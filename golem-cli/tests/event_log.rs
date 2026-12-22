//! Each run writes its events to `events.jsonl` in its folder as they happen.
//!
//! nextest-SLOW by nature: each case drives full runs.

mod common;

use common::{run_dir, run_stub, run_stub_opts, RunResult, StubOpts};
use golem_events::{EventKind, WireEvent};

fn log(res: &RunResult) -> Vec<WireEvent> {
    let path = run_dir(res).join("events.jsonl");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .lines()
        .map(|l| serde_json::from_str(l).expect("each line SHALL be one event"))
        .collect()
}

#[test]
fn a_run_logs_every_event_in_order_numbered_by_line() {
    let r = run_stub("", &[]);
    assert_eq!(r.code, 0, "stderr: {}", r.stderr);
    let events = log(&r);

    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    let lines: Vec<u64> = (1..=events.len() as u64).collect();
    assert_eq!(seqs, lines, "seq SHALL be the line number");

    let position = |pred: &dyn Fn(&EventKind) -> bool| {
        events
            .iter()
            .position(|e| pred(&e.kind))
            .unwrap_or_else(|| panic!("event missing; log: {events:?}"))
    };
    let started = position(&|k| matches!(k, EventKind::FlowStarted { .. }));
    let step = position(&|k| matches!(k, EventKind::StepFinished { .. }));
    let finished = position(&|k| matches!(k, EventKind::FlowFinished { success: true, .. }));
    assert!(
        started < step && step < finished,
        "events SHALL be in order"
    );
}

#[test]
fn the_log_is_written_while_the_run_is_going() {
    // The flow's only step reads the log of its own run: the step can only
    // pass if the events before it are already on disk.
    let first = run_stub("", &[]);
    std::fs::write(
        first.dir.join("probe.test.toml"),
        common::slow_flow().replace(
            r#"run = "sleep 0.5""#,
            r#"run = "grep -q FlowStarted \"$(ls -d .golem/results/*/ | tail -1)events.jsonl\"""#,
        ),
    )
    .expect("write probe flow");
    let r = run_stub_opts(
        "",
        &["--flow", "probe.test.toml"],
        StubOpts {
            again: Some(first),
            ..StubOpts::default()
        },
    );
    assert_eq!(
        r.code, 0,
        "the probe step SHALL find the log; stderr: {}",
        r.stderr
    );
}

#[test]
fn no_results_writes_no_log() {
    let r = run_stub("", &["--no-results"]);
    assert_eq!(r.code, 0, "stderr: {}", r.stderr);
    let results = r.dir.join(".golem/results");
    let logs: Vec<_> = walk(&results)
        .into_iter()
        .filter(|p| p.ends_with("events.jsonl"))
        .collect();
    assert!(logs.is_empty(), "{logs:?}");
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

#[test]
fn the_devices_of_one_flow_run_start_under_one_flow_run_number() {
    // Two apps that cannot share a device make one flow run with two slots.
    let first = run_stub("", &[]);
    let flow = common::fixture_flow().replace(
        "[[block]]",
        &format!(
            "[[flow.apps]]\nname = \"other\"\nbundle = \"{}\"\n[[flow.apps.devices]]\nos = [\"android:latest\"]\ntype = \"tablet\"\n\n[[block]]",
            golem_driver::stub::STUB_BUNDLE_ID
        ),
    );
    std::fs::write(first.dir.join("two.test.toml"), flow).expect("write flow");
    let r = run_stub_opts(
        "",
        &["--flow", "two.test.toml"],
        StubOpts {
            again: Some(first),
            ..StubOpts::default()
        },
    );
    assert_eq!(r.code, 0, "stderr: {}", r.stderr);
    let started: Vec<(String, Option<usize>)> = log(&r)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::FlowStarted { flow_run, .. } => Some((e.device_id.0, flow_run)),
            _ => None,
        })
        .collect();
    assert_eq!(started.len(), 2, "{started:?}");
    assert_ne!(started[0].0, started[1].0, "two devices: {started:?}");
    assert!(started.iter().all(|(_, n)| *n == Some(1)), "{started:?}");
}

