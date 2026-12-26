//! Records stored by the controller and exchanged with agents.

use crate::config::{Credential, Job};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    #[default]
    Queued,
    Running,
    Success,
    Failed,
    Canceled,
    Timeout,
    /// The agent stopped reporting the run.
    Lost,
}

impl Status {
    pub fn name(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Running => "running",
            Status::Success => "success",
            Status::Failed => "failed",
            Status::Canceled => "canceled",
            Status::Timeout => "timeout",
            Status::Lost => "lost",
        }
    }

    pub fn finished(self) -> bool {
        !matches!(self, Status::Queued | Status::Running)
    }

    pub fn is_failure(self) -> bool {
        matches!(self, Status::Failed | Status::Timeout | Status::Lost)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Deploy,
    /// Merge request checks: test steps only.
    Test,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StepState {
    pub name: String,
    pub status: Status,
    #[serde(default)]
    pub skipped: bool,
    #[serde(default)]
    pub started: u64,
    #[serde(default)]
    pub finished: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TestFailure {
    pub name: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TestSummary {
    pub total: u32,
    pub failed: u32,
    pub skipped: u32,
    #[serde(default)]
    pub failures: Vec<TestFailure>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CommitInfo {
    pub sha: String,
    pub author: String,
    pub message: String,
    /// One line per commit since the last successful run.
    #[serde(default)]
    pub changes: Vec<String>,
    /// Commit dates of the last weeks, used by adaptive polling.
    #[serde(default)]
    pub recent: Vec<u64>,
    #[serde(default)]
    pub recent_since: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Run {
    pub job: String,
    pub number: u64,
    pub status: Status,
    #[serde(default)]
    pub mode: Mode,
    /// `manual`, `webhook`, `poll`, `cron`, `api` or `merge-request`.
    pub trigger: String,
    #[serde(default)]
    pub triggered_by: String,
    /// Requested commit; empty means the head of the branch.
    #[serde(default)]
    pub sha: String,
    /// Ref fetched instead of the branch, used for merge requests.
    #[serde(default)]
    pub git_ref: String,
    #[serde(default)]
    pub commit: CommitInfo,
    #[serde(default)]
    pub agent: String,
    #[serde(default)]
    pub locks: Vec<String>,
    pub queued_at: u64,
    #[serde(default)]
    pub started_at: u64,
    #[serde(default)]
    pub finished_at: u64,
    #[serde(default)]
    pub steps: Vec<StepState>,
    #[serde(default)]
    pub tests: Option<TestSummary>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub error: String,
    /// Why a queued run has not started yet.
    #[serde(default)]
    pub waiting: String,
    #[serde(default)]
    pub superseded: u32,
    #[serde(default)]
    pub cancel_requested: bool,
}

impl Run {
    pub fn id(&self) -> String {
        format!("{}#{}", self.job, self.number)
    }

    pub fn duration(&self) -> u64 {
        if self.started_at == 0 {
            return 0;
        }
        let end = if self.finished_at == 0 {
            crate::util::now()
        } else {
            self.finished_at
        };
        end.saturating_sub(self.started_at)
    }
}

/// What the controller remembers about a job between runs.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct JobState {
    pub next_number: u64,
    /// Latest commit seen per `repo#branch`.
    pub seen: BTreeMap<String, String>,
    pub last_status: Option<Status>,
    pub last_run: u64,
    pub last_finished: u64,
    /// Commit of the last successful deploy run.
    pub deployed_sha: String,
    pub deployed_at: u64,
    pub deployed_by: String,
    pub failing_since: u64,
    pub last_alert: u64,
    pub muted_until: u64,
    pub webhook_seen: bool,
    pub poll_error: String,
    pub history: crate::adaptive::History,
    pub last_poll: u64,
    /// Interval last written to the event log.
    pub poll_every: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchSpec {
    pub repo: String,
    pub branch: String,
    pub env: String,
    pub credential: Option<Credential>,
}

/// A run handed to an agent, with every value already resolved.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Assignment {
    pub run: Run,
    pub job: Job,
    pub credential: Option<Credential>,
    pub watch: Vec<WatchSpec>,
    pub env: BTreeMap<String, String>,
    /// Values that must never appear in logs.
    pub secrets: Vec<String>,
    pub previous_sha: String,
    pub url: String,
    pub timeout: u64,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct PollRequest {
    pub running: Vec<String>,
    pub disk_percent: Option<u8>,
    pub version: String,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct PollResponse {
    pub assignments: Vec<Assignment>,
    pub cancel: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Default, Clone)]
pub struct Update {
    pub job: String,
    pub number: u64,
    pub log_offset: u64,
    pub log: String,
    pub steps: Vec<StepState>,
    pub commit: CommitInfo,
    pub tests: Option<TestSummary>,
    pub warnings: Vec<String>,
    pub finished: Option<Status>,
    pub error: String,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct UpdateResponse {
    pub cancel: bool,
    /// Size of the log stored by the controller.
    pub log_offset: u64,
}
