//! The run page's model (`src/viewer/web/model.mjs`): what it makes of a
//! run's events. It runs under node; without node these tests pass with a
//! note, except in CI, where they fail.

use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};

/// The model's summary of `events`, each `(device, kind)`.
fn summarize(events: &[(&str, Value)]) -> Option<Value> {
    let log: String = events
        .iter()
        .enumerate()
        .map(|(i, (device, kind))| {
            json!({ "seq": i + 1, "device_id": device, "wall_time_unix_nanos": 0, "kind": kind })
                .to_string()
                + "\n"
        })
        .collect();
    summarize_log(&log)
}

fn summarize_log(log: &str) -> Option<Value> {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/viewer_js/summarize.mjs");
    let child = Command::new("node")
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(e) if std::env::var_os("CI").is_none() => {
            eprintln!("skipped: node not found ({e})");
            return None;
        }
        Err(e) => panic!("node is needed to test the run page's model: {e}"),
    };
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(log.as_bytes())
        .expect("write log");
    let out = child.wait_with_output().expect("node runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(serde_json::from_slice(&out.stdout).expect("summary is JSON"))
}

const PHONE: &str = "android/Phone";
const TABLET: &str = "android/Tablet";

fn flow_started(run: Option<u64>) -> Value {
    json!({ "FlowStarted": { "flow_name": "login.test", "os_major": 36, "repeat": null, "flow_run": run } })
}

fn step_started(index: u64) -> Value {
    json!({ "StepStarted": { "global_step_index": index, "block_name": "b", "step_index_in_block": 0, "action": "tap", "selector_label": "on_text=\"OK\"" } })
}

fn step_finished(index: u64, outcome: Value, screenshot: Option<&str>) -> Value {
    json!({ "StepFinished": { "global_step_index": index, "outcome": outcome, "duration_ms": 10, "retry_count": 0, "screenshot_path": screenshot, "tree_stats": {} } })
}

fn trace(after: Option<u64>) -> Value {
    let n = after.unwrap_or(0);
    json!({ "TraceCaptured": { "after_step": after, "screenshot_path": format!("/r/t/{n:03}.png"), "tree_path": format!("/r/t/{n:03}.json") } })
}

fn flow_finished(success: bool) -> Value {
    json!({ "FlowFinished": { "flow_name": "login.test", "success": success, "duration_ms": 100, "seed": 1, "os_major": 36, "code": null, "repeat": null } })
}

#[test]
fn the_devices_of_one_flow_run_are_lanes_of_one_run() {
    let Some(s) = summarize(&[
        (
            "suite",
            json!({ "SuitePlanned": { "flow_runs": ["#1 Login: android"], "install_entries": [], "device_availability": [] } }),
        ),
        (PHONE, flow_started(Some(1))),
        (TABLET, flow_started(Some(1))),
        (PHONE, step_started(1)),
        (TABLET, step_started(1)),
        (
            TABLET,
            step_finished(
                1,
                json!({ "Failed": { "message": "not found", "code": "ElementNotFound" } }),
                Some("/r/fail.png"),
            ),
        ),
        (PHONE, step_finished(1, json!("Success"), None)),
        (PHONE, flow_finished(true)),
        (TABLET, flow_finished(false)),
    ]) else {
        return;
    };
    let runs = s["runs"].as_array().expect("runs");
    assert_eq!(runs.len(), 1, "{s}");
    assert_eq!(runs[0]["label"], "Login: android");
    assert_eq!(runs[0]["status"], "failed");
    let lanes: Vec<(&str, &str)> = runs[0]["lanes"]
        .as_array()
        .expect("lanes")
        .iter()
        .map(|l| {
            (
                l["device"].as_str().expect("device"),
                l["status"].as_str().expect("status"),
            )
        })
        .collect();
    assert_eq!(lanes, [(PHONE, "passed"), (TABLET, "failed")]);
    assert_eq!(runs[0]["lanes"][1]["steps"], json!([[1, "failed"]]));
    assert_eq!(runs[0]["lanes"][1]["latest"], "/r/fail.png");
}

#[test]
fn trace_frames_that_arrive_after_their_steps_line_up_by_step() {
    let Some(s) = summarize(&[
        (PHONE, flow_started(Some(1))),
        (PHONE, trace(None)),
        (PHONE, step_started(1)),
        (PHONE, step_finished(1, json!("Success"), None)),
        (PHONE, step_started(2)),
        (PHONE, step_finished(2, json!("Success"), None)),
        // A recorded block's frames come when the block ends.
        (PHONE, trace(Some(2))),
        (PHONE, trace(Some(1))),
    ]) else {
        return;
    };
    let lane = &s["runs"][0]["lanes"][0];
    assert_eq!(lane["frames"], json!([0, 1, 2]));
    assert_eq!(lane["latest"], "/r/t/002.png");
    assert_eq!(lane["status"], "running");
}