#[test]
fn a_trace_run_logs_each_snapshot_once_it_is_on_disk() {
    // Unrecorded, so each frame is captured live whether or not ffmpeg is
    // installed: the stub's recording is not a real video to cut frames from.
    let r = run_stub("", &["--trace", "--no-record"]);
    assert_eq!(r.code, 0, "stderr: {}", r.stderr);
    let shots: Vec<(Option<u64>, String, String)> = log(&r)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::TraceCaptured {
                after_step,
                screenshot_path,
                tree_path,
                ..
            } => Some((after_step, screenshot_path, tree_path)),
            _ => None,
        })
        .collect();
    let steps: Vec<Option<u64>> = shots.iter().map(|s| s.0).collect();
    assert_eq!(steps, vec![None, Some(1)], "{shots:?}");
    for (_, png, tree) in &shots {
        assert!(std::path::Path::new(png).is_file(), "{png}");
        assert!(std::path::Path::new(tree).is_file(), "{tree}");
    }
}

/// The run page's model of a run's log (see golem-orchestrator's
/// `viewer_model.rs`): `None` without node, outside CI.
fn run_page_model(res: &RunResult) -> Option<serde_json::Value> {
    use std::io::Write;
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../golem-orchestrator/tests/viewer_js/summarize.mjs"
    );
    let log = std::fs::read(run_dir(res).join("events.jsonl")).expect("read log");
    let mut child = match std::process::Command::new("node")
        .arg(script)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(_) if std::env::var_os("CI").is_none() => return None,
        Err(e) => panic!("node is needed to test the run page's model: {e}"),
    };
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(&log)
        .expect("write log");
    let out = child.wait_with_output().expect("node runs");
    assert!(out.status.success());
    Some(serde_json::from_slice(&out.stdout).expect("summary is JSON"))
}

#[test]
fn the_run_page_shows_a_trace_run_as_one_lane_with_a_frame_per_step() {
    let r = run_stub("", &["--trace", "--no-record"]);
    assert_eq!(r.code, 0, "stderr: {}", r.stderr);
    let Some(model) = run_page_model(&r) else {
        return;
    };
    let runs = model["runs"].as_array().expect("runs");
    assert_eq!(runs.len(), 1, "{model}");
    assert_eq!(runs[0]["status"], "passed");
    let lane = &runs[0]["lanes"][0];
    assert_eq!(lane["status"], "passed");
    assert_eq!(lane["steps"], serde_json::json!([[1, "passed"]]));
    assert_eq!(lane["frames"], serde_json::json!([0, 1]));
    let latest = lane["latest"].as_str().expect("a screenshot");
    assert!(std::path::Path::new(latest).is_file(), "{latest}");
    assert_eq!(model["finished"]["passed"], 1);
    assert_eq!(model["status"], "passed");
    assert!(
        model["title"]
            .as_str()
            .is_some_and(|t| !t.is_empty() && t != "Run"),
        "{model}"
    );
}

#[test]
fn a_skipped_flow_run_is_named_by_its_number() {
    // `--coverage one` runs one of the two axes and skips the other.
    let r = run_stub("", &["--flow", "coverage.test.toml", "--coverage", "one"]);
    assert_eq!(r.code, 0, "stderr: {}", r.stderr);
    let events = log(&r);
    let started: Vec<Option<usize>> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::FlowStarted { flow_run, .. } => Some(*flow_run),
            _ => None,
        })
        .collect();
    let skipped: Vec<Option<usize>> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::FlowSkipped { flow_run, .. } => Some(*flow_run),
            _ => None,
        })
        .collect();
    assert_eq!(started.len(), 1, "{started:?}");
    assert_eq!(skipped.len(), 1, "{skipped:?}");
    let mut both = [started[0], skipped[0]];
    both.sort();
    assert_eq!(both, [Some(1), Some(2)], "one run each");

    let Some(model) = run_page_model(&r) else {
        return;
    };
    let mut statuses: Vec<(u64, String)> = model["runs"]
        .as_array()
        .expect("runs")
        .iter()
        .map(|r| {
            (
                r["key"].as_u64().expect("numbered"),
                r["status"].as_str().expect("status").to_string(),
            )
        })
        .collect();
    statuses.sort();
    let skipped_run = skipped[0].expect("numbered") as u64;
    for (key, status) in statuses {
        let expected = if key == skipped_run {
            "skipped"
        } else {
            "passed"
        };
        assert_eq!(status, expected, "run #{key}: {model}");
    }
}
