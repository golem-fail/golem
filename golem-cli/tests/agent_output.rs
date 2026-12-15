//! Integration: `golem run` without `--output` prints toon when a coding
//! agent runs it, says why, and keeps toon in the rerun command.

mod common;

use common::{run_stub_opts, StubOpts};

const NOTE: &str = "output: toon (AI_AGENT is set); --output human for the console view";

fn run(extra_args: &[&str], agent_marker: Option<&'static str>) -> common::RunResult {
    run_stub_opts(
        "fail_on_runs = [1]",
        extra_args,
        StubOpts {
            agent_marker,
            ..StubOpts::default()
        },
    )
}

#[test]
fn an_agent_gets_toon_with_a_rerun_that_keeps_it() {
    let r = run(&[], Some("AI_AGENT"));
    assert_eq!(r.code, 1, "stderr={}", r.stderr);
    assert!(r.stdout.starts_with("# F=flow-run"), "stdout={}", r.stdout);
    assert_eq!(
        r.stderr.matches(NOTE).count(),
        1,
        "the switch SHALL be said once; stderr={}",
        r.stderr
    );
    let rerun = r
        .stdout
        .lines()
        .find_map(|l| l.strip_prefix(" rerun "))
        .expect("a failed flow SHALL name its rerun in toon");
    assert!(
        rerun.starts_with("golem run fixture.test.toml") && rerun.ends_with("--output toon"),
        "{rerun}"
    );
}

#[test]
fn a_person_gets_the_human_view_and_no_note() {
    let r = run(&[], None);
    assert_eq!(r.code, 1, "stderr={}", r.stderr);
    assert!(r.stdout.is_empty(), "stdout={}", r.stdout);
    assert!(!r.stderr.contains("output: toon"), "stderr={}", r.stderr);
    assert!(r.stderr.contains("rerun failed"), "stderr={}", r.stderr);
}

#[test]
fn output_wins_over_an_agent_marker() {
    let r = run(&["--output", "human"], Some("AI_AGENT"));
    assert!(r.stdout.is_empty(), "stdout={}", r.stdout);
    assert!(!r.stderr.contains("output: toon"), "stderr={}", r.stderr);
}

#[test]
fn a_persons_ide_terminal_marker_keeps_the_human_view() {
    let r = run(&[], Some("CLAUDECODE"));
    assert!(r.stdout.is_empty(), "stdout={}", r.stdout);
    assert!(!r.stderr.contains("output: toon"), "stderr={}", r.stderr);
}
