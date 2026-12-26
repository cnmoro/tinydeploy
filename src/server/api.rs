//! Agent protocol, REST API, health and metrics.

use super::{App, Trigger};
use crate::http::{Request, Response};
use crate::model::{PollRequest, Status, Update};
use crate::util;
use crate::vault::Role;
use serde_json::{Value, json};

fn error(status: u16, message: impl Into<String>) -> Response {
    Response::json(status, &json!({"error": message.into()}))
}

fn bearer(request: &Request) -> &str {
    request
        .header("authorization")
        .strip_prefix("Bearer ")
        .unwrap_or("")
}

/// Who is calling, from an API token or a browser session.
pub fn identity(app: &App, request: &Request) -> Option<(String, Role)> {
    let token = bearer(request);
    if !token.is_empty() {
        return app
            .vault
            .check_token(token)
            .map(|(n, r)| (format!("token {n}"), r));
    }
    let id = request.cookie("td_session")?;
    let (user, csrf) = {
        let sessions = app.sessions.lock().unwrap();
        let s = sessions.get(id).filter(|s| s.expires > util::now())?;
        (s.user.clone(), s.csrf.clone())
    };
    // Changes made with the browser session need the anti-forgery header.
    if request.method != "GET"
        && !util::ct_eq(request.header("x-csrf-token").as_bytes(), csrf.as_bytes())
    {
        return None;
    }
    let role = app.vault.users().ok()?.get(&user)?.role;
    Some((user, role))
}

pub fn health(app: &App) -> Response {
    let st = app.state.lock().unwrap();
    let running = st
        .live
        .iter()
        .filter(|r| r.status == Status::Running)
        .count();
    let config = app.config();
    Response::json(
        200,
        &json!({
            "status": "ok",
            "version": env!("CARGO_PKG_VERSION"),
            "running": running,
            "queued": st.live.len() - running,
            "config_ok": config.errors.is_empty() && app.config_error.lock().unwrap().is_empty(),
        }),
    )
}

pub fn metrics(app: &App, request: &Request) -> Response {
    if identity(app, request).is_none() {
        return error(401, "an API token is required");
    }
    let config = app.config();
    let st = app.state.lock().unwrap();
    let running = st
        .live
        .iter()
        .filter(|r| r.status == Status::Running)
        .count();
    let mut out = format!(
        "tinydeploy_jobs {}\ntinydeploy_runs_running {running}\ntinydeploy_runs_queued {}\n",
        config.jobs.len(),
        st.live.len() - running
    );
    for (name, state) in &st.states {
        if config.jobs.contains_key(name) && state.last_status.is_some() {
            out.push_str(&format!(
                "tinydeploy_job_failing{{job=\"{name}\"}} {}\n",
                u8::from(state.failing_since > 0)
            ));
            out.push_str(&format!(
                "tinydeploy_job_last_finished{{job=\"{name}\"}} {}\n",
                state.last_finished
            ));
        }
    }
    for (name, agent) in &st.agents {
        out.push_str(&format!(
            "tinydeploy_agent_last_seen{{agent=\"{name}\"}} {}\n",
            agent.last_seen
        ));
    }
    Response::text(200, out)
}

pub fn agent(app: &App, action: &str, request: &Request) -> Response {
    let Some(name) = app.agent_for_token(bearer(request)) else {
        return error(401, "unknown agent token");
    };
    match action {
        "poll" => match serde_json::from_slice::<PollRequest>(&request.body) {
            Ok(body) => Response::json(200, &app.poll_agent(&name, &body)),
            Err(e) => error(400, e.to_string()),
        },
        "update" => match serde_json::from_slice::<Update>(&request.body) {
            Ok(body) if util::valid_name(&body.job) => match app.update(&name, body) {
                Some(response) => Response::json(200, &response),
                None => error(409, "this run is not active"),
            },
            _ => error(400, "invalid update"),
        },
        _ => error(404, "not found"),
    }
}

