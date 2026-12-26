//! Runs one assignment on an agent.

use crate::adaptive;
use crate::client;
use crate::config::{Pipeline, Step, Verify};
use crate::git;
use crate::junit;
use crate::model::{Assignment, CommitInfo, Mode, Status, StepState, TestSummary};
use crate::util::{self, Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_LINE: usize = 16 * 1024;
const MAX_LOG: u64 = 50 * 1024 * 1024;

/// Writes timestamped lines, with secrets removed, to the run log.
#[derive(Clone)]
pub struct Logger {
    file: Arc<Mutex<(fs::File, u64)>>,
    secrets: Arc<Vec<String>>,
}

impl Logger {
    pub fn open(path: &Path, secrets: Vec<String>) -> Result<Logger> {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path)
            .context("creating log")?;
        Ok(Logger {
            file: Arc::new(Mutex::new((file, 0))),
            secrets: Arc::new(secrets),
        })
    }

    pub fn line(&self, text: &str) {
        let text = util::mask(text, &self.secrets);
        let mut guard = self.file.lock().unwrap();
        if guard.1 > MAX_LOG {
            return;
        }
        let mut entry = format!(
            "[{}] {}\n",
            util::fmt_clock(util::now()),
            util::truncate(&text, MAX_LINE)
        );
        guard.1 += entry.len() as u64;
        if guard.1 > MAX_LOG {
            entry.push_str("log limit of 50 MB reached; further output is discarded\n");
        }
        let _ = guard.0.write_all(entry.as_bytes());
    }

    fn mask(&self, text: &str) -> String {
        util::mask(text, &self.secrets)
    }

    fn pipe(&self, reader: impl Read + Send + 'static) -> std::thread::JoinHandle<()> {
        let log = self.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match (&mut reader)
                    .take(MAX_LINE as u64)
                    .read_until(b'\n', &mut buf)
                {
                    Ok(0) | Err(_) => break,
                    Ok(_) => log.line(String::from_utf8_lossy(&buf).trim_end_matches(['\n', '\r'])),
                }
            }
        })
    }
}

/// Progress shared with the thread that reports to the controller.
#[derive(Default, Clone)]
pub struct Progress {
    pub steps: Vec<StepState>,
    pub commit: CommitInfo,
    pub tests: Option<TestSummary>,
    pub warnings: Vec<String>,
    pub finished: Option<Status>,
    pub error: String,
}

enum Stop {
    Failed(String),
    Canceled,
    Timeout(String),
}

impl From<String> for Stop {
    fn from(message: String) -> Stop {
        Stop::Failed(message)
    }
}

struct Runner<'a> {
    a: &'a Assignment,
    data: &'a Path,
    log: Logger,
    progress: Arc<Mutex<Progress>>,
    cancel: Arc<AtomicBool>,
    deadline: Instant,
    env: BTreeMap<String, String>,
    changed: Option<Vec<String>>,
}

pub fn execute(
    a: &Assignment,
    data: &Path,
    log: Logger,
    progress: Arc<Mutex<Progress>>,
    cancel: Arc<AtomicBool>,
) {
    let deadline = Instant::now() + Duration::from_secs(a.timeout.max(1));
    let mut runner = Runner {
        a,
        data,
        log: log.clone(),
        progress: progress.clone(),
        cancel,
        deadline,
        env: BTreeMap::new(),
        changed: None,
    };
    let result = runner.run();
    let (status, message) = match result {
        Ok(()) => (Status::Success, String::new()),
        Err(Stop::Failed(m)) => (Status::Failed, m),
        Err(Stop::Canceled) => (Status::Canceled, "canceled".into()),
        Err(Stop::Timeout(m)) => (Status::Timeout, m),
    };
    let message = log.mask(&message);
    if !message.is_empty() {
        log.line(&format!("ERROR: {message}"));
    }
    log.line(&format!("finished: {}", status.name()));
    let mut p = progress.lock().unwrap();
    for step in p.steps.iter_mut().filter(|s| !s.status.finished()) {
        step.status = status;
        step.finished = util::now();
    }
    p.error = message;
    p.finished = Some(status);
}

