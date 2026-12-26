# tinydeploy manual

The complete reference for configuring tinydeploy. It is written so that an AI
agent can set up jobs correctly from this document alone, and it is just as
useful for people. The same text is built into the program:

```sh
tinydeploy manual
```

Contents:

1. [Instructions for AI agents](#1-instructions-for-ai-agents)
2. [Concepts and files](#2-concepts-and-files)
3. [Job file reference](#3-job-file-reference)
4. [What happens during a run](#4-what-happens-during-a-run)
5. [Recipes](#5-recipes)
6. [Server configuration reference](#6-server-configuration-reference)
7. [Secrets and credentials](#7-secrets-and-credentials)
8. [Triggers, webhooks and adaptive polling](#8-triggers-webhooks-and-adaptive-polling)
9. [Notifications](#9-notifications)
10. [Commands and HTTP API](#10-commands-and-http-api)
11. [Troubleshooting](#11-troubleshooting)

---

## 1. Instructions for AI agents

### Procedure to create or change a job

1. **Look before writing.** Find the configuration file (`-c`, `$TINYDEPLOY_CONFIG`
   or `./tinydeploy.yml`). Read it to learn which agents, credentials, providers
   and notifiers exist. Read a neighbouring job file and follow its style.
2. **Inspect the application.** Check the repository for `Dockerfile`,
   `compose.yml`, test commands and existing deploy scripts. Do not invent
   commands, service names or paths: confirm each one exists.
3. **Write `jobs/<name>.yml`** with `enabled: false`.
4. **Validate:** `tinydeploy validate -c <file>`. It must report `0 invalid`.
   Fix every error and every "secret is not set" warning that concerns your job.
5. **Ask the person** before the first real deployment, then set `enabled: true`
   and run it: `tinydeploy run <name> --follow`.
6. **Confirm the result**: the command exits with status 0 only on success. Also
   check that the service answers, not only that the run is green.

The server reloads job files automatically within a few seconds. A file with a
mistake is ignored (the other jobs keep working) and the error is shown by
`validate`, on the dashboard and in the server output.

### Rules

- **Never write a password or token in a YAML file.** Store it with
  `tinydeploy secret set NAME` and refer to it as `secret:NAME`.
- **Never point two systems at one deploy directory.** When migrating, disable
  the old Jenkins job before enabling the tinydeploy job.
- **Keep `strategy: reset-preserving`** unless the person asks otherwise.
  `reset` destroys changes made on the server.
- **Unknown fields are errors.** Use only the fields listed here.
- **`merge_requests: true` runs code from merge requests on the agent.** Enable it
  only when everyone who can open one is trusted.
- Test steps must not use production databases, volumes or published ports.

### Minimal job

```yaml
# jobs/shop-web.yml  (the file name is the job name)
repo: https://git.example.com/shop/web.git
branch: main
agent: local
deploy:
  dir: /srv/shop/web
steps:
  - name: deploy
    run: |
      docker compose build
      docker compose up -d
verify:
  compose_dir: .
```

---

## 2. Concepts and files

| Term | Meaning |
|---|---|
| controller | `tinydeploy server`: web interface, API, webhooks, queue, scheduler |
| agent | a machine that runs jobs; the built-in "local agent" or `tinydeploy agent` |
| job | one repository and branch, plus what to do when it changes |
| run | one execution of a job, numbered from 1 |
| lock | a name; two runs holding the same lock never run together |

```
tinydeploy.yml        server configuration
jobs/*.yml            one job per file
data/                 state (do not edit)
  master.key          encryption key for secrets: back it up, keep it private
  secrets.enc         encrypted secrets
  users.json          accounts (password hashes)
  tokens.json         API token digests
  runs/<job>/<n>/     run.json and log.txt
  state/<job>.json    last commit, last status, polling history
  agent/              workspaces and backups of the local agent
    work/<job>/src    clean checkout of the job
    backups/<job>/    copies of local changes from deploy directories
  history/<job>/      previous versions of jobs edited in the web interface
```

---

## 3. Job file reference

### A job with every field

```yaml
name: shop-api                 # optional; default is the file name
title: Shop - API              # shown in the interface and notifications
description: Public API of the shop
project: shop                  # groups jobs; scopes secrets, env and notifiers
enabled: true
agent: local                   # where it runs
repo: https://git.example.com/shop/api.git
branch: main
credential: git                # name from the server file, or inline:
# credential: { username: oauth2, password: "secret:git-token" }

triggers:
  webhook: true
  poll: 30m                    # or false
  adaptive: true               # check quiet repositories less often
  poll_max: 24h
  cron: "0 3 * * *"            # optional, UTC
  merge_requests: false

watch:                         # other repositories that also trigger this job
  - repo: https://git.example.com/shop/common.git
    branch: main
    env: COMMON_SHA            # receives that repository's commit id
    # credential: git          # default: the job's credential

env:
  NODE_ENV: production
  API_KEY: secret:api-key      # masked in logs

locks: [shop-compose]
timeout: 30m

deploy:
  dir: /srv/shop/api           # absolute path on the agent
  strategy: reset-preserving

test:
  - name: unit tests
    run: |
      docker build --target test -t shop-api-test .
      docker run --rm -v "$PWD/reports:/app/reports" shop-api-test
reports: ["reports/**/*.xml"]

steps:
  - name: build
    cwd: ..                    # relative to deploy.dir
    run: docker compose build --build-arg COMMON_SHA="$COMMON_SHA" api
  - name: migrate
    when_changed: ["migrations/**"]
    cwd: ..
    run: docker compose run --rm api ./migrate
  - name: start
    cwd: ..
    run: docker compose up -d --no-deps api

verify:
  compose_dir: ..
  services: [api]
  wait: 15s
  log_tail: 50
  http:
    - url: http://127.0.0.1:8080/health
      status: 200
      retries: 10
      interval: 3s

post:
  success: []
  failure:
    - run: docker compose -f ../compose.yml ps
  always: []

notify: [team]                 # [] silences this job
keep_runs: 30
```

### Top level

| Field | Default | Meaning |
|---|---|---|
| `name` | file name | letters, digits, `-`, `_`, `.`; max 100 |
| `title`, `description` | empty | free text |
| `project` | empty | group name |
| `enabled` | `true` | disabled jobs are not polled and cannot be run |
| `agent` | `local` | must be `local_agent.name` or a key of `agents` |
| `repo` | **required** | Git URL (https, ssh) or path |
| `branch` | `main` | one branch |
| `credential` | none | name or `{username, password}`; `username` defaults to `oauth2` |
| `env` | `{}` | environment variables; values may be `secret:NAME` or `env:NAME` |
| `locks` | `[]` | shared lock names, global across agents |
| `timeout` | `defaults.timeout` (1h) | for the whole run |
| `deploy` | none | directory to update before `steps` |
| `test` | `[]` | steps run first, in a clean checkout |
| `reports` | `[]` | JUnit XML globs, relative to the checkout |
| `steps` | `[]` | the deployment |
| `verify` | none | checks after `steps` |
| `post` | empty | `success`, `failure`, `always` step lists |
| `pipeline_file` | none | read `test`, `reports`, `steps`, `verify`, `post` from the repository |
| `notify` | project, then global | notifier names |
| `keep_runs` | `defaults.keep_runs` (30) | history size |

A job needs at least one step in `test` or `steps`, or a `pipeline_file`.

### `triggers`

| Field | Default | Meaning |
|---|---|---|
| `webhook` | `true` | react to push events from a configured provider |
| `poll` | `defaults.poll` (5m) | interval such as `30m`; `false` turns polling off; minimum 10s |
| `adaptive` | `defaults.adaptive_poll` (`true`) | see [section 8](#8-triggers-webhooks-and-adaptive-polling) |
| `poll_max` | `defaults.poll_max` (24h) | upper limit for adaptive polling |
| `cron` | none | five fields, UTC: minute hour day month weekday |
| `merge_requests` | `false` | run only `test` for merge/pull requests targeting `branch` |

### `deploy.strategy`

| Value | Behaviour |
|---|---|
| `reset-preserving` (default) | `git reset --hard` to the commit, then puts back files changed on the server. The server's version wins; a warning is shown if the file also changed upstream. Copies are kept in `backups/<job>/` |
| `stash-ff` | stash local changes, fast-forward only, pop. Fails if history diverged; cannot go back to an older commit |
| `reset` | `git reset --hard`; **local changes are lost** |

Untracked files (such as `.env`) stay in place in every strategy. The directory
must have `branch` checked out. If it does not exist, it is cloned.

### A step (`test`, `steps`, `post.*`)

| Field | Default | Meaning |
|---|---|---|
| `run` | **required** | script text |
| `name` | `step N` | shown in the interface |
| `cwd` | see below | relative to the default directory, or absolute |
| `shell` | `bash -eo pipefail` | used when the script has no `#!` line |
| `timeout` | job timeout | per step |
| `when_changed` | `[]` | **only in `steps`**: run only if a matching file changed since the last successful deploy (always runs the first time) |

Default directory: `test` runs in the clean checkout; `steps` and `post` run in
`deploy.dir`, or in the checkout when there is no `deploy`.

Globs: `*` matches inside one directory, `**` across directories, `?` one character.

Agents run on Linux, macOS or Windows. On Windows, scripts are still `bash`
scripts (from Git for Windows), so write paths with forward slashes
(`C:/apps/shop`); call `powershell -Command ...` from inside a script when you
need it. `deploy.dir` must be absolute in the agent's system.

### `verify`

| Field | Default | Meaning |
|---|---|---|
| `compose_dir` | deploy dir | where `docker compose` runs (relative paths start at the deploy dir) |
| `services` | all services | must be `running` (or `healthy`) and not restarting |
| `wait` | 10s | pause before checking |
| `log_tail` | 50 | log lines shown for a failed service |
| `http` | `[]` | `url`, `status` (200), `retries` (10), `interval` (3s) |

Services are checked when `compose_dir` or `services` is set. A service with a
Docker healthcheck gets up to 3 more minutes to leave `starting`. Do not list
one-off containers (migrations and the like): they exit and would fail the check.

---

## 4. What happens during a run

1. **Queue.** A job never runs twice at once. While a run is queued, newer
   triggers update it instead of adding more. It waits for its locks, for
   `deploy.dir` to be free and for an agent slot.
2. **checkout** into `work/<job>/src`, then removes untracked files there.
3. **test** steps in that checkout, with `COMPOSE_PROJECT_NAME=tdtest-<job>`, so
   Compose resources are separate from production (fixed `container_name` and
   published ports still collide: avoid them in test setups). If a test command
   mentions `compose`, the test project is removed afterwards with its volumes.
   Reports are read. **A failed command or a failed test stops the run here, and
   the deploy directory is not touched.**
4. **update deploy directory** (only with `deploy`).
5. **steps**, in order; the first failure stops.
6. **verify**.
7. **post**: `success` or `failure` (also on cancel and timeout), then `always`.
   These have their own 10 minute limit. A failing post step fails a green run.
   They run only if the checkout succeeded.

A merge request run does only 2 and 3, and receives no `secret:` or `env:` values.

### Environment variables in every step

| Variable | Value |
|---|---|
| `CI` | `true` |
| `JOB_NAME` | job name |
| `BUILD_NUMBER` | run number |
| `BUILD_URL` | link to the run (empty without `public_url`) |
| `GIT_COMMIT` | full commit id |
| `GIT_BRANCH` | the job's branch |
| `WORKSPACE` | path of the clean checkout |
| `TINYDEPLOY_STATUS` | in `post` only: `success`, `failed` or `canceled` |
| watch `env` names | commit id of each watched repository |

Plus the project `env` and the job `env`. The Git credential of the job is **not**
given to scripts. A script that runs `git fetch` itself needs it explicitly:

```yaml
env:
  GIT_USER: secret:git-user
  GIT_PASS: secret:git-password
```

---

## 5. Recipes

### Docker Compose application

See [Minimal job](#minimal-job).

### Tests before deploying

```yaml
test:
  - run: docker build --target test .     # the Dockerfile has a `test` stage
```

With reports:

```yaml
test:
  - run: docker compose run --rm -v "$PWD/reports:/app/reports" api pytest --junitxml=reports/junit.xml
reports: ["reports/*.xml"]
```

### Several jobs sharing one Compose project

Give them the same lock; otherwise two `up` commands can remove each other's
containers.

```yaml
locks: [shop-compose]
deploy: { dir: /srv/shop/api }
steps:
  - cwd: ..
    run: docker compose up -d --no-deps --build api
```

Jobs with the same `deploy.dir` on one agent are serialized automatically.

### Rebuild when a shared library changes

```yaml
watch:
  - repo: https://git.example.com/shop/common.git
    branch: main
    env: COMMON_SHA
steps:
  - run: docker compose build --build-arg COMMON_SHA="$COMMON_SHA" api
```

In the Dockerfile, declare `ARG COMMON_SHA` right before the step that installs
the library, so that only that layer and the following ones are rebuilt.

### Slow step only when dependencies change

```yaml
steps:
  - name: build image
    when_changed: ["requirements*.txt", "Dockerfile"]
    run: docker compose build api
  - name: restart
    run: docker compose up -d --force-recreate api
```

The comparison is with the last **successful** deploy, so a failed build is
retried next time.

### Keep the pipeline in the application repository

Job file:

```yaml
repo: https://git.example.com/shop/api.git
deploy: { dir: /srv/shop/api }
pipeline_file: .tinydeploy.yml
```

`.tinydeploy.yml` in the repository may contain only `test`, `reports`, `steps`,
`verify` and `post`. Whoever can push to the branch then controls what runs on
the agent.

### Scheduled task

```yaml
triggers: { webhook: false, poll: false, cron: "30 2 * * 1-5" }
steps:
  - run: ./nightly-report.sh
```

### Checks only (no deployment)

Leave out `deploy` and put the commands in `test`.

---

## 6. Server configuration reference

`tinydeploy init` writes a commented starter file. Relative directories are
relative to the file.

```yaml
listen: 127.0.0.1:8420
public_url: https://deploy.example.com
data_dir: data
jobs_dir: jobs

local_agent: { name: local, slots: 2 }

agents:                       # remote agents
  build2:
    token: secret:agent-build2
    slots: 2

credentials:                  # Git accounts jobs can name
  git: { username: oauth2, password: "secret:git-token" }

providers:                    # the key is used in the webhook URL: /hook/<key>
  gitlab:
    type: gitlab              # gitlab or github
    url: https://gitlab.example.com
    # api_url: ...            # only if the API is not at the usual place
    token: secret:gitlab-api  # to create webhooks and set commit statuses
    webhook_secret: secret:hook-secret
    commit_status: true
    auto_hooks: true

notifiers:
  team:
    type: ntfy
    server: https://ntfy.example.com
    topic: deploys
    token: secret:ntfy-token
    on: [failure, recovered, system]

notify: [team]                # default for all jobs and for system alerts

projects:
  shop:
    notify: [team]
    env: { REGION: eu }

defaults:
  poll: 5m
  adaptive_poll: true
  poll_max: 24h
  timeout: 1h
  keep_runs: 30

disk_warn_percent: 90
agent_offline_after: 2m
```

Changes to `listen`, `data_dir` and `local_agent` need a restart; everything else
is applied while running. Durations are written as `30s`, `5m`, `1h30m`, `2d`.

---

## 7. Secrets and credentials

```sh
printf '%s' "$TOKEN" | tinydeploy secret set git-token -c tinydeploy.yml
tinydeploy secret set shop/api-key      # typed without echo
tinydeploy secret list
tinydeploy secret rm git-token
```

- Secrets are encrypted with `data/master.key`. They can be replaced, never read back.
- A job of project `shop` resolving `secret:api-key` uses `shop/api-key` if it
  exists, else `api-key`. It cannot read another project's secrets.
- Server settings (webhook secrets, notifier and agent tokens) use global names.
- `env:NAME` reads an environment variable of the controller instead.
- Secret values, and passwords written inside repository URLs, are replaced by
  `***` in logs. Values shorter than 4 characters are not masked, and an encoded
  form (for example base64) is not recognized.
- Git credentials are passed to `git` in memory, never written to `.git/config`.
- Use a project or group access token with `read_repository`, not a personal password.

---

## 8. Triggers, webhooks and adaptive polling

### Webhooks

The webhook address is `<public_url>/hook/<provider key>`; the secret is the
provider's `webhook_secret` (GitLab "Secret token", GitHub "Secret"). Events:
push, and merge/pull request if wanted.

With `token` configured, tinydeploy creates and updates them for you:

```sh
tinydeploy hooks sync --dry-run
tinydeploy hooks sync
```

or automatically with `auto_hooks: true`. GitLab needs a token with the `api`
scope and the Maintainer role. A self-hosted GitLab may need an administrator to
allow webhooks to local addresses (Admin → Settings → Network → Outbound requests).

A push is matched by repository address and branch, including `watch` entries.
`[skip ci]` or `[ci skip]` in the commit message skips it (webhooks only: a job
that relies on polling alone does not read commit messages).

### Polling

`git ls-remote` on the branch. The **first** check only records the current
commit, so adding a job never deploys by itself: run it once by hand. A commit
already reported by a webhook is not run again. If polling finds a commit that the
webhook should have delivered (two minutes without it), a system alert is sent.

### Adaptive polling (on by default)

The configured interval is a floor: a repository is never checked **more** often.

| Situation | Interval used |
|---|---|
| updated in the last 24 hours | configured |
| observed for less than 7 days | configured |
| otherwise | configured × factor, at most `poll_max` |

The factor is the larger of:

- ⌊days observed (up to 28) ÷ days with updates⌋, the usual rhythm;
- the whole weeks without any update, in days (7, 14, 21, ...), so that a long
  silence spaces the checks further while a few quiet days change nothing.

With `poll: 30m`:

| Update rhythm | Checked every |
|---|---|
| daily or on weekdays | 30m |
| every other day | 1h |
| weekly | 3h30m |
| monthly | about 14h |
| nothing for 2 weeks | at least 7h |
| nothing for 7 weeks or more | 24h (the `poll_max` default) |

Without a webhook, the first commit after a quiet period can therefore wait up to
`poll_max` to be noticed. Once noticed, the job is back at the configured
interval for 24 hours. Lower `poll_max` where that delay is not acceptable.

It learns from updates seen by polling and webhooks, and, after the first run,
from the commit dates of the branch. The interval in use and the reason are shown
on the dashboard, on the job page, in `tinydeploy jobs` and in the events log.
Turn it off with `triggers.adaptive: false` or `defaults.adaptive_poll: false`.

---

## 9. Notifications

| Event | When | Default priority / tag |
|---|---|---|
| `failure` | a job starts failing (and every `remind_every` while broken) | 5 / `rotating_light` |
| `recovered` | first success after failures | 3 / `white_check_mark` |
| `success` | every other success | 2 / `rocket` |
| `aborted` | canceled; also a timeout, for notifiers without `failure` | 4 / `no_entry` |
| `system` | agent offline or back, disk almost full, webhook problems, polling errors, invalid job file | 4 / `warning` |

`on` defaults to `[failure, recovered, system]`. System events go to the
notifiers of the **global** `notify` list; a problem that persists, such as a
repository that cannot be polled, is repeated at most once an hour.

```yaml
notifiers:
  team:
    type: ntfy
    server: https://ntfy.sh        # or your own server
    topic: secret:ntfy-topic
    token: secret:ntfy-token       # or username + password
    on: [failure, recovered, success, aborted, system]
    priority: { failure: 5, success: 1 }
    tags: { failure: [fire] }
    log_tail: 0                    # log lines added to failures (0 = none)
    remind_every: 6h
  chat:
    type: webhook                  # generic JSON POST
    url: https://example.com/hooks/deploys
    token: secret:chat-token
```

Send a test: `tinydeploy notify-test team`.

On a public ntfy server anyone who knows the topic can read it: use a long random
topic kept as a secret, or your own server with access control, and leave
`log_tail: 0`. Mute a job from its page or with `POST /api/jobs/<job>/mute`.

A generic webhook receives: `event`, `title`, `message`, `url`, and for runs
`job`, `project`, `run`, `status`, `branch`, `sha`, `author`, `agent`, `duration`.

---

## 10. Commands and HTTP API

### On the server (use `-c FILE`)

```
tinydeploy init [DIR]
tinydeploy validate
tinydeploy user add|passwd NAME [--role admin|operator|viewer]    (password on stdin)
tinydeploy user list|rm NAME
tinydeploy secret set|rm NAME ; secret list
tinydeploy token create NAME [--role ...] ; token list ; token rm NAME
tinydeploy hooks sync [--dry-run]
tinydeploy notify-test NAME
tinydeploy import-jenkins JENKINS_HOME -o DIR [--agent NAME] [--enable]
tinydeploy backup FILE.tar.gz
tinydeploy systemd server|agent
tinydeploy server
```

`user add` defaults to `admin`, `token create` to `operator`.

### From anywhere

```sh
export TINYDEPLOY_URL=https://deploy.example.com
export TINYDEPLOY_TOKEN=td_...
tinydeploy jobs [--json]
tinydeploy run shop-api --follow          # exit status 0 only on success
tinydeploy run shop-api --sha 1a2b3c4d    # deploy a specific commit (rollback)
tinydeploy runs shop-api [--json]
tinydeploy logs shop-api 12 --follow
tinydeploy cancel shop-api 12
```

### HTTP API (`Authorization: Bearer td_...`)

| Request | Role | Result |
|---|---|---|
| `GET /api/jobs`, `GET /api/jobs/{job}` | viewer | status, deployed commit, polling interval |
| `GET /api/jobs/{job}/runs` | viewer | last 100 runs |
| `GET /api/runs/{job}/{n}` | viewer | one run: status, steps, tests |
| `GET /api/runs/{job}/{n}/log?offset=0` | viewer | `{data, offset, status, done}` |
| `POST /api/jobs/{job}/run` `{"sha": ""}` | operator | `{run, number}` |
| `POST /api/runs/{job}/{n}/cancel` | operator | |
| `POST /api/jobs/{job}/mute` `{"for": "2h"}` | operator | `"0"` unmutes |
| `POST /api/notifiers/{name}/test` | operator | |
| `POST /api/reload` | admin | errors found |
| `GET /health` | none | counts and `config_ok` |
| `GET /metrics` | viewer | Prometheus text |

Run status: `queued`, `running`, `success`, `failed`, `canceled`, `timeout`, `lost`.

---

## 11. Troubleshooting

| Message or symptom | Cause and fix |
|---|---|
| `unknown field` | misspelled or misplaced key; compare with section 3 |
| `unknown agent 'x'` | add it under `agents`, or use the local agent's name |
| `secret 'x' is not set` | `tinydeploy secret set x` |
| run stays `queued` | the run page says why: disabled job, lock, previous run, no free slot, agent offline |
| `... has branch 'a' checked out but the job deploys 'b'` | switch the branch in the deploy directory, or change `branch` |
| `exists but is not a Git clone` | point `deploy.dir` at the clone, or at a new path |
| Git "Permission denied" in the deploy directory | the agent's user needs write access to it |
| Docker "permission denied" | add the agent's user to the `docker` group and restart it |
| run is `lost` | the agent restarted during the run; run it again |
| webhook answers 401 | the secret in the provider differs from `webhook_secret` |
| webhook says `no matching job` | `repo` or `branch` differ from what the event reports |
| new job does not deploy by itself | expected: the first poll records a baseline; run it once |
| a change takes long to be picked up | adaptive polling spaced the checks; use a webhook, lower `poll_max` or set `adaptive: false` |
| no notification | check `on`, the `notify` lists, mute, and the Events page |
