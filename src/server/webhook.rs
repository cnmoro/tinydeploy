//! Push and merge request events from GitLab and GitHub.

use super::sched_repo_key as repo_key;
use super::{App, Trigger};
use crate::config::{Job, ProviderKind};
use crate::http::{Request, Response};
use crate::model::Mode;
use crate::util;
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;

struct Push {
    repos: Vec<String>,
    branch: String,
    sha: String,
    by: String,
    message: String,
}

struct MergeRequest {
    repos: Vec<String>,
    target: String,
    sha: String,
    git_ref: String,
    by: String,
}

enum Parsed {
    Push(Push),
    MergeRequest(MergeRequest),
    Ignored(&'static str),
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

fn repos(values: &[&Value]) -> Vec<String> {
    values
        .iter()
        .filter_map(|v| v.as_str())
        .map(util::normalize_repo)
        .collect()
}

fn gitlab(event: &str, body: &Value) -> Parsed {
    let project = &body["project"];
    let repos = repos(&[
        &project["git_http_url"],
        &project["git_ssh_url"],
        &project["web_url"],
    ]);
    match event {
        "Push Hook" => {
            let after = text(&body["after"]);
            let Some(branch) = body["ref"]
                .as_str()
                .and_then(|r| r.strip_prefix("refs/heads/"))
            else {
                return Parsed::Ignored("not a branch");
            };
            if after.chars().all(|c| c == '0') {
                return Parsed::Ignored("branch deleted");
            }
            let message = body["commits"]
                .as_array()
                .and_then(|c| c.iter().find(|c| c["id"].as_str() == Some(&after)))
                .map(|c| text(&c["message"]))
                .unwrap_or_default();
            let sha = body["checkout_sha"].as_str().map_or(after, str::to_string);
            Parsed::Push(Push {
                repos,
                branch: branch.to_string(),
                sha,
                by: text(&body["user_name"]),
                message,
            })
        }
        "Merge Request Hook" => {
            let mr = &body["object_attributes"];
            let action = mr["action"].as_str().unwrap_or_default();
            // An update without `oldrev` only changed the title, labels and so on.
            if !(matches!(action, "open" | "reopen")
                || action == "update" && mr["oldrev"].is_string())
            {
                return Parsed::Ignored("merge request without new code");
            }
            let Some(iid) = mr["iid"].as_u64() else {
                return Parsed::Ignored("merge request without id");
            };
            Parsed::MergeRequest(MergeRequest {
                repos,
                target: text(&mr["target_branch"]),
                sha: text(&mr["last_commit"]["id"]),
                git_ref: format!("refs/merge-requests/{iid}/head"),
                by: text(&body["user"]["name"]),
            })
        }
        _ => Parsed::Ignored("event type not used"),
    }
}

fn github(event: &str, body: &Value) -> Parsed {
    let repository = &body["repository"];
    let repos = repos(&[
        &repository["clone_url"],
        &repository["ssh_url"],
        &repository["html_url"],
    ]);
    match event {
        "push" => {
            let Some(branch) = body["ref"]
                .as_str()
                .and_then(|r| r.strip_prefix("refs/heads/"))
            else {
                return Parsed::Ignored("not a branch");
            };
            if body["deleted"].as_bool() == Some(true) {
                return Parsed::Ignored("branch deleted");
            }
            Parsed::Push(Push {
                repos,
                branch: branch.to_string(),
                sha: text(&body["after"]),
                by: text(&body["pusher"]["name"]),
                message: text(&body["head_commit"]["message"]),
            })
        }
        "pull_request" => {
            if !matches!(
                body["action"].as_str(),
                Some("opened" | "reopened" | "synchronize")
            ) {
                return Parsed::Ignored("pull request without new code");
            }
            let Some(number) = body["number"].as_u64() else {
                return Parsed::Ignored("pull request without number");
            };
            let pr = &body["pull_request"];
            Parsed::MergeRequest(MergeRequest {
                repos,
                target: text(&pr["base"]["ref"]),
                sha: text(&pr["head"]["sha"]),
                git_ref: format!("refs/pull/{number}/head"),
                by: text(&pr["user"]["login"]),
            })
        }
        "ping" => Parsed::Ignored("ping"),
        _ => Parsed::Ignored("event type not used"),
    }
}

fn authentic(kind: ProviderKind, secret: &str, request: &Request) -> bool {
    match kind {
        ProviderKind::Gitlab => util::ct_eq(
            request.header("x-gitlab-token").as_bytes(),
            secret.as_bytes(),
        ),
        ProviderKind::Github => {
            let Some(signature) = request
                .header("x-hub-signature-256")
                .strip_prefix("sha256=")
                .and_then(util::unhex)
            else {
                return false;
            };
            let mut mac =
                <Hmac<Sha256>>::new_from_slice(secret.as_bytes()).expect("any key length works");
            mac.update(&request.body);
            mac.verify_slice(&signature).is_ok()
        }
    }
}

impl App {
    fn on_push(&self, push: &Push) -> (Vec<String>, Vec<String>) {
        let config = self.config();
        let (mut queued, mut ignored) = (Vec::new(), Vec::new());
        // A skipped commit is still recorded, or polling would deploy it later.
        let skip = push.message.contains("[skip ci]") || push.message.contains("[ci skip]");
        for job in config.jobs.values().filter(|j| j.triggers.webhook) {
            let matches = |repo: &str, branch: &str| {
                branch == push.branch && push.repos.contains(&util::normalize_repo(repo))
            };
            let main = matches(&job.repo, &job.branch);
            let watch = job.watch.iter().find(|w| matches(&w.repo, &w.branch));
            let key = match (main, watch) {
                (true, _) => repo_key(&job.repo, &job.branch),
                (false, Some(w)) => repo_key(&w.repo, &w.branch),
                (false, None) => continue,
            };
            let duplicate = {
                let mut st = self.state.lock().unwrap();
                st.missed.remove(&job.name);
                let state = st.states.entry(job.name.clone()).or_default();
                state.webhook_seen = true;
                let old = if job.enabled {
                    state.seen.insert(key, push.sha.clone())
                } else {
                    None
                };
                let duplicate = old.as_deref() == Some(push.sha.as_str());
                if !duplicate {
                    let now = util::now();
                    state.history.observe(now);
                    state.history.record(now, now);
                }
                self.store.save_state(&job.name, state);
                duplicate
            };
            if skip {
                ignored.push(format!("{}: the commit message asks to skip", job.name));
                continue;
            }
            if duplicate {
                ignored.push(format!("{}: commit already handled", job.name));
                continue;
            }
            let mut trigger = Trigger::new("webhook", &push.by);
            if main {
                trigger = trigger.at(&push.sha);
            }
            match self.enqueue(&job.name, trigger) {
                Ok(id) => queued.push(id),
                Err(e) => ignored.push(e),
            }
        }
        (queued, ignored)
    }

    fn on_merge_request(&self, mr: &MergeRequest) -> (Vec<String>, Vec<String>) {
        let config = self.config();
        let (mut queued, mut ignored) = (Vec::new(), Vec::new());
        let wanted = |j: &&Job| {
            j.triggers.merge_requests
                && j.branch == mr.target
                && mr.repos.contains(&util::normalize_repo(&j.repo))
        };
        for job in config.jobs.values().filter(wanted) {
            let mut trigger = Trigger::new("merge-request", &mr.by).at(&mr.sha);
            trigger.git_ref.clone_from(&mr.git_ref);
            trigger.mode = Mode::Test;
            match self.enqueue(&job.name, trigger) {
                Ok(id) => queued.push(id),
                Err(e) => ignored.push(e),
            }
        }
        (queued, ignored)
    }
}

pub fn receive(app: &App, name: &str, request: &Request) -> Response {
    let config = app.config();
    let Some(provider) = config.server.providers.get(name) else {
        return Response::text(404, "unknown provider");
    };
    let secret = match app.vault.resolve(&provider.webhook_secret, "") {
        Ok(s) if !s.is_empty() => s,
        _ => {
            app.system_alert(
                "hook-secret",
                "Webhook secret missing",
                &format!("provider {name}"),
            );
            return Response::text(503, "webhook secret is not configured");
        }
    };
    if !authentic(provider.kind, &secret, request) {
        app.system_alert(
            &format!("hook-auth:{name}"),
            "Webhook rejected",
            &format!("wrong secret for provider {name}"),
        );
        return Response::text(401, "invalid token or signature");
    }
    let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
        return Response::text(400, "the body must be JSON");
    };
    let parsed = match provider.kind {
        ProviderKind::Gitlab => gitlab(request.header("x-gitlab-event"), &body),
        ProviderKind::Github => github(request.header("x-github-event"), &body),
    };
    let (summary, queued, ignored) = match parsed {
        Parsed::Push(push) => {
            let (queued, ignored) = app.on_push(&push);
            (
                format!(
                    "{name}: push to {} {}",
                    push.repos.first().map_or("?", |s| s),
                    push.branch
                ),
                queued,
                ignored,
            )
        }
        Parsed::MergeRequest(mr) => {
            let (queued, ignored) = app.on_merge_request(&mr);
            (
                format!("{name}: merge request into {}", mr.target),
                queued,
                ignored,
            )
        }
        Parsed::Ignored(reason) => (format!("{name}: {reason}"), Vec::new(), Vec::new()),
    };
    let outcome = match (queued.is_empty(), ignored.is_empty()) {
        (false, _) => format!("queued {}", queued.join(", ")),
        (true, false) => ignored.join("; "),
        (true, true) => "no matching job".into(),
    };
    app.store.event("webhook", format!("{summary}: {outcome}"));
    Response::json(200, &json!({"queued": queued, "ignored": ignored}))
}