impl Runner<'_> {
    fn check(&self) -> std::result::Result<(), Stop> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(Stop::Canceled);
        }
        if Instant::now() >= self.deadline {
            return Err(Stop::Timeout(format!(
                "job timeout of {} reached",
                util::fmt_duration(self.a.timeout)
            )));
        }
        Ok(())
    }

    fn sleep(&self, time: Duration) -> std::result::Result<(), Stop> {
        let end = Instant::now() + time;
        while Instant::now() < end {
            self.check()?;
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    fn warn(&self, message: String) {
        self.log.line(&format!("WARNING: {message}"));
        self.progress.lock().unwrap().warnings.push(message);
    }

    fn begin(&self, name: &str) -> usize {
        let mut p = self.progress.lock().unwrap();
        p.steps.push(StepState {
            name: name.to_string(),
            status: Status::Running,
            started: util::now(),
            ..Default::default()
        });
        self.log.line(&format!("=== {name}"));
        p.steps.len() - 1
    }

    fn end(&self, index: usize, status: Status) {
        let mut p = self.progress.lock().unwrap();
        p.steps[index].status = status;
        p.steps[index].finished = util::now();
    }

    fn stage<T>(
        &mut self,
        name: &str,
        work: impl FnOnce(&mut Self) -> std::result::Result<T, Stop>,
    ) -> std::result::Result<T, Stop> {
        self.check()?;
        let index = self.begin(name);
        let result = work(self);
        self.end(
            index,
            match &result {
                Ok(_) => Status::Success,
                Err(Stop::Failed(_)) => Status::Failed,
                Err(Stop::Canceled) => Status::Canceled,
                Err(Stop::Timeout(_)) => Status::Timeout,
            },
        );
        result
    }

    fn run(&mut self) -> std::result::Result<(), Stop> {
        let a = self.a;
        let workspace = self.data.join("work").join(&a.job.name).join("src");
        let git_ref = if a.run.git_ref.is_empty() {
            a.job.branch.clone()
        } else {
            a.run.git_ref.clone()
        };
        self.log.line(&format!(
            "run {} on agent {} ({})",
            a.run.id(),
            a.run.agent,
            a.run.trigger
        ));

        let sha = self.stage("checkout", |r| {
            let sha = git::checkout(
                &workspace,
                &a.job.repo,
                &git_ref,
                &a.run.sha,
                a.credential.as_ref(),
            )?;
            r.describe(&workspace, &sha)?;
            Ok(sha)
        })?;
        self.changed = git::changed_files(&workspace, &a.previous_sha, &sha);
        self.prepare_env(&workspace, &sha)?;

        let mut pipeline = Pipeline {
            test: a.job.test.clone(),
            reports: a.job.reports.clone(),
            steps: a.job.steps.clone(),
            verify: a.job.verify.clone(),
            post: a.job.post.clone(),
        };
        if let Some(file) = &a.job.pipeline_file {
            let path = workspace.join(file);
            // A symlink in the repository must not point outside of it.
            let real = fs::canonicalize(&path).context(format!("pipeline file {file}"))?;
            if !real.starts_with(fs::canonicalize(&workspace).context("workspace")?) {
                return Err(Stop::Failed(format!(
                    "pipeline file {file} points outside the repository"
                )));
            }
            let text = fs::read_to_string(real).context(format!("pipeline file {file}"))?;
            pipeline = serde_yaml_ng::from_str(&text).context(format!("pipeline file {file}"))?;
            self.log.line(&format!("using pipeline from {file}"));
        }

        let result = self.body(&pipeline, &workspace, &sha);
        self.post(&pipeline, &workspace, result)
    }

    fn body(
        &mut self,
        pipeline: &Pipeline,
        workspace: &Path,
        sha: &str,
    ) -> std::result::Result<(), Stop> {
        let a = self.a;
        if !pipeline.test.is_empty() {
            self.test(pipeline, workspace)?;
        }
        if a.run.mode == Mode::Test {
            if pipeline.test.is_empty() {
                self.log
                    .line("this job has no test steps; nothing to check");
            }
            return Ok(());
        }
        let mut cwd = workspace.to_path_buf();
        if let Some(deploy) = &a.job.deploy {
            cwd = deploy.dir.clone();
            let backups = self.data.join("backups").join(&a.job.name);
            self.stage("update deploy directory", |r| {
                let log = r.log.clone();
                let sync = git::Sync {
                    dir: &deploy.dir,
                    repo: &a.job.repo,
                    branch: &a.job.branch,
                    sha,
                    strategy: deploy.strategy,
                    credential: a.credential.as_ref(),
                    backups: &backups,
                };
                for w in git::sync(&sync, &mut |m| log.line(&m))? {
                    r.warn(w);
                }
                Ok(())
            })?;
        }
        for (i, step) in pipeline.steps.iter().enumerate() {
            let name = step_name(step, "step", i);
            if !step.when_changed.is_empty()
                && let Some(changed) = &self.changed
                && !changed
                    .iter()
                    .any(|f| step.when_changed.iter().any(|p| util::glob_match(p, f)))
            {
                self.log
                    .line(&format!("=== {name}: skipped, no matching file changed"));
                self.progress.lock().unwrap().steps.push(StepState {
                    name,
                    status: Status::Success,
                    skipped: true,
                    ..Default::default()
                });
                continue;
            }
            self.stage(&name, |r| r.shell(step, &cwd, &BTreeMap::new()))?;
        }
        if let Some(verify) = &pipeline.verify {
            self.stage("verify", |r| r.verify(verify, &cwd))?;
        }
        Ok(())
    }

    fn test(&mut self, pipeline: &Pipeline, workspace: &Path) -> std::result::Result<(), Stop> {
        // Keeps test containers, networks and volumes apart from the deployment.
        let project = format!("tdtest-{}", util::slug(&self.a.job.name).replace('.', "-"));
        let extra = BTreeMap::from([("COMPOSE_PROJECT_NAME".to_string(), project.clone())]);
        let mut result = Ok(());
        for (i, step) in pipeline.test.iter().enumerate() {
            let name = format!("test: {}", step_name(step, "test", i));
            result = self.stage(&name, |r| r.shell(step, workspace, &extra));
            if result.is_err() {
                break;
            }
        }
        if pipeline.test.iter().any(|s| s.run.contains("compose")) {
            let mut down = Command::new("docker");
            down.args(["compose", "-p", &project, "down", "-v", "--remove-orphans"])
                .current_dir(workspace);
            let _ = util::run_with_timeout(&mut down, Duration::from_secs(120));
        }
        let log = self.log.clone();
        let summary = junit::collect(workspace, &pipeline.reports, &mut |m| log.line(&m));
        let failed = summary.as_ref().map_or(0, |s| s.failed);
        if let Some(s) = &summary {
            self.log.line(&format!(
                "tests: {} run, {} failed, {} skipped",
                s.total, s.failed, s.skipped
            ));
        }
        {
            let mut p = self.progress.lock().unwrap();
            // A command may succeed while its report lists failures.
            if failed > 0
                && let Some(step) = p
                    .steps
                    .iter_mut()
                    .rev()
                    .find(|s| s.name.starts_with("test: "))
            {
                step.status = Status::Failed;
            }
            p.tests = summary;
        }
        result?;
        if failed > 0 {
            return Err(Stop::Failed(format!("{failed} test(s) failed")));
        }
        Ok(())
    }

    fn post(
        &mut self,
        pipeline: &Pipeline,
        workspace: &Path,
        result: std::result::Result<(), Stop>,
    ) -> std::result::Result<(), Stop> {
        if self.a.run.mode == Mode::Test {
            return result;
        }
        let (status, steps) = match &result {
            Ok(()) => ("success", &pipeline.post.success),
            Err(Stop::Canceled) => ("canceled", &pipeline.post.failure),
            Err(_) => ("failed", &pipeline.post.failure),
        };
        let all: Vec<&Step> = steps.iter().chain(&pipeline.post.always).collect();
        if all.is_empty() {
            return result;
        }
        // Cleanup gets its own time budget and cannot be cancelled, so it also
        // runs after a timeout or cancel.
        self.cancel = Arc::new(AtomicBool::new(false));
        self.deadline = Instant::now() + Duration::from_secs(600);
        self.env.insert("TINYDEPLOY_STATUS".into(), status.into());
        let cwd = match &self.a.job.deploy {
            Some(d) if d.dir.is_dir() => d.dir.clone(),
            _ => workspace.to_path_buf(),
        };
        let mut post_error = None;
        for (i, step) in all.iter().enumerate() {
            let name = format!("post: {}", step_name(step, "step", i));
            if let Err(e) = self.stage(&name, |r| r.shell(step, &cwd, &BTreeMap::new())) {
                post_error.get_or_insert(e);
            }
        }
        match (result, post_error) {
            (Ok(()), Some(e)) => Err(e),
            (result, _) => result,
        }
    }

    fn describe(&mut self, workspace: &Path, sha: &str) -> Result<()> {
        let info = git::text(workspace, &["log", "-1", "--format=%an%x1f%s", sha])?;
        let (author, message) = info.split_once('\u{1f}').unwrap_or((info.as_str(), ""));
        let mut changes = Vec::new();
        if !self.a.previous_sha.is_empty() {
            let range = format!("{}..{sha}", self.a.previous_sha);
            if let Ok(log) = git::text(
                workspace,
                &["log", "--format=%h %an: %s", "-n", "30", &range, "--"],
            ) {
                changes = log.lines().map(str::to_string).collect();
            }
        }
        // Commit dates let adaptive polling know the rhythm of the repository.
        let (mut recent, mut recent_since) = (Vec::new(), 0);
        if self.a.run.mode == Mode::Deploy {
            let window = format!("--since={}.days", adaptive::WINDOW_DAYS);
            if let Ok(times) = git::text(
                workspace,
                &["log", "--first-parent", &window, "--format=%ct", sha, "--"],
            ) {
                recent = times
                    .lines()
                    .filter_map(|t| t.parse().ok())
                    .take(500)
                    .collect();
                let until = format!("--until={}.days", adaptive::WINDOW_DAYS);
                let older = git::text(workspace, &["log", "-1", &until, "--format=%ct", sha, "--"]);
                recent_since = if older.is_ok_and(|t| !t.is_empty()) {
                    util::now().saturating_sub(adaptive::WINDOW_DAYS * 86_400)
                } else {
                    recent.iter().copied().min().unwrap_or(0)
                };
                // A quiet repository still tells when it was last touched.
                if recent.is_empty()
                    && let Ok(t) = git::text(workspace, &["log", "-1", "--format=%ct", sha, "--"])
                {
                    recent.extend(t.parse::<u64>().ok());
                }
            }
        }
        self.log
            .line(&format!("commit {sha} by {author}: {message}"));
        self.progress.lock().unwrap().commit = CommitInfo {
            sha: sha.to_string(),
            author: self.log.mask(author),
            message: self.log.mask(message),
            changes: changes.iter().map(|c| self.log.mask(c)).collect(),
            recent,
            recent_since,
        };
        Ok(())
    }

    fn prepare_env(&mut self, workspace: &Path, sha: &str) -> std::result::Result<(), Stop> {
        let a = self.a;
        let number = a.run.number.to_string();
        // The Jenkins-compatible names let imported scripts run unchanged.
        let standard = [
            ("CI", "true".to_string()),
            ("JOB_NAME", a.job.name.clone()),
            ("BUILD_NUMBER", number),
            ("BUILD_URL", a.url.clone()),
            ("GIT_COMMIT", sha.to_string()),
            ("GIT_BRANCH", a.job.branch.clone()),
            ("WORKSPACE", workspace.display().to_string()),
        ];
        self.env = standard
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        for watch in &a.watch {
            let head = git::remote_head(&watch.repo, &watch.branch, watch.credential.as_ref())?
                .ok_or_else(|| format!("watched branch '{}' does not exist", watch.branch))?;
            self.log.line(&format!("{} = {head}", watch.env));
            self.env.insert(watch.env.clone(), head);
        }
        self.env.extend(a.env.clone());
        Ok(())
    }

    fn command(&self, program: &str, cwd: &Path, extra: &BTreeMap<String, String>) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(cwd)
            .env_remove("TINYDEPLOY_TOKEN")
            .envs(&self.env)
            .envs(extra);
        cmd
    }

    /// Runs a command to completion, streaming its output into the log.
    fn stream(&mut self, cmd: &mut Command, limit: Option<u64>) -> std::result::Result<(), Stop> {
        let step_deadline = limit.map(|s| Instant::now() + Duration::from_secs(s.max(1)));
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .context(format!(
                "cannot start {}",
                cmd.get_program().to_string_lossy()
            ))?;
        let out = self.log.pipe(child.stdout.take().expect("piped"));
        let err = self.log.pipe(child.stderr.take().expect("piped"));
        let mut stop = None;
        let status = loop {
            if let Some(status) = child.try_wait().context("waiting for command")? {
                break status;
            }
            let mut reason = self.check().err();
            if reason.is_none() && step_deadline.is_some_and(|d| Instant::now() >= d) {
                reason = Some(Stop::Timeout("step timeout reached".into()));
            }
            if let Some(reason) = reason {
                util::kill_group(child.id(), libc::SIGTERM);
                let asked = Instant::now();
                while child.try_wait().context("waiting for command")?.is_none()
                    && asked.elapsed() < Duration::from_secs(5)
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
                util::kill_group(child.id(), libc::SIGKILL);
                stop = Some(reason);
                break child.wait().context("waiting for command")?;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        // A background process may keep the output open after the script ends.
        let waiting = Instant::now();
        while !(out.is_finished() && err.is_finished())
            && waiting.elapsed() < Duration::from_secs(3)
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        if !(out.is_finished() && err.is_finished()) {
            util::kill_group(child.id(), libc::SIGKILL);
        }
        if let Some(reason) = stop {
            return Err(reason);
        }
        if !status.success() {
            let code = status.code().map_or_else(
                || "killed by a signal".to_string(),
                |c| format!("exit code {c}"),
            );
            return Err(Stop::Failed(format!("command failed ({code})")));
        }
        Ok(())
    }

    fn shell(
        &mut self,
        step: &Step,
        default_cwd: &Path,
        extra: &BTreeMap<String, String>,
    ) -> std::result::Result<(), Stop> {
        let cwd = match &step.cwd {
            Some(c) => default_cwd.join(c),
            None => default_cwd.to_path_buf(),
        };
        let dir = self
            .data
            .join("tmp")
            .join(format!("{}-{}", self.a.job.name, self.a.run.number));
        fs::create_dir_all(&dir).context("creating script directory")?;
        let script: PathBuf = dir.join("step.sh");
        fs::write(&script, &step.run).context("writing script")?;
        // The interpreter is called directly, so the script needs no execute bit.
        let line = match step.run.strip_prefix("#!") {
            Some(rest) => rest.lines().next().unwrap_or("").to_string(),
            None => step
                .shell
                .clone()
                .unwrap_or_else(|| "bash -eo pipefail".into()),
        };
        let mut words = line.split_whitespace();
        let program = words
            .next()
            .ok_or_else(|| "empty interpreter line".to_string())?;
        let mut cmd = self.command(program, &cwd, extra);
        cmd.args(words).arg(&script);
        let result = self.stream(&mut cmd, step.timeout.map(|d| d.0));
        let _ = fs::remove_dir_all(dir);
        result
    }

    fn compose(&self, dir: &Path, args: &[&str]) -> Result<String> {
        let mut cmd = self.command("docker", dir, &BTreeMap::new());
        cmd.arg("compose").args(args);
        let out = util::run_with_timeout(&mut cmd, Duration::from_secs(60))?;
        if !out.status.success() {
            return Err(format!(
                "docker compose {}: {}",
                args[0],
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// State of every container of a service (`running`, `healthy`, `exited`,
    /// ...) with its number of automatic restarts.
    fn containers(&self, dir: &Path, service: &str) -> Result<Vec<(String, u32)>> {
        let ids = self.compose(dir, &["ps", "-q", "--all", service])?;
        let ids: Vec<&str> = ids.lines().collect();
        if ids.is_empty() {
            return Ok(vec![("missing".into(), 0)]);
        }
        let mut cmd = Command::new("docker");
        cmd.args([
            "inspect",
            "--format",
            "{{.State.Status}} {{.RestartCount}} {{if .State.Health}}{{.State.Health.Status}}{{end}}",
        ])
        .args(ids);
        let out = util::run_with_timeout(&mut cmd, Duration::from_secs(60))?;
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|line| {
                let mut words = line.split_whitespace();
                let status = words.next().unwrap_or("unknown");
                let restarts = words.next().and_then(|n| n.parse().ok()).unwrap_or(0);
                let state = match words.next() {
                    Some(health) if status == "running" => health,
                    _ => status,
                };
                (state.to_string(), restarts)
            })
            .collect())
    }

    /// The first problem of a service, given the restart count seen earlier.
    fn service_state(&self, dir: &Path, service: &str, restarts_before: u32) -> Result<String> {
        let containers = self.containers(dir, service)?;
        let restarts: u32 = containers.iter().map(|c| c.1).sum();
        let problem = containers
            .iter()
            .map(|c| c.0.as_str())
            .find(|s| !matches!(*s, "running" | "healthy"));
        Ok(match problem {
            Some(state) => state.to_string(),
            // Only restarts that happen now count; old ones are history.
            None if restarts > restarts_before => "restarting".into(),
            None => containers
                .first()
                .map_or_else(|| "missing".into(), |c| c.0.clone()),
        })
    }

    fn verify(&mut self, verify: &Verify, cwd: &Path) -> std::result::Result<(), Stop> {
        let dir = verify
            .compose_dir
            .clone()
            .map_or_else(|| cwd.to_path_buf(), |d| cwd.join(d));
        if verify.compose_dir.is_some() || !verify.services.is_empty() {
            let services: Vec<String> = if verify.services.is_empty() {
                self.compose(&dir, &["config", "--services"])?
                    .lines()
                    .map(str::to_string)
                    .collect()
            } else {
                verify.services.clone()
            };
            let mut before = Vec::new();
            for service in &services {
                before.push(
                    self.containers(&dir, service)?
                        .iter()
                        .map(|c| c.1)
                        .sum::<u32>(),
                );
            }
            self.sleep(Duration::from_secs(verify.wait.map_or(10, |d| d.0)))?;
            for (service, restarts) in services.iter().zip(before) {
                let mut state = self.service_state(&dir, service, restarts)?;
                // Containers with a healthcheck get extra time to become healthy.
                let patience = Instant::now() + Duration::from_secs(180);
                while state == "starting" && Instant::now() < patience {
                    self.sleep(Duration::from_secs(3))?;
                    state = self.service_state(&dir, service, restarts)?;
                }
                self.log.line(&format!("service {service}: {state}"));
                if state != "running" && state != "healthy" {
                    let tail = verify.log_tail.unwrap_or(50).to_string();
                    let mut cmd = self.command("docker", &dir, &BTreeMap::new());
                    cmd.args(["compose", "logs", "--no-color", "--tail", &tail, service]);
                    let _ = self.stream(&mut cmd, Some(60));
                    return Err(Stop::Failed(format!("service '{service}' is {state}")));
                }
            }
        } else if let Some(wait) = verify.wait {
            self.sleep(Duration::from_secs(wait.0))?;
        }
        for check in &verify.http {
            let mut last = String::new();
            let mut passed = false;
            for attempt in 1..=check.retries.max(1) {
                self.check()?;
                match client::request("GET", &check.url, &[], None, Duration::from_secs(15)) {
                    Ok(reply) if reply.status == check.status => {
                        passed = true;
                        break;
                    }
                    Ok(reply) => last = format!("status {}", reply.status),
                    Err(e) => last = e,
                }
                if attempt < check.retries {
                    self.sleep(Duration::from_secs(check.interval.0))?;
                }
            }
            if !passed {
                return Err(Stop::Failed(format!(
                    "health check {} failed: {last}",
                    check.url
                )));
            }
            self.log.line(&format!("health check {} ok", check.url));
        }
        Ok(())
    }
}

fn step_name(step: &Step, kind: &str, index: usize) -> String {
    if step.name.is_empty() {
        format!("{kind} {}", index + 1)
    } else {
        step.name.clone()
    }
}
