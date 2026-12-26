//! Command line: administration on the server and a remote client.

use crate::client;
use crate::config::{self, Config};
use crate::jenkins;
use crate::server::{notify, provider};
use crate::util::{self, Context, Result};
use crate::vault::{Role, Vault};
use serde_json::{Value, json};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Arguments split into positionals and `--options`.
pub struct Args {
    words: Vec<String>,
    options: Vec<(String, Option<String>)>,
}

const VALUE_OPTIONS: &[&str] = &[
    "config",
    "server",
    "token-file",
    "data",
    "role",
    "out",
    "agent",
    "sha",
];

impl Args {
    pub fn parse(raw: impl IntoIterator<Item = String>) -> Result<Args> {
        let mut args = Args {
            words: Vec::new(),
            options: Vec::new(),
        };
        let mut raw = raw.into_iter();
        while let Some(a) = raw.next() {
            let name = match a.as_str() {
                "-c" => "config".to_string(),
                "-o" => "out".to_string(),
                "-f" => "follow".to_string(),
                _ => match a.strip_prefix("--") {
                    Some(n) => n.to_string(),
                    None => {
                        args.words.push(a);
                        continue;
                    }
                },
            };
            if let Some((n, v)) = name.split_once('=') {
                args.options.push((n.to_string(), Some(v.to_string())));
            } else if VALUE_OPTIONS.contains(&name.as_str()) {
                let value = raw
                    .next()
                    .ok_or_else(|| format!("--{name} needs a value"))?;
                args.options.push((name, Some(value)));
            } else {
                args.options.push((name, None));
            }
        }
        Ok(args)
    }

    pub fn flag(&self, name: &str) -> bool {
        self.options.iter().any(|(n, _)| n == name)
    }

    pub fn option(&self, name: &str) -> Option<&str> {
        self.options
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .and_then(|(_, v)| v.as_deref())
    }

    pub fn word(&self, index: usize) -> Option<&str> {
        self.words.get(index).map(String::as_str)
    }

    pub fn need(&self, index: usize, what: &str) -> Result<&str> {
        self.word(index)
            .ok_or_else(|| format!("missing {what} (see: tinydeploy help)"))
    }

    pub fn config_path(&self) -> PathBuf {
        self.option("config")
            .map(str::to_string)
            .or_else(|| std::env::var("TINYDEPLOY_CONFIG").ok())
            .unwrap_or_else(|| "tinydeploy.yml".into())
            .into()
    }
}

/// Reads a secret value from a pipe, or from the terminal without echo.
fn read_hidden(prompt: &str) -> Result<String> {
    let stdin = std::io::stdin();
    let terminal = stdin.is_terminal();
    let mut value = String::new();
    if terminal {
        eprint!("{prompt}: ");
        std::io::stderr().flush().ok();
        set_echo(false);
        let read = stdin.lock().read_line(&mut value);
        set_echo(true);
        eprintln!();
        read.context("reading input")?;
    } else {
        use std::io::Read;
        stdin
            .lock()
            .read_to_string(&mut value)
            .context("reading input")?;
    }
    let value = value.trim_end_matches(['\n', '\r']).to_string();
    if value.is_empty() {
        Err("empty value".into())
    } else {
        Ok(value)
    }
}

fn set_echo(on: bool) {
    // SAFETY: termios is plain data; both calls only use the pointer passed in.
    unsafe {
        let mut term: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut term) == 0 {
            if on {
                term.c_lflag |= libc::ECHO;
            } else {
                term.c_lflag &= !libc::ECHO;
            }
            libc::tcsetattr(0, libc::TCSANOW, &term);
        }
    }
}

fn vault(args: &Args) -> Result<Vault> {
    Ok(Vault::new(
        config::load_server(&args.config_path())?.data_dir,
    ))
}

fn role(args: &Args, default: Role) -> Result<Role> {
    args.option("role").map_or(Ok(default), str::parse)
}

