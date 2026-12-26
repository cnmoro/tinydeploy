//! Queue, dispatch, results and polling.

use super::{App, Sched};
use crate::config::{Config, Credential, CredentialRef, Event, Job};
use crate::git;
use crate::model::{
    Assignment, Mode, PollRequest, PollResponse, Run, Status, Update, UpdateResponse, WatchSpec,
};
use crate::util::{self, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

/// Why a run is being created.
#[derive(Debug, Clone, Default)]
pub struct Trigger {
    pub kind: String,
    pub by: String,
    pub sha: String,
    pub git_ref: String,
    pub mode: Mode,
}

impl Trigger {
    pub fn new(kind: &str, by: &str) -> Trigger {
        Trigger {
            kind: kind.into(),
            by: by.into(),
            ..Default::default()
        }
    }

    pub fn at(mut self, sha: &str) -> Trigger {
        self.sha = sha.to_string();
        self
    }
}

/// A run started by a person for a specific commit is never merged with another.
fn pinned(run: &Run) -> bool {
    matches!(run.trigger.as_str(), "manual" | "api") && !run.sha.is_empty()
}

pub fn repo_key(repo: &str, branch: &str) -> String {
    format!("{}#{branch}", util::normalize_repo(repo))
}

/// Named locks of a job, plus one for its deploy directory.
fn locks_of(job: &Job, mode: Mode) -> Vec<String> {
    let mut locks = job.locks.clone();
    if mode == Mode::Deploy
        && let Some(d) = &job.deploy
    {
        locks.push(format!("directory {} on {}", d.dir.display(), job.agent));
    }
    locks
}

impl App {
    pub fn enqueue(&self, name: &str, trigger: Trigger) -> Result<String> {
        let config = self.config();
        let job = config
            .jobs
            .get(name)
            .ok_or_else(|| format!("unknown job '{name}'"))?;
        if !job.enabled {
            return Err(format!("job '{name}' is disabled"));
        }
        if !trigger.sha.is_empty()
            && (trigger.sha.len() < 7 || !trigger.sha.chars().all(|c| c.is_ascii_hexdigit()))
        {
            return Err(format!("invalid commit id '{}'", trigger.sha));
        }
        let mut st = self.state.lock().unwrap();
        let fresh_pinned =
            matches!(trigger.kind.as_str(), "manual" | "api") && !trigger.sha.is_empty();
        if !fresh_pinned
            && let Some(run) = st.live.iter_mut().find(|r| {
                r.job == name
                    && r.status == Status::Queued
                    && r.mode == trigger.mode
                    && r.git_ref == trigger.git_ref
                    && !pinned(r)
            })
        {
            run.sha = trigger.sha;
            run.trigger = trigger.kind;
            run.triggered_by = trigger.by;
            run.superseded += 1;
            self.store.save_run(run)?;
            let id = run.id();
            drop(st);
            self.wake.notify_all();
            return Ok(id);
        }
        let state = st.states.entry(name.to_string()).or_default();
        let number = state.next_number.max(self.store.last_number(name)) + 1;
        state.next_number = number;
        self.store.save_state(name, state);
        let run = Run {
            job: name.to_string(),
            number,
            status: Status::Queued,
            mode: trigger.mode,
            trigger: trigger.kind,
            triggered_by: trigger.by,
            sha: trigger.sha,
            git_ref: trigger.git_ref,
            agent: job.agent.clone(),
            queued_at: util::now(),
            ..Default::default()
        };
        self.store.save_run(&run)?;
        let id = run.id();
        st.live.push(run);
        drop(st);
        self.wake.notify_all();
        Ok(id)
    }

    fn credential(
        &self,
        config: &Config,
        reference: Option<&CredentialRef>,
        project: &str,
    ) -> Result<Option<Credential>> {
        let credential = match reference {
            None => return Ok(None),
            Some(CredentialRef::Inline(c)) => c.clone(),
            Some(CredentialRef::Named(n)) => config
                .server
                .credentials
                .get(n)
                .cloned()
                .ok_or_else(|| format!("unknown credential '{n}'"))?,
        };
        Ok(Some(Credential {
            username: self.vault.resolve(&credential.username, project)?,
            password: self.vault.resolve(&credential.password, project)?,
        }))
    }

    fn assignment(
        &self,
        config: &Config,
        job: &Job,
        run: &Run,
        previous_sha: String,
    ) -> Result<Assignment> {
        let project = job.project.as_str();
        let mut secrets = Vec::new();
        let credential = self.credential(config, job.credential.as_ref(), project)?;
        secrets.extend(credential.iter().map(|c| c.password.clone()));
        let mut watch = Vec::new();
        for w in &job.watch {
            let reference = w.credential.as_ref().or(job.credential.as_ref());
            let credential = self.credential(config, reference, project)?;
            secrets.extend(credential.iter().map(|c| c.password.clone()));
            watch.push(WatchSpec {
                repo: w.repo.clone(),
                branch: w.branch.clone(),
                env: w.env.clone(),
                credential,
            });
        }
        let urls = std::iter::once(&job.repo).chain(job.watch.iter().map(|w| &w.repo));
        secrets.extend(urls.filter_map(|u| util::url_password(u)));
        let mut env = BTreeMap::new();
        let project_env = config.server.projects.get(project).map(|p| &p.env);
        for (key, value) in project_env.into_iter().flatten().chain(&job.env) {
            let sensitive = value.starts_with("secret:") || value.starts_with("env:");
            // Merge request code is not trusted with secrets.
            if sensitive && run.mode == Mode::Test {
                continue;
            }
            let resolved = self.vault.resolve(value, project)?;
            if sensitive {
                secrets.push(resolved.clone());
            }
            env.insert(key.clone(), resolved);
        }
        let base = config.server.public_url.trim_end_matches('/');
        let url = if base.is_empty() {
            String::new()
        } else {
            format!("{base}/jobs/{}/runs/{}", job.name, run.number)
        };
        // Values that look like secrets must not be stored in the definition sent out.
        let mut job = job.clone();
        job.env.clear();
        job.credential = None;
        for w in &mut job.watch {
            w.credential = None;
        }
        let timeout = job.timeout.unwrap_or(config.server.defaults.timeout).0;
        Ok(Assignment {
            run: run.clone(),
            job,
            credential,
            watch,
            env,
            secrets,
            previous_sha,
            url,
            timeout,
        })
    }

    /// Picks the queued runs that `agent` can start now.
    fn dispatch(&self, st: &mut Sched, agent: &str) -> PollResponse {
        let config = self.config();
        let mut response = PollResponse::default();
        let cancel: Vec<String> = st
            .live
            .iter()
            .filter(|r| r.agent == agent && r.cancel_requested && r.status == Status::Running)
            .map(Run::id)
            .filter(|id| !st.cancel_sent.contains(id))
            .collect();
        st.cancel_sent.extend(cancel.iter().cloned());
        response.cancel = cancel;

        let mut busy: HashSet<String> = st
            .live
            .iter()
            .filter(|r| r.status == Status::Running)
            .map(|r| r.job.clone())
            .collect();
        let mut held: HashMap<String, String> = st
            .live
            .iter()
            .filter(|r| r.status == Status::Running)
            .flat_map(|r| r.locks.iter().map(|l| (l.clone(), r.id())))
            .collect();
        let used = st
            .live
            .iter()
            .filter(|r| r.status == Status::Running && r.agent == agent)
            .count();
        let mut free = self.slots(agent).saturating_sub(used);
        let mut failed = Vec::new();

        for i in 0..st.live.len() {
            if st.live[i].status != Status::Queued {
                continue;
            }
            let Some(job) = config.jobs.get(&st.live[i].job) else {
                failed.push((
                    st.live[i].id(),
                    "the job was removed or its file is invalid".to_string(),
                ));
                continue;
            };
            if job.agent != agent {
                continue;
            }
            let locks = locks_of(job, st.live[i].mode);
            let blocked = if !job.enabled {
                Some("the job is disabled".to_string())
            } else if busy.contains(&job.name) {
                Some("waiting for the previous run of this job".to_string())
            } else if let Some((lock, owner)) = locks.iter().find_map(|l| held.get_key_value(l)) {
                Some(format!("waiting for lock '{lock}' held by {owner}"))
            } else if free == 0 {
                Some(format!("waiting for a free slot on agent {agent}"))
            } else {
                None
            };
            if let Some(reason) = blocked {
                // Reserve its locks so that later runs cannot keep overtaking it.
                let id = st.live[i].id();
                for lock in locks {
                    held.entry(lock).or_insert_with(|| id.clone());
                }
                st.live[i].waiting = reason;
                continue;
            }
            let previous = st
                .states
                .get(&job.name)
                .map(|s| s.deployed_sha.clone())
                .unwrap_or_default();
            let mut run = st.live[i].clone();
            run.status = Status::Running;
            run.started_at = util::now();
            run.agent = agent.to_string();
            run.locks = locks.clone();
            run.waiting.clear();
            match self.assignment(&config, job, &run, previous) {
                Ok(assignment) => {
                    busy.insert(job.name.clone());
                    held.extend(locks.into_iter().map(|l| (l, run.id())));
                    free -= 1;
                    if let Err(e) = self.store.save_run(&run) {
                        eprintln!("{e}");
                    }
                    st.live[i] = run;
                    response.assignments.push(assignment);
                }
                Err(e) => failed.push((st.live[i].id(), e)),
            }
        }
        for (id, error) in failed {
            self.fail_now(st, &id, Status::Failed, &error);
        }
        response
    }

    /// Ends a run from the controller side, without an agent report.
    fn fail_now(&self, st: &mut Sched, id: &str, status: Status, error: &str) {
        let Some(i) = st.live.iter().position(|r| r.id() == id) else {
            return;
        };
        let (job, number) = (st.live[i].job.clone(), st.live[i].number);
        let size = std::fs::metadata(self.store.log_path(&job, number)).map_or(0, |m| m.len());
        let line = format!("[{}] {error}\n", util::fmt_clock(util::now()));
        let _ = self.store.append_log(&job, number, size, line.as_bytes());
        st.live[i].error = error.to_string();
        self.finish(st, i, status);
    }

    /// Long poll from an agent.
    pub fn poll_agent(&self, agent: &str, request: &PollRequest) -> PollResponse {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut st = self.state.lock().unwrap();
        let info = st.agents.entry(agent.to_string()).or_default();
        info.last_seen = util::now();
        info.disk_percent = request.disk_percent;
        info.version.clone_from(&request.version);
        let lost: Vec<String> = st
            .live
            .iter()
            .filter(|r| {
                r.agent == agent
                    && r.status == Status::Running
                    && util::now().saturating_sub(r.started_at) > 30
                    && !request.running.contains(&r.id())
            })
            .map(Run::id)
            .collect();
        for id in lost {
            self.fail_now(
                &mut st,
                &id,
                Status::Lost,
                "the agent no longer reports this run (was it restarted?)",
            );
        }
        loop {
            let response = self.dispatch(&mut st, agent);
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !response.assignments.is_empty()
                || !response.cancel.is_empty()
                || remaining.is_zero()
            {
                if let Some(info) = st.agents.get_mut(agent) {
                    info.last_seen = util::now();
                }
                return response;
            }
            st = self
                .wake
                .wait_timeout(st, remaining.min(Duration::from_secs(1)))
                .unwrap()
                .0;
        }
    }

    /// Progress report from an agent. `None` means the run is not its business.
    pub fn update(&self, agent: &str, update: Update) -> Option<UpdateResponse> {
        let mut st = self.state.lock().unwrap();
        if let Some(info) = st.agents.get_mut(agent) {
            info.last_seen = util::now();
        }
        let Some(i) = st.live.iter().position(|r| {
            r.job == update.job
                && r.number == update.number
                && r.agent == agent
                && r.status == Status::Running
        }) else {
            // Acknowledge repeats of a result that was already stored.
            let stored = self.store.load_run(&update.job, update.number)?;
            let done = stored.agent == agent
                && stored.status.finished()
                && update.finished == Some(stored.status);
            return done.then(|| UpdateResponse {
                cancel: false,
                log_offset: update.log_offset + update.log.len() as u64,
            });
        };
        let size = self
            .store
            .append_log(
                &update.job,
                update.number,
                update.log_offset,
                update.log.as_bytes(),
            )
            .map_err(|e| eprintln!("{e}"))
            .ok()?;
        let run = &mut st.live[i];
        let started = run.commit.sha.is_empty() && !update.commit.sha.is_empty();
        run.steps = update.steps;
        if !update.commit.sha.is_empty() {
            run.commit = update.commit;
        }
        run.tests = update.tests;
        run.warnings = update.warnings;
        run.error = update.error;
        let cancel = run.cancel_requested;
        if let Err(e) = self.store.save_run(run) {
            eprintln!("{e}");
        }
        if started {
            self.outbox.commit_status(&self.config(), &st.live[i]);
        }
        if let Some(status) = update.finished.filter(|s| s.finished()) {
            self.finish(&mut st, i, status);
        }
        Some(UpdateResponse {
            cancel,
            log_offset: size,
        })
    }

    fn finish(&self, st: &mut Sched, index: usize, status: Status) {
        let mut run = st.live.remove(index);
        st.cancel_sent.remove(&run.id());
        run.status = status;
        run.finished_at = util::now();
        run.waiting.clear();
        for step in run.steps.iter_mut().filter(|s| !s.status.finished()) {
            step.status = status;
            step.finished = run.finished_at;
        }
        if let Err(e) = self.store.save_run(&run) {
            eprintln!("{e}");
        }
        let config = self.config();
        let state = st.states.entry(run.job.clone()).or_default();
        let job = config.jobs.get(&run.job);
        if run.mode == Mode::Deploy {
            if run.commit.recent_since > 0 {
                state
                    .history
                    .learn(&run.commit.recent, run.commit.recent_since, run.finished_at);
            }
            state.last_status = Some(status);
            state.last_run = run.number;
            state.last_finished = run.finished_at;
            if status == Status::Success && !run.commit.sha.is_empty() {
                state.deployed_sha.clone_from(&run.commit.sha);
                state.deployed_at = run.finished_at;
                state.deployed_by = format!("#{}", run.number);
            }
            // Remember the head that was just built so polling does not repeat it.
            if let Some(job) = job
                && run.sha.is_empty()
                && !run.commit.sha.is_empty()
                && status != Status::Canceled
            {
                state
                    .seen
                    .insert(repo_key(&job.repo, &job.branch), run.commit.sha.clone());
            }
            if let Some(job) = job {
                self.announce(&config, job, &run, state);
            }
        }
        self.store.save_state(&run.job, state);
        if !run.commit.sha.is_empty() {
            self.outbox.commit_status(&config, &run);
        }
        let keep = job
            .and_then(|j| j.keep_runs)
            .unwrap_or(config.server.defaults.keep_runs);
        self.store.prune(&run.job, keep);
        self.wake.notify_all();
    }

    /// Decides which notifications a finished run produces.
    fn announce(&self, config: &Config, job: &Job, run: &Run, state: &mut crate::model::JobState) {
        let now = util::now();
        let names = job
            .notify
            .as_ref()
            .or_else(|| {
                config
                    .server
                    .projects
                    .get(&job.project)
                    .and_then(|p| p.notify.as_ref())
            })
            .unwrap_or(&config.server.notify);
        let first_failure = run.status.is_failure() && state.failing_since == 0;
        let recovered = run.status == Status::Success && state.failing_since != 0;
        if first_failure {
            state.failing_since = now;
        } else if recovered {
            state.failing_since = 0;
        }
        let muted = state.muted_until > now;
        let mut alerted = false;
        for name in names {
            let Some(n) = config.server.notifiers.get(name) else {
                continue;
            };
            let wants = |e: Event| n.on.contains(&e);
            let event = match run.status {
                s if s.is_failure() => {
                    let remind = n
                        .remind_every
                        .is_some_and(|d| now.saturating_sub(state.last_alert) >= d.0);
                    if (first_failure || remind) && wants(Event::Failure) {
                        Some(Event::Failure)
                    } else if s == Status::Timeout && first_failure && wants(Event::Aborted) {
                        Some(Event::Aborted)
                    } else {
                        None
                    }
                }
                Status::Success if recovered && wants(Event::Recovered) => Some(Event::Recovered),
                Status::Success => wants(Event::Success).then_some(Event::Success),
                Status::Canceled => wants(Event::Aborted).then_some(Event::Aborted),
                _ => None,
            };
            let Some(event) = event else { continue };
            alerted |= run.status.is_failure();
            if !muted {
                let tail = if event == Event::Failure && n.log_tail > 0 {
                    self.store.log_tail(&run.job, run.number, n.log_tail)
                } else {
                    String::new()
                };
                self.outbox.run(config, name, event, job, run, &tail);
            }
        }
        if alerted {
            state.last_alert = now;
        }
    }

    pub fn cancel(&self, job: &str, number: u64, by: &str) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        let id = format!("{job}#{number}");
        let Some(i) = st.live.iter().position(|r| r.id() == id) else {
            return Err(format!("{id} is not queued or running"));
        };
        self.store.event("cancel", format!("{id} canceled by {by}"));
        let offline_after = self.config().server.agent_offline_after.0.max(40);
        let offline = st
            .agents
            .get(&st.live[i].agent)
            .is_none_or(|a| util::now().saturating_sub(a.last_seen) > offline_after);
        if st.live[i].status == Status::Queued || offline {
            self.fail_now(&mut st, &id, Status::Canceled, &format!("canceled by {by}"));
        } else {
            st.live[i].cancel_requested = true;
            self.store.save_run(&st.live[i])?;
        }
        drop(st);
        self.wake.notify_all();
        Ok(())
    }

    pub fn mute(&self, job: &str, seconds: u64) -> Result<()> {
        if !self.config().jobs.contains_key(job) {
            return Err(format!("unknown job '{job}'"));
        }
        let mut st = self.state.lock().unwrap();
        let state = st.states.entry(job.to_string()).or_default();
        state.muted_until = if seconds == 0 {
            0
        } else {
            util::now().saturating_add(seconds)
        };
        self.store.save_state(job, state);
        Ok(())
    }

    /// Looks at the remote branches of one job and enqueues it when they moved.
    fn poll_job(
        &self,
        config: &Config,
        job: &Job,
        cache: &mut HashMap<String, Result<Option<String>>>,
    ) {
        let project = job.project.as_str();
        let mut heads = Vec::new();
        let mut error = String::new();
        let targets = std::iter::once((&job.repo, &job.branch, job.credential.as_ref(), true))
            .chain(job.watch.iter().map(|w| {
                (
                    &w.repo,
                    &w.branch,
                    w.credential.as_ref().or(job.credential.as_ref()),
                    false,
                )
            }));
        for (repo, branch, reference, main) in targets {
            let result = self
                .credential(config, reference, project)
                .and_then(|credential| {
                    let who = credential
                        .as_ref()
                        .map(|c| c.password.clone())
                        .unwrap_or_default();
                    cache
                        .entry(format!("{repo}#{branch}#{who}"))
                        .or_insert_with(|| git::remote_head(repo, branch, credential.as_ref()))
                        .clone()
                });
            match result {
                Ok(Some(sha)) => heads.push((repo_key(repo, branch), sha, main)),
                Ok(None) => {
                    error = format!(
                        "branch '{branch}' not found in {}",
                        util::normalize_repo(repo)
                    )
                }
                Err(e) => error = e,
            }
        }
        let mut changed_main = None;
        let mut changed_watch = false;
        {
            let mut st = self.state.lock().unwrap();
            let state = st.states.entry(job.name.clone()).or_default();
            let now = util::now();
            state.last_poll = now;
            let mut dirty = state.poll_error != error;
            state.poll_error.clone_from(&error);
            if !heads.is_empty() {
                dirty |= state.history.observe(now);
            }
            for (key, sha, main) in heads {
                // The first sighting is only recorded, so nothing is redeployed
                // just because a job was added.
                if let Some(old) = state.seen.insert(key, sha.clone()) {
                    if old != sha {
                        dirty = true;
                        if main {
                            changed_main = Some(sha);
                        } else {
                            changed_watch = true;
                        }
                    }
                } else {
                    dirty = true;
                }
            }
            if changed_main.is_some() || changed_watch {
                state.history.record(now, now);
            }
            if dirty {
                self.store.save_state(&job.name, state);
            }
            if let Some(sha) = &changed_main
                && job.triggers.webhook
                && state.webhook_seen
            {
                st.missed
                    .insert(job.name.clone(), (sha.clone(), util::now()));
            }
        }
        if error.is_empty() {
            self.clear_alert(&format!("poll:{}", job.name));
        } else {
            self.system_alert(
                &format!("poll:{}", job.name),
                "Cannot poll repository",
                &format!("{}: {error}", job.name),
            );
        }
        let trigger = match changed_main {
            Some(sha) => Trigger::new("poll", "new commit").at(&sha),
            None if changed_watch => Trigger::new("poll", "watched repository changed"),
            None => return,
        };
        if let Err(e) = self.enqueue(&job.name, trigger) {
            self.store.event("poll", format!("{}: {e}", job.name));
        }
    }

    /// Seconds until the next check of a job, logging when the rhythm changes.
    fn current_interval(&self, config: &Config, job: &Job) -> Option<u64> {
        let now = util::now();
        let mut st = self.state.lock().unwrap();
        let state = st.states.entry(job.name.clone()).or_default();
        let plan = job.check_interval(&config.server.defaults, &state.history, now)?;
        if state.poll_every != plan.seconds {
            if state.poll_every != 0 {
                self.store.event(
                    "polling",
                    format!(
                        "{}: now checked every {} instead of {} ({})",
                        job.name,
                        util::fmt_duration(plan.seconds),
                        util::fmt_duration(state.poll_every),
                        plan.reason
                    ),
                );
            }
            state.poll_every = plan.seconds;
            self.store.save_state(&job.name, state);
        }
        Some(plan.seconds)
    }

    pub(super) fn poll_loop(&self) {
        let mut next: HashMap<String, Instant> = HashMap::new();
        // When each job was last checked by this process.
        let mut last: HashMap<String, Instant> = HashMap::new();
        loop {
            let config = self.config();
            let mut cache = HashMap::new();
            next.retain(|name, _| config.jobs.contains_key(name));
            last.retain(|name, _| config.jobs.contains_key(name));
            for (i, job) in config.jobs.values().enumerate() {
                let Some(interval) = self.current_interval(&config, job).filter(|_| job.enabled)
                else {
                    next.remove(&job.name);
                    last.remove(&job.name);
                    continue;
                };
                // Spread the first checks so the Git server is not hit all at once.
                let first = *next.entry(job.name.clone()).or_insert_with(|| {
                    Instant::now() + Duration::from_millis(500 * i as u64 % 60_000)
                });
                let due = match last.get(&job.name) {
                    Some(checked) => checked.elapsed() >= Duration::from_secs(interval),
                    None => first <= Instant::now(),
                };
                if due {
                    self.poll_job(&config, job, &mut cache);
                    last.insert(job.name.clone(), Instant::now());
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}
