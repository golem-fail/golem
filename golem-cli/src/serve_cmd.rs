#![allow(clippy::disallowed_macros)] // a command renderer: stdout is its output
//! `golem serve`: print the viewer URL of each run asked for, and keep the
//! daemon serving them until no tab has shown one for `--idle-timeout`.
//!
//! The CLI resolves each `RUN` against the daemon's index on disk, so a
//! prefix or a folder never reaches the server: only whole tokens appear in
//! URLs.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use golem_orchestrator::{daemon, ipc, viewer};
use golem_report::history;
use golem_report::run_index::{self, Index};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::cli::ServeArgs;
use crate::results_cmd;

/// The exit code for a `RUN` that names no run, or several.
const NO_SUCH_RUN: i32 = 2;

/// How often `golem serve` asks the daemon how many tabs are open.
const POLL: Duration = Duration::from_secs(1);

/// A run the viewer can show.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Indexed {
    token: String,
    folder: PathBuf,
}

/// What a `RUN` argument names.
#[derive(Debug, PartialEq, Eq)]
enum Named {
    One(Indexed),
    None,
    Many(Vec<Indexed>),
}

pub async fn run(args: &ServeArgs) -> Result<i32> {
    let socket = ipc::socket_path();
    let ttl = viewer::user_config_path()
        .and_then(|p| viewer::Config::read(&p))
        .map(|c| c.token_ttl)
        .unwrap_or(run_index::DEFAULT_TTL);
    let indexed = servable(
        &Index::load(&viewer::index_path(&socket)),
        SystemTime::now(),
        ttl,
    );

    let (picked, listing) = if args.latest {
        let root = results_cmd::results_root();
        let runs = history::list_runs(&root)
            .with_context(|| format!("listing the runs in {}", root.display()))?;
        let Some(latest) = results_cmd::latest(&runs) else {
            eprintln!("golem serve: no runs in {}", root.display());
            return Ok(1);
        };
        match indexed.iter().find(|i| i.token == latest.token) {
            Some(run) => (vec![run.clone()], None),
            None => {
                eprintln!(
                    "golem serve: the newest run, {}, has no viewer URL: {}",
                    latest.token, NOT_SERVABLE
                );
                return Ok(NO_SUCH_RUN);
            }
        }
    } else if args.runs.is_empty() {
        let root = results_cmd::results_root();
        let runs = history::list_runs(&root)
            .with_context(|| format!("listing the runs in {}", root.display()))?;
        if runs.is_empty() {
            eprintln!("No runs in {}", root.display());
            return Ok(0);
        }
        let served: Vec<Indexed> = runs
            .iter()
            .filter_map(|r| indexed.iter().find(|i| i.token == r.token).cloned())
            .collect();
        (served, Some(runs))
    } else {
        let mut picked = Vec::new();
        for arg in &args.runs {
            match name(&indexed, arg) {
                Named::One(run) => picked.push(run),
                Named::None => {
                    eprintln!("golem serve: no run matches {arg:?}; `golem serve` lists them");
                    return Ok(NO_SUCH_RUN);
                }
                Named::Many(runs) => {
                    eprintln!("golem serve: {arg:?} matches {} runs:", runs.len());
                    for run in runs {
                        eprintln!("  {}  {}", run.token, run.folder.display());
                    }
                    return Ok(NO_SUCH_RUN);
                }
            }
        }
        (picked, None)
    };

    let idle_timeout = Duration::from_secs(args.idle_timeout);
    if args.detach {
        return detach(&socket, &picked, listing.as_deref(), idle_timeout).await;
    }
    serve(&socket, &picked, listing.as_deref(), idle_timeout).await
}