fn job_summary(app: &App, name: &str) -> Option<Value> {
    let config = app.config();
    let job = config.jobs.get(name)?;
    let st = app.state.lock().unwrap();
    let state = st.states.get(name).cloned().unwrap_or_default();
    let active: Vec<Value> = st
        .live
        .iter()
        .filter(|r| r.job == name)
        .map(|r| json!({"number": r.number, "status": r.status, "waiting": r.waiting}))
        .collect();
    let plan = job
        .check_interval(&config.server.defaults, &state.history, util::now())
        .filter(|_| job.enabled);
    Some(json!({
        "poll_every": plan.as_ref().map(|p| p.seconds),
        "poll_configured": job.poll_interval(&config.server.defaults),
        "poll_reason": plan.as_ref().map(|p| p.reason.clone()),
        "last_poll": state.last_poll,
        "name": job.name, "title": job.title, "project": job.project, "agent": job.agent,
        "enabled": job.enabled, "branch": job.branch,
        "repo": util::normalize_repo(&job.repo),
        "last_status": state.last_status, "last_run": state.last_run,
        "last_finished": state.last_finished, "deployed_sha": state.deployed_sha,
        "failing": state.failing_since > 0, "poll_error": state.poll_error, "active": active,
    }))
}

fn body_json(request: &Request) -> Value {
    serde_json::from_slice(&request.body).unwrap_or(Value::Null)
}

pub fn rest(app: &App, path: &[&str], request: &Request) -> Response {
    let Some((who, role)) = identity(app, request) else {
        return error(
            401,
            "send 'Authorization: Bearer <token>' (see: tinydeploy token create)",
        );
    };
    let get = request.method == "GET";
    let needs = match path {
        _ if get => Role::Viewer,
        ["reload"] => Role::Admin,
        _ => Role::Operator,
    };
    if role < needs {
        return error(403, "your role does not allow this");
    }
    let result: Result<Value, (u16, String)> = match path {
        ["jobs"] if get => {
            let names: Vec<String> = app.config().jobs.keys().cloned().collect();
            Ok(json!(
                names
                    .iter()
                    .filter_map(|n| job_summary(app, n))
                    .collect::<Vec<_>>()
            ))
        }
        ["jobs", name] if get => job_summary(app, name).ok_or((404, "unknown job".into())),
        ["jobs", name, "runs"] if get => Ok(json!(app.store.list_runs(name, 100))),
        ["jobs", name, "run"] if !get => {
            let sha = body_json(request)["sha"].as_str().unwrap_or("").to_string();
            app.enqueue(name, Trigger::new("api", &who).at(&sha))
                .map(|id| json!({"run": id, "number": id.rsplit('#').next().and_then(|n| n.parse::<u64>().ok())}))
                .map_err(|e| (409, e))
        }
        ["jobs", name, "mute"] if !get => {
            let text = body_json(request)["for"]
                .as_str()
                .unwrap_or("0")
                .to_string();
            util::parse_duration(&text)
                .and_then(|secs| app.mute(name, secs))
                .map(|()| json!({"ok": true}))
                .map_err(|e| (400, e))
        }
        ["runs", job, number] if get => number
            .parse()
            .ok()
            .and_then(|n| app.store.load_run(job, n))
            .map(|r| json!(r))
            .ok_or((404, "unknown run".into())),
        ["runs", job, number, "log"] if get => number
            .parse::<u64>()
            .ok()
            .and_then(|n| app.store.load_run(job, n))
            .map(|run| {
                let offset = request
                    .query
                    .get("offset")
                    .and_then(|o| o.parse().ok())
                    .unwrap_or(0);
                let (next, data) = app.store.read_log(job, run.number, offset, 256 * 1024);
                let done = run.status.finished() && data.is_empty();
                json!({"offset": next, "data": data, "status": run.status, "done": done})
            })
            .ok_or((404, "unknown run".into())),
        ["runs", job, number, "cancel"] if !get => number
            .parse()
            .map_err(|_| (404, "unknown run".to_string()))
            .and_then(|n| {
                app.cancel(job, n, &who)
                    .map(|()| json!({"ok": true}))
                    .map_err(|e| (409, e))
            }),
        ["notifiers", name, "test"] if !get => match app.config().server.notifiers.get(*name) {
            Some(n) => app
                .outbox
                .test_message(n)
                .map(|()| json!({"ok": true}))
                .map_err(|e| (502, e)),
            None => Err((404, "unknown notifier".into())),
        },
        ["reload"] if !get => {
            app.reload();
            let failure = app.config_error.lock().unwrap().clone();
            Ok(json!({"error": failure, "job_errors": app.config().errors}))
        }
        _ => Err((404, "not found".into())),
    };
    match result {
        Ok(value) => Response::json(200, &value),
        Err((status, message)) => error(status, message),
    }
}
