//! Run history: one folder per run under the results root, named by the run's
//! token, and the limits that prune old runs.
//!
//! A token is the run's start time in milliseconds (10 characters) followed by
//! 128 random bits (26 characters), both in lowercase Crockford base32, so
//! sorting folder names sorts runs by start time.

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
const TIME_LEN: usize = 10;
const RANDOM_LEN: usize = 26;
/// Length of a run token.
pub const TOKEN_LEN: usize = TIME_LEN + RANDOM_LEN;
/// The file a run holds locked while it is in progress.
pub const LOCK_FILE: &str = ".lock";
/// The file that marks a folder as a session's rather than a run's.
pub const SESSION_FILE: &str = "session.json";
/// How long runs are kept when `max_age` is not set.
pub const DEFAULT_MAX_AGE: Duration = Duration::from_secs(90 * 24 * 60 * 60);

/// A new token for a run that starts at `start`.
pub fn new_token(start: SystemTime) -> String {
    let ms = start
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    // The random half is the viewer's URL secret (#624): `rand::random` draws
    // from a cryptographically secure generator.
    let random: u128 = rand::random();
    let mut token = String::with_capacity(TOKEN_LEN);
    for i in (0..TIME_LEN).rev() {
        token.push(ALPHABET[((ms >> (5 * i)) & 31) as usize] as char);
    }
    for i in (0..RANDOM_LEN).rev() {
        token.push(ALPHABET[((random >> (5 * i)) & 31) as usize] as char);
    }
    token
}

/// Whether `s` has the exact shape of a run token.
pub fn is_token(s: &str) -> bool {
    s.len() == TOKEN_LEN && s.bytes().all(|b| ALPHABET.contains(&b))
}

/// When the run named by `token` started; `None` if it is not a token.
pub fn token_started_at(token: &str) -> Option<SystemTime> {
    if !is_token(token) {
        return None;
    }
    let mut ms: u64 = 0;
    for b in token.bytes().take(TIME_LEN) {
        let digit = ALPHABET.iter().position(|&a| a == b)? as u64;
        ms = ms.checked_mul(32)?.checked_add(digit)?;
    }
    UNIX_EPOCH.checked_add(Duration::from_millis(ms))
}

/// The `[results]` limits of `~/.golem/config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Keep at most this many runs; `None` means no count limit.
    pub keep: Option<usize>,
    /// Delete runs that started longer ago than this; `None` turns it off.
    pub max_age: Option<Duration>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            keep: None,
            max_age: Some(DEFAULT_MAX_AGE),
        }
    }
}

/// Parse a `max_age` value: a whole number followed by `d`, `h` or `m`, or
/// `off` / `0` to turn the age limit off.
pub fn parse_max_age(s: &str) -> Result<Option<Duration>, String> {
    let s = s.trim();
    if s == "off" || s == "0" {
        return Ok(None);
    }
    let err = || {
        format!("max_age is a number of days, hours or minutes (\"90d\", \"12h\", \"30m\") or \"off\", not {s:?}")
    };
    let unit_at = s.len().checked_sub(1).ok_or_else(err)?;
    let (num, unit) = s.split_at(unit_at);
    let n: u64 = num.parse().map_err(|_| err())?;
    let secs = match unit {
        "d" => n.checked_mul(24 * 60 * 60),
        "h" => n.checked_mul(60 * 60),
        "m" => n.checked_mul(60),
        _ => return Err(err()),
    }
    .ok_or_else(err)?;
    Ok((secs > 0).then(|| Duration::from_secs(secs)))
}

/// A run folder under the results root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub token: String,
    pub path: PathBuf,
    pub started_at: SystemTime,
}

/// The runs under `root`, newest first. Entries whose name is not a token,
/// and anything that is not a real folder (a symlink included), are not runs.
pub fn list_runs(root: &Path) -> io::Result<Vec<Run>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut runs = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some(started_at) = token_started_at(&name) else {
            continue;
        };
        let path = entry.path();
        let is_dir = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir());
        if is_dir {
            runs.push(Run {
                token: name,
                path,
                started_at,
            });
        }
    }
    runs.sort_by(|a, b| b.token.cmp(&a.token));
    Ok(runs)
}