/// The `viewer` message that asks the daemon to serve `runs`: while this
/// connection lasts, or with `detach`, until no tab has shown one for it.
fn viewer_request(runs: &[Indexed], detach: Option<Duration>) -> Vec<u8> {
    let tokens: Vec<&str> = runs.iter().map(|r| r.token.as_str()).collect();
    let mut request = serde_json::json!({ "type": "viewer", "tokens": tokens });
    if let Some(idle) = detach {
        request["detach_secs"] = idle.as_secs().into();
    }
    let mut line = request.to_string().into_bytes();
    line.push(b'\n');
    line
}

/// Ask the daemon to serve `runs` on its own, print their URLs, and return.
async fn detach(
    socket: &Path,
    runs: &[Indexed],
    listing: Option<&[history::Run]>,
    idle_timeout: Duration,
) -> Result<i32> {
    let stream = connect(socket, false).await?;
    let (read, mut write) = stream.into_split();
    write
        .write_all(&viewer_request(runs, Some(idle_timeout)))
        .await
        .context("asking the golem daemon to serve the runs")?;
    let line = BufReader::new(read)
        .lines()
        .next_line()
        .await?
        .context("the golem daemon closed the connection")?;
    let reply: serde_json::Value =
        serde_json::from_str(&line).context("invalid reply from the golem daemon")?;
    if reply["type"] == "error" {
        anyhow::bail!("{}", reply["message"].as_str().unwrap_or("unknown error"));
    }
    for warning in reply["warnings"].as_array().into_iter().flatten() {
        eprintln!("golem serve: {}", warning.as_str().unwrap_or_default());
    }
    print_urls(
        reply["base_url"].as_str().unwrap_or_default(),
        runs,
        listing,
    );
    eprintln!(
        "Serving {} until no tab has shown one for {}s",
        count(runs.len()),
        idle_timeout.as_secs()
    );
    Ok(0)
}

fn count(runs: usize) -> String {
    format!("{runs} run{}", if runs == 1 { "" } else { "s" })
}

const NOT_SERVABLE: &str = "its token has expired, or it ran before golem recorded tokens";

/// The index's runs that the viewer would serve: the folder still holds the
/// token, and the token has not expired, unless the run is still going.
fn servable(index: &Index, now: SystemTime, ttl: Duration) -> Vec<Indexed> {
    let mut runs: Vec<Indexed> = index
        .entries()
        .filter(|(folder, token)| {
            run_index::holds_token(folder, token)
                && (!run_index::expired(token, now, ttl) || history::is_running(folder))
        })
        .map(|(folder, token)| Indexed {
            token: token.to_string(),
            folder: folder.to_path_buf(),
        })
        .collect();
    runs.sort_by(|a, b| b.token.cmp(&a.token));
    runs
}

/// The run `arg` names: a whole token, a run's folder, or a token prefix.
fn name(runs: &[Indexed], arg: &str) -> Named {
    if let Some(run) = runs.iter().find(|r| r.token == arg) {
        return Named::One(run.clone());
    }
    if let Ok(folder) = Path::new(arg).canonicalize() {
        return runs
            .iter()
            .find(|r| r.folder == folder)
            .map_or(Named::None, |r| Named::One(r.clone()));
    }
    if arg.is_empty() {
        return Named::None;
    }
    let mut matches: Vec<Indexed> = runs
        .iter()
        .filter(|r| r.token.starts_with(arg))
        .cloned()
        .collect();
    match matches.len() {
        0 => Named::None,
        1 => Named::One(matches.remove(0)),
        _ => Named::Many(matches),
    }
}

fn url(base: &str, token: &str) -> String {
    format!("{base}/{token}/")
}

