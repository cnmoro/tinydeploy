# tinydeploy

A small CI/CD server for teams that use Jenkins to do one thing: **when a branch
changes, test it and deploy it on a server.**

One binary of about 4 MB, for Linux, macOS and Windows, is the controller, the
agent, the web interface, the command line client and the Jenkins importer. No JVM, no database, no
plugins. An idle controller with 64 jobs loaded used about 3.5 MB of memory.

- Git **webhooks** (GitLab and GitHub), registered for you through their APIs
- **Adaptive polling**: quiet repositories are checked less often
- **Tests** in an isolated checkout, before the deploy directory is touched
- Safe updates of deploy directories that have **local changes**
- **Verification** of Docker Compose services and HTTP health checks
- Native **ntfy** notifications, plus generic webhooks
- Remote **agents** that only make outgoing connections
- Shared **locks**, queue with coalescing, cancel, timeouts, history
- Encrypted **secrets**, masked in logs; roles and API tokens
- Jobs as **YAML files**, editable on disk or in the browser
- **Importer** for Jenkins freestyle jobs

The full reference is in **[MANUAL.md](MANUAL.md)**, written so that AI agents can
configure jobs from it. It is also built in: `tinydeploy manual`.

## Contents

- [How it works](#how-it-works)
- [Install](#install)
- [Quick start](#quick-start)
- [Running in production](#running-in-production)
- [Remote agents](#remote-agents)
- [Webhooks](#webhooks)
- [Adaptive polling](#adaptive-polling)
- [Notifications](#notifications)
- [Migrating from Jenkins](#migrating-from-jenkins)
- [Security](#security)
- [Backup and restore](#backup-and-restore)
- [Limitations](#limitations)
- [Development](#development)

## How it works

```
 GitLab / GitHub ──webhook──▶ ┌──────────── controller ─────────────┐ ──▶ ntfy / webhooks
        ▲                     │ web UI · API · queue · scheduler    │
        └──── ls-remote ───── │ YAML jobs · files under data/       │
                              └──────▲──────────────────▲───────────┘
                                     │ long poll        │ long poll
                              ┌──────┴──────┐    ┌──────┴──────┐
                              │ local agent │    │ remote agent│
                              │ git, bash,  │    │ git, bash,  │
                              │ docker      │    │ docker      │
                              └─────────────┘    └─────────────┘
```

1. A webhook, a poll, a schedule, a person or an API call **queues a run**.
2. An agent with a free slot takes it, once its locks are free.
3. The agent **checks out** the commit in its own workspace and runs the **test**
   steps there.
4. Only if they pass, it **updates the deploy directory**, runs the **deploy
   steps** and **verifies** the services.
5. The log streams to the controller, which records the result, reports the
   commit status and **notifies**.

The controller keeps everything in plain files, so there is nothing else to
install or maintain. If it is down, a run already started on an agent continues,
and its result is delivered when the controller returns.

## Install

Download the binary for your system from the
[latest release](https://github.com/cnmoro/tinydeploy/releases/latest):

| System | File |
|---|---|
| Linux x86_64 | `tinydeploy-linux-x86_64` |
| Linux arm64 | `tinydeploy-linux-arm64` |
| Linux armv7 (32-bit, e.g. Raspberry Pi OS) | `tinydeploy-linux-armv7` |
| macOS, Apple silicon | `tinydeploy-macos-arm64` |
| macOS, Intel | `tinydeploy-macos-x86_64` |
| Windows x86_64 | `tinydeploy-windows-x86_64.exe` |
| Windows arm64 | `tinydeploy-windows-arm64.exe` |

The Linux binaries are static and run on any distribution. On Linux or macOS:

```sh
file=tinydeploy-linux-x86_64     # the one from the table
base=https://github.com/cnmoro/tinydeploy/releases/latest/download
curl -fLO $base/$file -O $base/SHA256SUMS
grep " $file\$" SHA256SUMS | sha256sum -c      # macOS: shasum -a 256 -c
sudo install -m 755 $file /usr/local/bin/tinydeploy
```

On Windows, rename the file to `tinydeploy.exe` and put it in a folder on the
`PATH`. The binaries are not signed, so Windows SmartScreen or macOS Gatekeeper
may warn about a copy downloaded with a browser (on macOS:
`xattr -d com.apple.quarantine FILE`).

Requirements on every machine that runs jobs: `git`, `bash` and, for container
deployments, Docker with the Compose plugin. The controller needs `git` for
polling. HTTPS uses the certificates of the system.

Controller and agents may run different systems.

### Windows and macOS

- On Windows, install [Git for Windows](https://git-scm.com/download/win). Steps
  are `bash` scripts there too, run by the `bash` that comes with it.
- Stopping a run on Windows ends its processes at once; on Linux and macOS they
  receive `SIGTERM` five seconds before.
- Windows has no Unix permissions: keep the data folder, which holds the
  encryption key, somewhere only the service account and administrators can read.
- `tinydeploy systemd` is for Linux. On macOS use launchd, and on Windows the
  Task Scheduler or a service wrapper, to start `tinydeploy server` or
  `tinydeploy agent` at boot.

### Building from source

Rust 1.89 or newer is required.

```sh
cargo build --release

# static Linux binary
sudo apt install musl-tools
rustup target add x86_64-unknown-linux-musl
CC_x86_64_unknown_linux_musl=musl-gcc cargo build --release --target x86_64-unknown-linux-musl
```

## Quick start

```sh
tinydeploy init demo && cd demo
tinydeploy user add admin                 # asks for a password
tinydeploy server                         # http://127.0.0.1:8420
```

Edit `jobs/example.yml`:

```yaml
enabled: true
repo: https://git.example.com/group/app.git
branch: main
credential: { username: oauth2, password: "secret:git-token" }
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
```

```sh
tinydeploy secret set git-token           # asks for the value
tinydeploy validate
```

The server picks up the file by itself. Press **Run now** in the browser for the
first deployment; from then on new commits deploy automatically. (The first poll
only records the current commit, so adding a job never deploys by surprise.)

## Running in production

The steps below are for Linux. Create a user for tinydeploy and give it what
deployments need: the `docker` group and write access to the deploy directories.

```sh
sudo useradd --system --create-home --home-dir /var/lib/tinydeploy tinydeploy
sudo usermod -aG docker tinydeploy
sudo tinydeploy init /etc/tinydeploy
```

In `/etc/tinydeploy/tinydeploy.yml` set `data_dir: /var/lib/tinydeploy/data` and
`public_url`, then:

```sh
sudo chown -R tinydeploy: /etc/tinydeploy /var/lib/tinydeploy
sudo -u tinydeploy tinydeploy user add admin -c /etc/tinydeploy/tinydeploy.yml
tinydeploy systemd server | sudo tee /etc/systemd/system/tinydeploy.service
sudo systemctl enable --now tinydeploy
```

Run administration commands as that user (`sudo -u tinydeploy ...`) so that the
files keep the right owner.

**HTTPS.** The server speaks plain HTTP and listens on `127.0.0.1` by default.
Put a TLS reverse proxy in front of it, or publish it on a private network:

```sh
# Caddy
caddy reverse-proxy --from deploy.example.com --to 127.0.0.1:8420
# Tailscale
tailscale serve --bg 8420
```

Set `public_url` to the `https://` address so that session cookies are marked
secure and links are correct.

## Remote agents

An agent connects to the controller, so the deployment server needs no open port.

Controller:

```yaml
agents:
  web1: { token: "secret:agent-web1", slots: 2 }
```

```sh
openssl rand -hex 24 | tee web1.token | tinydeploy secret set agent-web1
```

Agent machine (copy `web1.token` there, mode 600):

```sh
tinydeploy agent --server https://deploy.example.com \
  --token-file /etc/tinydeploy/agent.token --data /var/lib/tinydeploy-agent
```

`tinydeploy systemd agent` prints a unit file to adapt. Jobs choose it with
`agent: web1`. The agent receives the secrets of the runs it executes, so use
HTTPS or a private encrypted network.

## Webhooks

```yaml
public_url: https://deploy.example.com
providers:
  gitlab:
    type: gitlab
    url: https://gitlab.example.com
    token: secret:gitlab-api          # scope `api`, Maintainer role
    webhook_secret: secret:hook-secret
    commit_status: true
    auto_hooks: true
```

tinydeploy creates the webhook of every repository used by an enabled job. To do
it by hand instead, point the repository's webhook at
`https://deploy.example.com/hook/gitlab` with the same secret.

## Adaptive polling

Polling stays useful as a safety net, but checking a repository that changes once
a month every 30 minutes is waste. The configured interval is a floor; a
repository that is quiet is checked less often, up to `poll_max` (24h):

| Updates (with `poll: 30m`) | Checked every |
|---|---|
| daily or on weekdays | 30m |
| weekly | 3h30m |
| monthly | about 14h |
| none for 7 weeks or more | 24h |

The rule is *configured interval × average days between updates over the last
four weeks*; a silence of one or more whole weeks raises the factor to that number
of days. Any update in the last 24 hours brings it back to the configured value.
Without a webhook, the first commit after a quiet period can wait up to
`poll_max` to be noticed. The current interval and the reason are always visible:

```
Checked every 3h30m (configured 30m; updates on 4 of the last 28 days).
```

It is **on by default**. Disable it per job (`triggers.adaptive: false`) or for
all (`defaults.adaptive_poll: false`). Webhooks are unaffected.

## Notifications

```yaml
notifiers:
  team:
    type: ntfy
    server: https://ntfy.sh
    topic: secret:ntfy-topic
    on: [failure, recovered, system]
notify: [team]
```

You get one alert when a job starts failing and one when it recovers, not one per
run. Alerts also cover offline agents, full disks and webhooks that stopped
arriving. `tinydeploy notify-test team` checks the channel.

## Migrating from Jenkins

```sh
sudo tinydeploy import-jenkins /var/lib/jenkins -o ./jobs --agent local
```

It converts freestyle jobs with shell steps: repository, branch, polling and
timer schedules, credential bindings, retention. It prints what it could not
convert and which secrets you must create (secret values are never read from
Jenkins). Scripts run unchanged: the usual `BUILD_NUMBER`, `WORKSPACE`,
`GIT_COMMIT` and `JOB_NAME` variables are provided.

Imported jobs are **disabled**. Recommended order:

1. Install tinydeploy next to Jenkins. Run it as a user that can write to the
   same directories (running it as the `jenkins` user is the simplest).
2. Create the listed secrets, ideally with a new access token instead of a
   personal password.
3. Pick one job. Disable it in Jenkins, set `enabled: true`, run it by hand,
   then push a commit and watch it.
4. Move the other jobs, project by project. Scripts that use `flock` keep
   working alongside Jenkins jobs that lock the same files.
5. When all is stable, turn Jenkins off and keep its directory for a while.

Later, you may replace the Git handling inside imported scripts with `deploy`,
`test` and `verify`.

Pipeline (Jenkinsfile) jobs are reported but not converted: rewrite their stages
as `test`, `steps`, `verify` and `post`.

## Security

- Anyone who can edit a job can run commands on the agents. Editing jobs and
  secrets requires the `admin` role.
- An agent with Docker access is effectively root on its machine. Protect the
  controller as you protect those servers.
- Passwords are hashed with Argon2; API tokens are stored as digests; secrets are
  encrypted with ChaCha20-Poly1305 using `data/master.key`.
- Sessions use `HttpOnly`, `SameSite=Strict` cookies and anti-forgery tokens;
  repeated wrong passwords are delayed and then blocked for five minutes.
- The webhook endpoint requires the secret and can only queue configured jobs.
- Merge request checks are off by default because they execute contributed code.

## Backup and restore

```sh
tinydeploy backup tinydeploy-backup.tar.gz -c /etc/tinydeploy/tinydeploy.yml
```

The archive holds the configuration, jobs, history and **the encryption key**.
To restore, stop the service, extract it at `/` and start again. Checkouts are
not included.

## Limitations

By design, there are no plugins, Jenkinsfile/Groovy, matrix or parallel stages,
manual approval gates, artifact storage, LDAP/SSO, or built-in TLS. Git is the
only source control, and there is one controller.

## Development

```sh
cargo test                 # unit tests and an end-to-end test of the binary
cargo clippy --all-targets
```

CI runs both on Linux, macOS and Windows, then builds every binary. To publish a
release, raise `version` in `Cargo.toml`, run `cargo build` so that `Cargo.lock`
follows, and push to `main`: the release `vX.Y.Z` is created with the binaries
and their checksums. A push that keeps the version publishes nothing.

The end-to-end test starts a server, a local and a remote agent, Git
repositories and a fake ntfy server. It needs `git` and `bash`, not Docker.

| File | Contents |
|---|---|
| `src/config.rs` | YAML configuration and validation |
| `src/server/` | scheduler, webhooks, notifications, API, web interface |
| `src/agent.rs`, `src/exec.rs` | agent loop and job execution |
| `src/git.rs` | Git calls and safe deploy directory updates |
| `src/adaptive.rs` | adaptive polling rule |
| `src/sys.rs` | everything that differs between operating systems |
| `src/jenkins.rs` | importer |
| `src/http.rs`, `src/store.rs`, `src/vault.rs` | HTTP server, state files, secrets |