#[test]
fn a_device_that_runs_one_flow_after_another_starts_a_lane_for_each() {
    let Some(s) = summarize(&[
        (PHONE, flow_started(Some(1))),
        (PHONE, step_started(1)),
        (PHONE, flow_finished(true)),
        (PHONE, flow_started(Some(2))),
        (PHONE, step_started(1)),
        (PHONE, step_started(2)),
    ]) else {
        return;
    };
    let steps: Vec<&Value> = s["runs"]
        .as_array()
        .expect("runs")
        .iter()
        .map(|r| &r["lanes"][0]["steps"])
        .collect();
    assert_eq!(
        steps,
        [
            &json!([[1, "running"]]),
            &json!([[1, "running"], [2, "running"]])
        ]
    );
}

#[test]
fn a_flow_started_without_a_run_number_is_a_run_of_its_own() {
    let Some(s) = summarize(&[(PHONE, flow_started(None)), (TABLET, flow_started(None))]) else {
        return;
    };
    assert_eq!(s["runs"].as_array().expect("runs").len(), 2, "{s}");
}

#[test]
fn a_device_event_outside_any_flow_makes_no_lane() {
    let Some(s) = summarize(&[
        (PHONE, flow_started(Some(1))),
        (
            "android/sdk_gphone64_arm64",
            json!({ "RegistrationCompleted": { "device_name": "sdk_gphone64_arm64", "platform": "android", "port": 8279 } }),
        ),
    ]) else {
        return;
    };
    assert_eq!(s["runs"][0]["lanes"].as_array().expect("lanes").len(), 1);
    assert_eq!(s["sessions"], json!([]));
}

#[test]
fn a_session_without_flows_shows_its_device_as_a_lane() {
    let Some(s) = summarize(&[
        (PHONE, step_started(1)),
        (PHONE, step_finished(1, json!("Success"), None)),
    ]) else {
        return;
    };
    assert_eq!(s["runs"], json!([]));
    assert_eq!(s["sessions"][0]["device"], PHONE);
    assert_eq!(s["sessions"][0]["steps"], json!([[1, "passed"]]));
}

#[test]
fn install_output_is_kept_per_device_and_app() {
    let install = |app: &str| json!({ "InstallStarted": { "app_name": app, "bundle_id": "com.example.app", "script_path": "/s.sh", "target": "Phone", "os_major": 36 } });
    let line = |app: &str| json!({ "InstallOutput": { "app_name": app, "line": "building" } });
    let done = |app: &str, ok: bool| json!({ "InstallFinished": { "app_name": app, "bundle_id": "com.example.app", "success": ok, "duration_ms": 5, "exit_code": null, "error": null, "code": null, "target": "Phone", "os_major": 36 } });
    let Some(s) = summarize(&[
        (PHONE, install("app")),
        (TABLET, install("app")),
        (PHONE, line("app")),
        (TABLET, line("app")),
        (PHONE, line("app")),
        (PHONE, done("app", true)),
        (TABLET, done("app", false)),
        // Output after an install finished belongs to none.
        (PHONE, line("app")),
        (
            PHONE,
            json!({ "InstallSkipped": { "app_name": "other", "bundle_id": "com.example.other", "target": "Phone", "reason": "no-build" } }),
        ),
    ]) else {
        return;
    };
    assert_eq!(
        s["installs"],
        json!([
            { "device": PHONE, "app": "app", "status": "passed", "lines": 2 },
            { "device": TABLET, "app": "app", "status": "failed", "lines": 1 },
            { "device": PHONE, "app": "other", "status": "skipped", "lines": 0 },
        ])
    );
}

fn suite_finished() -> (&'static str, Value) {
    (
        "suite",
        json!({ "SuiteFinished": { "duration_ms": 1, "passed": 0, "failed": 0, "skipped": 0 } }),
    )
}

#[test]
fn a_planned_run_that_never_started_is_not_run_once_the_suite_ends() {
    let plan = planned(&["#1 Login: android"]);
    let Some(during) = summarize(std::slice::from_ref(&plan)) else {
        return;
    };
    assert_eq!(during["runs"][0]["status"], "planned");
    let after = summarize(&[plan, suite_finished()]).expect("node");
    assert_eq!(after["runs"][0]["status"], "not run");
}

