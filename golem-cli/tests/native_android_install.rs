//! Runs the rendered native-android install script against stubbed
//! `./gradlew`, `adb` and `aapt2`, so the build/install decisions are covered
//! by `cargo t` with no SDK, no emulator and no Gradle.
//!
//! One project and one set of stubs serve every case, with the behaviour
//! picked through env vars: a freshly written executable costs ~350ms of exec
//! overhead on macOS, and per case that would double the runtime.
//!
//! Still nextest-SLOW (>2s) under the full parallel suite, ~0.9s on its own:
//! 7 cases, each one bash run of the script plus its stubs, so the cost is
//! process spawning under contention. Same shape as tauri_install_guards.rs.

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
    sdk: PathBuf,
}

struct Outcome {
    ok: bool,
    stderr: String,
    gradle_task: String,
    adb_args: String,
    /// What the config block's hooks recorded, one line each.
    hooks: String,
}

fn write_exe(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, body).expect("write stub");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod");
}

fn fixture() -> Fixture {
    fixture_with("")
}

/// `config` goes at the end of the script's golem:config block, as a
/// project's own lines would.
fn fixture_with(config: &str) -> Fixture {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path().to_path_buf();

    // Stands in for `./gradlew :app:assemble<Variant>`: writes the APK AGP
    // would, in the shape $FAKE_GRADLE asks for.
    write_exe(
        &root.join("android/gradlew"),
        r#"#!/usr/bin/env bash
echo "$1" > "$REC/gradle"
variant="${1#:app:assemble}"
case "$variant" in
  FreeRelease) dir=free/release; name=app-free-release ;;
  Release)     dir=release;      name=app-release ;;
  *)           dir=debug;        name=app-debug ;;
esac
out="app/build/outputs/apk/$dir"
mkdir -p "$out"
case "${FAKE_GRADLE:-ok}" in
  ok)       : > "$out/$name.apk" ;;
  unsigned) : > "$out/$name-unsigned.apk" ;;
  stale)    : > "$out/$name.apk"; touch -t 202001010000 "$out/$name.apk" ;;
  fail)     echo "FAILURE: Build failed with an exception." >&2; exit 1 ;;
esac
"#,
    );
    write_exe(
        &root.join("bin/adb"),
        "#!/usr/bin/env bash\necho \"$*\" > \"$REC/adb\"\n",
    );
    let sdk = root.join("sdk");
    write_exe(
        &sdk.join("build-tools/36.0.0/aapt2"),
        "#!/usr/bin/env bash\necho \"${FAKE_APP_ID:-com.example.app}\"\n",
    );

    let script = root.join("install.sh");
    let rendered = render_install_script(
        InstallFramework::NativeAndroid,
        &[("GRADLE_ROOT", "android"), ("MODULE_NAME", "app")],
    )
    .expect("render")
    .replace("# <<< golem:config", &format!("{config}# <<< golem:config"));
    fs::write(&script, rendered).expect("write script");

    Fixture {
        _tmp: tmp,
        root,
        script,
        sdk,
    }
}

impl Fixture {
    fn run(&self, env: &[(&str, &str)], with_sdk: bool) -> Outcome {
        self.run_mode("", env, with_sdk)
    }

