//! Outgoing calls: notifications, commit statuses and webhook registration.
//! Everything runs in the background with retries, so a slow or broken
//! destination never delays the scheduler.

use super::provider;
use crate::client;
use crate::config::{Config, Event, Job, Notifier, NotifierKind};
use crate::model::{Run, Status};
use crate::util::{self, Result};
use crate::vault::Vault;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type LogFn = Box<dyn Fn(&str, String) + Send + Sync>;

#[derive(Clone)]
pub struct Outbox {
    vault: Vault,
    log: Arc<Mutex<Option<LogFn>>>,
    /// Commit statuses are sent one at a time so they arrive in order.
    statuses: std::sync::mpsc::Sender<Box<dyn FnOnce() + Send>>,
}

#[derive(Debug, Clone, Default)]
pub struct Message {
    pub title: String,
    pub body: String,
    pub url: String,
    pub priority: u8,
    pub tags: Vec<String>,
    /// Extra fields for generic webhooks.
    pub data: Value,
}

fn defaults(event: Event) -> (u8, &'static str) {
    match event {
        Event::Failure => (5, "rotating_light"),
        Event::Recovered => (3, "white_check_mark"),
        Event::Success => (2, "rocket"),
        Event::Aborted => (4, "no_entry"),
        Event::System => (4, "warning"),
    }
}

/// Builds the HTTP request for a notifier. Returns `(url, authorization, body)`.
pub fn build_request(
    n: &Notifier,
    message: &Message,
    vault: &Vault,
) -> Result<(String, Option<String>, Vec<u8>)> {
    let secret = |v: &Option<String>| v.as_deref().map(|v| vault.resolve(v, "")).transpose();
    let auth = match (
        secret(&n.token)?,
        secret(&n.username)?,
        secret(&n.password)?,
    ) {
        (Some(token), _, _) => Some(format!("Bearer {token}")),
        (None, Some(user), Some(password)) => Some(client::basic_auth(&user, &password)),
        _ => None,
    };
    let (url, body) = match n.kind {
        NotifierKind::Ntfy => {
            // ntfy turns messages above 4 KB into attachments.
            let mut body = json!({
                "topic": vault.resolve(&n.topic, "")?,
                "title": util::truncate(&message.title, 250),
                "message": util::truncate(&message.body, 3800),
                "priority": message.priority,
                "tags": message.tags,
            });
            if !message.url.is_empty() {
                body["click"] = json!(message.url);
                body["actions"] =
                    json!([{"action": "view", "label": "Open run", "url": message.url}]);
            }
            (vault.resolve(&n.server, "")?, body)
        }
        NotifierKind::Webhook => {
            let mut body = message.data.clone();
            body["title"] = json!(message.title);
            body["message"] = json!(message.body);
            body["url"] = json!(message.url);
            (vault.resolve(&n.url, "")?, body)
        }
    };
    Ok((
        url.trim_end_matches('/').to_string(),
        auth,
        serde_json::to_vec(&body).map_err(|e| e.to_string())?,
    ))
}

/// Sends once. `Err((message, retry))` says whether trying again may help.
pub fn deliver(
    n: &Notifier,
    message: &Message,
    vault: &Vault,
) -> std::result::Result<(), (String, bool)> {
    let (url, auth, body) = build_request(n, message, vault).map_err(|e| (e, false))?;
    let mut headers = vec![
        ("content-type", "application/json"),
        ("user-agent", "tinydeploy"),
    ];
    if let Some(a) = &auth {
        headers.push(("authorization", a.as_str()));
    }
    match client::request("POST", &url, &headers, Some(&body), Duration::from_secs(20)) {
        Ok(reply) if reply.ok() => Ok(()),
        Ok(reply) => Err((
            format!("status {}", reply.status),
            reply.status == 429 || reply.status >= 500,
        )),
        Err(e) => Err((e, true)),
    }
}

impl Outbox {
    pub fn start(vault: Vault) -> Outbox {
        let (statuses, queue) = std::sync::mpsc::channel::<Box<dyn FnOnce() + Send>>();
        std::thread::spawn(move || {
            for task in queue {
                task();
            }
        });
        Outbox {
            vault,
            log: Arc::default(),
            statuses,
        }
    }

    pub fn set_log(&self, log: LogFn) {
        *self.log.lock().unwrap() = Some(log);
    }

    fn record(&self, kind: &str, text: String) {
        if let Some(log) = self.log.lock().unwrap().as_ref() {
            log(kind, text);
        }
    }

    fn send(&self, name: &str, notifier: Notifier, message: Message) {
        let (outbox, name) = (self.clone(), name.to_string());
        std::thread::spawn(move || {
            let mut failure = String::new();
            for wait in [0, 5, 30, 120, 600] {
                std::thread::sleep(Duration::from_secs(wait));
                match deliver(&notifier, &message, &outbox.vault) {
                    Ok(()) => {
                        outbox.record("notification", format!("sent to {name}: {}", message.title));
                        return;
                    }
                    Err((e, retry)) => {
                        failure = e;
                        if !retry {
                            break;
                        }
                    }
                }
            }
            outbox.record(
                "notification",
                format!("could not send to {name}: {} ({failure})", message.title),
            );
        });
    }

