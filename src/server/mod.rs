//! The controller: configuration, background threads and HTTP routing.

mod api;
pub mod notify;
pub mod provider;
mod sched;
mod ui;
mod webhook;

use crate::agent::Agent;
use crate::config::{self, Config};
use crate::cron::Cron;
use crate::http::{self, Request, Response};
use crate::model::{JobState, Run};
use crate::store::Store;
use crate::util::{self, Context, Result};
use crate::vault::{Role, Vault};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, SystemTime};

pub use sched::Trigger;
use sched::repo_key as sched_repo_key;

#[derive(Default)]
pub struct AgentInfo {
    pub last_seen: u64,
    pub disk_percent: Option<u8>,
    pub version: String,
    offline_alerted: bool,
    disk_alerted: bool,
}

/// Everything the scheduler changes, behind one lock.
#[derive(Default)]
pub struct Sched {
    /// Queued and running runs, oldest first.
    pub live: Vec<Run>,
    pub states: BTreeMap<String, JobState>,
    pub agents: BTreeMap<String, AgentInfo>,
    /// Commits found by polling while the webhook should have reported them.
    missed: HashMap<String, (String, u64)>,
    cancel_sent: HashSet<String>,
    controller_disk_alerted: bool,
}

pub struct Session {
    pub user: String,
    pub csrf: String,
    pub expires: u64,
}

pub struct App {
    pub config_path: PathBuf,
    config: RwLock<Arc<Config>>,
    pub config_error: Mutex<String>,
    pub store: Store,
    pub vault: Vault,
    pub state: Mutex<Sched>,
    /// Signalled whenever there may be new work for an agent.
    pub wake: Condvar,
    pub outbox: notify::Outbox,
    local_token: String,
    pub sessions: Mutex<HashMap<String, Session>>,
    failed_logins: Mutex<HashMap<String, (u32, u64)>>,
    alerts: Mutex<HashMap<String, u64>>,
}

type Fingerprint = Vec<(PathBuf, Option<SystemTime>, u64)>;

fn fingerprint(config_path: &std::path::Path, jobs_dir: &std::path::Path) -> Fingerprint {
    let mut files = vec![config_path.to_path_buf()];
    files.extend(config::job_files(jobs_dir));
    files
        .into_iter()
        .map(|p| {
            let meta = std::fs::metadata(&p).ok();
            (
                p,
                meta.as_ref().and_then(|m| m.modified().ok()),
                meta.map_or(0, |m| m.len()),
            )
        })
        .collect()
}

impl App {
    pub fn config(&self) -> Arc<Config> {
        self.config.read().unwrap().clone()
    }

    pub fn reload(&self) {
        match config::load(&self.config_path) {
            Ok(mut new) => {
                let old = self.config();
                if new.server.listen != old.server.listen
                    || new.server.data_dir != old.server.data_dir
                {
                    self.store
                        .event("config", "changes to 'listen' or 'data_dir' need a restart");
                    new.server.data_dir = old.server.data_dir.clone();
                }
                if new.errors != old.errors {
                    for e in &new.errors {
                        eprintln!("configuration: {e}");
                        self.system_alert(&format!("job:{e}"), "Invalid job file", e);
                    }
                }
                *self.config.write().unwrap() = Arc::new(new);
                self.config_error.lock().unwrap().clear();
                self.store.event("config", "configuration loaded");
                self.sync_hooks_if_enabled();
                self.wake.notify_all();
            }
            Err(e) => {
                eprintln!("configuration not reloaded: {e}");
                self.system_alert("config", "Configuration not reloaded", &e);
                *self.config_error.lock().unwrap() = e;
            }
        }
    }

    fn sync_hooks_if_enabled(&self) {
        let config = self.config();
        if config.server.providers.values().any(|p| p.auto_hooks) {
            self.outbox.sync_hooks(config, true);
        }
    }

    /// Sends a `system` notification, at most once per hour for the same key.
    pub fn system_alert(&self, key: &str, title: &str, text: &str) {
        let now = util::now();
        {
            let mut alerts = self.alerts.lock().unwrap();
            if alerts
                .get(key)
                .is_some_and(|t| now.saturating_sub(*t) < 3600)
            {
                return;
            }
            alerts.insert(key.to_string(), now);
        }
        self.store.event("system", format!("{title}: {text}"));
        self.outbox.system(&self.config(), title, text);
    }

    fn clear_alert(&self, key: &str) {
        self.alerts.lock().unwrap().remove(key);
    }

