//! Drives the real binary: server, agents, Git repositories, webhooks and ntfy.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_tinydeploy");

struct Killer(Child);
impl Drop for Killer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A bare "server" repository plus a clone used to push commits.
struct Repo {
    bare: PathBuf,
    work: PathBuf,
}

impl Repo {
    fn new(root: &Path, name: &str) -> Repo {
        let bare = root.join(format!("{name}.git"));
        let work = root.join(format!("{name}-work"));
        fs::create_dir_all(&bare).unwrap();
        fs::create_dir_all(&work).unwrap();
        git(&bare, &["init", "--quiet", "--bare"]);
        git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git(&work, &["init", "--quiet"]);
        git(&work, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
        Repo { bare, work }
    }

    fn commit(&self, files: &[(&str, &str)], message: &str) -> String {
        for (name, content) in files {
            fs::write(self.work.join(name), content).unwrap();
        }
        git(&self.work, &["add", "-A"]);
        git(&self.work, &["commit", "--quiet", "-m", message]);
        git(&self.work, &["push", "--quiet", "origin", "main"]);
        git(&self.work, &["rev-parse", "HEAD"])
    }
}

fn http(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("server is not listening");
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        request.push_str(&format!("{k}: {v}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream.write_all(request.as_bytes()).unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    let (head, body) = reply.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, body.to_string(), head.to_string())
}

/// Records every JSON body posted to it, like an ntfy server would receive.
/// `(Authorization header, JSON body)` of each request.
type Inbox = Arc<Mutex<Vec<(String, serde_json::Value)>>>;

fn fake_ntfy() -> (u16, Inbox) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let store = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let (mut length, mut auth) = (0, String::new());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                let lower = line.to_ascii_lowercase();
                if let Some(v) = lower.strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
                if lower.starts_with("authorization:") {
                    auth = line.split_once(':').unwrap().1.trim().to_string();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            store
                .lock()
                .unwrap()
                .push((auth, serde_json::from_slice(&body).unwrap()));
            let _ = reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
        }
    });
    (port, seen)
}