    fn message(n: &Notifier, event: Event) -> Message {
        let (priority, tag) = defaults(event);
        Message {
            priority: n
                .priority
                .get(event.name())
                .copied()
                .unwrap_or(priority)
                .clamp(1, 5),
            tags: n
                .tags
                .get(event.name())
                .cloned()
                .unwrap_or_else(|| vec![tag.to_string()]),
            data: json!({"event": event.name()}),
            ..Default::default()
        }
    }

    pub fn run(
        &self,
        config: &Config,
        name: &str,
        event: Event,
        job: &Job,
        run: &Run,
        log_tail: &str,
    ) {
        let Some(n) = config.server.notifiers.get(name) else {
            return;
        };
        let mut message = Self::message(n, event);
        let what = match (event, run.status) {
            (Event::Recovered, _) => "recovered",
            (_, Status::Success) => "deployed",
            (_, Status::Canceled) => "canceled",
            (_, Status::Timeout) => "timed out",
            (_, Status::Lost) => "was lost",
            _ => "failed",
        };
        let title = if job.title.is_empty() {
            &job.name
        } else {
            &job.title
        };
        message.title = format!("{title} {what}");
        let sha = util::truncate(&run.commit.sha, 8);
        let mut body = format!("{} · {} {sha} · run #{}", run.agent, job.branch, run.number);
        if !run.commit.message.is_empty() {
            body.push_str(&format!("\n{}: {}", run.commit.author, run.commit.message));
        }
        if let Some(step) = run.steps.iter().find(|s| s.status.is_failure()) {
            body.push_str(&format!("\nfailed step: {}", step.name));
        }
        if run.status.is_failure() && !run.error.is_empty() {
            body.push_str(&format!("\n{}", run.error));
        }
        body.push_str(&format!(
            "\nduration: {}",
            util::fmt_duration(run.duration())
        ));
        if !log_tail.is_empty() {
            body.push_str(&format!("\n\n{log_tail}"));
        }
        message.body = body;
        let base = config.server.public_url.trim_end_matches('/');
        if !base.is_empty() {
            message.url = format!("{base}/jobs/{}/runs/{}", job.name, run.number);
        }
        message.data = json!({
            "event": event.name(), "job": job.name, "project": job.project, "run": run.number,
            "status": run.status.name(), "branch": job.branch, "sha": run.commit.sha,
            "author": run.commit.author, "agent": run.agent, "duration": run.duration(),
        });
        self.send(name, n.clone(), message);
    }

    /// Alerts about the system itself go to the global notifiers.
    pub fn system(&self, config: &Config, title: &str, text: &str) {
        for name in &config.server.notify {
            let Some(n) = config
                .server
                .notifiers
                .get(name)
                .filter(|n| n.on.contains(&Event::System))
            else {
                continue;
            };
            let mut message = Self::message(n, Event::System);
            message.title = title.to_string();
            message.body = text.to_string();
            message.url = config.server.public_url.trim_end_matches('/').to_string();
            self.send(name, n.clone(), message);
        }
    }

    pub fn test_message(&self, notifier: &Notifier) -> std::result::Result<(), String> {
        let mut message = Self::message(notifier, Event::Success);
        message.title = "tinydeploy test".into();
        message.body = "This notification channel works.".into();
        deliver(notifier, &message, &self.vault).map_err(|(e, _)| e)
    }

    pub fn commit_status(&self, config: &Config, run: &Run) {
        let Some(job) = config.jobs.get(&run.job) else {
            return;
        };
        let Some((p, path)) = config
            .server
            .providers
            .values()
            .filter(|p| p.commit_status)
            .find_map(|p| Some((p.clone(), p.repo_path(&job.repo)?)))
        else {
            return;
        };
        let base = config.server.public_url.trim_end_matches('/');
        let url = if base.is_empty() {
            String::new()
        } else {
            format!("{base}/jobs/{}/runs/{}", run.job, run.number)
        };
        let (outbox, sha, status, name) = (
            self.clone(),
            run.commit.sha.clone(),
            run.status,
            run.job.clone(),
        );
        let _ = self.statuses.send(Box::new(move || {
            if let Err(e) =
                provider::commit_status(&p, &outbox.vault, &path, &sha, &name, status, &url)
            {
                outbox.record("status", format!("{name}: {e}"));
            }
        }));
    }

    pub fn sync_hooks(&self, config: Arc<Config>, only_auto: bool) {
        let outbox = self.clone();
        std::thread::spawn(move || {
            for line in provider::sync_hooks(&config, &outbox.vault, only_auto, false) {
                outbox.record("hooks", line);
            }
        });
    }
}