    /// Returns the agent name that owns a bearer token.
    pub fn agent_for_token(&self, token: &str) -> Option<String> {
        if token.is_empty() {
            return None;
        }
        let config = self.config();
        if let Some(local) = &config.server.local_agent
            && util::ct_eq(token.as_bytes(), self.local_token.as_bytes())
        {
            return Some(local.name.clone());
        }
        config
            .server
            .agents
            .iter()
            .find(|(_, a)| {
                self.vault
                    .resolve(&a.token, "")
                    .is_ok_and(|t| !t.is_empty() && util::ct_eq(t.as_bytes(), token.as_bytes()))
            })
            .map(|(name, _)| name.clone())
    }

    pub fn slots(&self, agent: &str) -> usize {
        let config = self.config();
        match &config.server.local_agent {
            Some(l) if l.name == agent => l.slots,
            _ => config.server.agents.get(agent).map_or(0, |a| a.slots),
        }
    }

    /// Verifies a password, slowing down repeated failures.
    pub fn login(
        &self,
        user: &str,
        password: &str,
    ) -> std::result::Result<(String, Role), &'static str> {
        let now = util::now();
        {
            let failures = self.failed_logins.lock().unwrap();
            if failures
                .get(user)
                .is_some_and(|(n, t)| *n >= 10 && now.saturating_sub(*t) < 300)
            {
                return Err("Too many attempts. Wait five minutes.");
            }
        }
        let Some(role) = self.vault.check_password(user, password) else {
            let mut failures = self.failed_logins.lock().unwrap();
            if failures.len() > 1000 {
                failures.retain(|_, (_, t)| now.saturating_sub(*t) < 300);
            }
            let entry = failures.entry(user.to_string()).or_insert((0, now));
            if now.saturating_sub(entry.1) >= 300 {
                entry.0 = 0;
            }
            *entry = (entry.0 + 1, now);
            drop(failures);
            std::thread::sleep(Duration::from_millis(500));
            return Err("Wrong user name or password.");
        };
        self.failed_logins.lock().unwrap().remove(user);
        let id = util::random_token();
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, s| s.expires > now);
        sessions.insert(
            id.clone(),
            Session {
                user: user.to_string(),
                csrf: util::random_token(),
                expires: now + 43_200,
            },
        );
        Ok((id, role))
    }

    fn route(self: &Arc<Self>, request: Request) -> Response {
        let path = request.path.clone();
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        match segments.as_slice() {
            ["health"] => api::health(self),
            ["hook", provider] if request.method == "POST" => {
                webhook::receive(self, provider, &request)
            }
            ["agent", action] if request.method == "POST" => api::agent(self, action, &request),
            ["api", rest @ ..] => api::rest(self, rest, &request),
            ["metrics"] => api::metrics(self, &request),
            _ => ui::handle(self, &segments, &request),
        }
    }

    /// Enqueues jobs whose cron expression matches the current minute.
    fn run_cron(&self, minute: u64) {
        let config = self.config();
        for job in config.jobs.values().filter(|j| j.enabled) {
            if let Some(expr) = &job.triggers.cron
                && Cron::parse(expr).is_ok_and(|c| c.matches(minute * 60))
                && let Err(e) = self.enqueue(&job.name, Trigger::new("cron", "schedule"))
            {
                self.store.event("cron", format!("{}: {e}", job.name));
            }
        }
    }

    fn check_health(&self) {
        let config = self.config();
        let now = util::now();
        let offline_after = config.server.agent_offline_after.0.max(40);
        let limit = config.server.disk_warn_percent;
        let mut alerts = Vec::new();
        {
            let mut st = self.state.lock().unwrap();
            for (name, info) in &mut st.agents {
                let offline = now.saturating_sub(info.last_seen) > offline_after;
                if offline && !info.offline_alerted {
                    alerts.push((
                        format!("offline:{name}:{now}"),
                        format!("Agent {name} is offline"),
                        "no contact with the controller".to_string(),
                    ));
                } else if !offline && info.offline_alerted {
                    alerts.push((
                        format!("online:{name}:{now}"),
                        format!("Agent {name} is back"),
                        "connected again".to_string(),
                    ));
                }
                info.offline_alerted = offline;
                let full = info.disk_percent.is_some_and(|p| p >= limit);
                if full && !info.disk_alerted {
                    let used = info.disk_percent.unwrap_or(0);
                    alerts.push((
                        format!("disk:{name}:{now}"),
                        format!("Disk almost full on {name}"),
                        format!("{used}% used"),
                    ));
                }
                info.disk_alerted = full;
            }
            let late: Vec<(String, String)> = st
                .missed
                .iter()
                .filter(|(_, (_, since))| now.saturating_sub(*since) > 120)
                .map(|(job, (sha, _))| (job.clone(), sha.clone()))
                .collect();
            for (job, sha) in late {
                st.missed.remove(&job);
                alerts.push((
                    format!("missed:{job}"),
                    "Webhook did not arrive".to_string(),
                    format!(
                        "{job}: commit {} was found by polling only",
                        util::truncate(&sha, 8)
                    ),
                ));
            }
        }
        // Like the agents' disks, reported once until there is room again.
        let full = util::disk_percent(&config.server.data_dir).is_some_and(|p| p >= limit);
        if full
            != std::mem::replace(
                &mut self.state.lock().unwrap().controller_disk_alerted,
                full,
            )
            && full
        {
            alerts.push((
                format!("disk:controller:{now}"),
                "Disk almost full on the controller".to_string(),
                "check the data directory".to_string(),
            ));
        }
        for (key, title, text) in alerts {
            self.system_alert(&key, &title, &text);
        }
    }

    fn housekeeping(self: Arc<Self>) {
        let mut seen = fingerprint(&self.config_path, &self.config().server.jobs_dir);
        let mut minute = util::now() / 60;
        let mut ticks = 0u64;
        loop {
            std::thread::sleep(Duration::from_secs(1));
            ticks += 1;
            if ticks.is_multiple_of(2) {
                let current = fingerprint(&self.config_path, &self.config().server.jobs_dir);
                if current != seen {
                    seen = current;
                    self.reload();
                }
            }
            let now = util::now() / 60;
            if now != minute {
                minute = now;
                self.run_cron(minute);
            }
            if ticks.is_multiple_of(10) {
                self.check_health();
            }
        }
    }
}

