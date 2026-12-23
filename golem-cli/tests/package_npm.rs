//! Runs the npm packaging suite (`scripts/tests/package-npm.test.sh`) so
//! `cargo t` covers the packager and launcher, which otherwise first run in the
//! Release workflow, after the tag.

use std::path::PathBuf;
use std::process::Command;

#[test]
fn npm_packages_carry_a_runnable_binary_per_platform() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("golem-cli has a parent directory")
        .to_path_buf();
    let harness = repo_root.join("scripts/tests/package-npm.test.sh");

    let out = Command::new("bash")
        .arg(&harness)
        .current_dir(&repo_root)
        .output()
        .expect("the package-npm harness SHALL be runnable");

    assert!(
        out.status.success(),
        "package-npm.test.sh failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}
