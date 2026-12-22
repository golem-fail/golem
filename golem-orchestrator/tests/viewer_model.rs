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
    node("summarize.mjs", log)
}

/// What `script` (in `tests/viewer_js`) prints for `input` on its stdin.
fn node(script: &str, input: &str) -> Option<Value> {
    let script = format!("{}/tests/viewer_js/{script}", env!("CARGO_MANIFEST_DIR"));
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
        .write_all(input.as_bytes())
        .expect("write input");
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
    assert_eq!(
        runs[0]["failure"],
        json!({ "step": 1, "code": "ElementNotFound", "message": "not found" }),
        "a failed run SHALL name its first failed step"
    );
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
fn each_screen_is_numbered_by_the_step_that_acted_on_it() {
    let steps = [
        (PHONE, flow_started(Some(1))),
        (PHONE, trace(None)),
        (PHONE, step_started(1)),
        (PHONE, step_finished(1, json!("Success"), None)),
        (PHONE, step_started(2)),
        (PHONE, step_finished(2, json!("Success"), None)),
        (PHONE, step_started(3)),
        (PHONE, step_finished(3, json!("Success"), None)),
        (PHONE, trace(Some(3))),
    ];
    let Some(running) = summarize(&steps) else {
        return;
    };
    let lane = &running["runs"][0]["lanes"][0];
    assert_eq!(
        lane["screens"],
        json!([1, 4]),
        "the newest screen is the next step's while it runs"
    );
    assert_eq!(
        lane["actedOn"],
        json!([[1, 0, true], [2, 0, false], [3, 0, false]]),
        "with no frame right before it, a step acted on an older screen"
    );
    let ended: Vec<_> = steps
        .into_iter()
        .chain([(PHONE, flow_finished(true))])
        .collect();
    let ended = summarize(&ended).expect("node");
    assert_eq!(ended["runs"][0]["lanes"][0]["screens"], json!([1, "end"]));
}

#[test]
fn a_live_frame_shows_as_the_frame_after_its_step() {
    let Some(s) = summarize(&[
        (PHONE, flow_started(Some(1))),
        (PHONE, step_started(1)),
        (
            PHONE,
            json!({ "LiveFrame": { "after_step": 1, "screenshot_path": "/r/live/001.png", "screen": { "x": 0, "y": 0, "width": 402, "height": 874 } } }),
        ),
        (PHONE, step_finished(1, json!("Success"), None)),
    ]) else {
        return;
    };
    let lane = &s["runs"][0]["lanes"][0];
    assert_eq!(lane["frames"], json!([1]));
    assert_eq!(lane["latest"], "/r/live/001.png");
    assert_eq!(lane["screen"]["height"], 874);
}

#[test]
fn each_step_overlays_what_it_matched_touched_and_swiped() {
    let rect = |x: i32| json!({ "x": x, "y": 0, "width": 10, "height": 10 });
    let pt = |x: i32, y: i32| json!({ "x": x, "y": y });
    let sub = |s: Value| json!({ "Substep": s });
    let Some(s) = summarize(&[
        (PHONE, flow_started(Some(1))),
        (
            PHONE,
            json!({ "TraceCaptured": { "after_step": null, "screenshot_path": "/r/t/000.png", "tree_path": "/r/t/000.json", "screen": { "x": 0, "y": 0, "width": 402, "height": 874 } } }),
        ),
        (PHONE, step_started(1)),
        (
            PHONE,
            sub(
                json!({ "ElementResolved": { "selector": "s", "bounds": rect(1), "tap_point": pt(6, 5) } }),
            ),
        ),
        (
            PHONE,
            sub(
                json!({ "AmbiguousMatch": { "count": 2, "picked": "a", "others": ["b"], "other_bounds": [rect(2)] } }),
            ),
        ),
        (
            PHONE,
            sub(json!({ "Tap": { "point": pt(6, 5), "element_bounds": rect(1) } })),
        ),
        (PHONE, step_finished(1, json!("Success"), None)),
        // An assertion matches but touches nothing.
        (PHONE, step_started(2)),
        (
            PHONE,
            sub(
                json!({ "ElementResolved": { "selector": "s", "bounds": rect(3), "tap_point": pt(8, 5) } }),
            ),
        ),
        (PHONE, step_finished(2, json!("Success"), None)),
        (PHONE, step_started(3)),
        (
            PHONE,
            sub(
                json!({ "ScrollAttempt": { "attempt": 1, "direction": "down", "strategy_index": 0, "container": false, "from": pt(0, 9), "to": pt(0, 1), "result": "PageScrolled", "tree_stats": {} } }),
            ),
        ),
        (
            PHONE,
            sub(
                json!({ "ScrollAttempt": { "attempt": 2, "direction": "down", "strategy_index": 0, "container": false, "from": pt(1, 9), "to": pt(1, 1), "result": "PageScrolled", "tree_stats": {} } }),
            ),
        ),
        // Found and tapped on the scrolled screen, which no frame shows.
        (
            PHONE,
            sub(
                json!({ "ElementResolved": { "selector": "s", "bounds": rect(5), "tap_point": pt(9, 5) } }),
            ),
        ),
        (
            PHONE,
            sub(json!({ "Tap": { "point": pt(9, 5), "element_bounds": rect(5) } })),
        ),
        (PHONE, step_finished(3, json!("Success"), None)),
        (PHONE, step_started(4)),
        (
            PHONE,
            sub(
                json!({ "Pinch": { "center": pt(5, 5), "scale": 1.5, "element_bounds": rect(4) } }),
            ),
        ),
        (
            PHONE,
            sub(
                json!({ "Swipe": { "from": pt(0, 0), "to": pt(2, 2), "duration_ms": null, "path": [pt(0, 0), pt(1, 1), pt(2, 2)] } }),
            ),
        ),
        (PHONE, step_finished(4, json!("Success"), None)),
    ]) else {
        return;
    };
    let lane = &s["runs"][0]["lanes"][0];
    assert_eq!(lane["screen"]["width"], 402);
    assert_eq!(
        lane["overlays"],
        json!([
            [1, [
                { "shape": "match", "rect": rect(1) },
                { "shape": "other", "rect": rect(2) },
                { "shape": "touch", "at": pt(6, 5) },
            ]],
            [2, [{ "shape": "match", "rect": rect(3) }]],
            [3, [
                { "shape": "path", "points": [pt(0, 9), pt(0, 1)], "label": "1", "faded": true },
                { "shape": "path", "points": [pt(1, 9), pt(1, 1)], "label": "2", "faded": false },
            ]],
            [4, [
                { "shape": "match", "rect": rect(4) },
                { "shape": "pinch", "center": pt(5, 5), "scale": 1.5 },
                { "shape": "path", "points": [pt(0, 0), pt(1, 1), pt(2, 2)] },
            ]],
        ])
    );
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
    assert_eq!(
        s["runs"][0]["failure"],
        json!({ "step": null, "code": "DeviceNotFound", "message": "no device fits" })
    );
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
fn a_run_is_titled_by_its_flows_names() {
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
    assert_eq!(suite["title"], "Login, Checkout");
    let more = summarize(&[planned(&[
        "#1 Login: android/v36/phone apps=[app]",
        "#2 Checkout: android/v36/phone apps=[app]",
        "#3 Search: android/v36/phone apps=[app]",
        "#4 Logout: android/v36/phone apps=[app]",
    ])])
    .expect("node");
    assert_eq!(more["title"], "Login, Checkout and 2 more");
    assert_eq!(more["runs"][0]["target"], "android/v36/phone");
    let session = summarize(&[(PHONE, step_started(1))]).expect("node");
    assert_eq!(session["title"], "Session");
}

#[test]
fn a_planned_run_knows_its_flow_before_it_starts() {
    let Some(s) = summarize(&[(
        "suite",
        json!({ "SuitePlanned": {
            "flow_runs": ["#1 Login: android/v36/phone apps=[app]", "#2 Login: android/v36/phone apps=[app]"],
            "install_entries": [],
            "device_availability": [],
            "flows": [{ "name": "login.test", "repeat": 0 }, { "name": "login.test", "repeat": 1 }],
        } }),
    )]) else {
        return;
    };
    assert_eq!(s["runs"][1]["status"], "planned");
    assert_eq!(s["runs"][1]["flow"], "login.test");
    assert_eq!(s["runs"][1]["repeat"], 1);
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

fn block_started(name: &str) -> Value {
    json!({ "BlockStarted": { "block_name": name, "block_index": 0, "iteration": 0 } })
}

fn a11y_audit(issues: usize, screenshot: Option<&str>) -> Value {
    let issue =
        json!({ "check_id": "touch_target_too_small", "severity": "warning", "message": "small" });
    json!({ "A11yAudit": { "audit": { "label": "b", "issues": vec![issue; issues], "screenshot_path": screenshot } } })
}

#[test]
fn each_accessibility_audit_keeps_its_numbered_issues_and_marked_screenshot() {
    let Some(s) = summarize(&[
        (PHONE, flow_started(Some(1))),
        (PHONE, block_started("login")),
        (PHONE, a11y_audit(2, Some("/r/s/1_login_0_a11y.png"))),
        (PHONE, block_started("verify")),
        (PHONE, a11y_audit(1, None)),
    ]) else {
        return;
    };
    assert_eq!(
        s["runs"][0]["lanes"][0]["a11y"],
        json!([
            { "block": "login", "issues": [1, 2], "shot": "/r/s/1_login_0_a11y.png" },
            { "block": "verify", "issues": [1], "shot": null },
        ]),
        "each audit's issues SHALL be numbered from 1, as its screenshot marks them"
    );
}

#[test]
fn a_block_is_placed_within_its_flow_and_a_step_within_its_block() {
    // (seconds since 0, event): a 10 s flow whose block runs from 2 s to
    // 7 s, with a 1 s step a second into the block, and one still running.
    let at = |secs: f64, kind: Value| {
        json!({ "seq": 1, "device_id": PHONE, "wall_time_unix_nanos": (secs * 1e9) as u64 + 1_000_000_000_000, "kind": kind })
            .to_string()
    };
    let mut lines = vec![
        at(0.0, flow_started(Some(1))),
        at(2.0, block_started("login")),
        at(3.0, step_started(1)),
        at(4.0, step_finished(1, json!("Success"), None)),
        at(4.0, step_started(2)),
        at(4.5, step_finished(2, json!("Success"), None)),
        at(
            7.0,
            json!({ "BlockFinished": { "block_name": "login", "block_index": 0, "iteration": 0, "recording_path": null } }),
        ),
        at(10.0, flow_finished(true)),
    ];
    let Some(done) = summarize_log(&lines.join("\n")) else {
        return;
    };
    assert_eq!(
        done["runs"][0]["lanes"][0]["timeline"],
        json!([{
            "block": "login",
            "span": { "offset": 0.2, "width": 0.5 },
            "steps": [{ "offset": 0.2, "width": 0.2 }, { "offset": 0.4, "width": 0.1 }],
        }])
    );

    // Live: nothing after the second step started at 4 s, so the block and
    // the step reach the latest event, and the flow does too.
    lines.truncate(5);
    let live = summarize_log(&lines.join("\n")).expect("node");
    assert_eq!(
        live["runs"][0]["lanes"][0]["timeline"],
        json!([{
            "block": "login",
            "span": { "offset": 0.5, "width": 0.5 },
            "steps": [{ "offset": 0.5, "width": 0.5 }, { "offset": 1, "width": 0 }],
        }]),
        "an end not reached yet SHALL be the latest event"
    );
}

#[test]
fn each_substep_belongs_to_its_devices_step_started_last_and_reads_as_the_cli_words_it() {
    let substep = |kind: Value| json!({ "Substep": kind });
    let mut slow = step_finished(2, json!("Success"), None);
    slow["StepFinished"]["duration_ms"] = json!(6000);
    slow["StepFinished"]["retry_count"] = json!(1);
    let Some(summary) = summarize(&[
        (PHONE, flow_started(Some(1))),
        (PHONE, step_started(1)),
        (
            PHONE,
            substep(
                json!({ "ElementResolved": { "selector": "OK", "bounds": { "x": 1, "y": 2, "width": 3, "height": 4 }, "tap_point": { "x": 2, "y": 4 } } }),
            ),
        ),
        (
            PHONE,
            substep(json!({ "Tap": { "point": { "x": 2, "y": 4 }, "element_bounds": null } })),
        ),
        (PHONE, step_finished(1, json!("Success"), None)),
        // A settle reported after its step ended stays with it.
        (
            PHONE,
            substep(
                json!({ "PostSettle": { "action": "tap", "duration_ms": 120, "stable": true } }),
            ),
        ),
        (PHONE, step_started(2)),
        (
            PHONE,
            substep(
                json!({ "CompanionRestarted": { "attempt": 1, "max": 3, "reconnect_ms": 1500 } }),
            ),
        ),
        (
            PHONE,
            substep(
                json!({ "ScrollAttempt": { "attempt": 1, "direction": "Down", "strategy_index": 0, "container": false, "from": { "x": 5, "y": 90 }, "to": { "x": 5, "y": 10 }, "result": { "Stall": { "count": 1, "max": 3 } }, "tree_stats": { "fetches": 2, "min_nodes": 10, "max_nodes": 12 } } }),
            ),
        ),
        (PHONE, slow),
        (PHONE, step_started(3)),
        (PHONE, step_finished(3, json!("Success"), None)),
    ]) else {
        return;
    };
    assert_eq!(
        summary["runs"][0]["lanes"][0]["details"],
        json!([
            [
                1,
                [],
                [
                    "element_resolved \"OK\" bounds=(1,2,3,4) tap=(2,4)",
                    "tap (2,4)",
                    "post_settle tap 120ms (stable)",
                ]
            ],
            [
                2,
                ["RETRY 1", "SLOW", "companion restart 1.5s"],
                [
                    "[recovered] companion restart 1/3 (reconnect 1500ms)",
                    "[scroll] ↓ preset 1 (5,90)→(5,10) → stall 1/3 {2 trees, 10~12 nodes}",
                ]
            ],
        ]),
        "a step with neither substeps nor tags has no details"
    );
}

const CHECKOUT: &str = r#"
[flow]
name = "Check out"

[[data]]
term = "lamp"
[[data]]
term = "desk"

[[block]]
name = "launch"
[[block]]
name = "sign_in"
[[block.branch]]
if_visible = "Welcome tour"
goto = "skip_tour"
[[block.branch]]
goto = "browse"
[[block]]
name = "skip_tour"
next = "browse"
[[block]]
name = "browse"
for_each = "data"
[[block]]
name = "apple_pay"
where = { os = "ios" }
[[block]]
name = "done"
"#;

fn block_at(name: &str, index: u64, iteration: u64) -> Value {
    json!({ "BlockStarted": { "block_name": name, "block_index": index, "iteration": iteration } })
}

fn branch_taken(block: &str, taken: Value, goto: &str) -> Value {
    json!({ "BranchTaken": { "block_name": block, "iteration": 0, "taken": taken, "goto": goto, "waited_ms": 5 } })
}

#[test]
fn each_device_follows_its_own_path_through_the_flows_chart() {
    let chart = golem_orchestrator::viewer::flow::chart(CHECKOUT).expect("chart");
    let edge = |from: &str, kind: &str| {
        chart
            .edges
            .iter()
            .position(|e| {
                let id = match e.from {
                    golem_orchestrator::viewer::flow::Node::Block(i) => format!("b{i}"),
                    golem_orchestrator::viewer::flow::Node::Branch(i) => format!("d{i}"),
                };
                let k = serde_json::to_value(e).expect("edge")["kind"].clone();
                id == from && k == kind
            })
            .expect("edge")
    };
    let log: String = [
        (PHONE, flow_started(Some(1))),
        (TABLET, flow_started(Some(1))),
        (PHONE, block_at("launch", 0, 0)),
        (TABLET, block_at("launch", 0, 0)),
        (PHONE, block_at("sign_in", 1, 0)),
        (TABLET, block_at("sign_in", 1, 0)),
        (
            PHONE,
            branch_taken("sign_in", json!({ "by": "else" }), "browse"),
        ),
        (
            TABLET,
            branch_taken(
                "sign_in",
                json!({ "by": "arm", "index": 0, "condition": "if_visible \"Welcome tour\"" }),
                "skip_tour",
            ),
        ),
        (PHONE, block_at("browse", 3, 0)),
        (TABLET, block_at("skip_tour", 2, 0)),
        (PHONE, block_at("browse", 3, 1)),
        (PHONE, block_at("done", 5, 0)),
        (PHONE, flow_finished(true)),
    ]
    .iter()
    .enumerate()
    .map(|(i, (device, kind))| {
        json!({ "seq": i + 1, "device_id": device, "wall_time_unix_nanos": 0, "kind": kind })
            .to_string()
            + "\n"
    })
    .collect();
    let input = json!({ "log": log, "chart": chart }).to_string();
    let Some(paths) = node("flow_path.mjs", &input) else {
        return;
    };
    assert_eq!(
        paths[0],
        json!({
            "device": PHONE,
            "blocks": { "0": "passed", "1": "passed", "3": "passed", "4": "skipped", "5": "passed" },
            "edges": [
                edge("b0", "fall"),
                edge("b1", "decide"),
                edge("d1", "else"),
                edge("b3", "fall"),
                edge("b4", "fall"),
                edge("b5", "fall"),
            ],
        }),
        "the else arm, the data rows in one block, past apple_pay's where, to the end"
    );
    assert_eq!(
        paths[1],
        json!({
            "device": TABLET,
            "blocks": { "0": "passed", "1": "passed", "2": "running" },
            "edges": [edge("b0", "fall"), edge("b1", "decide"), edge("d1", "arm")],
        }),
        "the arm that matched, and the block it is in now"
    );
}

#[test]
fn a_running_block_lists_the_steps_it_has_still_to_run() {
    let chart = golem_orchestrator::viewer::flow::chart(
        r#"
[flow]
name = "Three"
[[block]]
name = "b"
steps = [
  { action = "tap", on_text = "A" },
  { action = "swipe", direction = "up" },
  { action = "assert_visible", on_text = "C" },
]
"#,
    )
    .expect("chart");
    let started = |i: u64, n: u64| json!({ "StepStarted": { "global_step_index": i, "block_name": "b", "step_index_in_block": n, "action": "tap", "selector_label": null } });
    let log: String = [
        flow_started(Some(1)),
        block_at("b", 0, 0),
        started(1, 0),
        step_finished(1, json!("Success"), None),
        started(2, 1),
    ]
    .iter()
    .enumerate()
    .map(|(i, kind)| {
        json!({ "seq": i + 1, "device_id": PHONE, "wall_time_unix_nanos": 0, "kind": kind })
            .to_string()
            + "\n"
    })
    .collect();
    let input = json!({ "log": log, "chart": chart }).to_string();
    let Some(paths) = node("flow_path.mjs", &input) else {
        return;
    };
    assert_eq!(paths[0]["pending"], json!(["assert_visible"]));
}

#[test]
fn a_branch_that_loops_back_into_its_own_block_is_a_path_taken() {
    let chart = golem_orchestrator::viewer::flow::chart(
        r#"
[flow]
name = "Loop"
[[block]]
name = "count"
[[block.branch]]
if_var = "_loop"
gte = 1
goto = "done"
[[block.branch]]
goto = "count"
[[block]]
name = "done"
"#,
    )
    .expect("chart");
    let log: String = [
        flow_started(Some(1)),
        block_at("count", 0, 0),
        json!({ "BranchTaken": { "block_name": "count", "iteration": 0, "taken": { "by": "else" }, "goto": "count", "waited_ms": 0 } }),
        block_at("count", 0, 1),
        json!({ "BranchTaken": { "block_name": "count", "iteration": 1, "taken": { "by": "arm", "index": 0, "condition": "if_var _loop gte 1" }, "goto": "done", "waited_ms": 0 } }),
        block_at("done", 1, 0),
        flow_finished(true),
    ]
    .iter()
    .enumerate()
    .map(|(i, kind)| {
        json!({ "seq": i + 1, "device_id": PHONE, "wall_time_unix_nanos": 0, "kind": kind })
            .to_string()
            + "\n"
    })
    .collect();
    let input = json!({ "log": log, "chart": chart }).to_string();
    let Some(paths) = node("flow_path.mjs", &input) else {
        return;
    };
    // b0→d0 decide, d0 arm 0 → b1, d0 else → b0, b1 → end.
    assert_eq!(paths[0]["edges"], json!([0, 1, 2, 3]), "{paths}");
}

#[test]
fn a_child_flows_blocks_stay_off_the_chart_and_its_run_flow_block_runs_in_their_stead() {
    let chart = golem_orchestrator::viewer::flow::chart(
        r#"
[flow]
name = "Parent"
[[block]]
name = "open"
[[block]]
name = "log_in"
run_flow = "login.test.toml"
[[block]]
name = "check"
"#,
    )
    .expect("chart");
    let lane_log = |events: &[Value]| -> String {
        events
            .iter()
            .enumerate()
            .map(|(i, kind)| {
                json!({ "seq": i + 1, "device_id": PHONE, "wall_time_unix_nanos": 0, "kind": kind })
                    .to_string()
                    + "\n"
            })
            .collect()
    };
    let inside = [
        flow_started(Some(1)),
        block_at("open", 0, 0),
        // The child's blocks, numbered in its own file.
        block_at("type_email", 0, 0),
        block_at("submit", 1, 0),
    ];
    let input = json!({ "log": lane_log(&inside), "chart": chart }).to_string();
    let Some(paths) = node("flow_path.mjs", &input) else {
        return;
    };
    assert_eq!(
        paths[0],
        json!({ "device": PHONE, "blocks": { "0": "passed", "1": "running" }, "edges": [0] }),
        "while its child flow runs, the run_flow block is the one running"
    );

    let mut done = inside.to_vec();
    done.extend([block_at("check", 2, 0), flow_finished(true)]);
    let input = json!({ "log": lane_log(&done), "chart": chart }).to_string();
    let paths = node("flow_path.mjs", &input).expect("node");
    assert_eq!(
        paths[0],
        json!({
            "device": PHONE,
            "blocks": { "0": "passed", "1": "passed", "2": "passed" },
            "edges": [0, 1, 2],
        })
    );
}