/// Address the built-in agent uses to reach its own controller.
fn loopback(address: SocketAddr) -> String {
    let port = address.port();
    match address.ip() {
        ip if !ip.is_unspecified() => format!("http://{address}"),
        std::net::IpAddr::V4(_) => format!("http://127.0.0.1:{port}"),
        std::net::IpAddr::V6(_) => format!("http://[::1]:{port}"),
    }
}

pub fn run(config_path: PathBuf) -> Result<()> {
    let config = config::load(&config_path)?;
    let data = config.server.data_dir.clone();
    std::fs::create_dir_all(&data).context("creating data directory")?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700));
    }
    let _lock = util::FileLock::acquire(&data.join("server.lock"))?;
    let listener = TcpListener::bind(&config.server.listen)
        .context(format!("cannot listen on {}", config.server.listen))?;
    let address = listener.local_addr().context("reading listen address")?;
    let store = Store::open(data.clone())?;
    let vault = Vault::new(&data);
    let mut sched = Sched {
        states: store.load_states(),
        live: store.unfinished(),
        ..Default::default()
    };
    // Give known agents time to reconnect before reporting them offline.
    for name in config.server.agents.keys() {
        sched.agents.insert(
            name.clone(),
            AgentInfo {
                last_seen: util::now(),
                ..Default::default()
            },
        );
    }
    for e in &config.errors {
        eprintln!("configuration: {e}");
    }
    let outbox = notify::Outbox::start(vault.clone());
    let app = Arc::new(App {
        config_path,
        config: RwLock::new(Arc::new(config)),
        config_error: Mutex::new(String::new()),
        store,
        vault,
        state: Mutex::new(sched),
        wake: Condvar::new(),
        outbox,
        local_token: util::random_token(),
        sessions: Mutex::default(),
        failed_logins: Mutex::default(),
        alerts: Mutex::default(),
    });
    {
        let app = app.clone();
        app.outbox.set_log(Box::new({
            let app = Arc::downgrade(&app);
            move |kind, text| {
                if let Some(app) = app.upgrade() {
                    app.store.event(kind, text);
                }
            }
        }));
    }
    let config = app.config();
    println!(
        "tinydeploy {} listening on http://{address} with {} job(s)",
        env!("CARGO_PKG_VERSION"),
        config.jobs.len()
    );
    if app.vault.users()?.is_empty() {
        println!("no users yet: run 'tinydeploy user add admin' to sign in to the web interface");
    }
    {
        let app = app.clone();
        std::thread::spawn(move || app.housekeeping());
    }
    {
        let app = app.clone();
        std::thread::spawn(move || app.poll_loop());
    }
    app.sync_hooks_if_enabled();
    if config.server.local_agent.is_some() {
        let agent = Agent {
            server: loopback(address),
            token: app.local_token.clone(),
            data: data.join("agent"),
        };
        std::thread::spawn(move || {
            if let Err(e) = agent.run() {
                eprintln!("local agent: {e}");
            }
        });
    }
    let handler = app.clone();
    http::serve(listener, Arc::new(move |request| handler.route(request)));
    Ok(())
}
