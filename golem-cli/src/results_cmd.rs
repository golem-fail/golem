#![allow(clippy::disallowed_macros)] // a command renderer: stdout is its output

//! `golem results`: list the runs kept under `.golem/results/`, and the
//! `[results]` limits of `~/.golem/config.toml` that bound them.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{bail, Context, Result};
use golem_report::history::{self, Limits, Outcome, Run};

use crate::cli::ResultsArgs;

/// The folder `golem run` keeps its runs in, when no `--output-dir` is given.
pub fn results_root() -> PathBuf {
    let relative = Path::new(".golem/results");
    std::env::current_dir().map_or_else(|_| relative.to_path_buf(), |cwd| cwd.join(relative))
}

/// The `[results]` limits of the config file at `path`; the defaults when the
/// file or the table is absent.
pub fn read_limits(path: &Path) -> Result<Limits> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Limits::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let doc: toml::Table = text
        .parse()
        .with_context(|| format!("reading {}", path.display()))?;
    limits_from(&doc).with_context(|| format!("reading [results] in {}", path.display()))
}

pub(crate) fn limits_from(doc: &toml::Table) -> Result<Limits> {
    let mut limits = Limits::default();
    let Some(results) = doc.get("results") else {
        return Ok(limits);
    };
    let Some(results) = results.as_table() else {
        bail!("[results] is a table");
    };
    for key in results.keys() {
        if key != "keep" && key != "max_age" {
            bail!("unknown key {key:?}; [results] takes keep and max_age");
        }
    }
    match results.get("keep") {
        None => {}
        Some(toml::Value::Integer(n)) if *n >= 1 => {
            limits.keep = Some(usize::try_from(*n).unwrap_or(usize::MAX));
        }
        Some(other) => bail!("keep is a whole number of runs, 1 or more, not {other}"),
    }
    match results.get("max_age") {
        None => {}
        Some(toml::Value::String(s)) => {
            limits.max_age = history::parse_max_age(s).map_err(anyhow::Error::msg)?;
        }
        Some(toml::Value::Integer(0)) => limits.max_age = None,
        Some(other) => bail!("max_age is a string such as \"90d\", or \"off\", not {other}"),
    }
    Ok(limits)
}

pub fn run(args: &ResultsArgs) -> Result<i32> {
    let root = results_root();
    let runs = history::list_runs(&root)
        .with_context(|| format!("listing the runs in {}", root.display()))?;
    if args.latest {
        let Some(run) = latest(&runs) else {
            eprintln!("golem results: no runs in {}", root.display());
            return Ok(1);
        };
        println!("{}", run.path.display());
        return Ok(0);
    }
    let rows: Vec<Row> = runs.iter().map(Row::of).collect();
    if args.json {
        println!("{}", json(&rows));
    } else if rows.is_empty() {
        eprintln!("No runs in {}", root.display());
    } else {
        print!("{}", human(&rows));
    }
    Ok(0)
}

/// The newest run, passing over sessions: a script that reads the latest
/// results after `golem run` wants that run's.
pub(crate) fn latest(runs: &[Run]) -> Option<&Run> {
    runs.iter()
        .find(|run| !matches!(history::outcome(&run.path), Outcome::Session { .. }))
}

struct Row<'a> {
    run: &'a Run,
    outcome: Outcome,
}

impl<'a> Row<'a> {
    fn of(run: &'a Run) -> Self {
        Self {
            run,
            outcome: history::outcome(&run.path),
        }
    }
}

fn started(at: SystemTime) -> chrono::DateTime<chrono::Utc> {
    at.into()
}

fn json(rows: &[Row]) -> String {
    let runs: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            let mut run = serde_json::json!({
                "id": row.run.token,
                "path": row.run.path.display().to_string(),
                "kind": if matches!(row.outcome, Outcome::Session { .. }) { "session" } else { "run" },
                "started_at": started(row.run.started_at)
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            });
            match row.outcome {
                Outcome::Finished {
                    passed,
                    failed,
                    duration_ms,
                } => {
                    run["status"] = "finished".into();
                    run["passed"] = passed.into();
                    run["failed"] = failed.into();
                    run["duration_ms"] = duration_ms.into();
                }
                Outcome::Running => run["status"] = "running".into(),
                Outcome::Incomplete => run["status"] = "incomplete".into(),
                Outcome::Session { open } => {
                    run["status"] = if open { "open" } else { "closed" }.into();
                }
            }
            run
        })
        .collect();
    serde_json::json!({ "runs": runs }).to_string()
}

fn human(rows: &[Row]) -> String {
    let mut out = String::new();
    for row in rows {
        out.push_str(&format!(
            "{}  {}  {}\n",
            when(row.run),
            row.run.token,
            what(row.outcome)
        ));
    }
    out
}

