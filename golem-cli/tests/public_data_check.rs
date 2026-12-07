//! Runs the public-data check's own suite (`scripts/tests/public-data-check.test.sh`)
//! so `cargo t` covers the logic behind a required status check and the
//! pre-push hook. A gap lets a private domain or address into the public
//! history; a false positive blocks every PR.

use std::path::PathBuf;
use std::process::Command;

#[test]
fn public_data_check_flags_private_domains_and_addresses_only() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("golem-cli has a parent directory")
        .to_path_buf();
    let harness = repo_root.join("scripts/tests/public-data-check.test.sh");

    let out = Command::new("bash")
        .arg(&harness)
        .current_dir(&repo_root)
        .output()
        .expect("the public-data-check harness SHALL be runnable");

    assert!(
        out.status.success(),
        "public-data-check.test.sh failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}
