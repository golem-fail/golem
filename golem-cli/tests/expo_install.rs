//! Runs the rendered Expo install script in EAS mode against stubbed `eas`,
//! `curl`, `git`, `xcrun` and `adb`, so the choice between reusing a
//! matching EAS build and starting one is covered by `cargo t` with no Expo
//! account. The script reads `eas`'s JSON with Node, which every Expo
//! project has; without `node` on PATH the tests skip.
//!
//! One project and one set of stubs serve every case, with the behaviour
//! picked through env vars: a freshly written executable costs ~350ms of exec
//! overhead on macOS.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use golem_cli::scaffold::{render_install_script, InstallFramework};
use tempfile::TempDir;

struct Fixture {
    _tmp: TempDir,
    root: PathBuf,
    script: PathBuf,
}

struct Outcome {
    ok: bool,
    stderr: String,
    /// Every stub call, in order, one per line.
    log: String,
}

fn write_exe(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, body).expect("write stub");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod");
}

fn have_node() -> bool {
    Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// A build as `eas build:list --json` and `eas build --json` print it.
fn build(url: &str, simulator: bool) -> String {
    format!(
        r#"{{"id":"b1","status":"FINISHED","platform":"IOS","isForIosSimulator":{simulator},"artifacts":{{"buildUrl":"{url}","applicationArchiveUrl":"{url}"}}}}"#
    )
}

fn fixture() -> Fixture {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path().to_path_buf();
    let bin = root.join("bin");

    // One stub for every tool, linked under each name: macOS checks each
    // newly written executable on its first run, ~350ms apiece.
    // `eas build:list` prints FAKE_LIST only when its flags contain
    // FAKE_LIST_WHEN, as EAS filters on the server. `curl` downloads a
    // simulator tarball of App.app for a `sim` URL, an empty file otherwise.
    write_exe(
        &bin.join("stub"),
        r#"#!/usr/bin/env bash
case "${0##*/}" in
  eas)
    echo "eas $*" >> "$REC"
    case "$1" in
      whoami) [[ "${FAKE_LOGGED_IN:-yes}" == yes ]] ;;
      fingerprint:generate) echo '{"hash":"fp-123","sources":[]}' ;;
      build:list)
        if [[ "$*" == *"${FAKE_LIST_WHEN:-}"* ]]; then echo "${FAKE_LIST:-[]}"; else echo "[]"; fi ;;
      build) echo "${FAKE_BUILD:-[]}" ;;
      env:exec) bash -c "$3" ;;
    esac ;;
  npx)
    echo "npx $* [APP_VARIANT=${APP_VARIANT:-} EAS_BUILD_PROFILE=${EAS_BUILD_PROFILE:-}]" >> "$REC"
    case "$1 $2" in
      "expo export")
        out="${@: -1}"; mkdir -p "$out/_expo"
        echo '{"version":0,"fileMetadata":{}}' > "$out/metadata.json" ;;
      "expo-updates runtimeversion:resolve")
        echo "some log line"
        echo "{\"runtimeVersion\":\"rv-${APP_VARIANT:-none}\"}" ;;
      "expo config")
        if [[ -n "${FAKE_CONFIG_NOISE:-}" ]]; then echo "$FAKE_CONFIG_NOISE"; fi
        rv='{"policy":"fingerprint"}'
        if [[ -n "${FAKE_RUNTIME_VERSION:-}" ]]; then rv="$FAKE_RUNTIME_VERSION"; fi
        echo "{\"name\":\"app\",\"variant\":\"${APP_VARIANT:-}\",\"runtimeVersion\":$rv}" ;;
    esac ;;
  git)
    case "$1" in
      rev-parse) echo "abc123" ;;
      status) printf '%s' "${FAKE_DIRTY:-}" ;;
    esac ;;
  curl)
    out=""; url=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        -o) out="$2"; shift ;;
        -*) ;;
        *) url="$1" ;;
      esac
      shift
    done
    echo "curl $url" >> "$REC"
    if [[ "$url" == *sim* ]]; then cp "$SIM_TGZ" "$out"; else : > "$out"; fi ;;
  adb) echo "adb $*" >> "$REC" ;;
  xcrun)
    case "$1 $2" in
      "simctl list") printf '{ "devices" : { "r" : [ { "udid" : "SIM" } ] } }\n' ;;
      "simctl install") echo "simctl install $3 $4" >> "$REC" ;;
      "devicectl --version") echo 1 ;;
      "devicectl device") echo "$*" >> "$REC" ;;
    esac ;;
