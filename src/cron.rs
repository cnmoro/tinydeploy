//! Five-field cron expressions, evaluated in UTC.

use crate::util::{Result, civil_from_days};

#[derive(Debug, Clone)]
pub struct Cron {
    fields: [u64; 5],
    any_day_of_month: bool,
    any_day_of_week: bool,
}

const RANGES: [(u32, u32); 5] = [(0, 59), (0, 23), (1, 31), (1, 12), (0, 7)];

impl Cron {
    pub fn parse(text: &str) -> Result<Cron> {
        let parts: Vec<&str> = text.split_whitespace().collect();
        if parts.len() != 5 {
            return Err(format!(
                "cron '{text}' must have 5 fields: minute hour day month weekday"
            ));
        }
        let mut fields = [0u64; 5];
        for (i, part) in parts.iter().enumerate() {
            let (lo, hi) = RANGES[i];
            for item in part.split(',') {
                let bad = || format!("cron '{text}': invalid field '{item}'");
                let (range, step) = match item.split_once('/') {
                    Some((r, s)) => (r, s.parse::<u32>().ok().filter(|&s| s > 0).ok_or_else(bad)?),
                    None => (item, 1),
                };
                let (from, to) = if range == "*" {
                    (lo, hi)
                } else if let Some((a, b)) = range.split_once('-') {
                    (a.parse().map_err(|_| bad())?, b.parse().map_err(|_| bad())?)
                } else {
                    let n: u32 = range.parse().map_err(|_| bad())?;
                    (n, if step > 1 { hi } else { n })
                };
                if from < lo || to > hi || from > to {
                    return Err(bad());
                }
                for v in (from..=to).step_by(step as usize) {
                    fields[i] |= 1 << v;
                }
            }
        }
        // Sunday may be written as 0 or 7.
        if fields[4] & (1 << 7) != 0 {
            fields[4] |= 1;
        }
        Ok(Cron {
            fields,
            any_day_of_month: parts[2] == "*",
            any_day_of_week: parts[4] == "*",
        })
    }

    pub fn matches(&self, epoch_secs: u64) -> bool {
        let days = (epoch_secs / 86_400) as i64;
        let secs = epoch_secs % 86_400;
        let (_, month, day) = civil_from_days(days);
        let weekday = (days + 4).rem_euclid(7) as u32; // 1970-01-01 was a Thursday
        let has = |i: usize, v: u32| self.fields[i] & (1 << v) != 0;
        let dom = has(2, day);
        let dow = has(4, weekday);
        let day_ok = match (self.any_day_of_month, self.any_day_of_week) {
            (false, false) => dom || dow,
            _ => dom && dow,
        };
        has(0, (secs / 60 % 60) as u32) && has(1, (secs / 3600) as u32) && has(3, month) && day_ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching() {
        // 2023-11-14 22:15:00 UTC, a Tuesday
        let t = 1_700_000_100;
        assert!(Cron::parse("15 22 * * *").unwrap().matches(t));
        assert!(Cron::parse("*/5 * * * 2").unwrap().matches(t));
        assert!(
            Cron::parse("15 22 1 * 2").unwrap().matches(t),
            "day fields are OR-ed"
        );
        assert!(!Cron::parse("0 3 * * *").unwrap().matches(t));
        assert!(Cron::parse("61 * * * *").is_err());
        assert!(Cron::parse("* * *").is_err());
    }
}