const CONFIG_TEMPLATE: &str = r#"# tinydeploy configuration. Run `tinydeploy manual` for every option.
listen: 127.0.0.1:8420
public_url: http://127.0.0.1:8420   # address used in links and webhooks
data_dir: data
jobs_dir: jobs

local_agent:          # run jobs on this machine
  name: local
  slots: 2

# agents:
#   build2: { token: "secret:agent-build2", slots: 2 }

# credentials:
#   git: { username: oauth2, password: "secret:git-token" }

# providers:
#   gitlab:
#     type: gitlab
#     url: https://gitlab.example.com
#     token: secret:gitlab-api
#     webhook_secret: secret:hook-secret
#     commit_status: true
#     auto_hooks: true

# notifiers:
#   team:
#     type: ntfy
#     server: https://ntfy.sh
#     topic: secret:ntfy-topic
#     on: [failure, recovered, system]
# notify: [team]

defaults:
  poll: 5m
  adaptive_poll: true # check quiet repositories less often, never more often than 'poll'
  poll_max: 24h
  timeout: 1h
  keep_runs: 30
"#;

const JOB_TEMPLATE: &str = r#"# Example job. Edit it and set `enabled: true`.
enabled: false
repo: https://git.example.com/group/app.git
branch: main
agent: local
test:
  - name: unit tests
    run: docker build --target test .
deploy:
  dir: /srv/app
steps:
  - name: deploy
    run: |
      docker compose build
      docker compose up -d
verify:
  compose_dir: .
"#;

pub fn init(args: &Args) -> Result<()> {
    let dir = PathBuf::from(args.word(1).unwrap_or("."));
    let config = dir.join("tinydeploy.yml");
    if config.exists() {
        return Err(format!("{} already exists", config.display()));
    }
    util::write_atomic(&config, CONFIG_TEMPLATE.as_bytes(), 0o640)?;
    let job = dir.join("jobs/example.yml");
    if !job.exists() {
        util::write_atomic(&job, JOB_TEMPLATE.as_bytes(), 0o640)?;
    }
    println!("created {} and {}", config.display(), job.display());
    println!(
        "next: tinydeploy user add admin -c {0}  &&  tinydeploy server -c {0}",
        config.display()
    );
    Ok(())
}

fn load_checked(args: &Args) -> Result<Config> {
    let config = config::load(&args.config_path())?;
    for e in &config.errors {
        eprintln!("error: {e}");
    }
    Ok(config)
}

pub fn validate(args: &Args) -> Result<()> {
    let config = load_checked(args)?;
    let vault = Vault::new(&config.server.data_dir);
    let mut missing = std::collections::BTreeSet::new();
    let mut check = |value: &str, project: &str| {
        if value.starts_with("secret:") && vault.resolve(value, project).is_err() {
            missing.insert(value.trim_start_matches("secret:").to_string());
        }
    };
    let server = &config.server;
    for a in server.agents.values() {
        check(&a.token, "");
    }
    for p in server.providers.values() {
        check(&p.webhook_secret, "");
        p.token.iter().for_each(|t| check(t, ""));
    }
    for n in server.notifiers.values() {
        [&n.token, &n.password, &n.username]
            .into_iter()
            .flatten()
            .for_each(|v| check(v, ""));
        check(&n.topic, "");
    }
    for job in config.jobs.values() {
        use config::CredentialRef;
        let references = job
            .credential
            .iter()
            .chain(job.watch.iter().filter_map(|w| w.credential.as_ref()));
        for reference in references {
            let credential = match reference {
                CredentialRef::Named(n) => server.credentials.get(n),
                CredentialRef::Inline(c) => Some(c),
            };
            if let Some(c) = credential {
                check(&c.username, &job.project);
                check(&c.password, &job.project);
            }
        }
        job.env.values().for_each(|v| check(v, &job.project));
    }
    for name in &missing {
        eprintln!("warning: secret '{name}' is not set");
    }
    println!(
        "{} job(s) valid, {} invalid",
        config.jobs.len(),
        config.errors.len()
    );
    if config.errors.is_empty() {
        Ok(())
    } else {
        Err("the configuration has errors".into())
    }
}

