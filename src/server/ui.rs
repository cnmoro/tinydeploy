//! Server-rendered web interface.

use super::{App, Trigger};
use crate::config::{self, Job};
use crate::http::{Request, Response};
use crate::model::{Run, Status};
use crate::util::{self, html, url_encode};
use crate::vault::Role;
use std::collections::HashMap;
use std::fmt::Write;

const FAVICON: &str = "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 16 16'>\
    <rect width='16' height='16' rx='3' fill='#2455c9'/><path d='M4 9l4-5 4 5H9.5v3h-3V9z' fill='#fff'/></svg>";
const STYLE: &str = include_str!("../../assets/style.css");
const SCRIPT: &str = include_str!("../../assets/app.js");

struct Viewer {
    user: String,
    role: Role,
    csrf: String,
}

fn viewer(app: &App, request: &Request) -> Option<Viewer> {
    let id = request.cookie("td_session")?;
    let now = util::now();
    let (user, csrf) = {
        let mut sessions = app.sessions.lock().unwrap();
        let session = sessions.get_mut(id).filter(|s| s.expires > now)?;
        session.expires = now + 43_200;
        (session.user.clone(), session.csrf.clone())
    };
    let role = app.vault.users().ok()?.get(&user)?.role;
    Some(Viewer { user, role, csrf })
}

fn page(v: Option<&Viewer>, title: &str, body: &str) -> Response {
    let mut nav = String::from("<strong><a href=\"/\">tinydeploy</a></strong>");
    if let Some(v) = v {
        nav.push_str("<a href=\"/\">Jobs</a><a href=\"/events\">Events</a>");
        if v.role == Role::Admin {
            nav.push_str("<a href=\"/new\">New job</a><a href=\"/secrets\">Secrets</a>");
        }
        let _ = write!(
            nav,
            "<span class=\"muted\">{}</span><form class=\"inline\" method=\"post\" action=\"/logout\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{}\"><button>Sign out</button></form>",
            html(&v.user),
            v.csrf
        );
    }
    Response::html(
        200,
        format!(
            "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
             <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
             <title>{} · tinydeploy</title><link rel=\"stylesheet\" href=\"/static/style.css\"></head>\
             <body><header>{nav}</header><main>{body}</main><script src=\"/static/app.js\"></script></body></html>",
            html(title)
        ),
    )
}

fn message(v: &Viewer, status: u16, title: &str, text: &str) -> Response {
    let mut r = page(
        Some(v),
        title,
        &format!(
            "<h1>{}</h1><p>{}</p><p><a href=\"/\">Back to jobs</a></p>",
            html(title),
            html(text)
        ),
    );
    r.status = status;
    r
}

fn button(v: &Viewer, action: &str, label: &str, extra: &str) -> String {
    format!(
        "<form class=\"inline\" method=\"post\" action=\"{}\"><input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         {extra}<button>{}</button></form>",
        html(action),
        v.csrf,
        html(label)
    )
}

fn status_cell(status: Option<Status>) -> String {
    match status {
        Some(s) => format!("<span class=\"{0}\">{0}</span>", s.name()),
        None => "<span class=\"muted\">never run</span>".into(),
    }
}

fn login_page(error: &str, app: &App) -> Response {
    let hint = if app.vault.users().is_ok_and(|u| u.is_empty()) {
        "<p class=\"warn\">No users yet. On the server run <code>tinydeploy user add admin</code>.</p>"
    } else {
        ""
    };
    page(
        None,
        "Sign in",
        &format!(
            "<form class=\"login\" method=\"post\" action=\"/login\"><h1>Sign in</h1>{hint}\
             <p class=\"error\">{}</p><input name=\"user\" placeholder=\"User\" autocomplete=\"username\" required>\
             <input name=\"password\" type=\"password\" placeholder=\"Password\" autocomplete=\"current-password\" required>\
             <button>Sign in</button></form>",
            html(error)
        ),
    )
}

