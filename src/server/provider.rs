//! GitLab and GitHub APIs.

use crate::client::{self, Reply};
use crate::config::{Config, Provider, ProviderKind};
use crate::model::Status;
use crate::util::{self, Result};
use crate::vault::Vault;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

fn call(
    p: &Provider,
    token: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<Reply> {
    let url = format!("{}{path}", p.api_base());
    let bearer = format!("Bearer {token}");
    let mut headers = vec![
        ("user-agent", "tinydeploy"),
        ("content-type", "application/json"),
    ];
    match p.kind {
        ProviderKind::Gitlab => headers.push(("private-token", token)),
        ProviderKind::Github => headers.push(("authorization", bearer.as_str())),
    }
    let data = body.map(|b| b.to_string().into_bytes());
    client::request(
        method,
        &url,
        &headers,
        data.as_deref(),
        Duration::from_secs(30),
    )
}

fn project_path(p: &Provider, path: &str) -> String {
    match p.kind {
        ProviderKind::Gitlab => format!("/projects/{}", util::url_encode(path)),
        ProviderKind::Github => format!("/repos/{path}"),
    }
}

pub fn commit_status(
    p: &Provider,
    vault: &Vault,
    path: &str,
    sha: &str,
    job: &str,
    status: Status,
    url: &str,
) -> Result<()> {
    let token = vault.resolve(
        p.token.as_deref().ok_or("the provider has no API token")?,
        "",
    )?;
    let state = match (p.kind, status) {
        (ProviderKind::Gitlab, Status::Queued | Status::Running) => "running",
        (ProviderKind::Gitlab, Status::Success) => "success",
        (ProviderKind::Gitlab, Status::Canceled) => "canceled",
        (ProviderKind::Gitlab, _) => "failed",
        (ProviderKind::Github, Status::Queued | Status::Running) => "pending",
        (ProviderKind::Github, Status::Success) => "success",
        (ProviderKind::Github, Status::Failed) => "failure",
        (ProviderKind::Github, _) => "error",
    };
    let label = format!("tinydeploy/{job}");
    let mut body = json!({"state": state, "description": status.name()});
    let key = if p.kind == ProviderKind::Gitlab {
        "name"
    } else {
        "context"
    };
    body[key] = json!(label);
    if !url.is_empty() {
        body["target_url"] = json!(url);
    }
    let reply = call(
        p,
        &token,
        "POST",
        &format!("{}/statuses/{sha}", project_path(p, path)),
        Some(&body),
    )?;
    if reply.ok() {
        Ok(())
    } else {
        Err(format!(
            "commit status rejected with status {}",
            reply.status
        ))
    }
}

fn ensure_hook(
    p: &Provider,
    token: &str,
    secret: &str,
    path: &str,
    url: &str,
    merge_requests: bool,
) -> Result<&'static str> {
    let hooks = format!("{}/hooks", project_path(p, path));
    let reply = call(p, token, "GET", &format!("{hooks}?per_page=100"), None)?;
    if !reply.ok() {
        return Err(format!(
            "listing webhooks failed with status {} (is the token allowed to manage them?)",
            reply.status
        ));
    }
    let list: Vec<Value> = reply.json()?;
    let existing = list
        .iter()
        .find(|h| h["url"].as_str() == Some(url) || h["config"]["url"].as_str() == Some(url))
        .and_then(|h| h["id"].as_u64());
    let body = match p.kind {
        ProviderKind::Gitlab => json!({
            "url": url, "token": secret, "push_events": true,
            "merge_requests_events": merge_requests,
            "enable_ssl_verification": url.starts_with("https://"),
        }),
        ProviderKind::Github => {
            let events = if merge_requests {
                vec!["push", "pull_request"]
            } else {
                vec!["push"]
            };
            json!({"name": "web", "active": true, "events": events,
                   "config": {"url": url, "content_type": "json", "secret": secret}})
        }
    };
    let (method, target, done) = match existing {
        Some(id) if p.kind == ProviderKind::Gitlab => ("PUT", format!("{hooks}/{id}"), "updated"),
        Some(id) => ("PATCH", format!("{hooks}/{id}"), "updated"),
        None => ("POST", hooks, "created"),
    };
    let reply = call(p, token, method, &target, Some(&body))?;
    if reply.ok() {
        Ok(done)
    } else {
        Err(format!(
            "webhook not {done}: status {} {}",
            reply.status,
            util::truncate(&reply.body, 200)
        ))
    }
}

/// Creates or updates the webhook of every repository used by an enabled job.
pub fn sync_hooks(config: &Config, vault: &Vault, only_auto: bool, dry_run: bool) -> Vec<String> {
    let mut out = Vec::new();
    for (name, p) in config
        .server
        .providers
        .iter()
        .filter(|(_, p)| p.auto_hooks || !only_auto)
    {
        let base = config.server.public_url.trim_end_matches('/');
        if base.is_empty() {
            out.push(format!("{name}: set 'public_url' to register webhooks"));
            continue;
        }
        let url = format!("{base}/hook/{name}");
        let mut repos: BTreeMap<String, bool> = BTreeMap::new();
        for job in config
            .jobs
            .values()
            .filter(|j| j.enabled && j.triggers.webhook)
        {
            let all = std::iter::once(&job.repo).chain(job.watch.iter().map(|w| &w.repo));
            for path in all.filter_map(|r| p.repo_path(r)) {
                *repos.entry(path).or_default() |= job.triggers.merge_requests;
            }
        }
        if repos.is_empty() {
            continue;
        }
        let secrets = p
            .token
            .as_deref()
            .ok_or_else(|| "no API token configured".to_string())
            .and_then(|t| Ok((vault.resolve(t, "")?, vault.resolve(&p.webhook_secret, "")?)));
        let (token, secret) = match secrets {
            Ok(v) => v,
            Err(e) => {
                out.push(format!("{name}: {e}"));
                continue;
            }
        };
        for (path, merge_requests) in repos {
            if dry_run {
                out.push(format!("{name}: {path} would point to {url}"));
                continue;
            }
            match ensure_hook(p, &token, &secret, &path, &url, merge_requests) {
                Ok(done) => out.push(format!("{name}: {path} webhook {done}")),
                Err(e) => out.push(format!("{name}: {path}: {e}")),
            }
        }
    }
    out
}
