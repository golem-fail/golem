//! Integration: `golem check`'s exit codes, which CI keys on. The findings
//! themselves are covered by unit tests in `golem-orchestrator/src/check.rs`
//! and `golem-cli/src/check_cmd.rs`.

use std::path::Path;
use std::process::{Command, Output};

const CLEAN: &str = r#"
[flow]
name = "clean"

[[block]]
name = "main"
steps = [{ action = "hide_keyboard" }]
"#;

fn check(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_golem"))
        .arg("check")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("golem SHALL run")
}

fn code(out: &Output) -> i32 {
    out.status.code().expect("an exit code")
}

fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().expect("tempdir");
    // Its own golem.toml, so the check doesn't climb into a parent project.
    std::fs::write(tmp.path().join("golem.toml"), "").expect("golem.toml");
    for (name, text) in files {
        std::fs::write(tmp.path().join(name), text).expect("write");
    }
    tmp
}

#[test]
fn a_clean_suite_exits_zero() {
    let tmp = project(&[("a.test.toml", CLEAN)]);
    let out = check(tmp.path(), &[]);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn a_broken_flow_exits_one_and_names_its_file() {
    let tmp = project(&[("a.test.toml", CLEAN), ("b.test.toml", "[flow\n")]);
    let out = check(tmp.path(), &["--output", "github"]);
    assert_eq!(code(&out), 1);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.starts_with("::error file=b.test.toml,line=1,col=6::"),
        "{stdout}"
    );
}

#[test]
fn warnings_exit_one_only_with_deny_warnings() {
    let tmp = project(&[(
        "a.test.toml",
        &CLEAN.replace("name = \"clean\"", "name = \"clean\"\nseed = 1"),
    )]);
    assert_eq!(code(&check(tmp.path(), &[])), 0);
    assert_eq!(code(&check(tmp.path(), &["--deny-warnings"])), 1);
}

#[test]
fn a_selection_with_no_flows_has_its_own_exit_code() {
    let tmp = project(&[("a.test.toml", CLEAN)]);
    let out = check(tmp.path(), &["--tag", "nothing-has-this"]);
    assert_eq!(code(&out), 3, "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn json_output_is_on_stdout() {
    let tmp = project(&[("a.test.toml", CLEAN)]);
    let out = check(tmp.path(), &["--output", "json"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout SHALL be JSON");
    assert_eq!(v["flows"][0], "a.test.toml");
    assert_eq!(v["errors"], 0);
}