fn dashboard(app: &App, v: &Viewer) -> Response {
    let config = app.config();
    let mut body = String::new();
    let failure = app.config_error.lock().unwrap().clone();
    for error in std::iter::once(&failure)
        .filter(|e| !e.is_empty())
        .chain(&config.errors)
    {
        let _ = write!(body, "<div class=\"card error\">{}</div>", html(error));
    }
    let now = util::now();
    let st = app.state.lock().unwrap();
    body.push_str("<div class=\"card\">");
    let agent_names: Vec<String> = config
        .server
        .local_agent
        .iter()
        .map(|a| a.name.clone())
        .chain(config.server.agents.keys().cloned())
        .collect();
    for name in &agent_names {
        let info = st.agents.get(name);
        let online = info.is_some_and(|a| now.saturating_sub(a.last_seen) < 40);
        let running = st
            .live
            .iter()
            .filter(|r| &r.agent == name && r.status == Status::Running)
            .count();
        let disk = info
            .and_then(|a| a.disk_percent)
            .map_or(String::new(), |d| format!(", disk {d}%"));
        let _ = write!(
            body,
            "<div>Agent <b>{}</b>: <span class=\"{}\">{}</span>, {running}/{} slots busy{disk}</div>",
            html(name),
            if online { "success" } else { "failed" },
            if online { "online" } else { "offline" },
            app.slots(name)
        );
    }
    body.push_str("</div>");
    if !st.live.is_empty() {
        body.push_str("<h2>Queue</h2><div class=\"scroll\"><table><tr><th>Run</th><th>Status</th><th>Agent</th><th>Trigger</th><th></th></tr>");
        for r in &st.live {
            let _ = write!(
                body,
                "<tr><td><a href=\"/jobs/{0}/runs/{1}\">{0} #{1}</a></td><td>{2}</td><td>{3}</td><td>{4}</td><td class=\"muted\">{5}</td></tr>",
                html(&r.job),
                r.number,
                status_cell(Some(r.status)),
                html(&r.agent),
                html(&r.trigger),
                html(&r.waiting)
            );
        }
        body.push_str("</table></div>");
    }
    body.push_str("<h1>Jobs</h1><p><input id=\"filter\" placeholder=\"Filter by name, project, agent or status\" size=\"40\"></p>");
    body.push_str("<div class=\"scroll\"><table><thead><tr><th>Job</th><th>Project</th><th>Agent</th><th>Status</th><th>Deployed</th><th>Last run (UTC)</th><th>Checked every</th></tr></thead><tbody>");
    for job in config.jobs.values() {
        let state = st.states.get(&job.name).cloned().unwrap_or_default();
        let mut status = status_cell(state.last_status);
        if !job.enabled {
            status.push_str(" <span class=\"muted\">(disabled)</span>");
        }
        if !state.poll_error.is_empty() {
            let _ = write!(
                status,
                " <span class=\"warn\" title=\"{}\">poll error</span>",
                html(&state.poll_error)
            );
        }
        if state.muted_until > now {
            status.push_str(" <span class=\"muted\">muted</span>");
        }
        let text = format!(
            "{} {} {} {} {}",
            job.name,
            job.title,
            job.project,
            job.agent,
            state.last_status.map_or("never", Status::name)
        );
        let title = if job.title.is_empty() {
            &job.name
        } else {
            &job.title
        };
        let every = match job
            .check_interval(&config.server.defaults, &state.history, now)
            .filter(|_| job.enabled)
        {
            Some(p) => format!(
                "<span title=\"{}\">{}</span>",
                html(&p.reason),
                util::fmt_duration(p.seconds)
            ),
            None => "<span class=\"muted\">-</span>".into(),
        };
        let _ = write!(
            body,
            "<tr data-text=\"{}\"><td><a href=\"/jobs/{}\">{}</a></td><td>{}</td><td>{}</td><td>{status}</td><td><code>{}</code></td><td>{}</td><td>{every}</td></tr>",
            html(&text),
            html(&job.name),
            html(title),
            html(&job.project),
            html(&job.agent),
            html(util::truncate(&state.deployed_sha, 8)),
            util::fmt_time(state.last_finished)
        );
    }
    body.push_str("</tbody></table></div>");
    drop(st);
    page(Some(v), "Jobs", &body)
}