    fn run_mode(&self, mode: &str, env: &[(&str, &str)], with_sdk: bool) -> Outcome {
        let rec = self.root.join("rec");
        let _ = fs::remove_dir_all(&rec);
        if mode != "install-only" {
            let _ = fs::remove_dir_all(self.root.join("android/app"));
        }
        fs::create_dir_all(&rec).expect("rec dir");

        let path = format!(
            "{}:{}",
            self.root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut cmd = Command::new("bash");
        cmd.arg(&self.script)
            .args(["android", "emulator-5554", "com.example.app"])
            .args((!mode.is_empty()).then_some(mode))
            .current_dir(&self.root)
            .env("PATH", path)
            .env("REC", &rec)
            .env_remove("ANDROID_SDK_ROOT")
            .env_remove("BUILD_TYPE")
            .env_remove("FLAVOR");
        if with_sdk {
            cmd.env("ANDROID_HOME", &self.sdk);
        } else {
            cmd.env_remove("ANDROID_HOME");
        }
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("bash runs");
        let read = |name: &str| {
            fs::read_to_string(rec.join(name))
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        Outcome {
            ok: out.status.success(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            gradle_task: read("gradle"),
            adb_args: read("adb"),
            hooks: read("hooks"),
        }
    }
}

#[test]
fn native_android_builds_the_variant_and_installs_only_the_apk_it_wrote() {
    let fx = fixture();

    let o = fx.run(&[], true);
    assert!(o.ok, "a default build SHALL install:\n{}", o.stderr);
    assert_eq!(o.gradle_task, ":app:assembleDebug", "debug is the default");
    assert_eq!(
        o.adb_args, "-s emulator-5554 install -r android/app/build/outputs/apk/debug/app-debug.apk",
        "the script SHALL install the built APK itself, on the target serial"
    );

    let o = fx.run(&[("FLAVOR", "free"), ("BUILD_TYPE", "release")], true);
    assert!(
        o.ok,
        "a flavored release build SHALL install:\n{}",
        o.stderr
    );
    assert_eq!(o.gradle_task, ":app:assembleFreeRelease");
    assert!(
        o.adb_args
            .ends_with("apk/free/release/app-free-release.apk"),
        "the pick SHALL come from the variant's own directory, got {}",
        o.adb_args
    );

    let o = fx.run(
        &[("BUILD_TYPE", "release"), ("FAKE_GRADLE", "unsigned")],
        true,
    );
    assert!(!o.ok, "an unsigned-only build SHALL fail");
    assert!(
        o.stderr.contains("only unsigned APKs"),
        "the error SHALL name the signing problem:\n{}",
        o.stderr
    );
    assert_eq!(o.adb_args, "", "nothing SHALL be installed");

    let o = fx.run(&[("FAKE_GRADLE", "stale")], true);
    assert!(!o.ok, "an APK the build did not write SHALL fail");
    assert!(
        o.stderr.contains("not refreshed by this build"),
        "{}",
        o.stderr
    );
    assert_eq!(o.adb_args, "");

    let o = fx.run(&[("FAKE_GRADLE", "fail")], true);
    assert!(!o.ok, "a failed gradle build SHALL fail the install");
    assert!(o.stderr.contains("Build failed"), "{}", o.stderr);
    assert_eq!(o.adb_args, "");

    let o = fx.run(&[("FAKE_APP_ID", "com.example.app.debug")], true);
    assert!(!o.ok, "an applicationId other than the bundle SHALL fail");
    assert!(
        o.stderr.contains("'com.example.app.debug'") && o.stderr.contains("'com.example.app'"),
        "the error SHALL name both ids:\n{}",
        o.stderr
    );
    assert_eq!(o.adb_args, "");

    let o = fx.run(&[("FAKE_APP_ID", "com.other")], false);
    assert!(
        o.ok,
        "without SDK build-tools the id check SHALL be skipped, not fail:\n{}",
        o.stderr
    );
}

/// Hooks that record when they ran relative to the build and the install,
/// and fail when `HOOK_FAIL` names them.
const HOOKS: &str = r#"golem_pre_build() {
  [[ -e "$REC/gradle" ]] && echo "pre_build after the build" >> "$REC/hooks"
  echo "pre_build $*" >> "$REC/hooks"
  if [[ "${HOOK_FAIL:-}" == pre_build ]]; then echo "codegen failed" >&2; false; fi
  echo "unreached" >> "$REC/hooks"
}
golem_post_install() {
  [[ -e "$REC/adb" ]] || echo "post_install before the install" >> "$REC/hooks"
  echo "post_install $*" >> "$REC/hooks"
  if [[ "${HOOK_FAIL:-}" == post_install ]]; then echo "seeding failed" >&2; false; fi
}
"#;

#[test]
fn the_pre_build_hook_runs_before_the_build_with_the_scripts_arguments() {
    let fx = fixture_with(HOOKS);
    let o = fx.run(&[], true);
    assert!(o.ok, "{}", o.stderr);
    assert_eq!(
        o.hooks,
        "pre_build android emulator-5554 com.example.app\nunreached\n\
         post_install android emulator-5554 com.example.app"
    );

    let o = fx.run_mode("install-only", &[], true);
    assert!(o.ok, "{}", o.stderr);
    assert_eq!(
        o.hooks, "post_install android emulator-5554 com.example.app install-only",
        "install-only builds nothing, so pre_build SHALL NOT run"
    );
}

#[test]
fn a_failing_hook_fails_the_install_and_shows_its_stderr() {
    let fx = fixture_with(HOOKS);
    let o = fx.run(&[("HOOK_FAIL", "pre_build")], true);
    assert!(!o.ok, "a failing pre_build SHALL fail the install");
    assert!(o.stderr.contains("codegen failed"), "{}", o.stderr);
    assert!(
        !o.hooks.contains("unreached"),
        "the hook SHALL stop at its failing command: {}",
        o.hooks
    );
    assert_eq!(o.gradle_task, "", "nothing SHALL be built");

    let o = fx.run(&[("HOOK_FAIL", "post_install")], true);
    assert!(!o.ok, "a failing post_install SHALL fail the install");
    assert!(o.stderr.contains("seeding failed"), "{}", o.stderr);
}

#[test]
fn a_script_without_hooks_runs_none() {
    let o = fixture().run(&[], true);
    assert!(o.ok, "{}", o.stderr);
    assert_eq!(o.hooks, "");
    assert!(!o.stderr.contains("golem_pre_build"), "{}", o.stderr);
}