/// When `run` started, in local time.
pub(crate) fn when(run: &Run) -> String {
    chrono::DateTime::<chrono::Local>::from(run.started_at)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// A run's outcome in words.
pub(crate) fn what(outcome: Outcome) -> String {
    match outcome {
        Outcome::Finished {
            passed,
            failed,
            duration_ms,
        } => format!(
            "{passed} passed, {failed} failed, {}",
            duration(duration_ms)
        ),
        Outcome::Running => "running".to_string(),
        Outcome::Incomplete => "incomplete".to_string(),
        Outcome::Session { open: true } => "session, open".to_string(),
        Outcome::Session { open: false } => "session".to_string(),
    }
}

fn duration(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn limits(toml: &str) -> Result<Limits> {
        limits_from(&toml.parse().expect("toml"))
    }

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    #[test]
    fn with_no_results_table_the_defaults_apply() {
        assert_eq!(limits("").expect("limits"), Limits::default());
        assert_eq!(
            limits("[mcp]\nheaded = true").expect("limits"),
            Limits::default()
        );
    }

    #[test]
    fn keep_alone_keeps_the_90_day_default() {
        assert_eq!(
            limits("[results]\nkeep = 50").expect("limits"),
            Limits {
                keep: Some(50),
                max_age: Some(90 * DAY)
            }
        );
    }

    #[test]
    fn max_age_alone_sets_no_count_limit() {
        assert_eq!(
            limits("[results]\nmax_age = \"7d\"").expect("limits"),
            Limits {
                keep: None,
                max_age: Some(7 * DAY)
            }
        );
    }

    #[test]
    fn both_limits_are_read_and_max_age_turns_off() {
        assert_eq!(
            limits("[results]\nkeep = 5\nmax_age = \"off\"").expect("limits"),
            Limits {
                keep: Some(5),
                max_age: None
            }
        );
        assert_eq!(
            limits("[results]\nmax_age = 0").expect("limits").max_age,
            None
        );
    }

    #[test]
    fn bad_limits_are_refused() {
        for bad in [
            "[results]\nkeep = 0",
            "[results]\nkeep = -3",
            "[results]\nkeep = \"50\"",
            "[results]\nmax_age = 90",
            "[results]\nmax_age = \"90 days\"",
            "[results]\nkept = 5",
            "results = 5",
        ] {
            assert!(limits(bad).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn a_missing_config_file_means_the_defaults() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            read_limits(&tmp.path().join("config.toml")).expect("limits"),
            Limits::default()
        );
    }

    fn run_at(root: &Path, ms: u64) -> Run {
        let start = UNIX_EPOCH + Duration::from_millis(ms);
        let token = history::new_token(start);
        let (path, lock) = history::begin_run(root, &token).expect("begin");
        drop(lock);
        Run {
            token,
            path,
            started_at: start,
        }
    }

    #[test]
    fn sessions_are_listed_as_sessions_and_latest_passes_over_them() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let run = run_at(tmp.path(), 1_000);
        let token = history::new_token(UNIX_EPOCH + Duration::from_millis(2_000));
        let (path, lock) = history::begin_session(tmp.path(), &token).expect("begin");
        let session = Run {
            token,
            path,
            started_at: UNIX_EPOCH + Duration::from_millis(2_000),
        };
        let runs = vec![session.clone(), run.clone()];
        assert_eq!(latest(&runs), Some(&run));

        let rows = [Row::of(&session)];
        assert!(
            human(&rows).ends_with("session, open\n"),
            "{}",
            human(&rows)
        );
        let open: serde_json::Value = serde_json::from_str(&json(&rows)).expect("json");
        assert_eq!(open["runs"][0]["kind"], "session");
        assert_eq!(open["runs"][0]["status"], "open");
        drop(lock);
        let closed: serde_json::Value =
            serde_json::from_str(&json(&[Row::of(&session)])).expect("json");
        assert_eq!(closed["runs"][0]["status"], "closed");
        assert!(human(&[Row::of(&session)]).ends_with("  session\n"));
    }

    #[test]
    fn the_json_list_gives_each_runs_id_path_start_and_outcome() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let run = run_at(tmp.path(), 1_765_000_000_000);
        std::fs::write(
            run.path.join("results.json"),
            r#"{"suite":{"passed":3,"failed":1,"duration_ms":61000}}"#,
        )
        .expect("write");
        let json: serde_json::Value = serde_json::from_str(&json(&[Row::of(&run)])).expect("json");
        let entry = &json["runs"][0];
        assert_eq!(entry["id"], run.token.as_str());
        assert_eq!(entry["path"], run.path.display().to_string());
        assert_eq!(entry["started_at"], "2025-12-06T05:46:40.000Z");
        assert_eq!(entry["kind"], "run");
        assert_eq!(entry["status"], "finished");
        assert_eq!(entry["passed"], 3);
        assert_eq!(entry["failed"], 1);
        assert_eq!(entry["duration_ms"], 61000);
    }

    #[test]
    fn the_human_list_has_one_line_per_run_in_the_order_given() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let newer = run_at(tmp.path(), 2_000);
        let older = run_at(tmp.path(), 1_000);
        std::fs::write(
            newer.path.join("results.json"),
            r#"{"suite":{"passed":2,"failed":0,"duration_ms":4500}}"#,
        )
        .expect("write");
        let out = human(&[Row::of(&newer), Row::of(&older)]);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains(&newer.token) && lines[0].ends_with("2 passed, 0 failed, 4.5s"));
        assert!(lines[1].contains(&older.token) && lines[1].ends_with("incomplete"));
    }

    #[test]
    fn durations_read_in_seconds_then_minutes() {
        assert_eq!(duration(4_500), "4.5s");
        assert_eq!(duration(61_000), "1m01s");
    }
}