/// Plain explanation of how often a job is checked, and why.
fn polling_text(job: &Job, config: &config::Config, state: &crate::model::JobState) -> String {
    let defaults = &config.server.defaults;
    let now = util::now();
    let (Some(plan), Some(base)) = (
        job.check_interval(defaults, &state.history, now),
        job.poll_interval(defaults),
    ) else {
        return "Polling is off.".into();
    };
    if !job.enabled {
        return "Not checked while disabled.".into();
    }
    let checked = if state.last_poll == 0 {
        String::new()
    } else {
        format!(" Last check {} UTC.", util::fmt_time(state.last_poll))
    };
    format!(
        "Checked every {} (configured {}; {}).{checked}",
        util::fmt_duration(plan.seconds),
        util::fmt_duration(base),
        plan.reason
    )
}

fn job_page(app: &App, v: &Viewer, name: &str) -> Response {
    let config = app.config();
    let Some(job) = config.jobs.get(name) else {
        return message(
            v,
            404,
            "Unknown job",
            "It may have been removed, or its file may be invalid.",
        );
    };
    let state = app
        .state
        .lock()
        .unwrap()
        .states
        .get(name)
        .cloned()
        .unwrap_or_default();
    let base = format!("/jobs/{}", url_encode(name));
    let title = if job.title.is_empty() {
        &job.name
    } else {
        &job.title
    };
    let mut body = format!("<h1>{}</h1>", html(title));
    if !job.description.is_empty() {
        let _ = write!(body, "<p>{}</p>", html(&job.description));
    }
    let _ = write!(
        body,
        "<div class=\"card\">{} · branch <b>{}</b> · agent <b>{}</b><br>Deployed: <code>{}</code> {}<br>{}{}</div>",
        html(&util::normalize_repo(&job.repo)),
        html(&job.branch),
        html(&job.agent),
        html(util::truncate(&state.deployed_sha, 12)),
        util::fmt_time(state.deployed_at),
        html(&polling_text(job, &config, &state)),
        if state.poll_error.is_empty() {
            String::new()
        } else {
            format!(
                "<br><span class=\"warn\">Poll error: {}</span>",
                html(&state.poll_error)
            )
        }
    );
    if v.role >= Role::Operator {
        if job.enabled {
            body.push_str(&button(
                v,
                &format!("{base}/run"),
                "Run now",
                "<input name=\"sha\" placeholder=\"commit (optional)\" size=\"18\">",
            ));
        }
        let muted = state.muted_until > util::now();
        let choice = if muted {
            "<input type=\"hidden\" name=\"for\" value=\"0\">"
        } else {
            "<select name=\"for\"><option value=\"1h\">1 hour</option><option value=\"8h\">8 hours</option><option value=\"1d\">1 day</option><option value=\"7d\">7 days</option></select>"
        };
        body.push_str(&button(
            v,
            &format!("{base}/mute"),
            if muted { "Unmute" } else { "Mute alerts" },
            choice,
        ));
    }
    if v.role == Role::Admin {
        body.push_str(&button(
            v,
            &format!("{base}/toggle"),
            if job.enabled { "Disable" } else { "Enable" },
            "",
        ));
        let _ = write!(body, "<a href=\"{base}/edit\">Edit definition</a>");
    }
    body.push_str("<h2>Runs</h2><div class=\"scroll\"><table><tr><th>Run</th><th>Status</th><th>Trigger</th><th>Commit</th><th>Queued (UTC)</th><th>Duration</th></tr>");
    for r in app.store.list_runs(name, 50) {
        let _ = write!(
            body,
            "<tr><td><a href=\"{base}/runs/{0}\">#{0}</a></td><td>{1}</td><td>{2}</td><td><code>{3}</code> {4}</td><td>{5}</td><td>{6}</td></tr>",
            r.number,
            status_cell(Some(r.status)),
            html(&r.trigger),
            html(util::truncate(&r.commit.sha, 8)),
            html(util::truncate(&r.commit.message, 70)),
            util::fmt_time(r.queued_at),
            util::fmt_duration(r.duration())
        );
    }
    body.push_str("</table></div>");
    page(Some(v), title, &body)
}

