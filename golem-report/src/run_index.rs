//! Which folder holds the run behind each token, for the run viewer.
//!
//! One daemon serves the runs of every project on the machine, so it keeps an
//! index from each run's folder to that run's token. The folder decides: each
//! run folder holds its token in [`TOKEN_FILE`], and an entry counts only while
//! that file still names the entry's token. A new run in the same
//! `--output-dir` replaces the old run's entry and file.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::history;

/// The file in a run folder that names the run's token.
pub const TOKEN_FILE: &str = ".token";

/// How long a finished run's token stays valid after the run started, when
/// `[viewer] token_ttl` is not set.
pub const DEFAULT_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Write `token` as the token of the run in `dir`.
pub fn write_token(dir: &Path, token: &str) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(TOKEN_FILE), format!("{token}\n"))
}

/// Whether the run in `dir` is the run of `token`.
pub fn holds_token(dir: &Path, token: &str) -> bool {
    std::fs::read_to_string(dir.join(TOKEN_FILE)).is_ok_and(|text| text.trim_end() == token)
}

/// Whether `token` started more than `ttl` before `now`. A string that is
/// not a token has expired.
pub fn expired(token: &str, now: SystemTime, ttl: Duration) -> bool {
    match history::token_started_at(token) {
        Some(started) => now.duration_since(started).is_ok_and(|age| age > ttl),
        None => true,
    }
}

/// The index: one token per run folder, by the folder's canonical path.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Index {
    runs: BTreeMap<PathBuf, String>,
}

impl Index {
    /// The index in the file at `path`. A missing or unreadable file is an
    /// empty index: the run folders still hold their tokens, and the next
    /// runs fill it again.
    pub fn load(path: &Path) -> Self {
        let runs = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|json| {
                let runs = json.get("runs")?.as_object()?;
                Some(
                    runs.iter()
                        .filter_map(|(folder, token)| {
                            let token = token.as_str()?;
                            history::is_token(token)
                                .then(|| (PathBuf::from(folder), token.to_string()))
                        })
                        .collect(),
                )
            })
            .unwrap_or_default();
        Self { runs }
    }

    /// Write the index to `path`, through a temporary file renamed into
    /// place, so a reader never sees half of it.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let runs: serde_json::Map<String, serde_json::Value> = self
            .runs
            .iter()
            .map(|(folder, token)| (folder.display().to_string(), token.clone().into()))
            .collect();
        let text = serde_json::to_string_pretty(&serde_json::json!({ "runs": runs }))
            .map_err(io::Error::other)?;
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(format!(".{}.tmp", std::process::id()));
        let tmp = PathBuf::from(tmp);
        std::fs::write(&tmp, text + "\n")?;
        std::fs::rename(&tmp, path)
    }

    /// Make `token` the run of `folder`, replacing the run that was there.
    pub fn insert(&mut self, folder: &Path, token: &str) {
        self.runs.insert(canonical(folder), token.to_string());
    }

    /// The folder of the run `token`, as the index has it.
    pub fn folder_of(&self, token: &str) -> Option<&Path> {
        self.runs
            .iter()
            .find(|(_, t)| *t == token)
            .map(|(folder, _)| folder.as_path())
    }

    /// Drop the entry of `token`.
    pub fn remove(&mut self, token: &str) {
        self.runs.retain(|_, t| t != token);
    }

    /// Every entry, by folder.
    pub fn entries(&self) -> impl Iterator<Item = (&Path, &str)> {
        self.runs.iter().map(|(f, t)| (f.as_path(), t.as_str()))
    }

    /// Drop the entries whose folder is gone, whose folder holds another
    /// token, or whose token has expired and is not `live`. Deletes no run
    /// file. Returns how many entries it dropped.
    pub fn clean(&mut self, now: SystemTime, ttl: Duration, live: impl Fn(&str) -> bool) -> usize {
        let before = self.runs.len();
        self.runs.retain(|folder, token| {
            (live(token) || !expired(token, now, ttl)) && holds_token(folder, token)
        });
        before - self.runs.len()
    }
}

