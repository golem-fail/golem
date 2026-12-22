//! The run viewer's side of the daemon: each run's token, the index that
//! finds a token's folder (`golem_report::run_index`), and the HTTP server
//! that shows a run at its token's URL.

pub mod assets;
pub mod flow;
pub mod server;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use golem_report::history;
use golem_report::run_index::{self, Index};

/// How long a run is served after it ends, with `viewer.on`, once no tab
/// shows it: as long as `golem serve --detach` serves one by default.
pub const AFTER_RUN: Duration = Duration::from_secs(1800);

/// `~/.golem/config.toml`, or the file `GOLEM_CONFIG` names.
pub fn user_config_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("GOLEM_CONFIG") {
        return Ok(PathBuf::from(path));
    }
    Ok(dirs::home_dir()
        .context("could not determine the home directory")?
        .join(".golem/config.toml"))
}

/// The daemon on `socket` keeps its index next to it: a daemon on its own
/// socket (`GOLEM_SOCKET`) is the only writer of its own index.
pub fn index_path(socket: &Path) -> PathBuf {
    socket.with_extension("viewer.json")
}

/// The `[viewer]` table of `~/.golem/config.toml`. A project's `golem.toml`
/// has no say: a cloned repo must not expose the machine's devices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Whether each run and session starts the server and prints its URL.
    pub on: bool,
    /// The address the server listens on; loopback when unset.
    pub bind: Option<SocketAddr>,
    /// How long after its start a finished run's token stays valid.
    pub token_ttl: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            on: false,
            bind: None,
            token_ttl: run_index::DEFAULT_TTL,
        }
    }
}

impl Config {
    /// The `[viewer]` of the file at `path`; the defaults when there is no
    /// file.
    pub fn read(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let doc: toml::Table = text
            .parse()
            .with_context(|| format!("reading {}", path.display()))?;
        Self::from_table(&doc).with_context(|| format!("reading [viewer] in {}", path.display()))
    }

    /// The `[viewer]` of a parsed config file.
    pub fn from_table(doc: &toml::Table) -> Result<Self> {
        let mut config = Self::default();
        let Some(viewer) = doc.get("viewer") else {
            return Ok(config);
        };
        let Some(viewer) = viewer.as_table() else {
            bail!("[viewer] is a table");
        };
        for key in viewer.keys() {
            if !["on", "bind", "token_ttl"].contains(&key.as_str()) {
                bail!("unknown key {key:?}; [viewer] takes on, bind and token_ttl");
            }
        }
        match viewer.get("on") {
            None => {}
            Some(toml::Value::Boolean(on)) => config.on = *on,
            Some(other) => bail!("on is true or false, not {other}"),
        }
        match viewer.get("bind") {
            None => {}
            Some(toml::Value::String(s)) => {
                config.bind = Some(s.parse().map_err(|_| {
                    anyhow::anyhow!("bind is an address and port (\"127.0.0.1:7777\"), not {s:?}")
                })?);
            }
            Some(other) => bail!("bind is an address and port (\"127.0.0.1:7777\"), not {other}"),
        }
        match viewer.get("token_ttl") {
            None => {}
            Some(toml::Value::String(s)) => {
                config.token_ttl = history::parse_max_age(s)
                    .ok()
                    .flatten()
                    .with_context(|| {
                        format!("token_ttl is a number of days, hours or minutes (\"7d\", \"12h\", \"30m\"), not {s:?}")
                    })?;
            }
            Some(other) => bail!(
                "token_ttl is a number of days, hours or minutes (\"7d\", \"12h\", \"30m\"), not {other}"
            ),
        }
        Ok(config)
    }
}

/// The daemon's runs, by token: the index on disk, and which runs are live
/// in this daemon. A daemon that restarts has no live run.
#[derive(Debug)]
pub struct Runs {
    path: PathBuf,
    ttl: Duration,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    index: Index,
    live: HashMap<String, usize>,
}

/// A run in progress; dropping it ends the run, and its token then lasts
/// until its start time plus the TTL.
#[derive(Debug)]
pub struct LiveRun {
    runs: Arc<Runs>,
    token: String,
}

impl LiveRun {
    pub fn token(&self) -> &str {
        &self.token
    }
}

impl Drop for LiveRun {
    fn drop(&mut self) {
        if let Ok(mut state) = self.runs.state.lock() {
            if let Some(n) = state.live.get_mut(&self.token) {
                *n -= 1;
                if *n == 0 {
                    state.live.remove(&self.token);
                }
            }
        }
    }
}

/// The shortest a run's short id gets: its start time to about the second,
/// so it reads the same however few runs there are.
pub const SHORT_ID_MIN: usize = 8;