fn run_page(app: &App, v: &Viewer, name: &str, number: u64) -> Response {
    let live = app
        .state
        .lock()
        .unwrap()
        .live
        .iter()
        .find(|r| r.job == name && r.number == number)
        .cloned();
    let Some(r): Option<Run> = live.or_else(|| app.store.load_run(name, number)) else {
        return message(
            v,
            404,
            "Unknown run",
            "It may have been removed by the retention setting.",
        );
    };
    let base = format!("/jobs/{}", url_encode(name));
    let mut body = format!(
        "<h1><a href=\"{base}\">{}</a> #{number} {}</h1><div class=\"card\">{} by {} · agent {} · queued {} UTC · duration {}{}<br>",
        html(name),
        status_cell(Some(r.status)),
        html(&r.trigger),
        html(&r.triggered_by),
        html(&r.agent),
        util::fmt_time(r.queued_at),
        util::fmt_duration(r.duration()),
        if r.superseded > 0 {
            format!(" · replaced {} older request(s)", r.superseded)
        } else {
            String::new()
        }
    );
    if !r.commit.sha.is_empty() {
        let _ = write!(
            body,
            "<code>{}</code> {}: {}",
            html(util::truncate(&r.commit.sha, 12)),
            html(&r.commit.author),
            html(&r.commit.message)
        );
    }
    for (class, text) in [("warn", &r.waiting), ("error", &r.error)] {
        if !text.is_empty() {
            let _ = write!(body, "<br><span class=\"{class}\">{}</span>", html(text));
        }
    }
    for warning in &r.warnings {
        let _ = write!(
            body,
            "<br><span class=\"warn\">Warning: {}</span>",
            html(warning)
        );
    }
    body.push_str("</div>");
    if v.role >= Role::Operator {
        if !r.status.finished() {
            body.push_str(&button(
                v,
                &format!("{base}/runs/{number}/cancel"),
                "Cancel",
                "",
            ));
        } else if !r.commit.sha.is_empty() && r.mode == crate::model::Mode::Deploy {
            let extra = format!(
                "<input type=\"hidden\" name=\"sha\" value=\"{}\">",
                html(&r.commit.sha)
            );
            body.push_str(&button(
                v,
                &format!("{base}/run"),
                "Run this commit again",
                &extra,
            ));
        }
    }
    if !r.steps.is_empty() {
        body.push_str(
            "<div class=\"scroll\"><table><tr><th>Step</th><th>Status</th><th>Duration</th></tr>",
        );
        for s in &r.steps {
            let status = if s.skipped {
                "<span class=\"muted\">skipped</span>".into()
            } else {
                status_cell(Some(s.status))
            };
            let end = if s.finished == 0 {
                util::now()
            } else {
                s.finished
            };
            let _ = write!(
                body,
                "<tr><td>{}</td><td>{status}</td><td>{}</td></tr>",
                html(&s.name),
                util::fmt_duration(if s.started == 0 {
                    0
                } else {
                    end.saturating_sub(s.started)
                })
            );
        }
        body.push_str("</table></div>");
    }
    if let Some(t) = &r.tests {
        let _ = write!(
            body,
            "<h2>Tests: {} run, {} failed, {} skipped</h2>",
            t.total, t.failed, t.skipped
        );
        for f in &t.failures {
            let _ = write!(
                body,
                "<div class=\"card\"><b class=\"error\">{}</b><pre>{}</pre></div>",
                html(&f.name),
                html(&f.message)
            );
        }
    }
    if !r.commit.changes.is_empty() {
        let _ = write!(
            body,
            "<h2>Changes since the last deploy</h2><pre>{}</pre>",
            html(&r.commit.changes.join("\n"))
        );
    }
    let _ = write!(
        body,
        "<h2>Log <a class=\"muted\" href=\"{base}/runs/{number}/log\">download</a></h2>\
         <pre id=\"log\" data-url=\"/api/runs/{}/{number}/log\" data-live=\"{}\"></pre>",
        url_encode(name),
        !r.status.finished()
    );
    page(Some(v), &format!("{name} #{number}"), &body)
}