esac
"#,
    );
    for tool in ["eas", "git", "curl", "adb", "xcrun", "npx"] {
        std::os::unix::fs::symlink("stub", bin.join(tool)).expect("link stub");
    }

    let staging = root.join("staging");
    fs::create_dir_all(staging.join("App.app")).expect("App.app");
    let status = Command::new("tar")
        .args(["-czf", "../sim.tgz", "App.app"])
        .current_dir(&staging)
        .status()
        .expect("tar");
    assert!(status.success());

    let script = root.join("install.sh");
    fs::write(
        &script,
        render_install_script(
            InstallFramework::Expo,
            &[
                ("EXPO_DIR", "."),
                ("PM_RUNNER", "npx expo"),
                ("PM_INSTALL", ""),
                ("IOS_SCHEME", ""),
            ],
        )
        .expect("render"),
    )
    .expect("write script");

    Fixture {
        _tmp: tmp,
        root,
        script,
    }
}

impl Fixture {
    fn run(&self, device: &str, env: &[(&str, &str)]) -> Outcome {
        self.run_mode(device, "", env)
    }

    /// `$4 = install-only`: reuse the build another device's pass made.
    fn run_install_only(&self, device: &str, env: &[(&str, &str)]) -> Outcome {
        self.run_mode(device, "install-only", env)
    }