impl Runs {
    /// The index at `path`, cleaned of the entries that no longer name a
    /// run.
    pub fn open(path: PathBuf, ttl: Duration) -> Arc<Self> {
        let runs = Arc::new(Self {
            state: Mutex::new(State {
                index: Index::load(&path),
                live: HashMap::new(),
            }),
            path,
            ttl,
        });
        if let Ok(mut state) = runs.state.lock() {
            runs.clean_and_save(&mut state);
        }
        runs
    }

    /// Start the run `token` in `dir`: write its token file and index it,
    /// replacing the run that was in `dir`. Cleans the index too.
    pub fn begin(self: &Arc<Self>, dir: &Path, token: &str) -> std::io::Result<LiveRun> {
        run_index::write_token(dir, token)?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| std::io::Error::other("the run index lock is poisoned"))?;
        state.index.insert(dir, token);
        *state.live.entry(token.to_string()).or_default() += 1;
        self.clean_and_save(&mut state);
        Ok(LiveRun {
            runs: self.clone(),
            token: token.to_string(),
        })
    }

    /// Whether the run `token` is in progress in this daemon.
    pub fn is_live(&self, token: &str) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.live.contains_key(token))
    }

    /// The shortest start of `token`, at least [`SHORT_ID_MIN`] long, that
    /// no other indexed run's token shares: what `golem serve` takes for it.
    pub fn short_id(&self, token: &str) -> String {
        let Ok(state) = self.state.lock() else {
            return token.to_string();
        };
        let longest_shared = state
            .index
            .entries()
            .map(|(_, other)| other)
            .filter(|other| *other != token)
            .map(|other| {
                other
                    .bytes()
                    .zip(token.bytes())
                    .take_while(|(a, b)| a == b)
                    .count()
            })
            .max()
            .unwrap_or(0);
        let len = (longest_shared + 1).max(SHORT_ID_MIN).min(token.len());
        token[..len].to_string()
    }

    /// The folder of the run `token`, if the token names one and is valid at
    /// `now`. Anything else is the same `None`: a string that is not a token
    /// (checked before the disk is read), an unknown or expired token, or a
    /// folder that a newer run took over, whose entry this drops.
    pub fn resolve(&self, token: &str, now: SystemTime) -> Option<PathBuf> {
        if !history::is_token(token) {
            return None;
        }
        let mut state = self.state.lock().ok()?;
        let folder = state.index.folder_of(token)?.to_path_buf();
        let live = state.live.contains_key(token);
        if !live && run_index::expired(token, now, self.ttl) {
            return None;
        }
        if !run_index::holds_token(&folder, token) {
            state.index.remove(token);
            self.save(&state);
            return None;
        }
        Some(folder)
    }

    fn clean_and_save(&self, state: &mut State) {
        let State { index, live } = state;
        index.clean(SystemTime::now(), self.ttl, |t| live.contains_key(t));
        self.save(state);
    }

    fn save(&self, state: &State) {
        if let Err(e) = state.index.save(&self.path) {
            eprintln!(
                "  [viewer] could not write the run index {}: {e}",
                self.path.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn runs_in(tmp: &tempfile::TempDir) -> Arc<Runs> {
        Runs::open(tmp.path().join("golem.viewer.json"), run_index::DEFAULT_TTL)
    }

    #[test]
    fn a_short_id_is_the_shortest_unshared_start_of_a_token() {
        let tmp = tempfile::tempdir().expect("tmp");
        let runs = runs_in(&tmp);
        let t = |s: &str| format!("{s:0<36}");
        let alone = t("01ma3szr2d5q3w93");
        let _a = runs.begin(&tmp.path().join("a"), &alone).expect("begin");
        assert_eq!(runs.short_id(&alone), &alone[..SHORT_ID_MIN], "at least 8");
        // Another run started in the same millisecond: they share 13.
        let peer = t("01ma3szr2d5q3x");
        let _b = runs.begin(&tmp.path().join("b"), &peer).expect("begin");
        assert_eq!(runs.short_id(&alone), &alone[..14]);
        assert_eq!(runs.short_id(&peer), &peer[..14]);
    }

    #[test]
    fn a_live_run_resolves_to_its_folder_and_a_wrong_token_does_not() {
        let tmp = tempfile::tempdir().expect("tmp");
        let runs = runs_in(&tmp);
        let dir = tmp.path().join("out");
        let token = history::new_token(SystemTime::now());
        let _live = runs.begin(&dir, &token).expect("begin");
        let now = SystemTime::now();
        assert_eq!(
            runs.resolve(&token, now),
            Some(std::fs::canonicalize(&dir).expect("canonical"))
        );
        assert_eq!(
            runs.resolve(&history::new_token(SystemTime::now()), now),
            None
        );
        for path in ["../", "out", "..%2f", ""] {
            assert_eq!(runs.resolve(path, now), None, "{path:?}");
        }
    }

    #[test]
    fn a_live_run_never_expires_and_a_finished_one_does_after_the_ttl() {
        let tmp = tempfile::tempdir().expect("tmp");
        let runs = runs_in(&tmp);
        let dir = tmp.path().join("out");
        let token = history::new_token(SystemTime::now());
        let live = runs.begin(&dir, &token).expect("begin");
        let later = SystemTime::now() + 30 * DAY;
        assert!(runs.resolve(&token, later).is_some());
        drop(live);
        assert!(!runs.is_live(&token));
        assert!(runs.resolve(&token, SystemTime::now()).is_some());
        assert_eq!(runs.resolve(&token, later), None);
        assert!(dir.join(run_index::TOKEN_FILE).is_file());
    }

    #[test]
    fn a_second_run_in_the_same_folder_takes_its_url() {
        let tmp = tempfile::tempdir().expect("tmp");
        let runs = runs_in(&tmp);
        let dir = tmp.path().join("out");
        let first = history::new_token(SystemTime::now());
        drop(runs.begin(&dir, &first).expect("begin"));
        let second = history::new_token(SystemTime::now());
        let _live = runs.begin(&dir, &second).expect("begin");
        let now = SystemTime::now();
        assert_eq!(runs.resolve(&first, now), None);
        assert!(runs.resolve(&second, now).is_some());
    }

    #[test]
    fn a_folder_overwritten_outside_the_index_loses_its_entry() {
        let tmp = tempfile::tempdir().expect("tmp");
        let runs = runs_in(&tmp);
        let dir = tmp.path().join("out");
        let token = history::new_token(SystemTime::now());
        drop(runs.begin(&dir, &token).expect("begin"));
        run_index::write_token(&dir, &history::new_token(SystemTime::now())).expect("write");
        assert_eq!(runs.resolve(&token, SystemTime::now()), None);
        let index = Index::load(&tmp.path().join("golem.viewer.json"));
        assert_eq!(index.entries().count(), 0);
    }

    #[test]
    fn a_restarted_daemon_serves_its_finished_runs_and_cleans_the_gone() {
        let tmp = tempfile::tempdir().expect("tmp");
        let kept = tmp.path().join("kept");
        let gone = tmp.path().join("gone");
        let kept_token = history::new_token(SystemTime::now());
        let gone_token = history::new_token(SystemTime::now());
        {
            let runs = runs_in(&tmp);
            let _a = runs.begin(&kept, &kept_token).expect("begin");
            let _b = runs.begin(&gone, &gone_token).expect("begin");
        }
        std::fs::remove_dir_all(&gone).expect("rm");
        let runs = runs_in(&tmp);
        assert!(!runs.is_live(&kept_token));
        assert!(runs.resolve(&kept_token, SystemTime::now()).is_some());
        let index = Index::load(&tmp.path().join("golem.viewer.json"));
        assert_eq!(index.entries().count(), 1);
    }

    #[test]
    fn starting_a_run_drops_expired_entries_and_keeps_their_files() {
        let tmp = tempfile::tempdir().expect("tmp");
        let old = tmp.path().join("old");
        let old_token = history::new_token(SystemTime::now() - 30 * DAY);
        let runs = runs_in(&tmp);
        drop(runs.begin(&old, &old_token).expect("begin"));
        let _new = runs
            .begin(
                &tmp.path().join("new"),
                &history::new_token(SystemTime::now()),
            )
            .expect("begin");
        let index = Index::load(&tmp.path().join("golem.viewer.json"));
        assert_eq!(index.folder_of(&old_token), None);
        assert!(old.join(run_index::TOKEN_FILE).is_file());
    }

    #[test]
    fn the_index_sits_next_to_the_socket() {
        assert_eq!(
            index_path(Path::new("/home/u/.golem/golem.sock")),
            Path::new("/home/u/.golem/golem.viewer.json")
        );
    }

    #[test]
    fn viewer_config_reads_on_bind_and_token_ttl_and_rejects_the_rest() {
        let parse = |text: &str| Config::from_table(&text.parse::<toml::Table>().expect("toml"));
        assert_eq!(parse("").expect("empty"), Config::default());
        assert_eq!(
            parse("[viewer]\non = true\nbind = \"0.0.0.0:7777\"\ntoken_ttl = \"12h\"\n")
                .expect("set"),
            Config {
                on: true,
                bind: Some("0.0.0.0:7777".parse().expect("addr")),
                token_ttl: Duration::from_secs(12 * 60 * 60),
            }
        );
        for bad in [
            "[viewer]\nport = 1\n",
            "[viewer]\non = \"yes\"\n",
            "[viewer]\nbind = \"localhost\"\n",
            "[viewer]\ntoken_ttl = \"off\"\n",
            "[viewer]\ntoken_ttl = 7\n",
            "viewer = 1\n",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