fn editor(
    v: &Viewer,
    action: &str,
    title: &str,
    text: &str,
    error: &str,
    name_field: bool,
) -> Response {
    let mut body = format!("<h1>{}</h1>", html(title));
    if !error.is_empty() {
        let _ = write!(body, "<div class=\"card error\">{}</div>", html(error));
    }
    let name = if name_field {
        "<p><input name=\"name\" placeholder=\"job name, e.g. shop-web\" required></p>"
    } else {
        ""
    };
    let _ = write!(
        body,
        "<form method=\"post\" action=\"{}\"><input type=\"hidden\" name=\"csrf\" value=\"{}\">{name}\
         <textarea name=\"text\" spellcheck=\"false\">{}</textarea><p><button>Validate and save</button></p></form>\
         <p class=\"muted\">The manual lists every field: run <code>tinydeploy manual</code>.</p>",
        html(action),
        v.csrf,
        html(text)
    );
    page(Some(v), title, &body)
}

const NEW_JOB: &str = "# Every field is described in `tinydeploy manual`.
repo: https://git.example.com/group/app.git
branch: main
agent: local
# credential: git
deploy:
  dir: /srv/app
steps:
  - name: deploy
    run: |
      docker compose build
      docker compose up -d
verify:
  services: []
  compose_dir: .
";

/// Validates and saves a job file, keeping a copy of the previous one.
fn save_job(app: &App, v: &Viewer, name: &str, text: &str, create: bool) -> Result<String, String> {
    let config = app.config();
    let text = text.replace("\r\n", "\n");
    let job: Job = config::parse_job(&text, name, &config.server)?;
    if !util::valid_name(&job.name) {
        return Err("invalid job name".into());
    }
    if create && config.jobs.contains_key(&job.name)
        || !create && job.name != name && config.jobs.contains_key(&job.name)
    {
        return Err(format!("a job named '{}' already exists", job.name));
    }
    let path = match config.files.get(name).filter(|_| !create) {
        Some(path) => path.clone(),
        None => config.server.jobs_dir.join(format!("{}.yml", job.name)),
    };
    if create && path.exists() {
        return Err(format!("{} already exists", path.display()));
    }
    if let Ok(old) = std::fs::read(&path) {
        let history = app
            .store
            .dir()
            .join("history")
            .join(name)
            .join(format!("{}.yml", util::now()));
        util::write_atomic(&history, &old, 0o600)?;
    }
    util::write_atomic(&path, text.as_bytes(), 0o640)?;
    app.store
        .event("config", format!("job {} saved by {}", job.name, v.user));
    app.reload();
    Ok(job.name)
}

fn toggled(text: &str, enabled: bool) -> String {
    let line = format!("enabled: {enabled}");
    let mut found = false;
    let mut out: Vec<&str> = text
        .lines()
        .map(|l| {
            if l.starts_with("enabled:") {
                found = true;
                line.as_str()
            } else {
                l
            }
        })
        .collect();
    if !found {
        out.push(&line);
    }
    out.join("\n") + "\n"
}

fn secrets_page(app: &App, v: &Viewer, error: &str) -> Response {
    let mut body = String::from(
        "<h1>Secrets</h1><p class=\"muted\">Values can be replaced but never read back.</p>",
    );
    if !error.is_empty() {
        let _ = write!(body, "<div class=\"card error\">{}</div>", html(error));
    }
    match app.vault.secrets() {
        Ok(all) => {
            body.push_str("<table>");
            for name in all.keys() {
                let extra = format!(
                    "<input type=\"hidden\" name=\"name\" value=\"{}\">",
                    html(name)
                );
                let _ = write!(
                    body,
                    "<tr><td><code>{}</code></td><td>{}</td></tr>",
                    html(name),
                    button(v, "/secrets/delete", "Delete", &extra)
                );
            }
            body.push_str("</table>");
        }
        Err(e) => {
            let _ = write!(body, "<div class=\"card error\">{}</div>", html(&e));
        }
    }
    body.push_str("<h2>Set a secret</h2>");
    body.push_str(&button(
        v,
        "/secrets/set",
        "Save",
        "<input name=\"name\" placeholder=\"NAME or project/NAME\" required><input name=\"value\" type=\"password\" placeholder=\"value\" autocomplete=\"new-password\" required>",
    ));
    page(Some(v), "Secrets", &body)
}