pub fn secret(args: &Args) -> Result<()> {
    let vault = vault(args)?;
    match args.need(1, "action (set, list, rm)")? {
        "set" => {
            let name = args.need(2, "secret name")?;
            vault.set_secret(name, Some(&read_hidden("value")?))?;
            println!("secret '{name}' saved");
        }
        "list" => vault.secrets()?.keys().for_each(|k| println!("{k}")),
        "rm" => {
            let name = args.need(2, "secret name")?;
            if !vault.set_secret(name, None)? {
                return Err(format!("no secret named '{name}'"));
            }
        }
        other => return Err(format!("unknown action '{other}'")),
    }
    Ok(())
}

pub fn user(args: &Args) -> Result<()> {
    let vault = vault(args)?;
    match args.need(1, "action (add, passwd, list, rm)")? {
        action @ ("add" | "passwd") => {
            let name = args.need(2, "user name")?;
            let exists = vault.users()?.contains_key(name);
            if action == "add" && exists {
                return Err(format!("user '{name}' exists; use 'user passwd'"));
            }
            if action == "passwd" && !exists {
                return Err(format!("no user named '{name}'"));
            }
            let chosen = args.option("role").map(str::parse).transpose()?;
            vault.set_user(name, &read_hidden("password")?, chosen)?;
            println!("user '{name}' saved");
        }
        "list" => vault
            .users()?
            .iter()
            .for_each(|(n, u)| println!("{n}\t{:?}", u.role)),
        "rm" => {
            let name = args.need(2, "user name")?;
            if !vault.remove_user(name)? {
                return Err(format!("no user named '{name}'"));
            }
        }
        other => return Err(format!("unknown action '{other}'")),
    }
    Ok(())
}

pub fn token(args: &Args) -> Result<()> {
    let vault = vault(args)?;
    match args.need(1, "action (create, list, rm)")? {
        "create" => {
            let name = args.need(2, "token name")?;
            let secret = vault.create_token(name, role(args, Role::Operator)?)?;
            println!("{secret}");
            eprintln!("save it now; it cannot be shown again");
        }
        "list" => vault
            .tokens()?
            .iter()
            .for_each(|(n, t)| println!("{n}\t{:?}\t{}", t.role, util::fmt_time(t.created))),
        "rm" => {
            let name = args.need(2, "token name")?;
            if !vault.remove_token(name)? {
                return Err(format!("no token named '{name}'"));
            }
        }
        other => return Err(format!("unknown action '{other}'")),
    }
    Ok(())
}

pub fn hooks(args: &Args) -> Result<()> {
    if args.need(1, "action (sync)")? != "sync" {
        return Err("the only action is 'sync'".into());
    }
    let config = load_checked(args)?;
    let vault = Vault::new(&config.server.data_dir);
    let lines = provider::sync_hooks(&config, &vault, false, args.flag("dry-run"));
    if lines.is_empty() {
        println!("no repository belongs to a configured provider");
    }
    lines.iter().for_each(|l| println!("{l}"));
    Ok(())
}

pub fn notify_test(args: &Args) -> Result<()> {
    let server = config::load_server(&args.config_path())?;
    let name = args.need(1, "notifier name")?;
    let notifier = server
        .notifiers
        .get(name)
        .ok_or_else(|| format!("unknown notifier '{name}'"))?;
    let vault = Vault::new(&server.data_dir);
    let message = notify::Message {
        title: "tinydeploy test".into(),
        body: "This notification channel works.".into(),
        priority: 3,
        tags: vec!["white_check_mark".into()],
        data: json!({"event": "test"}),
        ..Default::default()
    };
    notify::deliver(notifier, &message, &vault).map_err(|(e, _)| e)?;
    println!("sent");
    Ok(())
}

