//! The agent asks the controller for work, so it needs no open port.

use crate::client;
use crate::exec::{self, Logger, Progress};
use crate::model::{Assignment, PollRequest, PollResponse, Status, Update, UpdateResponse};
use crate::sys;
use crate::util::{self, Context, Result};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct Agent {
    pub server: String,
    pub token: String,
    pub data: PathBuf,
}

type Running = Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>;

const CHUNK: usize = 256 * 1024;

impl Agent {
    fn post<B: serde::Serialize, R: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<(u16, Option<R>)> {
        let data = serde_json::to_vec(body).context("encoding request")?;
        let auth = format!("Bearer {}", self.token);
        let url = format!("{}{path}", self.server.trim_end_matches('/'));
        let reply = client::request(
            "POST",
            &url,
            &[
                ("authorization", &auth),
                ("content-type", "application/json"),
            ],
            Some(&data),
            Duration::from_secs(70),
        )?;
        let value = if reply.ok() {
            Some(reply.json()?)
        } else {
            None
        };
        Ok((reply.status, value))
    }

    pub fn run(self) -> Result<()> {
        fs::create_dir_all(self.data.join("spool")).context("creating agent directory")?;
        let _lock = util::FileLock::acquire(&self.data.join("agent.lock"))?;
        let agent = Arc::new(self);
        let running: Running = Default::default();
        let mut reported_error = String::new();
        loop {
            let request = PollRequest {
                running: running.lock().unwrap().keys().cloned().collect(),
                disk_percent: sys::disk_percent(&agent.data),
                version: env!("CARGO_PKG_VERSION").to_string(),
            };
            let error = match agent.post::<_, PollResponse>("/agent/poll", &request) {
                Ok((_, Some(response))) => {
                    for id in response.cancel {
                        if let Some(flag) = running.lock().unwrap().get(&id) {
                            flag.store(true, Ordering::SeqCst);
                        }
                    }
                    for assignment in response.assignments {
                        let id = assignment.run.id();
                        let cancel = Arc::new(AtomicBool::new(false));
                        running.lock().unwrap().insert(id.clone(), cancel.clone());
                        let (agent, running) = (agent.clone(), running.clone());
                        std::thread::spawn(move || {
                            if let Err(e) = agent.work(assignment, cancel) {
                                eprintln!("run {id}: {e}");
                            }
                            running.lock().unwrap().remove(&id);
                        });
                    }
                    String::new()
                }
                Ok((401, _)) => "the controller rejected the agent token".to_string(),
                Ok((status, _)) => format!("the controller answered with status {status}"),
                Err(e) => e,
            };
            if !error.is_empty() {
                if error != reported_error {
                    eprintln!("agent: {error}; retrying");
                }
                std::thread::sleep(Duration::from_secs(3));
            }
            reported_error = error;
        }
    }

    /// Executes a run while reporting progress from a second thread.
    fn work(self: &Arc<Self>, assignment: Assignment, cancel: Arc<AtomicBool>) -> Result<()> {
        let spool = self.data.join("spool").join(format!(
            "{}-{}.log",
            assignment.job.name, assignment.run.number
        ));
        let log = Logger::open(&spool, assignment.secrets.clone())?;
        let progress = Arc::new(Mutex::new(Progress::default()));
        let reporter = {
            let agent = self.clone();
            let (spool, progress, cancel) = (spool.clone(), progress.clone(), cancel.clone());
            let (job, number) = (assignment.job.name.clone(), assignment.run.number);
            std::thread::spawn(move || agent.report(&job, number, &spool, &progress, &cancel))
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            exec::execute(
                &assignment,
                &self.data,
                log.clone(),
                progress.clone(),
                cancel.clone(),
            );
        }));
        if result.is_err() {
            log.line("internal error while running the job");
            let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
            p.finished = Some(Status::Failed);
            p.error = "internal agent error".into();
        }
        let _ = reporter.join();
        let _ = fs::remove_file(spool);
        Ok(())
    }

    /// Sends log and status until the controller has everything, even if it was down.
    fn report(
        &self,
        job: &str,
        number: u64,
        spool: &Path,
        progress: &Mutex<Progress>,
        cancel: &AtomicBool,
    ) {
        let mut offset = 0u64;
        let mut last_sent = Instant::now() - Duration::from_secs(60);
        let mut last_state = String::new();
        let mut delay = Duration::from_millis(300);
        loop {
            std::thread::sleep(delay);
            // Read the state first: once finished, no more log lines are written.
            let p = progress.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let mut chunk = Vec::new();
            if let Ok(mut file) = fs::File::open(spool)
                && file.seek(SeekFrom::Start(offset)).is_ok()
            {
                let _ = file.take(CHUNK as u64).read_to_end(&mut chunk);
            }
            // Send whole lines so that multi-byte characters are never split.
            let end = chunk.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
            chunk.truncate(end);
            let more = chunk.len() + 20_000 > CHUNK;
            let state = format!(
                "{:?}{:?}{}",
                p.steps
                    .iter()
                    .map(|s| (s.status, s.skipped))
                    .collect::<Vec<_>>(),
                p.commit.sha,
                p.warnings.len()
            );
            if chunk.is_empty()
                && state == last_state
                && p.finished.is_none()
                && last_sent.elapsed() < Duration::from_secs(3)
            {
                continue;
            }
            let update = Update {
                job: job.to_string(),
                number,
                log_offset: offset,
                log: String::from_utf8_lossy(&chunk).into_owned(),
                steps: p.steps,
                commit: p.commit,
                tests: p.tests,
                warnings: p.warnings,
                finished: if more { None } else { p.finished },
                error: p.error,
            };
            match self.post::<_, UpdateResponse>("/agent/update", &update) {
                Ok((_, Some(response))) => {
                    offset += chunk.len() as u64;
                    last_sent = Instant::now();
                    last_state = state;
                    delay = Duration::from_millis(if more { 10 } else { 500 });
                    if response.cancel {
                        cancel.store(true, Ordering::SeqCst);
                    }
                    if update.finished.is_some() {
                        return;
                    }
                }
                // The controller no longer knows this run; stop it.
                Ok((404 | 409, _)) => {
                    cancel.store(true, Ordering::SeqCst);
                    if p.finished.is_some() {
                        return;
                    }
                    delay = Duration::from_secs(2);
                }
                _ => delay = (delay * 2).min(Duration::from_secs(15)),
            }
        }
    }
}