/// Held for as long as a run is in progress; dropping it ends the run.
#[derive(Debug)]
pub struct RunLock {
    _file: File,
}

/// Create the folder of run `token` under `root`, locked as in progress.
///
/// The folder is built under a temporary name and renamed into place with its
/// lock already held, so a concurrent [`prune`] never sees it unlocked.
pub fn begin_run(root: &Path, token: &str) -> io::Result<(PathBuf, RunLock)> {
    begin(root, token, false)
}

/// Create the folder of session `token` under `root`, as [`begin_run`] does
/// for a run, marked as a session's.
pub fn begin_session(root: &Path, token: &str) -> io::Result<(PathBuf, RunLock)> {
    begin(root, token, true)
}

fn begin(root: &Path, token: &str, session: bool) -> io::Result<(PathBuf, RunLock)> {
    std::fs::create_dir_all(root)?;
    let staging = root.join(format!(".{token}.new"));
    std::fs::create_dir(&staging)?;
    if session {
        std::fs::write(staging.join(SESSION_FILE), "{}\n")?;
    }
    let file = File::create(staging.join(LOCK_FILE))?;
    file.lock()?;
    let dir = root.join(token);
    std::fs::rename(&staging, &dir)?;
    Ok((dir, RunLock { _file: file }))
}

/// Whether the run in `dir` is still in progress: something holds its lock.
pub fn is_running(dir: &Path) -> bool {
    let Ok(file) = File::open(dir.join(LOCK_FILE)) else {
        return false;
    };
    matches!(file.try_lock(), Err(TryLockError::WouldBlock))
}

/// Delete the runs under `root` that `limits` no longer keep, oldest first.
///
/// A run in progress counts towards `keep` but is never deleted. Returns the
/// folders deleted and the ones that could not be.
pub fn prune(root: &Path, limits: Limits, now: SystemTime) -> io::Result<Pruned> {
    let mut pruned = Pruned::default();
    let runs = list_runs(root)?;
    for (i, run) in runs.iter().enumerate().rev() {
        let over_count = limits.keep.is_some_and(|keep| i >= keep);
        let too_old = limits.max_age.is_some_and(|max_age| {
            now.duration_since(run.started_at)
                .is_ok_and(|age| age > max_age)
        });
        if !(over_count || too_old) || is_running(&run.path) {
            continue;
        }
        match std::fs::remove_dir_all(&run.path) {
            Ok(()) => pruned.deleted.push(run.path.clone()),
            // Another run's prune got there first.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => pruned.failed.push((run.path.clone(), e)),
        }
    }
    Ok(pruned)
}

/// What [`prune`] did.
#[derive(Debug, Default)]
pub struct Pruned {
    pub deleted: Vec<PathBuf>,
    pub failed: Vec<(PathBuf, io::Error)>,
}

/// A run's outcome, read from its `results.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Finished {
        passed: u64,
        failed: u64,
        duration_ms: u64,
    },
    /// No `results.json` yet, and the run holds its lock.
    Running,
    /// No `results.json`, and nothing holds the lock: the run stopped early.
    Incomplete,
    /// A session's folder, with whether the session is still open.
    Session { open: bool },
}