#[test]
fn a_skipped_run_is_skipped_and_says_why() {
    let Some(s) = summarize(&[
        planned(&["#1 Login: android", "#2 Login: ios"]),
        (
            "suite",
            json!({ "FlowSkipped": { "flow_name": "login.test", "reason": "coverage group satisfied by peer run", "flow_run": 2 } }),
        ),
        suite_finished(),
    ]) else {
        return;
    };
    assert_eq!(s["runs"][1]["status"], "skipped");
    assert_eq!(
        s["runs"][1]["reason"],
        "coverage group satisfied by peer run"
    );
    assert_eq!(s["notices"], json!([]), "shown on its run, not as a notice");
}

#[test]
fn a_run_that_could_not_run_failed_with_its_code() {
    let Some(s) = summarize(&[
        planned(&["#1 Login: android"]),
        (
            "suite",
            json!({ "FlowCouldNotRun": { "flow_name": "login.test", "reason": "no device fits", "code": "DeviceNotFound", "flow_run": 1 } }),
        ),
        suite_finished(),
    ]) else {
        return;
    };
    assert_eq!(s["runs"][0]["status"], "failed");
    assert_eq!(s["runs"][0]["code"], "DeviceNotFound");
}

#[test]
fn a_skip_without_a_run_number_is_a_notice() {
    let Some(s) = summarize(&[
        planned(&["#1 Login: android"]),
        (
            "suite",
            json!({ "FlowSkipped": { "flow_name": "login.test", "reason": "covered" } }),
        ),
        suite_finished(),
    ]) else {
        return;
    };
    assert_eq!(s["runs"][0]["status"], "not run");
    assert_eq!(s["notices"], json!(["FlowSkipped"]));
}

#[test]
fn an_event_the_page_does_not_know_is_ignored() {
    let Some(s) = summarize(&[
        (PHONE, json!({ "SomethingNew": { "x": 1 } })),
        (PHONE, json!("UnitKind")),
    ]) else {
        return;
    };
    assert_eq!(s["runs"], json!([]));
    assert_eq!(s["notices"], json!([]));
}

fn planned(runs: &[&str]) -> (&'static str, Value) {
    (
        "suite",
        json!({ "SuitePlanned": { "flow_runs": runs, "install_entries": [], "device_availability": [] } }),
    )
}

#[test]
fn a_run_is_titled_by_its_flow_or_by_how_many_flows_it_ran() {
    let one = summarize(&[planned(&[
        "#1 Sign in: with SSO: android/v36/phone apps=[app]",
    ])]);
    let Some(one) = one else {
        return;
    };
    assert_eq!(one["title"], "Sign in: with SSO");
    let repeated = summarize(&[planned(&[
        "#1 Login: android/v36/phone apps=[app]",
        "#2 Login: ios/v26/phone apps=[app]",
    ])])
    .expect("node");
    assert_eq!(repeated["title"], "Login", "one flow on two platforms");
    let suite = summarize(&[planned(&[
        "#1 Login: android/v36/phone apps=[app]",
        "#2 Checkout: android/v36/phone apps=[app]",
    ])])
    .expect("node");
    assert_eq!(suite["title"], "2 flows");
    let session = summarize(&[(PHONE, step_started(1))]).expect("node");
    assert_eq!(session["title"], "Session");
}

#[test]
fn a_run_is_running_until_its_suite_ends_and_failed_if_any_flow_failed() {
    let done = |failed: u64| {
        (
            "suite",
            json!({ "SuiteFinished": { "duration_ms": 1, "passed": 1, "failed": failed, "skipped": 0 } }),
        )
    };
    let Some(running) = summarize(&[(PHONE, flow_started(Some(1)))]) else {
        return;
    };
    assert_eq!(running["status"], "running");
    let passed = summarize(&[(PHONE, flow_started(Some(1))), done(0)]).expect("node");
    assert_eq!(passed["status"], "passed");
    let failed = summarize(&[(PHONE, flow_started(Some(1))), done(1)]).expect("node");
    assert_eq!(failed["status"], "failed");
}

#[test]
fn a_run_started_at_its_first_event() {
    let at = |nanos: u64, kind: Value| {
        json!({ "seq": 1, "device_id": PHONE, "wall_time_unix_nanos": nanos, "kind": kind })
            .to_string()
    };
    let log = [
        at(1_797_562_788_000_000_000, step_started(1)),
        at(1_797_562_787_500_000_000, step_started(2)),
    ]
    .join("\n");
    let Some(s) = summarize_log(&log) else {
        return;
    };
    assert_eq!(s["startedAt"], 1_797_562_787_500.0);
}