/// Print the runs' URLs, then serve them until no tab has shown one for
/// `idle_timeout`, or Ctrl-C: the daemon serves a run only while some
/// connection like this one names it. A daemon that drains for a newer
/// golem is let go, and the newer one takes over.
async fn serve(
    socket: &Path,
    runs: &[Indexed],
    listing: Option<&[history::Run]>,
    idle_timeout: Duration,
) -> Result<i32> {
    let mut printed: Option<String> = None;
    let mut idle_since = Instant::now();
    let mut reconnecting = false;
    loop {
        let connected = tokio::select! {
            c = connect(socket, printed.is_some()) => c,
            _ = tokio::signal::ctrl_c() => return Ok(0),
        };
        let stream = match connected {
            Ok(stream) => {
                reconnecting = false;
                stream
            }
            Err(e) if printed.is_some() => {
                if idle_since.elapsed() >= idle_timeout {
                    eprintln!(
                        "golem serve: no daemon to serve from for {}s, stopping",
                        idle_timeout.as_secs()
                    );
                    return Ok(1);
                }
                if !reconnecting {
                    eprintln!("golem serve: {e:#}; retrying");
                    reconnecting = true;
                }
                tokio::select! {
                    () = tokio::time::sleep(POLL * 2) => continue,
                    _ = tokio::signal::ctrl_c() => return Ok(0),
                }
            }
            Err(e) => return Err(e),
        };
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        loop {
            if write.write_all(&viewer_request(runs, None)).await.is_err() {
                break;
            }
            let line = tokio::select! {
                l = lines.next_line() => l,
                _ = tokio::signal::ctrl_c() => return Ok(0),
            };
            let Ok(Some(line)) = line else { break };
            let reply: serde_json::Value =
                serde_json::from_str(&line).context("invalid reply from the golem daemon")?;
            if reply["type"] == "error" {
                anyhow::bail!("{}", reply["message"].as_str().unwrap_or("unknown error"));
            }
            let base = reply["base_url"].as_str().unwrap_or_default().to_string();
            if printed.as_deref() != Some(base.as_str()) {
                for warning in reply["warnings"].as_array().into_iter().flatten() {
                    eprintln!("golem serve: {}", warning.as_str().unwrap_or_default());
                }
                print_urls(&base, runs, listing);
                eprintln!(
                    "Serving {} until no tab has shown one for {}s, or Ctrl-C",
                    count(runs.len()),
                    idle_timeout.as_secs()
                );
                printed = Some(base);
            }
            if reply["viewers"].as_u64().unwrap_or(0) > 0 {
                idle_since = Instant::now();
            } else if idle_since.elapsed() >= idle_timeout {
                eprintln!(
                    "golem serve: no tab for {}s, stopping",
                    idle_timeout.as_secs()
                );
                return Ok(0);
            }
            if reply["draining"].as_bool() == Some(true) {
                break;
            }
            tokio::select! {
                () = tokio::time::sleep(POLL) => {}
                _ = tokio::signal::ctrl_c() => return Ok(0),
            }
        }
        tokio::select! {
            () = tokio::time::sleep(POLL / 2) => {}
            _ = tokio::signal::ctrl_c() => return Ok(0),
        }
    }
}

/// The daemon to serve from. The first time, start one if none runs, as
/// every command does. After that, the daemon went away, most likely for a
/// newer golem: attach to whichever daemon runs now, whatever its build, as
/// starting one would drain or refuse a newer daemon; start one only if
/// none does.
async fn connect(socket: &Path, again: bool) -> Result<tokio::net::UnixStream> {
    if again {
        if let Ok(stream) = ipc::attach(socket, &ipc::Identity::current(), ipc::HELLO_TIMEOUT).await
        {
            return Ok(stream);
        }
    }
    daemon::connect_or_start(
        socket,
        crate::daemon_starter().as_ref(),
        &daemon::ClientOptions::current(),
    )
    .await
}

fn print_urls(base: &str, runs: &[Indexed], listing: Option<&[history::Run]>) {
    match listing {
        Some(all) => print!("{}", list(base, runs, all)),
        None => {
            for run in runs {
                println!("{}", url(base, &run.token));
            }
        }
    }
}