fn events_page(app: &App, v: &Viewer) -> Response {
    let config = app.config();
    let mut body = String::from("<h1>Events</h1>");
    if v.role >= Role::Operator {
        for name in config.server.notifiers.keys() {
            body.push_str(&button(
                v,
                &format!("/notifiers/{}/test", url_encode(name)),
                &format!("Send test to {name}"),
                "",
            ));
        }
    }
    body.push_str(
        "<div class=\"scroll\"><table><tr><th>Time (UTC)</th><th>Kind</th><th>Event</th></tr>",
    );
    for e in app.store.events(200) {
        let _ = write!(
            body,
            "<tr><td>{}</td><td>{}</td><td>{}</td></tr>",
            util::fmt_time(e.time),
            html(&e.kind),
            html(&e.text)
        );
    }
    body.push_str("</table></div>");
    page(Some(v), "Events", &body)
}

fn post(app: &App, v: &Viewer, segments: &[&str], form: &HashMap<String, String>) -> Response {
    let field = |k: &str| form.get(k).map_or("", |s| s.trim());
    let admin = v.role == Role::Admin;
    let operator = v.role >= Role::Operator;
    let denied = || message(v, 403, "Not allowed", "Your role does not allow this.");
    match segments {
        ["logout"] => {
            app.sessions.lock().unwrap().retain(|_, s| s.csrf != v.csrf);
            Response::redirect("/login")
        }
        ["jobs", name, "run"] if operator => {
            match app.enqueue(name, Trigger::new("manual", &v.user).at(field("sha"))) {
                Ok(id) => {
                    let number = id.rsplit('#').next().unwrap_or_default();
                    Response::redirect(&format!("/jobs/{}/runs/{number}", url_encode(name)))
                }
                Err(e) => message(v, 409, "Cannot run", &e),
            }
        }
        ["jobs", name, "mute"] if operator => {
            match util::parse_duration(field("for")).and_then(|s| app.mute(name, s)) {
                Ok(()) => Response::redirect(&format!("/jobs/{}", url_encode(name))),
                Err(e) => message(v, 400, "Cannot mute", &e),
            }
        }
        ["jobs", name, "runs", number, "cancel"] if operator => {
            match number
                .parse()
                .map_err(|_| "unknown run".to_string())
                .and_then(|n| app.cancel(name, n, &v.user))
            {
                Ok(()) => Response::redirect(&format!("/jobs/{}/runs/{number}", url_encode(name))),
                Err(e) => message(v, 409, "Cannot cancel", &e),
            }
        }
        ["jobs", name, "toggle"] if admin => {
            let config = app.config();
            let Some((job, path)) = config.jobs.get(*name).zip(config.files.get(*name)) else {
                return message(v, 404, "Unknown job", name);
            };
            let result = std::fs::read_to_string(path)
                .map_err(|e| e.to_string())
                .and_then(|text| save_job(app, v, name, &toggled(&text, !job.enabled), false));
            match result {
                Ok(_) => Response::redirect(&format!("/jobs/{}", url_encode(name))),
                Err(e) => message(v, 400, "Cannot save", &e),
            }
        }
        ["jobs", name, "edit"] if admin => {
            let text = form.get("text").map_or("", String::as_str);
            match save_job(app, v, name, text, false) {
                Ok(saved) => Response::redirect(&format!("/jobs/{}", url_encode(&saved))),
                Err(e) => editor(
                    v,
                    &format!("/jobs/{}/edit", url_encode(name)),
                    name,
                    text,
                    &e,
                    false,
                ),
            }
        }
        ["new"] if admin => {
            let text = form.get("text").map_or("", String::as_str);
            match save_job(app, v, field("name"), text, true) {
                Ok(saved) => Response::redirect(&format!("/jobs/{}", url_encode(&saved))),
                Err(e) => editor(v, "/new", "New job", text, &e, true),
            }
        }
        ["secrets", action] if admin => {
            let value = form.get("value").map(String::as_str);
            let result = match *action {
                "set" => app.vault.set_secret(field("name"), value),
                "delete" => app.vault.set_secret(field("name"), None),
                _ => return message(v, 404, "Not found", ""),
            };
            match result {
                Ok(_) => {
                    app.store.event(
                        "secrets",
                        format!("secret {} changed by {}", field("name"), v.user),
                    );
                    Response::redirect("/secrets")
                }
                Err(e) => secrets_page(app, v, &e),
            }
        }
        ["notifiers", name, "test"] if operator => {
            let result = app
                .config()
                .server
                .notifiers
                .get(*name)
                .ok_or_else(|| "unknown notifier".to_string())
                .and_then(|n| app.outbox.test_message(n));
            match result {
                Ok(()) => message(
                    v,
                    200,
                    "Test sent",
                    &format!("The notifier '{name}' accepted the message."),
                ),
                Err(e) => message(v, 502, "Test failed", &e),
            }
        }
        ["jobs", ..] | ["new"] | ["secrets", ..] | ["notifiers", ..] => denied(),
        _ => message(v, 404, "Not found", "There is nothing at this address."),
    }
}