/// The outcome of the run in `dir`.
pub fn outcome(dir: &Path) -> Outcome {
    if dir.join(SESSION_FILE).is_file() {
        return Outcome::Session {
            open: is_running(dir),
        };
    }
    let summary = std::fs::read_to_string(dir.join("results.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|json| {
            let suite = json.get("suite")?;
            Some(Outcome::Finished {
                passed: suite.get("passed")?.as_u64()?,
                failed: suite.get("failed")?.as_u64()?,
                duration_ms: suite.get("duration_ms")?.as_u64()?,
            })
        });
    match summary {
        Some(finished) => finished,
        None if is_running(dir) => Outcome::Running,
        None => Outcome::Incomplete,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn at(ms: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(ms)
    }

    /// A finished run folder that started at `start`.
    fn finished_run(root: &Path, start: SystemTime) -> PathBuf {
        let token = new_token(start);
        let (dir, lock) = begin_run(root, &token).expect("begin run");
        drop(lock);
        dir
    }

    fn names(root: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(root)
            .expect("read root")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_token_is_36_lowercase_base32_characters_that_start_with_its_time() {
        let start = at(1_765_000_000_123);
        let token = new_token(start);
        assert_eq!(token.len(), TOKEN_LEN);
        assert!(is_token(&token), "{token}");
        assert_eq!(token, token.to_lowercase());
        assert_eq!(token_started_at(&token), Some(start));
    }

    #[test]
    fn tokens_sort_by_start_time_and_differ_at_the_same_time() {
        let earlier = new_token(at(1_000));
        let later = new_token(at(1_001));
        assert!(earlier < later);
        assert_ne!(new_token(at(5)), new_token(at(5)));
    }

    #[test]
    fn only_the_exact_token_shape_is_a_token() {
        let token = new_token(at(42));
        assert!(is_token(&token));
        assert!(!is_token(&token[1..]));
        assert!(!is_token(&format!("{token}0")));
        assert!(!is_token(&token.to_uppercase()));
        // `i`, `l`, `o` and `u` are not in the alphabet.
        assert!(!is_token(&format!("{}i", &token[..TOKEN_LEN - 1])));
        assert!(!is_token("session"));
        assert!(!is_token("../../../../../../../../etc/passwd0"));
        assert_eq!(token_started_at("results.json"), None);
    }

    #[test]
    fn max_age_takes_days_hours_minutes_or_off() {
        assert_eq!(parse_max_age("90d"), Ok(Some(90 * DAY)));
        assert_eq!(
            parse_max_age("12h"),
            Ok(Some(Duration::from_secs(12 * 3600)))
        );
        assert_eq!(parse_max_age("30m"), Ok(Some(Duration::from_secs(1800))));
        assert_eq!(parse_max_age("off"), Ok(None));
        assert_eq!(parse_max_age("0"), Ok(None));
        assert_eq!(parse_max_age("0d"), Ok(None));
        for bad in ["", "d", "90", "90s", "-1d", "1.5d", "ninety"] {
            assert!(parse_max_age(bad).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn the_default_limits_keep_any_number_of_runs_for_90_days() {
        assert_eq!(
            Limits::default(),
            Limits {
                keep: None,
                max_age: Some(90 * DAY)
            }
        );
    }

    #[test]
    fn runs_list_newest_first_and_other_entries_are_not_runs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let old = finished_run(root, at(1_000));
        let new = finished_run(root, at(2_000));
        std::fs::create_dir(root.join("session")).expect("session dir");
        std::fs::write(root.join("results.json"), "{}").expect("legacy file");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&old, root.join(new_token(at(3_000)))).expect("symlink");

        let runs = list_runs(root).expect("list");
        let paths: Vec<&PathBuf> = runs.iter().map(|r| &r.path).collect();
        assert_eq!(paths, vec![&new, &old]);
        assert_eq!(runs[1].started_at, at(1_000));
    }

    #[test]
    fn a_missing_root_has_no_runs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(list_runs(&tmp.path().join("absent"))
            .expect("list")
            .is_empty());
    }

    #[test]
    fn a_run_is_in_progress_while_its_lock_is_held() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (dir, lock) = begin_run(tmp.path(), &new_token(at(1))).expect("begin");
        assert!(is_running(&dir));
        assert_eq!(outcome(&dir), Outcome::Running);
        drop(lock);
        assert!(!is_running(&dir));
        assert_eq!(outcome(&dir), Outcome::Incomplete);
        assert_eq!(names(tmp.path()).len(), 1, "no staging folder is left");
    }

    #[test]
    fn a_session_folder_is_a_session_open_until_its_lock_drops() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (dir, lock) = begin_session(tmp.path(), &new_token(at(1))).expect("begin");
        assert_eq!(outcome(&dir), Outcome::Session { open: true });
        drop(lock);
        assert_eq!(outcome(&dir), Outcome::Session { open: false });
        assert_eq!(names(tmp.path()).len(), 1, "no staging folder is left");
    }

    #[test]
    fn a_finished_run_reports_its_suite_summary() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = finished_run(tmp.path(), at(1));
        std::fs::write(
            dir.join("results.json"),
            r#"{"suite":{"total":3,"passed":2,"failed":1,"skipped":0,"duration_ms":4500}}"#,
        )
        .expect("write");
        assert_eq!(
            outcome(&dir),
            Outcome::Finished {
                passed: 2,
                failed: 1,
                duration_ms: 4500
            }
        );
    }

    #[test]
    fn keep_deletes_the_oldest_runs_beyond_the_count() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let runs: Vec<PathBuf> = (1..=4).map(|i| finished_run(root, at(i * 1_000))).collect();
        let limits = Limits {
            keep: Some(2),
            max_age: None,
        };
        let pruned = prune(root, limits, at(10_000)).expect("prune");
        assert_eq!(pruned.deleted, vec![runs[0].clone(), runs[1].clone()]);
        assert!(runs[2].exists() && runs[3].exists());
    }

    #[test]
    fn max_age_deletes_runs_that_started_longer_ago() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let now = at(100 * DAY.as_millis() as u64);
        let old = finished_run(root, now - 91 * DAY);
        let recent = finished_run(root, now - 89 * DAY);
        let pruned = prune(root, Limits::default(), now).expect("prune");
        assert_eq!(pruned.deleted, vec![old]);
        assert!(recent.exists());
    }

    #[test]
    fn with_both_limits_a_run_goes_when_either_says_so() {
        let now = at(100 * DAY.as_millis() as u64);
        let ages = [10 * DAY, 3 * DAY, 2 * DAY, DAY];
        let both = |keep, max_age| {
            let tmp = tempfile::tempdir().expect("tempdir");
            let runs: Vec<PathBuf> = ages
                .iter()
                .map(|age| finished_run(tmp.path(), now - *age))
                .collect();
            let limits = Limits {
                keep: Some(keep),
                max_age: Some(max_age),
            };
            let deleted = prune(tmp.path(), limits, now).expect("prune").deleted;
            (runs, deleted)
        };

        // The age limit is the stricter one here.
        let (runs, deleted) = both(3, DAY * 5 / 2);
        assert_eq!(deleted, vec![runs[0].clone(), runs[1].clone()]);

        // And here the count is.
        let (runs, deleted) = both(1, 5 * DAY);
        assert_eq!(deleted, runs[..3].to_vec());
    }

    #[test]
    fn with_no_limits_nothing_is_deleted() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let run = finished_run(root, at(1));
        let limits = Limits {
            keep: None,
            max_age: None,
        };
        let pruned = prune(root, limits, at(1_000 * DAY.as_millis() as u64)).expect("prune");
        assert!(pruned.deleted.is_empty());
        assert!(run.exists());
    }

    #[test]
    fn a_run_in_progress_counts_towards_keep_but_is_never_deleted() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let (running, _lock) = begin_run(root, &new_token(at(1))).expect("begin");
        let newer = finished_run(root, at(2));
        let limits = Limits {
            keep: Some(1),
            max_age: Some(Duration::from_secs(1)),
        };
        let pruned = prune(root, limits, at(1_000 * DAY.as_millis() as u64)).expect("prune");
        assert_eq!(pruned.deleted, vec![newer]);
        assert!(running.exists());
    }

    #[test]
    fn prune_leaves_everything_that_is_not_a_run_folder() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let outside = tempfile::tempdir().expect("outside");
        let target = finished_run(outside.path(), at(1));
        std::fs::create_dir(root.join("session")).expect("session");
        std::fs::create_dir(root.join("login")).expect("legacy flow folder");
        std::fs::write(root.join("results.json"), "{}").expect("legacy file");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, root.join(new_token(at(2)))).expect("symlink");
        let before = names(root);

        let limits = Limits {
            keep: Some(1),
            max_age: Some(Duration::from_secs(1)),
        };
        let pruned = prune(root, limits, at(1_000 * DAY.as_millis() as u64)).expect("prune");
        assert!(pruned.deleted.is_empty());
        assert_eq!(names(root), before);
        assert!(target.exists(), "a symlinked run is not followed");
    }
}
