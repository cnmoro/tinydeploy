//! Adaptive polling: repositories that change rarely are checked less often.
//!
//! The configured interval is a floor: a repository is never checked more often
//! than that. The rule is deliberately simple so anyone can predict it:
//!
//! * changed in the last 24 hours, or observed for less than 7 days:
//!   use the configured interval;
//! * otherwise: configured interval × a factor, never above `poll_max`. The
//!   factor is the larger of the average days between updates over the last 28
//!   days and the whole weeks without any update, counted in days (7, 14, ...).
//!
//! With a 30 minute interval, a repository updated daily stays at 30 minutes, one
//! updated weekly moves to 3h30m, and one untouched for seven weeks is checked
//! once a day (the default `poll_max`).

use std::collections::BTreeSet;

pub const WINDOW_DAYS: u64 = 28;
pub const LEARNING_DAYS: u64 = 7;
const DAY: u64 = 86_400;

/// Days with at least one update, as remembered for a job.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct History {
    /// Start of the period the history is known to cover.
    pub since: u64,
    pub days: BTreeSet<u64>,
    pub last_change: u64,
}

impl History {
    /// Notes that observation started (only the first call has an effect).
    pub fn observe(&mut self, now: u64) -> bool {
        let new = self.since == 0;
        if new {
            self.since = now;
        }
        new
    }

    /// Records an update that happened at `when`.
    pub fn record(&mut self, when: u64, now: u64) {
        let when = when.min(now);
        self.days.insert(when / DAY);
        self.last_change = self.last_change.max(when);
        let oldest = now.saturating_sub(WINDOW_DAYS * DAY) / DAY;
        self.days.retain(|d| *d > oldest);
    }

    /// Learns from commit dates found in the repository. `covered_from` is the
    /// oldest moment those dates describe.
    pub fn learn(&mut self, commits: &[u64], covered_from: u64, now: u64) {
        self.observe(now);
        self.since = self.since.min(covered_from.min(now));
        for &when in commits {
            if when >= now.saturating_sub(WINDOW_DAYS * DAY) {
                self.record(when, now);
            } else {
                // Too old to count as activity, but it tells how long it has been quiet.
                self.last_change = self.last_change.max(when);
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Interval {
    pub seconds: u64,
    /// Plain explanation shown to users.
    pub reason: String,
}

pub fn interval(history: &History, base: u64, max: u64, enabled: bool, now: u64) -> Interval {
    let keep = |reason: &str| Interval {
        seconds: base,
        reason: reason.to_string(),
    };
    if !enabled {
        return keep("fixed interval");
    }
    if history.since == 0 {
        return keep("not observed yet");
    }
    if history.last_change != 0 && now.saturating_sub(history.last_change) < DAY {
        return keep("updated in the last 24 hours");
    }
    let observed = now.saturating_sub(history.since) / DAY;
    if observed < LEARNING_DAYS {
        return Interval {
            seconds: base,
            reason: format!("learning: {observed} of {LEARNING_DAYS} days observed"),
        };
    }
    let window = observed.min(WINDOW_DAYS);
    let oldest = now / DAY - window;
    let active = history.days.iter().filter(|d| **d > oldest).count() as u64;
    let rhythm = window / active.max(1);
    // A long silence spaces the checks further, one step per whole week, so a
    // weekend or a few quiet days change nothing.
    let last = if history.last_change != 0 {
        history.last_change
    } else {
        history.since
    };
    let quiet = now.saturating_sub(last) / DAY;
    let silence = quiet / 7 * 7;
    let seconds = base
        .saturating_mul(rhythm.max(silence))
        .min(max.max(base))
        .max(base);
    let reason = if silence > rhythm {
        format!("no updates for {quiet} days")
    } else {
        format!("updates on {active} of the last {window} days")
    };
    Interval { seconds, reason }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000 * DAY + 3600;
    const BASE: u64 = 1800;
    const MAX: u64 = 4 * 3600;

    /// History of 60 days with an update every `every` days, the latest 2 days ago.
    fn every(days: u64) -> History {
        let mut h = History::default();
        let commits: Vec<u64> = (0..)
            .map(|i| 2 + i * days)
            .take_while(|a| *a < 28)
            .map(|a| NOW - a * DAY)
            .collect();
        h.learn(&commits, NOW - 60 * DAY, NOW);
        h
    }

    fn seconds(h: &History) -> u64 {
        interval(h, BASE, MAX, true, NOW).seconds
    }

    #[test]
    fn frequent_updates_keep_the_configured_interval() {
        assert_eq!(seconds(&every(1)), BASE);
    }

    #[test]
    fn rare_updates_space_the_checks() {
        assert_eq!(seconds(&every(7)), 7 * BASE, "weekly");
        assert_eq!(seconds(&every(2)), 2 * BASE);
        assert_eq!(seconds(&every(40)), MAX, "almost never: capped");
    }

    #[test]
    fn long_silence_spaces_the_checks_further() {
        let day = 24 * 3600;
        // Daily updates that stopped `quiet` days ago.
        let stopped = |quiet: u64| {
            let mut h = History::default();
            let commits: Vec<u64> = (quiet..quiet + 28).map(|a| NOW - a * DAY).collect();
            h.learn(&commits, NOW - (quiet + 28) * DAY, NOW);
            interval(&h, BASE, day, true, NOW)
        };
        assert_eq!(stopped(3).seconds, BASE, "a long weekend changes nothing");
        assert_eq!(stopped(8).seconds, 7 * BASE);
        assert_eq!(stopped(8).reason, "no updates for 8 days");
        assert_eq!(stopped(22).seconds, 21 * BASE);
        assert_eq!(stopped(49).seconds, day);
        // Learned from the repository: only the date of an old commit is known.
        let mut h = History::default();
        h.learn(&[NOW - 180 * DAY], NOW - 28 * DAY, NOW);
        assert_eq!(interval(&h, BASE, day, true, NOW).seconds, day);
    }

    #[test]
    fn never_below_the_configured_interval() {
        let h = every(7);
        assert_eq!(
            interval(&h, 6 * 3600, MAX, true, NOW).seconds,
            6 * 3600,
            "floor wins over the cap"
        );
        assert_eq!(
            interval(&h, BASE, MAX, false, NOW).seconds,
            BASE,
            "switched off"
        );
    }

    #[test]
    fn new_jobs_and_fresh_updates_use_the_configured_interval() {
        let mut h = History::default();
        assert_eq!(seconds(&h), BASE);
        h.observe(NOW - 3 * DAY);
        assert_eq!(seconds(&h), BASE, "still learning");
        let mut h = every(7);
        h.record(NOW - 3600, NOW);
        assert_eq!(seconds(&h), BASE, "active right now");
    }
}