fn canonical(folder: &Path) -> PathBuf {
    std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn run_in(dir: &Path, started: SystemTime) -> String {
        let token = history::new_token(started);
        write_token(dir, &token).expect("token file");
        token
    }

    #[test]
    fn a_token_expires_ttl_after_its_run_started() {
        let now = SystemTime::now();
        let fresh = history::new_token(now - DAY);
        let old = history::new_token(now - 8 * DAY);
        assert!(!expired(&fresh, now, DEFAULT_TTL));
        assert!(expired(&old, now, DEFAULT_TTL));
        assert!(expired("../etc", now, DEFAULT_TTL));
    }

    #[test]
    fn editing_the_time_part_of_a_token_does_not_name_its_run() {
        let tmp = tempfile::tempdir().expect("tmp");
        let token = run_in(tmp.path(), SystemTime::now());
        let mut index = Index::default();
        index.insert(tmp.path(), &token);
        let mut edited = token.clone().into_bytes();
        edited[9] = if edited[9] == b'z' { b'y' } else { b'z' };
        let edited = String::from_utf8(edited).expect("ascii");
        assert!(history::is_token(&edited));
        assert_eq!(index.folder_of(&edited), None);
        assert!(!holds_token(tmp.path(), &edited));
    }

    #[test]
    fn a_folder_holds_one_token_and_a_new_run_replaces_the_old() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mut index = Index::default();
        let first = run_in(tmp.path(), SystemTime::now());
        index.insert(tmp.path(), &first);
        let second = run_in(tmp.path(), SystemTime::now());
        index.insert(tmp.path(), &second);
        assert_eq!(index.entries().count(), 1);
        assert_eq!(index.folder_of(&first), None);
        assert!(index.folder_of(&second).is_some());
        assert!(!holds_token(tmp.path(), &first));
    }

    #[test]
    fn a_folder_is_indexed_by_its_canonical_path() {
        let tmp = tempfile::tempdir().expect("tmp");
        let dir = tmp.path().join("out");
        let token = run_in(&dir, SystemTime::now());
        let mut index = Index::default();
        index.insert(&tmp.path().join("out/../out"), &token);
        let again = run_in(&dir, SystemTime::now());
        index.insert(&dir, &again);
        assert_eq!(index.entries().count(), 1);
        assert_eq!(
            index.folder_of(&again),
            Some(std::fs::canonicalize(&dir).expect("canonical").as_path())
        );
    }

    #[test]
    fn clean_drops_missing_mismatched_and_expired_entries_and_keeps_their_files() {
        let tmp = tempfile::tempdir().expect("tmp");
        let now = SystemTime::now();
        let mut index = Index::default();

        let kept = tmp.path().join("kept");
        let kept_token = run_in(&kept, now);
        index.insert(&kept, &kept_token);

        let gone = tmp.path().join("gone");
        let gone_token = run_in(&gone, now);
        index.insert(&gone, &gone_token);
        std::fs::remove_dir_all(&gone).expect("rm");

        let overwritten = tmp.path().join("overwritten");
        let stale = run_in(&overwritten, now);
        index.insert(&overwritten, &stale);
        run_in(&overwritten, now);

        let old = tmp.path().join("old");
        let old_token = run_in(&old, now - 30 * DAY);
        index.insert(&old, &old_token);
        std::fs::write(old.join("events.jsonl"), "{}\n").expect("log");

        let live = tmp.path().join("live");
        let live_token = run_in(&live, now - 30 * DAY);
        index.insert(&live, &live_token);

        let dropped = index.clean(now, DEFAULT_TTL, |t| t == live_token);
        assert_eq!(dropped, 3);
        let mut left: Vec<&str> = index.entries().map(|(_, t)| t).collect();
        left.sort_unstable();
        let mut want = vec![kept_token.as_str(), live_token.as_str()];
        want.sort_unstable();
        assert_eq!(left, want);
        assert!(old.join("events.jsonl").is_file());
        assert!(overwritten.join(TOKEN_FILE).is_file());
    }

    #[test]
    fn the_index_round_trips_through_its_file_and_leaves_no_temporary_file() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("golem.viewer.json");
        let run = tmp.path().join("run");
        let token = run_in(&run, SystemTime::now());
        let mut index = Index::default();
        index.insert(&run, &token);
        index.save(&path).expect("save");
        assert_eq!(Index::load(&path), index);
        let names: Vec<_> = std::fs::read_dir(tmp.path())
            .expect("ls")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
    }

    #[test]
    fn a_missing_or_corrupt_index_is_empty_and_non_tokens_are_skipped() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("index.json");
        assert_eq!(Index::load(&path), Index::default());
        std::fs::write(&path, "not json").expect("write");
        assert_eq!(Index::load(&path), Index::default());
        std::fs::write(&path, r#"{"runs":{"/a":"../b"}}"#).expect("write");
        assert_eq!(Index::load(&path), Index::default());
    }
}
