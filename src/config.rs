//! Server configuration and job definitions, both written in YAML.

use crate::adaptive::{self, History, Interval};
use crate::cron::Cron;
use crate::sys;
use crate::util::{self, Context, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// A duration written as `30s`, `5m`, `1h30m` or a number of seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Dur(pub u64);

impl Serialize for Dur {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&util::fmt_duration(self.0))
    }
}

impl<'de> Deserialize<'de> for Dur {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Dur, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Number(u64),
            Text(String),
        }
        match Raw::deserialize(d)? {
            Raw::Number(n) => Ok(Dur(n)),
            Raw::Text(t) => util::parse_duration(&t)
                .map(Dur)
                .map_err(serde::de::Error::custom),
        }
    }
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    #[serde(default = "default_listen")]
    pub listen: String,
    /// Address people and Git providers use to reach the server.
    #[serde(default)]
    pub public_url: String,
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    #[serde(default = "default_jobs_dir")]
    pub jobs_dir: PathBuf,
    #[serde(default)]
    pub local_agent: Option<LocalAgent>,
    #[serde(default)]
    pub agents: BTreeMap<String, AgentDef>,
    #[serde(default)]
    pub credentials: BTreeMap<String, Credential>,
    #[serde(default)]
    pub providers: BTreeMap<String, Provider>,
    #[serde(default)]
    pub notifiers: BTreeMap<String, Notifier>,
    /// Notifiers used by jobs and projects that do not choose their own.
    #[serde(default)]
    pub notify: Vec<String>,
    #[serde(default)]
    pub projects: BTreeMap<String, Project>,
    #[serde(default)]
    pub defaults: Defaults,
    #[serde(default = "default_disk_warn")]
    pub disk_warn_percent: u8,
    #[serde(default = "default_offline_after")]
    pub agent_offline_after: Dur,
}