    fn run_mode(&self, device: &str, mode: &str, env: &[(&str, &str)]) -> Outcome {
        let rec = self.root.join("rec.log");
        let _ = fs::remove_file(&rec);
        let platform = if device.starts_with("emulator") {
            "android"
        } else {
            "ios"
        };
        let path = format!(
            "{}:{}",
            self.root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut cmd = Command::new("bash");
        cmd.arg(&self.script)
            .args([platform, device, "com.example.app", mode])
            .current_dir(&self.root)
            .env("PATH", path)
            .env("REC", &rec)
            .env("SIM_TGZ", self.root.join("sim.tgz"))
            .env("EXPO_BUILD_MODE", "eas")
            .env("EXPO_TOKEN", "token");
        for k in [
            "EAS_MATCH",
            "EAS_PROFILE",
            "GOLEM_REBUILD",
            "GOLEM_UPDATES_DIR",
            "LOCAL_MATCH",
            "APP_VARIANT",
            "EAS_BUILD_PROFILE",
        ] {
            cmd.env_remove(k);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("bash runs");
        Outcome {
            ok: out.status.success(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            log: fs::read_to_string(&rec).unwrap_or_default(),
        }
    }
}

#[test]
fn eas_reuses_a_build_with_this_codes_fingerprint_and_starts_none() {
    if !have_node() {
        eprintln!("skipped: no node on PATH");
        return;
    }
    let fx = fixture();
    let list = format!("[{}]", build("https://x.test/sim.tar.gz", true));
    let o = fx.run(
        "SIM",
        &[
            ("EAS_MATCH", "fingerprint"),
            ("FAKE_LIST", &list),
            ("FAKE_LIST_WHEN", "--fingerprint-hash fp-123"),
        ],
    );
    assert!(o.ok, "{}", o.stderr);
    assert_eq!(
        o.log,
        "eas fingerprint:generate --platform ios --build-profile preview --json --non-interactive\n\
         eas build:list --platform ios --build-profile preview --status finished --simulator \
         --fingerprint-hash fp-123 --limit 10 --json --non-interactive\n\
         curl https://x.test/sim.tar.gz\n\
         simctl install SIM build/eas/ios-extract/App.app\n",
        "a matching build SHALL be downloaded and installed, with no `eas build`"
    );
}

#[test]
fn eas_with_no_matching_build_starts_one_and_installs_it() {
    if !have_node() {
        eprintln!("skipped: no node on PATH");
        return;
    }
    let fx = fixture();
    let made = format!("[{}]", build("https://x.test/new.apk", false));
    let o = fx.run("emulator-5554", &[("FAKE_BUILD", &made)]);
    assert!(o.ok, "{}", o.stderr);
    assert!(
        o.log.ends_with(
            "eas build --platform android --profile preview --non-interactive --wait --json\n\
             curl https://x.test/new.apk\n\
             adb -s emulator-5554 install -r build/eas/app-android.apk\n"
        ),
        "{}",
        o.log
    );

    let o = fx.run(
        "emulator-5554",
        &[("FAKE_BUILD", &made), ("GOLEM_REBUILD", "1")],
    );
    assert!(o.ok, "{}", o.stderr);
    assert!(
        o.log.starts_with("eas build --platform android"),
        "--rebuild SHALL skip the lookup, got:\n{}",
        o.log
    );
}

#[test]
fn eas_match_defaults_to_commit_and_latest_filters_on_nothing() {
    if !have_node() {
        eprintln!("skipped: no node on PATH");
        return;
    }
    let fx = fixture();
    let list = format!("[{}]", build("https://x.test/a.apk", false));

    let o = fx.run(
        "emulator-5554",
        &[
            ("FAKE_LIST", &list),
            ("FAKE_LIST_WHEN", "--git-commit-hash abc123"),
            ("FAKE_DIRTY", " M App.tsx"),
        ],
    );
    assert!(o.ok, "{}", o.stderr);
    assert!(o.log.contains("curl https://x.test/a.apk"), "{}", o.log);
    assert!(!o.log.contains("eas build "), "{}", o.log);
    assert!(
        o.stderr.contains("uncommitted changes"),
        "a dirty tree SHALL warn: {}",
        o.stderr
    );

    let o = fx.run(
        "emulator-5554",
        &[("EAS_MATCH", "latest"), ("FAKE_LIST", &list)],
    );
    assert!(o.ok, "{}", o.stderr);
    assert!(
        o.log.starts_with(
            "eas build:list --platform android --build-profile preview --status finished --limit 10"
        ),
        "latest SHALL compute nothing and filter on nothing, got:\n{}",
        o.log
    );

    let o = fx.run("emulator-5554", &[("EAS_MATCH", "newest")]);
    assert!(!o.ok);
    assert!(o.stderr.contains("unknown EAS_MATCH"), "{}", o.stderr);
}

#[test]
fn eas_on_a_simulator_needs_a_simulator_build() {
    if !have_node() {
        eprintln!("skipped: no node on PATH");
        return;
    }
    let fx = fixture();
    // A device build on the profile neither matches nor installs.
    let device_build = format!("[{}]", build("https://x.test/app.ipa", false));
    let o = fx.run(
        "SIM",
        &[("FAKE_LIST", &device_build), ("FAKE_BUILD", &device_build)],
    );
    assert!(!o.ok);
    assert!(
        o.stderr.contains("\"simulator\": true"),
        "the error SHALL name the eas.json setting: {}",
        o.stderr
    );
    assert!(!o.log.contains("curl"), "{}", o.log);

    // A phone takes the device build.
    let o = fx.run(
        "00008110-PHONE",
        &[("FAKE_LIST", &device_build), ("EAS_MATCH", "latest")],
    );
    assert!(o.ok, "{}", o.stderr);
    assert!(
        o.log.ends_with(
            "curl https://x.test/app.ipa\n\
             devicectl device install app --device 00008110-PHONE build/eas/app-ios.ipa\n"
        ),
        "{}",
        o.log
    );
}

#[test]
fn eas_needs_a_token_or_a_login() {
    let fx = fixture();
    let o = fx.run(
        "emulator-5554",
        &[("EXPO_TOKEN", ""), ("FAKE_LOGGED_IN", "no")],
    );
    assert!(!o.ok);
    assert!(o.stderr.contains("EXPO_TOKEN"), "{}", o.stderr);
    assert_eq!(o.log, "eas whoami\n", "nothing SHALL run after the check");
}

/// Runs the EAS branch with a matching build on the list, for the export
/// tests: they care about what happens after the install.
fn run_reusing(fx: &Fixture, env: &[(&str, &str)]) -> Outcome {
    let list = format!("[{}]", build("https://x.test/sim.tar.gz", true));
    let mut all = vec![("EAS_MATCH", "latest"), ("FAKE_LIST", list.as_str())];
    all.extend_from_slice(env);
    fx.run("SIM", &all)
}

#[test]
fn an_app_served_updates_gets_its_js_exported_with_the_eas_profiles_env() {
    if !have_node() {
        eprintln!("skipped: no node on PATH");
        return;
    }
    let fx = fixture();
    fs::write(
        fx.root.join("eas.json"),
        r#"{"build":{"preview":{"env":{"APP_VARIANT":"test"}}}}"#,
    )
    .expect("eas.json");
    let updates = fx.root.join("updates");
    let o = run_reusing(
        &fx,
        &[("GOLEM_UPDATES_DIR", updates.to_str().expect("utf8"))],
    );
    assert!(o.ok, "{}", o.stderr);

    let ios = updates.join("ios");
    assert!(ios.join("metadata.json").is_file(), "{}", o.log);
    assert_eq!(
        fs::read_to_string(ios.join("runtimeVersion")).expect("rv"),
        "rv-test\n",
        "the runtime version SHALL be resolved with the build's env"
    );
    let config = fs::read_to_string(ios.join("expoConfig.json")).expect("config");
    assert!(config.contains(r#""variant":"test""#), "{config}");
    assert!(
        o.log
            .contains("npx expo export --platform ios --clear --output-dir")
            && o.log
                .contains("[APP_VARIANT=test EAS_BUILD_PROFILE=preview]"),
        "{}",
        o.log
    );
    assert!(!updates.join("ios.next").exists());
}

#[test]
fn a_profile_naming_an_eas_environment_exports_inside_it() {
    if !have_node() {
        eprintln!("skipped: no node on PATH");
        return;
    }
    let fx = fixture();
    fs::write(
        fx.root.join("eas.json"),
        r#"{"build":{"preview":{"environment":"preview"}}}"#,
    )
    .expect("eas.json");
    let updates = fx.root.join("updates");
    let o = run_reusing(
        &fx,
        &[("GOLEM_UPDATES_DIR", updates.to_str().expect("utf8"))],
    );
    assert!(o.ok, "{}", o.stderr);
    assert!(
        o.log.contains("eas env:exec preview"),
        "EAS-hosted variables SHALL reach the export: {}",
        o.log
    );
    assert!(updates.join("ios/runtimeVersion").is_file());
}

#[test]
fn a_new_export_replaces_the_last_one() {
    if !have_node() {
        eprintln!("skipped: no node on PATH");
        return;
    }
    let fx = fixture();
    let updates = fx.root.join("updates");
    fs::create_dir_all(updates.join("ios")).expect("mkdir");
    fs::write(updates.join("ios/stale.js"), "old").expect("stale");
    let o = run_reusing(
        &fx,
        &[("GOLEM_UPDATES_DIR", updates.to_str().expect("utf8"))],
    );
    assert!(o.ok, "{}", o.stderr);
    assert!(updates.join("ios/metadata.json").is_file());
    assert!(!updates.join("ios/stale.js").exists());
}

#[test]
fn a_config_mixed_with_other_output_fails_and_keeps_the_last_export() {
    if !have_node() {
        eprintln!("skipped: no node on PATH");
        return;
    }
    let fx = fixture();
    let updates = fx.root.join("updates");
    fs::create_dir_all(updates.join("ios")).expect("mkdir");
    fs::write(updates.join("ios/metadata.json"), "last").expect("last");
    let o = run_reusing(
        &fx,
        &[
            ("GOLEM_UPDATES_DIR", updates.to_str().expect("utf8")),
            ("FAKE_CONFIG_NOISE", "Loaded the preview environment"),
        ],
    );
    assert!(!o.ok, "{}", o.log);
    assert!(o.stderr.contains("expoConfig.json"), "{}", o.stderr);
    assert_eq!(
        fs::read_to_string(updates.join("ios/metadata.json")).expect("kept"),
        "last"
    );
}

#[test]
fn without_updates_nothing_is_exported() {
    if !have_node() {
        eprintln!("skipped: no node on PATH");
        return;
    }
    let fx = fixture();
    let o = run_reusing(&fx, &[]);
    assert!(o.ok, "{}", o.stderr);
    assert!(!o.log.contains("npx"), "{}", o.log);
}

#[test]
fn install_only_does_not_export_again() {
    if !have_node() {
        eprintln!("skipped: no node on PATH");
        return;
    }
    let fx = fixture();
    let updates = fx.root.join("updates");
    // A first device's pass built, installed and exported.
    let first = run_reusing(
        &fx,
        &[("GOLEM_UPDATES_DIR", updates.to_str().expect("utf8"))],
    );
    assert!(first.ok, "{}", first.stderr);
    let o = fx.run_install_only(
        "SIM",
        &[("GOLEM_UPDATES_DIR", updates.to_str().expect("utf8"))],
    );
    assert!(o.ok, "{}", o.stderr);
    assert!(!o.log.contains("npx"), "{}", o.log);
}

/// A local Android build whose Gradle stub records its run and writes an APK.
fn local_android(fx: &Fixture) {
    let android = fx.root.join("android");
    fs::create_dir_all(&android).expect("android");
    write_exe(
        &android.join("gradlew"),
        r#"#!/usr/bin/env bash
echo "gradlew $*" >> "$REC"
mkdir -p app/build/outputs/apk/release
: > app/build/outputs/apk/release/app-release.apk
if [[ -n "${FAKE_GRADLE_FAIL:-}" ]]; then exit 1; fi
"#,
    );
}

fn run_local(fx: &Fixture, env: &[(&str, &str)]) -> Outcome {
    let updates = fx.root.join("updates");
    let updates = updates.to_str().expect("utf8").to_string();
    let mut all = vec![
        ("EXPO_BUILD_MODE", "local"),
        ("LOCAL_MATCH", "fingerprint"),
        ("GOLEM_UPDATES_DIR", updates.as_str()),
    ];
    all.extend_from_slice(env);
    fx.run("emulator-5554", &all)
}

#[test]
fn local_match_reuses_a_build_while_the_runtime_version_is_unchanged() {
    if !have_node() {
        eprintln!("skipped: no node on PATH");
        return;
    }
    let fx = fixture();
    local_android(&fx);

    let first = run_local(&fx, &[("APP_VARIANT", "test")]);
    assert!(first.ok, "{}", first.stderr);
    assert!(first.log.contains("gradlew"), "{}", first.log);

    let again = run_local(&fx, &[("APP_VARIANT", "test")]);
    assert!(again.ok, "{}", again.stderr);
    assert!(
        !again.log.contains("gradlew"),
        "SHALL NOT build: {}",
        again.log
    );
    assert!(
        again.stderr.contains("reusing the local Android build"),
        "{}",
        again.stderr
    );
    assert!(
        again.log.contains("adb -s emulator-5554 install -r")
            && again.log.contains("npx expo export --platform android"),
        "SHALL install the kept build and export the JS: {}",
        again.log
    );

    let other = run_local(&fx, &[("APP_VARIANT", "other")]);
    assert!(other.ok, "{}", other.stderr);
    assert!(
        other.log.contains("gradlew"),
        "a new runtime version SHALL build: {}",
        other.log
    );
}

#[test]
fn local_match_builds_under_rebuild_and_by_default() {
    if !have_node() {
        eprintln!("skipped: no node on PATH");
        return;
    }
    let fx = fixture();
    local_android(&fx);
    assert!(run_local(&fx, &[]).ok);

    let rebuild = run_local(&fx, &[("GOLEM_REBUILD", "1")]);
    assert!(rebuild.ok, "{}", rebuild.stderr);
    assert!(rebuild.log.contains("gradlew"), "{}", rebuild.log);

    let default = run_local(&fx, &[("LOCAL_MATCH", "none")]);
    assert!(default.ok, "{}", default.stderr);
    assert!(default.log.contains("gradlew"), "{}", default.log);
}

#[test]
fn local_match_does_not_reuse_a_build_that_failed() {
    if !have_node() {
        eprintln!("skipped: no node on PATH");
        return;
    }
    let fx = fixture();
    local_android(&fx);
    assert!(run_local(&fx, &[("APP_VARIANT", "test")]).ok);
    let failed = run_local(&fx, &[("APP_VARIANT", "other"), ("FAKE_GRADLE_FAIL", "1")]);
    assert!(!failed.ok, "{}", failed.log);

    let back = run_local(&fx, &[("APP_VARIANT", "test")]);
    assert!(back.ok, "{}", back.stderr);
    assert!(
        back.log.contains("gradlew"),
        "the half-built app SHALL NOT pass for the last good build: {}",
        back.log
    );
}

#[test]
fn local_match_builds_unless_the_runtime_version_policy_is_fingerprint() {
    if !have_node() {
        eprintln!("skipped: no node on PATH");
        return;
    }
    let fx = fixture();
    local_android(&fx);
    assert!(run_local(&fx, &[]).ok);

    for config in [r#"{"policy":"appVersion"}"#, r#""1.0.0""#] {
        let o = run_local(&fx, &[("FAKE_RUNTIME_VERSION", config)]);
        assert!(o.ok, "{}", o.stderr);
        assert!(o.log.contains("gradlew"), "{config}: {}", o.log);
        assert!(o.stderr.contains("policy is not"), "{}", o.stderr);
    }
}

#[test]
fn local_match_needs_updates() {
    let fx = fixture();
    let o = fx.run(
        "emulator-5554",
        &[("EXPO_BUILD_MODE", "local"), ("LOCAL_MATCH", "fingerprint")],
    );
    assert!(!o.ok);
    assert!(o.stderr.contains("updates = \"expo\""), "{}", o.stderr);
}

#[test]
fn the_pre_build_hook_runs_once_before_the_export_when_the_build_is_reused() {
    if !have_node() {
        eprintln!("skipped: no node on PATH");
        return;
    }
    let fx = fixture();
    local_android(&fx);
    let script = fs::read_to_string(&fx.script).expect("read");
    fs::write(
        &fx.script,
        script.replacen(
            "# <<< golem:config",
            "golem_pre_build() { echo pre_build >> \"$REC\"; }\n# <<< golem:config",
            1,
        ),
    )
    .expect("write");
    assert!(run_local(&fx, &[]).ok);

    let o = run_local(&fx, &[]);
    assert!(o.ok, "{}", o.stderr);
    assert_eq!(o.log.matches("pre_build").count(), 1, "{}", o.log);
    let hook = o.log.find("pre_build").expect("hook");
    let export = o.log.find("npx expo export").expect("export");
    assert!(hook < export, "{}", o.log);
}

#[test]
fn a_change_to_expo_public_values_clears_metros_cache_for_the_export() {
    if !have_node() {
        eprintln!("skipped: no node on PATH");
        return;
    }
    let fx = fixture();
    local_android(&fx);
    let clears = |o: &Outcome| o.log.contains("npx expo export --platform android --clear");

    let first = run_local(&fx, &[("EXPO_PUBLIC_PROBE", "a")]);
    assert!(first.ok, "{}", first.stderr);
    assert!(clears(&first), "a first export SHALL clear: {}", first.log);

    let same = run_local(&fx, &[("EXPO_PUBLIC_PROBE", "a")]);
    assert!(same.ok, "{}", same.stderr);
    assert!(!clears(&same), "{}", same.log);

    let changed = run_local(&fx, &[("EXPO_PUBLIC_PROBE", "b")]);
    assert!(changed.ok, "{}", changed.stderr);
    assert!(clears(&changed), "{}", changed.log);
}