pub fn import_jenkins(args: &Args) -> Result<()> {
    let home = args.need(1, "JENKINS_HOME directory")?;
    let out = args.option("out").unwrap_or("jobs");
    let options = jenkins::Options {
        agent: args.option("agent").unwrap_or("local").to_string(),
        enable: args.flag("enable"),
    };
    let report = jenkins::import(Path::new(home), Path::new(out), &options)?;
    println!("wrote {} job file(s) to {out}", report.written.len());
    if !options.enable {
        println!("they are disabled: review each one and set 'enabled: true'");
    }
    for (title, lines) in [
        ("skipped", &report.skipped),
        ("check by hand", &report.notes),
    ] {
        if !lines.is_empty() {
            println!("\n{title}:");
            lines.iter().for_each(|l| println!("  {l}"));
        }
    }
    if !report.secrets.is_empty() {
        println!("\nsecrets to set (tinydeploy secret set NAME):");
        report.secrets.iter().for_each(|s| println!("  {s}"));
    }
    Ok(())
}

pub fn backup(args: &Args) -> Result<()> {
    let target = args.need(1, "archive name, e.g. backup.tar.gz")?;
    let path = args.config_path();
    let server = config::load_server(&path)?;
    let full = std::fs::canonicalize(&path).context("configuration path")?;
    let mut cmd = std::process::Command::new("tar");
    cmd.arg("czf").arg(target).arg("--exclude=*.lock");
    // Checkouts and temporary files are rebuilt by the agent when needed.
    for skipped in ["work", "tmp", "spool"] {
        cmd.arg(format!(
            "--exclude={}",
            server.data_dir.join("agent").join(skipped).display()
        ));
    }
    for item in [&full, &server.jobs_dir, &server.data_dir] {
        cmd.arg(item);
    }
    // SAFETY: umask only changes the permissions of files created from now on.
    unsafe { libc::umask(0o077) };
    if !cmd.status().context("running tar")?.success() {
        return Err("tar failed".into());
    }
    println!("{target} contains the encryption key: keep it private");
    Ok(())
}

pub fn systemd(args: &Args) -> Result<()> {
    let exe = std::env::current_exe()
        .context("finding the program")?
        .display()
        .to_string();
    let (description, command) = match args.need(1, "role (server or agent)")? {
        "server" => (
            "tinydeploy controller",
            format!("{exe} server -c /etc/tinydeploy/tinydeploy.yml"),
        ),
        "agent" => (
            "tinydeploy agent",
            format!(
                "{exe} agent --server https://deploy.example.com --token-file /etc/tinydeploy/agent.token --data /var/lib/tinydeploy-agent"
            ),
        ),
        _ => return Err("choose 'server' or 'agent'".into()),
    };
    println!(
        "[Unit]\nDescription={description}\nAfter=network-online.target docker.service\nWants=network-online.target\n\n\
         [Service]\nUser=tinydeploy\nSupplementaryGroups=docker\nExecStart={command}\nRestart=always\nRestartSec=5\n\
         Environment=HOME=/var/lib/tinydeploy\n\n[Install]\nWantedBy=multi-user.target"
    );
    Ok(())
}

struct Remote {
    url: String,
    token: String,
}

impl Remote {
    fn new(args: &Args) -> Result<Remote> {
        let url = args
            .option("server")
            .map(str::to_string)
            .or_else(|| std::env::var("TINYDEPLOY_URL").ok())
            .ok_or("set TINYDEPLOY_URL or pass --server")?;
        let token = match args.option("token-file") {
            Some(f) => std::fs::read_to_string(f).context(f)?.trim().to_string(),
            None => std::env::var("TINYDEPLOY_TOKEN")
                .map_err(|_| "set TINYDEPLOY_TOKEN or pass --token-file")?,
        };
        Ok(Remote {
            url: url.trim_end_matches('/').to_string(),
            token,
        })
    }

    fn call(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
        let auth = format!("Bearer {}", self.token);
        let data = body.map(|b| b.to_string().into_bytes());
        let reply = client::request(
            method,
            &format!("{}{path}", self.url),
            &[
                ("authorization", &auth),
                ("content-type", "application/json"),
            ],
            data.as_deref(),
            Duration::from_secs(30),
        )?;
        let value: Value = reply.json()?;
        if reply.ok() {
            Ok(value)
        } else {
            Err(value["error"]
                .as_str()
                .map_or_else(|| format!("status {}", reply.status), str::to_string))
        }
    }

