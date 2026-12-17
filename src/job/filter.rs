//! Which jobs `job ls` shows, and which old jobs get deleted.

use std::fs;
use std::time::{Duration, SystemTime};

use super::models::{RunRecord, Status};
use super::store::{load_record, run_dir, runs_dir};
use super::{parse_iso_time, status_of_job};
use crate::error::Error;

/// A job that ended longer ago than this is deleted when a job starts.
const KEEP_ENDED: Duration = Duration::from_secs(30 * 24 * 3600);
/// With no filter, `ls` hides ended jobs older than this.
const DEFAULT_ENDED_WINDOW: Duration = Duration::from_secs(24 * 3600);

/// `N` keeps jobs younger than N minutes. `+N` keeps jobs older than N minutes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Age {
    Under(Duration),
    Over(Duration),
}

/// The words after `job ls`. Statuses combine with "or"; the age applies to all of them.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LsFilter {
    statuses: Vec<Status>,
    age: Option<Age>,
}

impl LsFilter {
    pub fn parse(words: &[String]) -> Result<Self, Error> {
        let mut filter = Self::default();
        for word in words {
            let digits = word.strip_prefix('+').unwrap_or(word);
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                if filter.age.is_some() {
                    return Err(Error::new(2, "job ls takes one number"));
                }
                let minutes: u64 = digits
                    .parse()
                    .map_err(|_| Error::new(2, format!("number {word} is too large")))?;
                let span = Duration::from_secs(minutes.saturating_mul(60));
                filter.age = Some(if digits.len() < word.len() {
                    Age::Over(span)
                } else {
                    Age::Under(span)
                });
            } else if let Some(status) = Status::from_word(word) {
                filter.statuses.push(status);
            } else {
                let valid: Vec<&str> = Status::ALL.iter().map(|s| s.as_str()).collect();
                return Err(Error::new(
                    2,
                    format!(
                        "unknown status {word}; use {} or a number of minutes",
                        valid.join(", ")
                    ),
                ));
            }
        }
        Ok(filter)
    }

    /// `age` is how long the job has been in `status`, `None` when that is unknown.
    pub fn matches(&self, status: Status, age: Option<Duration>) -> bool {
        if self.statuses.is_empty() && self.age.is_none() {
            return matches!(status, Status::Running | Status::Waiting)
                || age.is_some_and(|age| age < DEFAULT_ENDED_WINDOW);
        }
        if !self.statuses.is_empty() && !self.statuses.contains(&status) {
            return false;
        }
        match (self.age, age) {
            (None, _) => true,
            (Some(Age::Under(limit)), Some(age)) => age < limit,
            (Some(Age::Over(limit)), Some(age)) => age > limit,
            (Some(_), None) => false,
        }
    }
}

/// How long the job has been in `status`: since creation when waiting, since the
/// start when running, since the end otherwise. A lost job has no end, so it
/// counts from its last sign of life.
pub fn status_age(record: &RunRecord, status: Status) -> Option<Duration> {
    let since = match status {
        Status::Waiting => parse_iso_time(&record.created_at),
        Status::Running => parse_iso_time(record.started_at.as_ref().unwrap_or(&record.created_at)),
        _ => record
            .finished_at
            .as_deref()
            .and_then(parse_iso_time)
            .or_else(|| last_sign_of_life(&record.name)),
    };
    since?.elapsed().ok()
}

/// The later of the last record write and the last step.
fn last_sign_of_life(name: &str) -> Option<SystemTime> {
    let dir = run_dir(name);
    ["run.json", "steps"]
        .iter()
        .filter_map(|file| fs::symlink_metadata(dir.join(file)).ok()?.modified().ok())
        .max()
}

/// Delete jobs that ended more than 30 days ago. Running and waiting jobs stay.
/// A record written within that time cannot belong to such a job, so most
/// jobs are skipped on a file date alone, without being read.
pub fn prune_old() {
    let Ok(entries) = fs::read_dir(runs_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let written = fs::symlink_metadata(entry.path().join("run.json"))
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| at.elapsed().ok());
        if written.is_none_or(|age| age <= KEEP_ENDED) {
            continue;
        }
        let Ok(mut record) = load_record(&name) else {
            continue;
        };
        let status = status_of_job(&name, &mut record);
        if matches!(status, Status::Running | Status::Waiting) {
            continue;
        }
        if status_age(&record, status).is_some_and(|age| age > KEEP_ENDED) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|w| w.to_string()).collect()
    }

    fn minutes(n: u64) -> Option<Duration> {
        Some(Duration::from_secs(n * 60))
    }

    #[test]
    fn parse_and_match_cover_given_words_and_the_default() {
        let filter = LsFilter::parse(&words(&["failed", "timeout", "+30"])).unwrap();
        assert!(filter.matches(Status::Timeout, minutes(31)));
        assert!(!filter.matches(Status::Timeout, minutes(29)));
        assert!(!filter.matches(Status::Ok, minutes(31)));

        let under = LsFilter::parse(&words(&["30"])).unwrap();
        assert!(under.matches(Status::Ok, minutes(29)));
        assert!(!under.matches(Status::Ok, minutes(31)));
        assert!(!under.matches(Status::Ok, None));

        assert!(LsFilter::parse(&words(&["bogus"])).is_err());
        assert!(LsFilter::parse(&words(&["5", "+6"])).is_err());

        let none = LsFilter::default();
        assert!(none.matches(Status::Running, minutes(60 * 24 * 40)));
        assert!(none.matches(Status::Waiting, None));
        assert!(none.matches(Status::Ok, minutes(60 * 23)));
        assert!(!none.matches(Status::Ok, minutes(60 * 25)));
    }
}
