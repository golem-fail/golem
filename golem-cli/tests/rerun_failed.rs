//! Integration: a failed flow's `rerun` command in `results.json`, and the
//! same command printed after the summary, repeats that flow.

mod common;

use common::{read_results_json, run_stub};

/// Split a command the way a POSIX shell would for the quoting
/// `rerun_command` emits: single quotes and backslash escapes.
fn shell_split(cmd: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    word.push(q);
                }
            }
            '\\' => {
                in_word = true;
                if let Some(n) = chars.next() {
                    word.push(n);
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

#[test]
fn a_failed_flow_s_rerun_command_repeats_it_with_the_same_seed() {
    let first = run_stub("fail_on_runs = [1]", &["--var", "GREETING=it's here"]);
    assert_eq!(first.code, 1, "stderr={}", first.stderr);
    let v = read_results_json(&first, "");
    let flow = &v["flows"][0];
    let cmd = flow["rerun"]
        .as_str()
        .expect("a failed flow SHALL carry a rerun command");
    assert!(
        first.stderr.contains(cmd),
        "the summary SHALL print the same command; stderr={}",
        first.stderr
    );

    let words = shell_split(cmd);
    assert_eq!(words[..3], ["golem", "run", "fixture.test.toml"], "{cmd}");
    assert!(
        words
            .windows(2)
            .any(|w| w == ["--var", "GREETING=it's here"]),
        "the run's --var SHALL survive quoting; {cmd}"
    );
    // The harness names the flow and the platform itself.
    let mut rest: Vec<&str> = Vec::new();
    let mut it = words[3..].iter();
    while let Some(w) = it.next() {
        if w == "--platform" {
            it.next();
        } else {
            rest.push(w);
        }
    }

    let second = run_stub("", &rest);
    let v2 = read_results_json(&second, "");
    assert_eq!(
        v2["flows"][0]["seed"], flow["seed"],
        "the rerun SHALL use the failed run's seed"
    );
    assert_eq!(second.code, 0, "stderr={}", second.stderr);
    assert!(
        v2["flows"][0].get("rerun").is_none(),
        "a passing flow SHALL carry no rerun command"
    );
    assert!(
        !second.stderr.contains("rerun failed"),
        "a run with no failures SHALL print no rerun block"
    );
}