fn wait_for<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(v) = check() {
            return v;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct World {
    root: PathBuf,
    port: u16,
    token: String,
}

impl World {
    fn cli(&self, args: &[&str], stdin: &str) -> String {
        let mut child = Command::new(BIN)
            .args(args)
            .arg("-c")
            .arg(self.root.join("tinydeploy.yml"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn server(&self) -> Killer {
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("server.out"))
            .unwrap();
        let child = Command::new(BIN)
            .args(["server", "-c"])
            .arg(self.root.join("tinydeploy.yml"))
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let killer = Killer(child);
        wait_for("server", || {
            TcpStream::connect(("127.0.0.1", self.port)).ok()
        });
        killer
    }

    fn api(&self, method: &str, path: &str, body: &str) -> (u16, serde_json::Value) {
        let auth = format!("Bearer {}", self.token);
        let (status, body, _) = http(self.port, method, path, &[("Authorization", &auth)], body);
        (status, serde_json::from_str(&body).unwrap_or_default())
    }

    fn run(&self, job: &str) -> u64 {
        let (status, reply) = self.api("POST", &format!("/api/jobs/{job}/run"), "{}");
        assert_eq!(status, 200, "{reply}");
        reply["number"].as_u64().unwrap()
    }

    fn finished(&self, job: &str, number: u64) -> serde_json::Value {
        wait_for(&format!("{job} #{number}"), || {
            let (status, run) = self.api("GET", &format!("/api/runs/{job}/{number}"), "");
            (status == 200 && !matches!(run["status"].as_str(), Some("queued" | "running")))
                .then_some(run)
        })
    }

    fn log(&self, job: &str, number: u64) -> String {
        let (_, reply) = self.api("GET", &format!("/api/runs/{job}/{number}/log"), "");
        reply["data"].as_str().unwrap_or_default().to_string()
    }

    fn webhook(&self, repo: &Repo, sha: &str, token: &str) -> (u16, serde_json::Value) {
        self.push_event(repo, sha, token, "change")
    }

    fn push_event(
        &self,
        repo: &Repo,
        sha: &str,
        token: &str,
        message: &str,
    ) -> (u16, serde_json::Value) {
        let body = serde_json::json!({
            "ref": "refs/heads/main", "after": sha, "checkout_sha": sha, "user_name": "Test",
            "project": {"git_http_url": repo.bare.to_str().unwrap()},
            "commits": [{"id": sha, "message": message}],
        });
        let (status, body, _) = http(
            self.port,
            "POST",
            "/hook/gitlab",
            &[("X-Gitlab-Event", "Push Hook"), ("X-Gitlab-Token", token)],
            &body.to_string(),
        );
        (status, serde_json::from_str(&body).unwrap_or_default())
    }
}

#[test]
fn end_to_end() {
    let root = std::env::temp_dir().join(format!("tinydeploy-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("jobs")).unwrap();
    let (ntfy_port, messages) = fake_ntfy();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let app = Repo::new(&root, "app");
    let report = |ok: bool| {
        let failure = if ok {
            ""
        } else {
            "<failure message=\"expected 2\"/>"
        };
        format!(
            "<testsuite><testcase classname=\"math\" name=\"adds\">{failure}</testcase></testsuite>"
        )
    };
    app.commit(
        &[
            ("version.txt", "1\n"),
            ("local.conf", "default\n"),
            ("report.xml", &report(true)),
        ],
        "first",
    );
    let deploy = root.join("deploy");

    fs::write(
        root.join("tinydeploy.yml"),
        format!(
            r#"listen: 127.0.0.1:{port}
public_url: http://127.0.0.1:{port}
local_agent: {{ name: local, slots: 2 }}
agents:
  remote: {{ token: "secret:remote-token", slots: 1 }}
providers:
  gitlab: {{ type: gitlab, url: "https://git.example.com", webhook_secret: "secret:hook" }}
notifiers:
  team:
    type: ntfy
    server: http://127.0.0.1:{ntfy_port}
    topic: builds
    token: secret:ntfy
    on: [failure, recovered]
notify: [team]
"#
        ),
    )
    .unwrap();
    let repo = app.bare.display();
    let job = |name: &str, text: String| {
        fs::write(root.join("jobs").join(format!("{name}.yml")), text).unwrap()
    };
    job(
        "app",
        format!(
            r#"repo: {repo}
triggers: {{ poll: false }}
env: {{ API_KEY: "secret:api-key" }}
test:
  - name: unit
    run: cat report.xml
reports: ["report.xml"]
deploy: {{ dir: {deploy} }}
steps:
  - name: ship
    run: |
      echo "key=$API_KEY build=$BUILD_NUMBER"
      cp version.txt deployed.txt
  - name: only when the config changes
    when_changed: ["local.conf"]
    run: echo config-changed
"#,
            deploy = deploy.display()
        ),
    );
    job(
        "slow",
        format!(
            "repo: {repo}\nlocks: [shared]\ntriggers: {{ poll: false, webhook: false }}\nsteps: [{{ run: sleep 30 }}]\n"
        ),
    );
    job(
        "other",
        format!(
            "repo: {repo}\nlocks: [shared]\ntriggers: {{ poll: false, webhook: false }}\nsteps: [{{ run: echo other }}]\n"
        ),
    );
    job(
        "far",
        format!(
            "repo: {repo}\nagent: remote\ntriggers: {{ poll: false, webhook: false }}\npipeline_file: ci.yml\n"
        ),
    );

    let mut world = World {
        root: root.clone(),
        port,
        token: String::new(),
    };
    world.cli(&["secret", "set", "hook"], "hook-secret-value");
    world.cli(&["secret", "set", "ntfy"], "tk_ntfytoken");
    world.cli(&["secret", "set", "api-key"], "super-secret-key");
    world.cli(&["secret", "set", "remote-token"], "remote-agent-token");
    world.cli(&["user", "add", "admin"], "correct horse battery");
    world.token = world.cli(&["token", "create", "tests"], "");
    assert!(world.cli(&["validate"], "").contains("4 job(s) valid"));
    let server = world.server();

    // First deploy clones the repository; secrets are masked in the log.
    let n = world.run("app");
    let run = world.finished("app", n);
    let log = world.log("app", n);
    assert_eq!(run["status"], "success", "{log}");
    assert_eq!(
        fs::read_to_string(deploy.join("deployed.txt")).unwrap(),
        "1\n"
    );
    assert!(
        log.contains("key=*** build=1") && !log.contains("super-secret-key"),
        "{log}"
    );
    assert_eq!(run["tests"]["total"], 1);

    // A change made on the server survives the next deploy.
    fs::write(deploy.join("local.conf"), "production\n").unwrap();
    let sha = app.commit(&[("version.txt", "2\n")], "second");
    assert_eq!(world.webhook(&app, &sha, "wrong").0, 401);
    let (status, reply) = world.webhook(&app, &sha, "hook-secret-value");
    assert_eq!(
        (status, reply["queued"][0].as_str()),
        (200, Some("app#2")),
        "{reply}"
    );
    let run = world.finished("app", 2);
    assert_eq!(run["status"], "success", "{}", world.log("app", 2));
    assert_eq!(
        fs::read_to_string(deploy.join("deployed.txt")).unwrap(),
        "2\n"
    );
    assert_eq!(
        fs::read_to_string(deploy.join("local.conf")).unwrap(),
        "production\n"
    );
    assert_eq!(
        run["steps"].as_array().unwrap().last().unwrap()["skipped"],
        true
    );
    assert_eq!(
        world.webhook(&app, &sha, "hook-secret-value").1["queued"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // A skipped commit queues nothing and is remembered, so polling ignores it too.
    let sha = app.commit(&[("notes.txt", "x\n")], "notes [skip ci]");
    let (_, reply) = world.push_event(&app, &sha, "hook-secret-value", "notes [skip ci]");
    assert_eq!(reply["queued"].as_array().unwrap().len(), 0, "{reply}");
    let state = fs::read_to_string(root.join("data/state/app.json")).unwrap();
    assert!(state.contains(&sha), "{state}");

    // Failing tests stop the deploy and notify.
    let sha = app.commit(
        &[("version.txt", "3\n"), ("report.xml", &report(false))],
        "broken",
    );
    world.webhook(&app, &sha, "hook-secret-value");
    let run = world.finished("app", 3);
    assert_eq!(run["status"], "failed");
    assert_eq!(run["tests"]["failures"][0]["message"], "expected 2");
    assert_eq!(run["steps"][1]["status"], "failed", "{run}");
    assert_eq!(
        fs::read_to_string(deploy.join("version.txt")).unwrap(),
        "2\n",
        "deploy directory was touched"
    );
    let (auth, first) = wait_for("failure notification", || {
        messages.lock().unwrap().first().cloned()
    });
    assert_eq!(auth, "Bearer tk_ntfytoken");
    assert_eq!(
        (first["topic"].as_str(), first["priority"].as_u64()),
        (Some("builds"), Some(5))
    );
    assert_eq!(first["title"], "app failed");
    assert!(
        first["click"]
            .as_str()
            .unwrap()
            .ends_with("/jobs/app/runs/3")
    );

    // The same failure is not announced twice; the fix announces the recovery.
    let n = world.run("app");
    assert_eq!(world.finished("app", n)["status"], "failed");
    app.commit(
        &[("version.txt", "4\n"), ("report.xml", &report(true))],
        "fixed",
    );
    let n = world.run("app");
    assert_eq!(world.finished("app", n)["status"], "success");
    wait_for("recovery notification", || {
        (messages.lock().unwrap().len() >= 2).then_some(())
    });
    std::thread::sleep(Duration::from_millis(500));
    let titles: Vec<String> = messages
        .lock()
        .unwrap()
        .iter()
        .map(|m| m.1["title"].as_str().unwrap().into())
        .collect();
    assert_eq!(titles, ["app failed", "app recovered"]);

    // Locks, coalescing of queued runs and cancel.
    let slow = world.run("slow");
    wait_for("slow to start", || {
        (world.api("GET", "/api/runs/slow/1", "").1["status"] == "running").then_some(())
    });
    let other = world.run("other");
    assert_eq!(world.run("other"), other, "queued runs must be merged");
    wait_for("lock message", || {
        let run = world.api("GET", &format!("/api/runs/other/{other}"), "").1;
        run["waiting"]
            .as_str()?
            .contains("lock 'shared' held by slow#1")
            .then_some(())
    });
    assert_eq!(world.api("POST", "/api/runs/slow/1/cancel", "").0, 200);
    let started = Instant::now();
    assert_eq!(world.finished("slow", slow)["status"], "canceled");
    assert!(started.elapsed() < Duration::from_secs(15));
    assert_eq!(world.finished("other", other)["status"], "success");

    // A remote agent, using a pipeline file kept in the repository.
    app.commit(
        &[(
            "ci.yml",
            "steps:\n  - name: from the repo\n    run: echo remote-ok\n",
        )],
        "pipeline",
    );
    let far = world.run("far");
    assert_eq!(
        world.api("GET", &format!("/api/runs/far/{far}"), "").1["status"],
        "queued"
    );
    let _agent = Killer(
        Command::new(BIN)
            .args([
                "agent",
                "--server",
                &format!("http://127.0.0.1:{port}"),
                "--data",
            ])
            .arg(root.join("remote-agent"))
            .env("TINYDEPLOY_TOKEN", "remote-agent-token")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    assert_eq!(
        world.finished("far", far)["status"],
        "success",
        "{}",
        world.log("far", far)
    );
    assert!(world.log("far", far).contains("remote-ok"));

    // Polling records a baseline first and runs only when the branch moves.
    // The job is added while the server runs, which reloads the configuration.
    job(
        "polled",
        format!(
            "repo: {repo}\ntriggers: {{ poll: 10s, webhook: false }}\nsteps: [{{ run: cat version.txt }}]\n"
        ),
    );
    wait_for("baseline", || {
        (world.api("GET", "/api/jobs/polled", "").1["last_poll"].as_u64()? > 0).then_some(())
    });
    assert!(
        world
            .api("GET", "/api/jobs/polled/runs", "")
            .1
            .as_array()
            .unwrap()
            .is_empty()
    );
    let sha = app.commit(&[("version.txt", "5\n")], "for the poller");
    let run = world.finished("polled", 1);
    assert_eq!(
        (run["trigger"].as_str(), run["commit"]["sha"].as_str()),
        (Some("poll"), Some(sha.as_str()))
    );

    // Adaptive polling explains itself and keeps the configured interval for active repositories.
    let (_, summary) = world.api("GET", "/api/jobs/polled", "");
    assert_eq!(
        (
            summary["poll_every"].as_u64(),
            summary["poll_configured"].as_u64()
        ),
        (Some(10), Some(10))
    );
    assert_eq!(
        summary["poll_reason"], "updated in the last 24 hours",
        "{summary}"
    );

    // The web interface needs a login and an anti-forgery token.
    assert_eq!(http(port, "GET", "/", &[], "").0, 303);
    assert_eq!(http(port, "GET", "/api/jobs", &[], "").0, 401);
    let (status, _, head) = http(
        port,
        "POST",
        "/login",
        &[],
        "user=admin&password=correct+horse+battery",
    );
    assert_eq!(status, 303);
    let cookie = head
        .lines()
        .find_map(|l| l.strip_prefix("Set-Cookie: "))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    for page in [
        "/",
        "/jobs/app",
        "/jobs/app/runs/3",
        "/jobs/app/edit",
        "/new",
        "/secrets",
        "/events",
    ] {
        let (status, body, _) = http(port, "GET", page, &[("Cookie", &cookie)], "");
        assert_eq!(status, 200, "{page}");
        assert!(
            body.contains("</html>") && !body.contains("super-secret-key"),
            "{page}"
        );
    }
    assert_eq!(
        http(
            port,
            "POST",
            "/jobs/app/run",
            &[("Cookie", &cookie)],
            "csrf=nope"
        )
        .0,
        403
    );
    assert_eq!(
        http(
            port,
            "POST",
            "/api/jobs/app/run",
            &[("Cookie", &cookie)],
            "{}"
        )
        .0,
        401
    );

    // History is still there after a restart, and numbering continues.
    drop(server);
    let _server = world.server();
    assert_eq!(
        world.api("GET", "/api/runs/app/3", "").1["status"],
        "failed"
    );
    let n = world.run("app");
    assert_eq!(n, 6);
    assert_eq!(
        world.finished("app", n)["status"],
        "success",
        "{}",
        world.log("app", n)
    );

    fs::remove_dir_all(root).unwrap();
}

/// The shipped examples and the files written by `init` must always be valid.
#[test]
fn examples_are_valid() {
    let validate = |config: &Path| {
        let out = Command::new(BIN)
            .arg("validate")
            .arg("-c")
            .arg(config)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(
            out.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        text
    };
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    assert!(validate(&examples.join("tinydeploy.yml")).contains("3 job(s) valid"));

    let dir = std::env::temp_dir().join(format!("tinydeploy-init-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    assert!(
        Command::new(BIN)
            .arg("init")
            .arg(&dir)
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(validate(&dir.join("tinydeploy.yml")).contains("1 job(s) valid"));
    fs::remove_dir_all(dir).unwrap();
}