    /// Prints a run log, waiting for new lines when `follow` is set.
    fn log(&self, job: &str, number: u64, follow: bool) -> Result<String> {
        let mut offset = 0;
        loop {
            let reply = self.call(
                "GET",
                &format!("/api/runs/{job}/{number}/log?offset={offset}"),
                None,
            )?;
            let data = reply["data"].as_str().unwrap_or_default();
            print!("{data}");
            std::io::stdout().flush().ok();
            offset = reply["offset"].as_u64().unwrap_or(offset);
            let status = reply["status"].as_str().unwrap_or_default().to_string();
            if !data.is_empty() {
                continue;
            }
            if !follow || reply["done"].as_bool() == Some(true) {
                return Ok(status);
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

pub fn remote(command: &str, args: &Args) -> Result<()> {
    let remote = Remote::new(args)?;
    let job = || -> Result<&str> {
        let name = args.need(1, "job name")?;
        if util::valid_name(name) {
            Ok(name)
        } else {
            Err(format!("invalid job name '{name}'"))
        }
    };
    let finish = |status: String| match status.as_str() {
        "success" | "running" | "queued" => Ok(()),
        other => Err(format!("run {other}")),
    };
    match command {
        "jobs" => {
            let jobs = remote.call("GET", "/api/jobs", None)?;
            if args.flag("json") {
                println!("{jobs}");
                return Ok(());
            }
            for j in jobs.as_array().into_iter().flatten() {
                let every = j["poll_every"].as_u64().map_or(String::new(), |s| {
                    format!(" every {}", util::fmt_duration(s))
                });
                println!(
                    "{:<40} {:<10} {:<8}{every}{}",
                    j["name"].as_str().unwrap_or(""),
                    j["last_status"].as_str().unwrap_or("-"),
                    util::truncate(j["deployed_sha"].as_str().unwrap_or(""), 8),
                    if j["enabled"].as_bool() == Some(false) {
                        " (disabled)"
                    } else {
                        ""
                    }
                );
            }
        }
        "run" => {
            let name = job()?;
            let body = json!({"sha": args.option("sha").unwrap_or("")});
            let reply = remote.call("POST", &format!("/api/jobs/{name}/run"), Some(body))?;
            let number = reply["number"].as_u64().ok_or("unexpected response")?;
            eprintln!("queued {name} #{number}");
            if args.flag("follow") {
                return finish(remote.log(name, number, true)?);
            }
        }
        "runs" => {
            let runs = remote.call("GET", &format!("/api/jobs/{}/runs", job()?), None)?;
            if args.flag("json") {
                println!("{runs}");
                return Ok(());
            }
            for r in runs.as_array().into_iter().flatten().take(20) {
                println!(
                    "#{:<6} {:<9} {:<13} {} {}",
                    r["number"],
                    r["status"].as_str().unwrap_or(""),
                    r["trigger"].as_str().unwrap_or(""),
                    util::fmt_time(r["queued_at"].as_u64().unwrap_or(0)),
                    util::truncate(r["commit"]["message"].as_str().unwrap_or(""), 60)
                );
            }
        }
        "logs" => {
            let name = job()?;
            let number = match args.word(2) {
                Some(n) => n.parse().map_err(|_| "the run number must be a number")?,
                None => remote.call("GET", &format!("/api/jobs/{name}/runs"), None)?[0]["number"]
                    .as_u64()
                    .ok_or("this job has no runs")?,
            };
            let status = remote.log(name, number, args.flag("follow"))?;
            if args.flag("follow") {
                return finish(status);
            }
        }
        "cancel" => {
            let number: u64 = args
                .need(2, "run number")?
                .parse()
                .map_err(|_| "the run number must be a number")?;
            remote.call(
                "POST",
                &format!("/api/runs/{}/{number}/cancel", job()?),
                Some(json!({})),
            )?;
        }
        other => return Err(format!("unknown command '{other}'")),
    }
    Ok(())
}