pub fn handle(app: &App, segments: &[&str], request: &Request) -> Response {
    let get = request.method == "GET";
    match segments {
        ["favicon.ico"] => return Response::new(200, "image/svg+xml", FAVICON),
        ["static", "style.css"] => return Response::new(200, "text/css", STYLE),
        ["static", "app.js"] => return Response::new(200, "text/javascript", SCRIPT),
        ["login"] if get => return login_page("", app),
        ["login"] if request.method == "POST" => {
            let form = util::parse_form(&String::from_utf8_lossy(&request.body));
            let get_field = |k: &str| form.get(k).map_or("", String::as_str);
            return match app.login(get_field("user"), get_field("password")) {
                Ok((id, _)) => {
                    let secure = if app.config().server.public_url.starts_with("https://") {
                        "; Secure"
                    } else {
                        ""
                    };
                    Response::redirect("/").with(
                        "Set-Cookie",
                        format!("td_session={id}; Path=/; HttpOnly; SameSite=Strict{secure}"),
                    )
                }
                Err(e) => login_page(e, app),
            };
        }
        _ => {}
    }
    let Some(v) = viewer(app, request) else {
        return Response::redirect("/login");
    };
    if request.method == "POST" {
        let form = util::parse_form(&String::from_utf8_lossy(&request.body));
        if !util::ct_eq(
            form.get("csrf").map_or("", String::as_str).as_bytes(),
            v.csrf.as_bytes(),
        ) {
            return message(
                &v,
                403,
                "Request rejected",
                "Reload the page and try again.",
            );
        }
        return post(app, &v, segments, &form);
    }
    let admin = v.role == Role::Admin;
    match segments {
        [] => dashboard(app, &v),
        ["jobs", name] => job_page(app, &v, name),
        ["jobs", name, "runs", number] => match number.parse() {
            Ok(n) => run_page(app, &v, name, n),
            Err(_) => message(&v, 404, "Unknown run", number),
        },
        ["jobs", name, "runs", number, "log"] => match number
            .parse::<u64>()
            .ok()
            .and_then(|n| app.store.load_run(name, n))
        {
            Some(run) => {
                let data = std::fs::read(app.store.log_path(name, run.number)).unwrap_or_default();
                Response::new(200, "text/plain; charset=utf-8", data).with(
                    "Content-Disposition",
                    format!("attachment; filename=\"{}-{}.log\"", run.job, run.number),
                )
            }
            None => message(&v, 404, "Unknown run", number),
        },
        ["jobs", name, "edit"] if admin => {
            match app.config().files.get(*name).map(std::fs::read_to_string) {
                Some(Ok(text)) => editor(
                    &v,
                    &format!("/jobs/{}/edit", url_encode(name)),
                    name,
                    &text,
                    "",
                    false,
                ),
                _ => message(&v, 404, "Unknown job", name),
            }
        }
        ["new"] if admin => editor(&v, "/new", "New job", NEW_JOB, "", true),
        ["secrets"] if admin => secrets_page(app, &v, ""),
        ["events"] => events_page(app, &v),
        _ => message(&v, 404, "Not found", "There is nothing at this address."),
    }
}