/// `golem results`' list, with each servable run's URL.
fn list(base: &str, servable: &[Indexed], all: &[history::Run]) -> String {
    let mut out = String::new();
    for run in all {
        let outcome = history::outcome(&run.path);
        let link = if servable.iter().any(|s| s.token == run.token) {
            url(base, &run.token)
        } else {
            "-".to_string()
        };
        out.push_str(&format!(
            "{}  {}  {}  {link}\n",
            results_cmd::when(run),
            run.token,
            results_cmd::what(outcome),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn indexed(dir: &Path, name: &str, started: SystemTime) -> Indexed {
        let folder = dir.join(name);
        let token = history::new_token(started);
        run_index::write_token(&folder, &token).expect("token");
        Indexed {
            token,
            folder: folder.canonicalize().expect("canonical"),
        }
    }

    #[test]
    fn a_run_is_named_by_its_token_its_folder_or_a_unique_prefix() {
        let tmp = tempfile::tempdir().expect("tmp");
        let a = indexed(tmp.path(), "a", SystemTime::now());
        let b = indexed(tmp.path(), "b", SystemTime::now() - DAY);
        let runs = vec![a.clone(), b.clone()];
        assert_eq!(name(&runs, &a.token), Named::One(a.clone()));
        assert_eq!(
            name(&runs, tmp.path().join("b").to_str().expect("utf8")),
            Named::One(b.clone())
        );
        let unique = a
            .token
            .char_indices()
            .map(|(i, _)| &a.token[..=i])
            .find(|p| !b.token.starts_with(p))
            .expect("a unique prefix");
        assert_eq!(name(&runs, unique), Named::One(a.clone()));
    }

    #[test]
    fn a_shared_prefix_names_every_match_and_an_unknown_run_names_none() {
        let tmp = tempfile::tempdir().expect("tmp");
        let now = SystemTime::now();
        let a = indexed(tmp.path(), "a", now);
        let b = indexed(tmp.path(), "b", now);
        let runs = vec![a.clone(), b.clone()];
        let shared = &a.token[..5];
        assert!(b.token.starts_with(shared));
        match name(&runs, shared) {
            Named::Many(m) => assert_eq!(m.len(), 2),
            other => panic!("{other:?}"),
        }
        assert_eq!(name(&runs, "zzzz"), Named::None);
        assert_eq!(name(&runs, ""), Named::None);
        assert_eq!(
            name(&runs, tmp.path().to_str().expect("utf8")),
            Named::None,
            "a folder that holds no indexed run names none"
        );
    }

    #[test]
    fn only_runs_the_viewer_would_serve_are_listed_newest_first() {
        let tmp = tempfile::tempdir().expect("tmp");
        let now = SystemTime::now();
        let old = indexed(tmp.path(), "old", now - DAY);
        let new = indexed(tmp.path(), "new", now);
        let expired = indexed(tmp.path(), "expired", now - 30 * DAY);
        let taken = indexed(tmp.path(), "taken", now);
        let mut index = Index::default();
        for run in [&old, &new, &expired, &taken] {
            index.insert(&run.folder, &run.token);
        }
        run_index::write_token(&taken.folder, &history::new_token(now)).expect("token");
        assert_eq!(
            servable(&index, now, run_index::DEFAULT_TTL),
            vec![new, old]
        );
    }

    #[test]
    fn the_list_shows_a_url_for_each_servable_run_and_a_dash_for_the_rest() {
        let tmp = tempfile::tempdir().expect("tmp");
        let now = SystemTime::now();
        let served = indexed(tmp.path(), "served", now);
        let other = indexed(tmp.path(), "other", now - DAY);
        let all = vec![
            history::Run {
                token: served.token.clone(),
                path: served.folder.clone(),
                started_at: now,
            },
            history::Run {
                token: other.token.clone(),
                path: other.folder.clone(),
                started_at: now - DAY,
            },
        ];
        let text = list("http://127.0.0.1:7777", std::slice::from_ref(&served), &all);
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines[0].ends_with(&format!("http://127.0.0.1:7777/{}/", served.token)),
            "{text}"
        );
        assert!(lines[1].ends_with("  -"), "{text}");
    }
}
