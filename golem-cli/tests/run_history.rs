//! Each `golem run` keeps its results in its own folder under
//! `.golem/results/`, and `[results]` in the user config prunes old ones.
//!
//! nextest-SLOW by nature: each case drives full runs.

mod common;

use common::{run_dir, run_stub, run_stub_opts, RunResult, StubOpts};

fn again(prev: RunResult, args: &[&str]) -> RunResult {
    run_stub_opts(
        "",
        args,
        StubOpts {
            again: Some(prev),
            ..StubOpts::default()
        },
    )
}

fn runs(res: &RunResult) -> Vec<std::path::PathBuf> {
    golem_report::history::list_runs(&res.dir.join(".golem/results"))
        .expect("list runs")
        .into_iter()
        .map(|r| r.path)
        .collect()
}

fn set_user_config(res: &RunResult, toml: &str) {
    std::fs::write(res.dir.join(".golem/config.toml"), toml).expect("write config");
}

#[test]
fn each_run_keeps_its_results_in_its_own_folder() {
    let first = run_stub("", &[]);
    assert_eq!(first.code, 0, "stderr: {}", first.stderr);
    let first_dir = run_dir(&first);
    let second = again(first, &[]);
    assert_eq!(second.code, 0, "stderr: {}", second.stderr);

    let runs = runs(&second);
    assert_eq!(runs.len(), 2, "runs: {runs:?}");
    assert_eq!(runs[1], first_dir, "the newer run lists first");
    for run in &runs {
        assert!(run.join("results.json").is_file(), "{}", run.display());
        assert!(
            !golem_report::history::is_running(run),
            "a finished run is not in progress"
        );
    }
    let name = runs[0]
        .file_name()
        .expect("name")
        .to_string_lossy()
        .into_owned();
    assert!(
        second.stderr.contains(&format!(".golem/results/{name}/")),
        "the Results line SHALL name the run's folder; stderr: {}",
        second.stderr
    );
}

#[test]
fn keep_prunes_the_older_runs_but_never_an_output_dir() {
    let first = run_stub("", &[]);
    let first_dir = run_dir(&first);
    let custom = again(first, &["--output-dir", "custom"]);
    assert_eq!(custom.code, 0, "stderr: {}", custom.stderr);
    assert!(custom.dir.join("custom/results.json").is_file());

    set_user_config(&custom, "[results]\nkeep = 1\n");
    let last = again(custom, &[]);
    assert_eq!(last.code, 0, "stderr: {}", last.stderr);

    let runs = runs(&last);
    assert_eq!(runs.len(), 1, "keep = 1 SHALL leave one run: {runs:?}");
    assert_ne!(runs[0], first_dir, "the oldest run goes first");
    assert!(
        last.dir.join("custom/results.json").is_file(),
        "--output-dir is never pruned"
    );
}

#[test]
fn a_bad_results_setting_fails_the_run_before_it_starts() {
    let first = run_stub("", &[]);
    set_user_config(&first, "[results]\nmax_age = \"forever\"\n");
    let bad = again(first, &[]);
    assert_ne!(bad.code, 0);
    assert!(bad.stderr.contains("max_age"), "stderr: {}", bad.stderr);
    assert_eq!(
        runs(&bad).len(),
        1,
        "no run folder for a run that never started"
    );
}

fn viewer_index(res: &RunResult) -> golem_report::run_index::Index {
    golem_report::run_index::Index::load(&res.dir.join(".golem/golem.viewer.json"))
}

fn token_of(dir: &std::path::Path) -> String {
    std::fs::read_to_string(dir.join(golem_report::run_index::TOKEN_FILE))
        .unwrap_or_else(|e| panic!("read the token in {}: {e}", dir.display()))
        .trim_end()
        .to_string()
}

#[test]
fn each_run_holds_its_token_and_the_daemon_indexes_its_folder() {
    let first = run_stub("", &[]);
    assert_eq!(first.code, 0, "stderr: {}", first.stderr);
    let dir = run_dir(&first);
    let token = token_of(&dir);
    assert_eq!(
        dir.file_name().and_then(|n| n.to_str()),
        Some(token.as_str()),
        "a history run's token SHALL be its folder name"
    );
    assert_eq!(
        viewer_index(&first).folder_of(&token),
        Some(std::fs::canonicalize(&dir).expect("canonical").as_path())
    );

    let custom = again(first, &["--output-dir", "custom"]);
    assert_eq!(custom.code, 0, "stderr: {}", custom.stderr);
    let out = custom.dir.join("custom");
    let first_custom = token_of(&out);
    assert!(golem_report::history::is_token(&first_custom));

    let second = again(custom, &["--output-dir", "custom"]);
    assert_eq!(second.code, 0, "stderr: {}", second.stderr);
    let second_custom = token_of(&second.dir.join("custom"));
    assert_ne!(first_custom, second_custom);
    let index = viewer_index(&second);
    assert_eq!(
        index.folder_of(&first_custom),
        None,
        "a second run in one --output-dir SHALL replace the first's entry"
    );
    assert!(index.folder_of(&second_custom).is_some());
    assert!(
        index.folder_of(&token).is_some(),
        "the history run SHALL keep its entry"
    );
}