fn default_listen() -> String {
    "127.0.0.1:8420".into()
}
fn default_data_dir() -> PathBuf {
    "data".into()
}
fn default_jobs_dir() -> PathBuf {
    "jobs".into()
}
fn default_disk_warn() -> u8 {
    90
}
fn default_offline_after() -> Dur {
    Dur(120)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalAgent {
    #[serde(default = "default_agent_name")]
    pub name: String,
    #[serde(default = "default_slots")]
    pub slots: usize,
}

fn default_agent_name() -> String {
    "local".into()
}
fn default_slots() -> usize {
    2
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentDef {
    pub token: String,
    #[serde(default = "default_slots")]
    pub slots: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Credential {
    #[serde(default = "default_git_user")]
    pub username: String,
    pub password: String,
}

fn default_git_user() -> String {
    "oauth2".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CredentialRef {
    Named(String),
    Inline(Credential),
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Gitlab,
    Github,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    #[serde(rename = "type")]
    pub kind: ProviderKind,
    /// Web address of the GitLab or GitHub instance.
    pub url: String,
    /// API root, only needed when it differs from the usual location.
    #[serde(default)]
    pub api_url: Option<String>,
    /// API token used to create webhooks and report commit statuses.
    #[serde(default)]
    pub token: Option<String>,
    pub webhook_secret: String,
    #[serde(default)]
    pub commit_status: bool,
    /// Create and update webhooks automatically when the configuration loads.
    #[serde(default)]
    pub auto_hooks: bool,
}

impl Provider {
    pub fn api_base(&self) -> String {
        if let Some(api) = &self.api_url {
            return api.trim_end_matches('/').to_string();
        }
        let url = self.url.trim_end_matches('/');
        match self.kind {
            ProviderKind::Gitlab => format!("{url}/api/v4"),
            ProviderKind::Github if url.ends_with("//github.com") => {
                "https://api.github.com".into()
            }
            ProviderKind::Github => format!("{url}/api/v3"),
        }
    }

    /// Returns `group/project` when `repo` belongs to this provider.
    pub fn repo_path(&self, repo: &str) -> Option<String> {
        let base = util::normalize_repo(&self.url);
        let host = base.split('/').next()?.split(':').next()?;
        let repo = util::normalize_repo(repo);
        let (repo_host, path) = repo.split_once('/')?;
        (repo_host.split(':').next()? == host && !path.is_empty()).then(|| path.to_string())
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Event {
    Failure,
    Recovered,
    Success,
    Aborted,
    System,
}

impl Event {
    pub fn name(self) -> &'static str {
        match self {
            Event::Failure => "failure",
            Event::Recovered => "recovered",
            Event::Success => "success",
            Event::Aborted => "aborted",
            Event::System => "system",
        }
    }
}

fn default_events() -> Vec<Event> {
    vec![Event::Failure, Event::Recovered, Event::System]
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NotifierKind {
    Ntfy,
    Webhook,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notifier {
    #[serde(rename = "type")]
    pub kind: NotifierKind,
    /// ntfy server, for example `https://ntfy.sh`.
    #[serde(default)]
    pub server: String,
    #[serde(default)]
    pub topic: String,
    /// Destination of a generic webhook.
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default = "default_events")]
    pub on: Vec<Event>,
    #[serde(default)]
    pub priority: BTreeMap<String, u8>,
    #[serde(default)]
    pub tags: BTreeMap<String, Vec<String>>,
    /// Number of log lines appended to failure messages (0 sends none).
    #[serde(default)]
    pub log_tail: usize,
    /// Repeat the alert while a job stays broken.
    #[serde(default)]
    pub remind_every: Option<Dur>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Project {
    #[serde(default)]
    pub notify: Option<Vec<String>>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Defaults {
    pub poll: Dur,
    /// Check quiet repositories less often (see the adaptive module).
    pub adaptive_poll: bool,
    /// Longest interval adaptive polling may reach.
    pub poll_max: Dur,
    pub timeout: Dur,
    pub keep_runs: usize,
}

impl Default for Defaults {
    fn default() -> Self {
        Defaults {
            poll: Dur(300),
            adaptive_poll: true,
            poll_max: Dur(24 * 3600),
            timeout: Dur(3600),
            keep_runs: 30,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Poll {
    Enabled(bool),
    Every(Dur),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Triggers {
    pub webhook: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poll: Option<Poll>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    /// Overrides `defaults.adaptive_poll`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adaptive: Option<bool>,
    /// Overrides `defaults.poll_max`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poll_max: Option<Dur>,
    /// Run only the test steps for merge requests / pull requests.
    pub merge_requests: bool,
}

impl Default for Triggers {
    fn default() -> Self {
        Triggers {
            webhook: true,
            poll: None,
            cron: None,
            adaptive: None,
            poll_max: None,
            merge_requests: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Watch {
    pub repo: String,
    #[serde(default = "default_branch")]
    pub branch: String,
    /// Environment variable that receives the watched commit id.
    pub env: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<CredentialRef>,
}

fn default_branch() -> String {
    "main".into()
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    /// `git reset --hard`, keeping files that were changed on the server.
    #[default]
    ResetPreserving,
    /// Stash local changes, fast-forward only, then restore them.
    StashFf,
    /// Plain `git reset --hard`; local changes are lost.
    Reset,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deploy {
    pub dir: PathBuf,
    #[serde(default)]
    pub strategy: Strategy,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Step {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub run: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Interpreter used when the script has no shebang line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<Dur>,
    /// Run only if a matching file changed since the last successful run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub when_changed: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpCheck {
    pub url: String,
    #[serde(default = "default_status")]
    pub status: u16,
    #[serde(default = "default_retries")]
    pub retries: u32,
    #[serde(default = "default_interval")]
    pub interval: Dur,
}

fn default_status() -> u16 {
    200
}
fn default_retries() -> u32 {
    10
}
fn default_interval() -> Dur {
    Dur(3)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Verify {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compose_dir: Option<PathBuf>,
    /// Services that must be running; empty means all services of the project.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait: Option<Dur>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_tail: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub http: Vec<HttpCheck>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Post {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub success: Vec<Step>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failure: Vec<Step>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub always: Vec<Step>,
}

impl Post {
    pub fn is_empty(&self) -> bool {
        self.success.is_empty() && self.failure.is_empty() && self.always.is_empty()
    }
}

/// The part of a job that may also live in the application repository.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Pipeline {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub test: Vec<Step>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reports: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify: Option<Verify>,
    #[serde(skip_serializing_if = "Post::is_empty")]
    pub post: Post,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default = "default_agent_name")]
    pub agent: String,
    pub repo: String,
    #[serde(default = "default_branch")]
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<CredentialRef>,
    #[serde(default)]
    pub triggers: Triggers,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub watch: Vec<Watch>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<Dur>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy: Option<Deploy>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub test: Vec<Step>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reports: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<Verify>,
    #[serde(default, skip_serializing_if = "Post::is_empty")]
    pub post: Post,
    /// File in the repository that replaces test/steps/verify/post.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_runs: Option<usize>,
}

impl Job {
    pub fn poll_interval(&self, defaults: &Defaults) -> Option<u64> {
        let secs = match &self.triggers.poll {
            None | Some(Poll::Enabled(true)) => defaults.poll.0,
            Some(Poll::Enabled(false)) => 0,
            Some(Poll::Every(d)) => d.0,
        };
        (secs > 0).then_some(secs.max(10))
    }

    /// Time between checks now, taking adaptive polling into account.
    pub fn check_interval(
        &self,
        defaults: &Defaults,
        history: &History,
        now: u64,
    ) -> Option<Interval> {
        let base = self.poll_interval(defaults)?;
        Some(adaptive::interval(
            history,
            base,
            self.triggers.poll_max.unwrap_or(defaults.poll_max).0,
            self.triggers.adaptive.unwrap_or(defaults.adaptive_poll),
            now,
        ))
    }

    pub fn validate(&self, server: &ServerConfig) -> Vec<String> {
        let mut errors = Vec::new();
        let mut err = |m: String| errors.push(m);
        if !util::valid_name(&self.name) {
            err(format!(
                "invalid name '{}': use letters, digits, '-', '_' or '.'",
                self.name
            ));
        }
        if self.repo.trim().is_empty() || self.repo.starts_with('-') {
            err("'repo' must be a Git URL or path".into());
        }
        if self.branch.is_empty()
            || self.branch.starts_with('-')
            || self.branch.contains([' ', '\n'])
        {
            err(format!("invalid branch '{}'", self.branch));
        }
        let known_agent = server.agents.contains_key(&self.agent)
            || server
                .local_agent
                .as_ref()
                .is_some_and(|a| a.name == self.agent);
        if !known_agent {
            err(format!("unknown agent '{}'", self.agent));
        }
        let creds = self
            .credential
            .iter()
            .chain(self.watch.iter().filter_map(|w| w.credential.as_ref()));
        for c in creds {
            if let CredentialRef::Named(n) = c
                && !server.credentials.contains_key(n)
            {
                err(format!("unknown credential '{n}'"));
            }
        }
        for n in self.notify.iter().flatten() {
            if !server.notifiers.contains_key(n) {
                err(format!("unknown notifier '{n}'"));
            }
        }
        for name in self.env.keys().chain(self.watch.iter().map(|w| &w.env)) {
            if !util::valid_env_name(name) {
                err(format!("invalid environment variable name '{name}'"));
            }
        }
        if let Some(c) = &self.triggers.cron
            && let Err(e) = Cron::parse(c)
        {
            err(e);
        }
        if let Some(d) = &self.deploy
            && !absolute_anywhere(&d.dir)
        {
            err("'deploy.dir' must be an absolute path".into());
        }
        if self.pipeline_file.is_none() && self.steps.is_empty() && self.test.is_empty() {
            err("define at least one step under 'steps' or 'test' (or set 'pipeline_file')".into());
        }
        if let Some(f) = &self.pipeline_file
            && (f.starts_with('/') || f.split('/').any(|p| p == ".."))
        {
            err("'pipeline_file' must be a path inside the repository".into());
        }
        let all = self
            .test
            .iter()
            .chain(&self.steps)
            .chain(&self.post.success)
            .chain(&self.post.failure);
        if all
            .chain(&self.post.always)
            .any(|s| s.run.trim().is_empty())
        {
            err("a step has an empty 'run'".into());
        }
        errors
    }
}

/// Everything read from disk at one moment.
#[derive(Debug, Clone)]
pub struct Config {
    pub server: ServerConfig,
    pub jobs: BTreeMap<String, Job>,
    /// File that defines each job.
    pub files: BTreeMap<String, PathBuf>,
    /// Problems in job files; the affected jobs are not loaded.
    pub errors: Vec<String>,
}

pub fn load_server(path: &Path) -> Result<ServerConfig> {
    let text = fs::read_to_string(path).context(format!("reading {}", path.display()))?;
    let mut server: ServerConfig = serde_yaml_ng::from_str(&text).context(path.display())?;
    // Relative directories are relative to the configuration file.
    let base = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let base = sys::canonicalize(base).context("resolving configuration directory")?;
    server.data_dir = base.join(&server.data_dir);
    server.jobs_dir = base.join(&server.jobs_dir);
    for name in &server.notify {
        if !server.notifiers.contains_key(name) {
            return Err(format!(
                "{}: 'notify' names unknown notifier '{name}'",
                path.display()
            ));
        }
    }
    for (project, p) in &server.projects {
        if let Some(n) = p
            .notify
            .iter()
            .flatten()
            .find(|n| !server.notifiers.contains_key(*n))
        {
            return Err(format!(
                "{}: project '{project}' names unknown notifier '{n}'",
                path.display()
            ));
        }
    }
    for (name, n) in &server.notifiers {
        let ok = match n.kind {
            NotifierKind::Ntfy => !n.server.is_empty() && !n.topic.is_empty(),
            NotifierKind::Webhook => !n.url.is_empty(),
        };
        if !ok {
            return Err(format!(
                "{}: notifier '{name}' needs server+topic (ntfy) or url (webhook)",
                path.display()
            ));
        }
    }
    Ok(server)
}

pub fn parse_job(text: &str, default_name: &str, server: &ServerConfig) -> Result<Job> {
    let mut job: Job = serde_yaml_ng::from_str(text).map_err(|e| e.to_string())?;
    if job.name.is_empty() {
        job.name = default_name.to_string();
    }
    let errors = job.validate(server);
    if errors.is_empty() {
        Ok(job)
    } else {
        Err(errors.join("; "))
    }
}

pub fn job_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("yml" | "yaml")))
        .collect();
    files.sort();
    files
}

pub fn load(path: &Path) -> Result<Config> {
    let server = load_server(path)?;
    let mut jobs = BTreeMap::new();
    let mut files = BTreeMap::new();
    let mut errors = Vec::new();
    for file in job_files(&server.jobs_dir) {
        let stem = file
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let parsed = fs::read_to_string(&file)
            .map_err(|e| e.to_string())
            .and_then(|text| parse_job(&text, stem, &server));
        match parsed {
            Ok(job) if jobs.contains_key(&job.name) => {
                errors.push(format!(
                    "{}: duplicate job name '{}'",
                    file.display(),
                    job.name
                ));
            }
            Ok(job) => {
                files.insert(job.name.clone(), file.clone());
                jobs.insert(job.name.clone(), job);
            }
            Err(e) => errors.push(format!("{}: {e}", file.display())),
        }
    }
    Ok(Config {
        server,
        jobs,
        files,
        errors,
    })
}

/// The agent that deploys may run another system than the controller, so both
/// `/srv/app` and `C:\\apps\\app` are accepted.
fn absolute_anywhere(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.starts_with('/')
        || text.starts_with("\\\\")
        || matches!(text.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> ServerConfig {
        serde_yaml_ng::from_str("local_agent: {}").unwrap()
    }

    #[test]
    fn minimal_job() {
        let job = parse_job(
            "repo: https://x/y.git\nsteps: [{run: make}]",
            "app",
            &server(),
        )
        .unwrap();
        assert_eq!(job.name, "app");
        assert!(job.enabled && job.triggers.webhook);
        assert_eq!(job.poll_interval(&Defaults::default()), Some(300));
    }

    #[test]
    fn mistakes_are_reported() {
        let s = server();
        assert!(
            parse_job("repo: x\nstep: []", "a", &s)
                .unwrap_err()
                .contains("unknown field")
        );
        let e = parse_job("repo: x\nagent: nope\nsteps: [{run: ls}]", "a", &s).unwrap_err();
        assert!(e.contains("unknown agent"), "{e}");
    }

    #[test]
    fn provider_paths() {
        let p: Provider = serde_yaml_ng::from_str(
            "type: gitlab\nurl: https://git.example.com\nwebhook_secret: x",
        )
        .unwrap();
        assert_eq!(
            p.repo_path("git@git.example.com:a/b/c.git").unwrap(),
            "a/b/c"
        );
        assert!(p.repo_path("https://other.com/a/b").is_none());
    }

    #[test]
    fn deploy_directories_of_every_system_are_absolute() {
        for path in [
            "/srv/app",
            "C:\\apps\\app",
            "d:/apps",
            "\\\\host\\share\\app",
        ] {
            assert!(absolute_anywhere(Path::new(path)), "{path}");
        }
        for path in ["app", "./app", "C:app", ""] {
            assert!(!absolute_anywhere(Path::new(path)), "{path}");
        }
    }
}
