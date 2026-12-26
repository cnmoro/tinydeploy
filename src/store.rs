//! State kept as plain files under the data directory.

use crate::model::{JobState, Run};
use crate::util::{self, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Mutex;

const MAX_EVENTS: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventRecord {
    pub time: u64,
    pub kind: String,
    pub text: String,
}

pub struct Store {
    dir: PathBuf,
    events: Mutex<Vec<EventRecord>>,
}

impl Store {
    pub fn open(dir: PathBuf) -> Result<Store> {
        for sub in ["runs", "state"] {
            fs::create_dir_all(dir.join(sub)).context(format!("creating {}", dir.display()))?;
        }
        let events = fs::read_to_string(dir.join("events.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        Ok(Store {
            dir,
            events: Mutex::new(events),
        })
    }

    pub fn dir(&self) -> &PathBuf {
        &self.dir
    }

    fn run_dir(&self, job: &str, number: u64) -> PathBuf {
        self.dir.join("runs").join(job).join(number.to_string())
    }

    pub fn log_path(&self, job: &str, number: u64) -> PathBuf {
        self.run_dir(job, number).join("log.txt")
    }

    pub fn save_run(&self, run: &Run) -> Result<()> {
        util::write_json(&self.run_dir(&run.job, run.number).join("run.json"), run)
    }

    pub fn load_run(&self, job: &str, number: u64) -> Option<Run> {
        if !util::valid_name(job) {
            return None;
        }
        let data = fs::read(self.run_dir(job, number).join("run.json")).ok()?;
        serde_json::from_slice(&data).ok()
    }

    fn numbers(&self, job: &str) -> Vec<u64> {
        if !util::valid_name(job) {
            return Vec::new();
        }
        let mut numbers: Vec<u64> = fs::read_dir(self.dir.join("runs").join(job))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect();
        numbers.sort_unstable_by(|a, b| b.cmp(a));
        numbers
    }

    pub fn last_number(&self, job: &str) -> u64 {
        self.numbers(job).first().copied().unwrap_or(0)
    }

    /// Newest runs first.
    pub fn list_runs(&self, job: &str, limit: usize) -> Vec<Run> {
        self.numbers(job)
            .into_iter()
            .take(limit)
            .filter_map(|n| self.load_run(job, n))
            .collect()
    }

    /// Runs that were queued or running when the controller stopped.
    pub fn unfinished(&self) -> Vec<Run> {
        let mut runs: Vec<Run> = fs::read_dir(self.dir.join("runs"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .flat_map(|job| self.list_runs(&job, 20))
            .filter(|r| !r.status.finished())
            .collect();
        runs.sort_by_key(|r| (r.queued_at, r.job.clone(), r.number));
        runs
    }

    /// Stores a chunk of log sent for position `offset`; repeated data is skipped.
    pub fn append_log(&self, job: &str, number: u64, offset: u64, data: &[u8]) -> Result<u64> {
        let path = self.log_path(job, number);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).context("creating run directory")?;
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .context("opening log")?;
        let size = file.metadata().context("reading log")?.len();
        if offset <= size {
            let skip = usize::try_from(size - offset).unwrap_or(usize::MAX);
            if skip < data.len() {
                file.write_all(&data[skip..]).context("writing log")?;
                return Ok(offset + data.len() as u64);
            }
        }
        Ok(size)
    }

    /// Reads up to `max` bytes of a log, ending at a line break when possible.
    pub fn read_log(&self, job: &str, number: u64, offset: u64, max: u64) -> (u64, String) {
        let mut data = Vec::new();
        if util::valid_name(job)
            && let Ok(mut file) = fs::File::open(self.log_path(job, number))
            && file.seek(SeekFrom::Start(offset)).is_ok()
        {
            let _ = file.take(max).read_to_end(&mut data);
        }
        if let Some(end) = data.iter().rposition(|&b| b == b'\n') {
            data.truncate(end + 1);
        }
        (
            offset + data.len() as u64,
            String::from_utf8_lossy(&data).into_owned(),
        )
    }

    pub fn log_tail(&self, job: &str, number: u64, lines: usize) -> String {
        let size = fs::metadata(self.log_path(job, number)).map_or(0, |m| m.len());
        let (_, text) = self.read_log(job, number, size.saturating_sub(16 * 1024), 16 * 1024);
        let all: Vec<&str> = text.lines().collect();
        all[all.len().saturating_sub(lines)..].join("\n")
    }

    /// Removes the oldest finished runs beyond `keep`.
    pub fn prune(&self, job: &str, keep: usize) {
        for number in self.numbers(job).into_iter().skip(keep.max(1)) {
            if self
                .load_run(job, number)
                .is_none_or(|r| r.status.finished())
            {
                let _ = fs::remove_dir_all(self.run_dir(job, number));
            }
        }
    }

    pub fn load_states(&self) -> BTreeMap<String, JobState> {
        fs::read_dir(self.dir.join("state"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let name = name.strip_suffix(".json")?.to_string();
                let state = serde_json::from_slice(&fs::read(e.path()).ok()?).ok()?;
                Some((name, state))
            })
            .collect()
    }

    pub fn save_state(&self, job: &str, state: &JobState) {
        if let Err(e) = util::write_json(&self.dir.join("state").join(format!("{job}.json")), state)
        {
            eprintln!("{e}");
        }
    }

    pub fn event(&self, kind: &str, text: impl Into<String>) {
        let record = EventRecord {
            time: util::now(),
            kind: kind.to_string(),
            text: text.into(),
        };
        let mut events = self.events.lock().unwrap();
        events.push(record.clone());
        let path = self.dir.join("events.jsonl");
        if events.len() > MAX_EVENTS + 100 {
            let excess = events.len() - MAX_EVENTS;
            events.drain(..excess);
            let all: String = events
                .iter()
                .filter_map(|e| serde_json::to_string(e).ok())
                .map(|l| l + "\n")
                .collect();
            let _ = util::write_atomic(&path, all.as_bytes(), 0o600);
        } else if let (Ok(line), Ok(mut file)) = (
            serde_json::to_string(&record),
            fs::OpenOptions::new().create(true).append(true).open(path),
        ) {
            let _ = writeln!(file, "{line}");
        }
    }

    /// Newest events first.
    pub fn events(&self, limit: usize) -> Vec<EventRecord> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .take(limit)
            .cloned()
            .collect()
    }
}
