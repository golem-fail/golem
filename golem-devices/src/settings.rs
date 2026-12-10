//! Per-platform device settings applied once per session, before any
//! flow runs. The orchestrator reads `[device_settings]` from
//! `golem.toml` and dispatches to platform-specific appliers below.
//!
//! Why this exists: emulator wipes / new system images reset OS-level
//! state that perturbs test runs — Android's stylus handwriting
//! overlay, Pixel onboarding tips, iOS first-run sheets. Manually
//! re-applying `adb shell settings put` after every wipe is fragile.
//! Centralising the knobs in `golem.toml` makes the desired state
//! declarative and reproducible.
//!
//! Keys are namespaced by the platform-native grouping: Android's
//! `<namespace>.<key>` (system / secure / global), iOS's
//! `<domain>.<key>` for `defaults write`. The applier translates the
//! TOML key to the right shell command.
//!
//! Every value golem writes is put back afterwards, the way `ime.rs` puts
//! the keyboard back: each key's original is read before it is written and
//! kept in a process-global registry and in `~/.golem/settings/`.
//! [`restore`] runs when a suite ends, [`restore_all`] when the process
//! exits, and a record a crashed run left behind is restored before the
//! next run applies its settings, so golem's own value is never taken for
//! the original.

use crate::{DeviceInfo, Platform};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// Where a setting lives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", tag = "platform")]
pub enum Store {
    /// `settings <namespace> <key>`: system, secure or global.
    Android { namespace: String },
    /// `defaults <domain> <key>`.
    Ios { domain: String },
}

/// A setting golem changed, and what it held before.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changed {
    pub store: Store,
    pub key: String,
    /// None when the key had no value.
    pub original: Option<Original>,
}

/// A key's value before golem wrote it. iOS keeps its `defaults` type, so a
/// boolean goes back as a boolean, not as the string golem wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Original {
    pub value: String,
    /// The `defaults write` type flag (`-bool`, `-int`, `-float`, `-string`).
    /// None on Android, where every setting is a string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ios_type: Option<String>,
}

/// Parse `settings get` output: the value, or None for the literal `null`
/// Android prints for a key that has none.
pub fn parse_android_value(stdout: &str) -> Option<String> {
    let v = stdout.trim_end_matches(['\r', '\n']);
    (v != "null").then(|| v.to_string())
}

/// The `defaults write` flag for a `defaults read-type` answer ("Type is
/// boolean"). None for a type golem can't write back (array, dictionary,
/// data, date).
pub fn ios_type_flag(read_type: &str) -> Option<&'static str> {
    match read_type.trim().strip_prefix("Type is ")? {
        "boolean" => Some("-bool"),
        "integer" => Some("-int"),
        "float" => Some("-float"),
        "string" => Some("-string"),
        _ => None,
    }
}

/// The command (after `adb -s <serial> shell` or `xcrun simctl spawn
/// <udid>`) that puts `changed` back: the original value, or deleting a key
/// that had none.
pub fn restore_args(changed: &Changed) -> Vec<String> {
    let s = |v: &str| v.to_string();
    match (&changed.store, &changed.original) {
        (Store::Android { namespace }, Some(o)) => vec![
            s("settings"),
            s("put"),
            namespace.clone(),
            changed.key.clone(),
            o.value.clone(),
        ],
        (Store::Android { namespace }, None) => vec![
            s("settings"),
            s("delete"),
            namespace.clone(),
            changed.key.clone(),
        ],
        (Store::Ios { domain }, Some(o)) => {
            let mut args = vec![
                s("defaults"),
                s("write"),
                domain.clone(),
                changed.key.clone(),
            ];
            if let Some(t) = &o.ios_type {
                args.push(t.clone());
            }
            args.push(o.value.clone());
            args
        }
        (Store::Ios { domain }, None) => {
            vec![
                s("defaults"),
                s("delete"),
                domain.clone(),
                changed.key.clone(),
            ]
        }
    }
}

/// Process-global map of `device udid → settings golem changed on it`, for
/// every device not yet restored.
fn changes() -> &'static Mutex<HashMap<String, Vec<Changed>>> {
    static MAP: OnceLock<Mutex<HashMap<String, Vec<Changed>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn record_path(udid: &str) -> PathBuf {
    let safe: String = udid
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    records_dir().join(format!("original-{safe}.json"))
}

#[cfg(not(test))]
fn records_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from);
    home.join(".golem").join("settings")
}

#[cfg(test)]
thread_local! {
    static RECORDS_DIR: std::cell::RefCell<PathBuf> = std::cell::RefCell::new(PathBuf::new());
}

#[cfg(test)]
fn records_dir() -> PathBuf {
    RECORDS_DIR.with(|d| d.borrow().clone())
}

async fn persist(udid: &str, entries: &[Changed]) {
    let path = record_path(udid);
    if let Some(dir) = path.parent() {
        let _ = tokio::fs::create_dir_all(dir).await;
    }
    match serde_json::to_vec_pretty(entries) {
        Ok(bytes) => {
            if let Err(e) = tokio::fs::write(&path, bytes).await {
                golem_common::diag::warn(format!(
                    "[settings] could not record {udid}'s original settings: {e}"
                ));
            }
        }
        Err(e) => golem_common::diag::warn(format!("[settings] {e}")),
    }
}

/// Run `args` on the device: `adb -s <udid> shell …` or `xcrun simctl spawn
/// <udid> …`.
async fn on_device(
    udid: &str,
    platform: Platform,
    args: &[String],
) -> std::io::Result<std::process::Output> {
    match platform {
        Platform::Android => {
            let mut argv = vec!["-s".to_string(), udid.to_string(), "shell".to_string()];
            argv.extend_from_slice(args);
            golem_common::command::output_argv("adb", &argv).await
        }
        Platform::Ios => {
            let mut argv = vec!["simctl".to_string(), "spawn".to_string(), udid.to_string()];
            argv.extend_from_slice(args);
            golem_common::command::output_argv("xcrun", &argv).await
        }
    }
}

/// Read a key's current value before golem writes it. Err when it can't be
/// read, or (iOS) its type can't be written back.
async fn read_original(
    device: &DeviceInfo,
    store: &Store,
    key: &str,
) -> Result<Option<Original>, String> {
    let s = |v: &str| v.to_string();
    match store {
        Store::Android { namespace } => {
            let out = on_device(
                &device.udid,
                device.platform,
                &[s("settings"), s("get"), namespace.clone(), s(key)],
            )
            .await
            .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
            }
            Ok(
                parse_android_value(&String::from_utf8_lossy(&out.stdout)).map(|value| Original {
                    value,
                    ios_type: None,
                }),
            )
        }
        Store::Ios { domain } => {
            let ty = on_device(
                &device.udid,
                device.platform,
                &[s("defaults"), s("read-type"), domain.clone(), s(key)],
            )
            .await
            .map_err(|e| e.to_string())?;
            // `read-type` fails for a key that has no value.
            if !ty.status.success() {
                return Ok(None);
            }
            let ty = String::from_utf8_lossy(&ty.stdout).to_string();
            let flag = ios_type_flag(&ty)
                .ok_or_else(|| format!("its type ({}) can't be put back", ty.trim()))?;
            let out = on_device(
                &device.udid,
                device.platform,
                &[s("defaults"), s("read"), domain.clone(), s(key)],
            )
            .await
            .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
            }
            Ok(Some(Original {
                value: String::from_utf8_lossy(&out.stdout).trim_end().to_string(),
                ios_type: Some(flag.to_string()),
            }))
        }
    }
}

fn platform_of(changed: &Changed) -> Platform {
    match changed.store {
        Store::Android { .. } => Platform::Android,
        Store::Ios { .. } => Platform::Ios,
    }
}

async fn put_back(udid: &str, entries: &[Changed]) {
    for changed in entries.iter().rev() {
        let args = restore_args(changed);
        match on_device(udid, platform_of(changed), &args).await {
            Ok(o) if o.status.success() => {}
            Ok(o) => golem_common::diag::warn(format!(
                "[settings] restoring {} on {udid} failed: {}",
                changed.key,
                String::from_utf8_lossy(&o.stderr).trim()
            )),
            Err(e) => golem_common::diag::warn(format!(
                "[settings] restoring {} on {udid} failed: {e}",
                changed.key
            )),
        }
    }
}

/// Write each entry, after recording the key's original. Returns warnings.
async fn apply(device: &DeviceInfo, entries: Vec<(Store, String, String)>) -> Vec<String> {
    let mut warnings = Vec::new();
    if entries.is_empty() {
        return warnings;
    }
    let known = changes()
        .lock()
        .expect("settings mutex poisoned")
        .contains_key(&device.udid);
    if !known {
        heal(device).await;
    }
    for (store, key, value) in entries {
        let label = match &store {
            Store::Android { namespace } => format!("device_settings.android {namespace}.{key}"),
            Store::Ios { domain } => format!("device_settings.ios {domain}.{key}"),
        };
        let recorded = changes()
            .lock()
            .expect("settings mutex poisoned")
            .get(&device.udid)
            .is_some_and(|v| v.iter().any(|c| c.store == store && c.key == key));
        if !recorded {
            let original = match read_original(device, &store, &key).await {
                Ok(o) => o,
                Err(e) => {
                    warnings.push(format!(
                        "{label} = {value:?} not applied: golem couldn't read its value to put \
                         back after the run: {e}"
                    ));
                    continue;
                }
            };
            let snapshot = {
                let mut map = changes().lock().expect("settings mutex poisoned");
                let list = map.entry(device.udid.clone()).or_default();
                list.push(Changed {
                    store: store.clone(),
                    key: key.clone(),
                    original,
                });
                list.clone()
            };
            persist(&device.udid, &snapshot).await;
        }
        let args = match &store {
            Store::Android { namespace } => vec![
                "settings".to_string(),
                "put".to_string(),
                namespace.clone(),
                key.clone(),
                value.clone(),
            ],
            Store::Ios { domain } => vec![
                "defaults".to_string(),
                "write".to_string(),
                domain.clone(),
                key.clone(),
                value.clone(),
            ],
        };
        match on_device(&device.udid, device.platform, &args).await {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr);
                warnings.push(format!("{label} = {value:?} failed: {stderr}"));
            }
            Err(e) => warnings.push(format!("{label} = {value:?} failed: {e}")),
        }
    }
    warnings
}

/// Apply Android settings via `adb shell settings put <ns> <key> <value>`.
/// `entries` keys are `<namespace>.<key>` (system / secure / global).
/// Errors are best-effort: a single failed key emits a warning but
/// other keys still apply.
pub async fn apply_android_settings(
    device: &DeviceInfo,
    entries: &HashMap<String, String>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut valid = Vec::new();
    for (full_key, value) in entries {
        let (namespace, key) = match full_key.split_once('.') {
            Some(pair) => pair,
            None => {
                warnings.push(format!(
                    "device_settings.android key {full_key:?} missing namespace prefix \
                     (expected system. / secure. / global.)"
                ));
                continue;
            }
        };
        if !matches!(namespace, "system" | "secure" | "global") {
            warnings.push(format!(
                "device_settings.android namespace {namespace:?} not one of system|secure|global"
            ));
            continue;
        }
        valid.push((
            Store::Android {
                namespace: namespace.to_string(),
            },
            key.to_string(),
            value.clone(),
        ));
    }
    warnings.extend(apply(device, valid).await);
    warnings
}

/// Apply iOS `defaults write` settings via `xcrun simctl spawn <udid>
/// defaults write <domain> <key> <value>`. Keys are
/// `<domain>.<key>` where dots in the domain itself are written with
/// underscores in the TOML key (e.g. `com_apple_springboard.foo`) —
/// the underscores are translated back to dots before invoking
/// `defaults write`.
pub async fn apply_ios_settings(
    device: &DeviceInfo,
    entries: &HashMap<String, String>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut valid = Vec::new();
    for (full_key, value) in entries {
        let (domain_us, key) = match full_key.split_once('.') {
            Some(pair) => pair,
            None => {
                warnings.push(format!(
                    "device_settings.ios key {full_key:?} missing domain prefix"
                ));
                continue;
            }
        };
        valid.push((
            Store::Ios {
                domain: domain_us.replace('_', "."),
            },
            key.to_string(),
            value.clone(),
        ));
    }
    warnings.extend(apply(device, valid).await);
    warnings
}

/// Apply all platform-relevant settings for a device. Idempotent —
/// safe to re-apply across flows on the same session, though the
/// orchestrator only calls this once per device per `golem run`.
pub async fn apply_device_settings(
    device: &DeviceInfo,
    android: &HashMap<String, String>,
    ios: &HashMap<String, String>,
) -> Vec<String> {
    match device.platform {
        Platform::Android => apply_android_settings(device, android).await,
        Platform::Ios => apply_ios_settings(device, ios).await,
    }
}

/// Put back the settings golem changed on each device in `udids`. A suite
/// calls it for its own devices when it ends: one daemon serves many suites,
/// and a device another of them is using keeps its settings.
pub async fn restore(udids: &[String]) {
    for udid in udids {
        let entries = changes()
            .lock()
            .expect("settings mutex poisoned")
            .remove(udid);
        if let Some(entries) = entries {
            put_back(udid, &entries).await;
            let _ = tokio::fs::remove_file(record_path(udid)).await;
        }
    }
}

/// Put back every setting this process changed. Called when the process
/// that changed them exits.
pub async fn restore_all() {
    let entries: Vec<(String, Vec<Changed>)> = changes()
        .lock()
        .expect("settings mutex poisoned")
        .drain()
        .collect();
    for (udid, entries) in entries {
        put_back(&udid, &entries).await;
        let _ = tokio::fs::remove_file(record_path(&udid)).await;
    }
}

/// Put back what a run that crashed or was killed left changed on `device`,
/// from its record. Runs before settings are applied.
pub async fn heal(device: &DeviceInfo) {
    let path = record_path(&device.udid);
    let Ok(bytes) = tokio::fs::read(&path).await else {
        return;
    };
    match serde_json::from_slice::<Vec<Changed>>(&bytes) {
        Ok(entries) => {
            golem_common::diag::info(format!(
                "[settings] putting back {} setting(s) a previous run left on {}",
                entries.len(),
                device.udid
            ));
            put_back(&device.udid, &entries).await;
        }
        Err(e) => golem_common::diag::warn(format!(
            "[settings] unreadable record {}: {e}",
            path.display()
        )),
    }
    let _ = tokio::fs::remove_file(&path).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DeviceState, DeviceType};
    use std::collections::HashMap;

    // Build a minimal device for a given platform. The settings appliers
    // only read `udid` and (for the dispatcher) `platform`.
    fn device(platform: Platform) -> DeviceInfo {
        DeviceInfo {
            name: "test-device".to_string(),
            udid: "UDID-XYZ".to_string(),
            platform,
            device_type: DeviceType::Phone,
            os_major: 17,
            os_version: "17.2".to_string(),
            state: DeviceState::Booted,
            physical: false,
            playstore: false,
            screen_width: None,
            screen_height: None,
            screen_scale: None,
            last_booted: None,
            runtime_id: None,
            device_type_id: None,
        }
    }

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    // 1. Empty Android entries spawn no process and yield no warnings.
    #[tokio::test]
    async fn android_empty_entries_yields_no_warnings() {
        let warnings = apply_android_settings(&device(Platform::Android), &HashMap::new()).await;
        assert!(
            warnings.is_empty(),
            "empty android entries SHALL produce no warnings, got {warnings:?}"
        );
    }

    // 2. An Android key with no namespace prefix is rejected (no `.` to split).
    #[tokio::test]
    async fn android_missing_namespace_prefix_warns() {
        let entries = map(&[("nodotkey", "1")]);
        let warnings = apply_android_settings(&device(Platform::Android), &entries).await;
        assert_eq!(
            warnings.len(),
            1,
            "missing-namespace key SHALL produce exactly one warning"
        );
        assert!(
            warnings[0].contains("missing namespace prefix") && warnings[0].contains("nodotkey"),
            "warning SHALL name the offending key and reason, got {:?}",
            warnings[0]
        );
    }

    // 3. An Android key whose namespace is not system|secure|global is rejected.
    #[tokio::test]
    async fn android_invalid_namespace_warns() {
        let entries = map(&[("bogus.some_key", "1")]);
        let warnings = apply_android_settings(&device(Platform::Android), &entries).await;
        assert_eq!(
            warnings.len(),
            1,
            "invalid-namespace key SHALL produce exactly one warning"
        );
        assert!(
            warnings[0].contains("not one of system|secure|global")
                && warnings[0].contains("bogus"),
            "warning SHALL name the bad namespace, got {:?}",
            warnings[0]
        );
    }

    // 5. Multiple invalid Android keys each produce their own warning.
    #[tokio::test]
    async fn android_multiple_invalid_keys_each_warn() {
        let entries = map(&[("nodot", "1"), ("wrongns.k", "2")]);
        let warnings = apply_android_settings(&device(Platform::Android), &entries).await;
        assert_eq!(
            warnings.len(),
            2,
            "two invalid keys SHALL produce two warnings, got {warnings:?}"
        );
    }

    // 6. Empty iOS entries spawn no process and yield no warnings.
    #[tokio::test]
    async fn ios_empty_entries_yields_no_warnings() {
        let warnings = apply_ios_settings(&device(Platform::Ios), &HashMap::new()).await;
        assert!(
            warnings.is_empty(),
            "empty ios entries SHALL produce no warnings, got {warnings:?}"
        );
    }

    // 7. An iOS key with no domain prefix (no `.`) is rejected before spawn.
    #[tokio::test]
    async fn ios_missing_domain_prefix_warns() {
        let entries = map(&[("nodotdomain", "1")]);
        let warnings = apply_ios_settings(&device(Platform::Ios), &entries).await;
        assert_eq!(
            warnings.len(),
            1,
            "missing-domain key SHALL produce exactly one warning"
        );
        assert!(
            warnings[0].contains("missing domain prefix") && warnings[0].contains("nodotdomain"),
            "warning SHALL name the offending key and reason, got {:?}",
            warnings[0]
        );
    }

    // 8. The Android dispatcher routes to the Android applier and ignores the
    //    iOS map: an invalid android key warns, an (ignored) ios entry does not.
    #[tokio::test]
    async fn dispatch_android_uses_android_map_only() {
        let android = map(&[("nodot", "1")]);
        let ios = map(&[("would.be.ios", "x")]);
        let warnings = apply_device_settings(&device(Platform::Android), &android, &ios).await;
        assert_eq!(
            warnings.len(),
            1,
            "android dispatch SHALL apply only the android map, got {warnings:?}"
        );
        assert!(
            warnings[0].contains("device_settings.android"),
            "android dispatch warning SHALL come from the android applier, got {:?}",
            warnings[0]
        );
    }

    // 9. The iOS dispatcher routes to the iOS applier and ignores the
    //    Android map.
    #[tokio::test]
    async fn dispatch_ios_uses_ios_map_only() {
        let android = map(&[("secure.would_be_android", "1")]);
        let ios = map(&[("nodot", "x")]);
        let warnings = apply_device_settings(&device(Platform::Ios), &android, &ios).await;
        assert_eq!(
            warnings.len(),
            1,
            "ios dispatch SHALL apply only the ios map, got {warnings:?}"
        );
        assert!(
            warnings[0].contains("device_settings.ios"),
            "ios dispatch warning SHALL come from the ios applier, got {:?}",
            warnings[0]
        );
    }

    // --- Putting settings back -------------------------------------------

    use golem_common::command::{set_test_runner, Canned, FakeCommandRunner};
    use std::sync::Arc;

    fn records_in(dir: &std::path::Path) {
        RECORDS_DIR.with(|d| *d.borrow_mut() = dir.to_path_buf());
    }

    fn adb(args: &[&str]) -> Vec<String> {
        let mut v = vec!["adb", "-s", "UDID-XYZ", "shell"];
        v.extend_from_slice(args);
        v.into_iter().map(str::to_string).collect()
    }

    fn simctl(args: &[&str]) -> Vec<String> {
        let mut v = vec!["xcrun", "simctl", "spawn", "UDID-XYZ"];
        v.extend_from_slice(args);
        v.into_iter().map(str::to_string).collect()
    }

    fn strs(v: &[String]) -> Vec<&str> {
        v.iter().map(String::as_str).collect()
    }

    #[test]
    fn android_null_is_no_value() {
        assert_eq!(parse_android_value("null\n"), None);
        assert_eq!(parse_android_value("1\n"), Some("1".to_string()));
        assert_eq!(parse_android_value("\n"), Some(String::new()));
    }

    #[test]
    fn ios_types_golem_can_write_back() {
        assert_eq!(ios_type_flag("Type is boolean\n"), Some("-bool"));
        assert_eq!(ios_type_flag("Type is integer"), Some("-int"));
        assert_eq!(ios_type_flag("Type is float"), Some("-float"));
        assert_eq!(ios_type_flag("Type is string"), Some("-string"));
        assert_eq!(ios_type_flag("Type is dictionary"), None);
        assert_eq!(ios_type_flag("Type is array"), None);
    }

    #[test]
    fn a_key_that_had_no_value_is_deleted_again() {
        let android = Changed {
            store: Store::Android {
                namespace: "system".into(),
            },
            key: "show_touches".into(),
            original: None,
        };
        assert_eq!(
            restore_args(&android),
            ["settings", "delete", "system", "show_touches"]
        );
        let ios = Changed {
            store: Store::Ios {
                domain: "com.apple.Preferences".into(),
            },
            key: "KeyboardAutocorrection".into(),
            original: None,
        };
        assert_eq!(
            restore_args(&ios),
            [
                "defaults",
                "delete",
                "com.apple.Preferences",
                "KeyboardAutocorrection"
            ]
        );
    }

    #[test]
    fn an_ios_value_goes_back_with_its_type() {
        let ios = Changed {
            store: Store::Ios {
                domain: "com.apple.Preferences".into(),
            },
            key: "KeyboardAutocorrection".into(),
            original: Some(Original {
                value: "1".into(),
                ios_type: Some("-bool".into()),
            }),
        };
        assert_eq!(
            restore_args(&ios),
            [
                "defaults",
                "write",
                "com.apple.Preferences",
                "KeyboardAutocorrection",
                "-bool",
                "1"
            ]
        );
    }

    #[tokio::test]
    async fn android_settings_are_put_back_after_the_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        records_in(dir.path());
        let fake = Arc::new(FakeCommandRunner::new());
        let get_touches = adb(&["settings", "get", "system", "show_touches"]);
        let get_anim = adb(&["settings", "get", "global", "window_animation_scale"]);
        fake.expect(&strs(&get_touches), Canned::ok_stdout("null\n"));
        fake.expect(&strs(&get_anim), Canned::ok_stdout("1.0\n"));
        let put_touches = adb(&["settings", "put", "system", "show_touches", "1"]);
        let put_anim = adb(&["settings", "put", "global", "window_animation_scale", "0"]);
        let delete_touches = adb(&["settings", "delete", "system", "show_touches"]);
        let reset_anim = adb(&["settings", "put", "global", "window_animation_scale", "1.0"]);
        for c in [&put_touches, &put_anim, &delete_touches, &reset_anim] {
            fake.expect(&strs(c), Canned::ok_stdout(""));
        }
        let _g = set_test_runner(fake.clone());
        let device = device(Platform::Android);

        let warnings = apply_android_settings(
            &device,
            &map(&[
                ("system.show_touches", "1"),
                ("global.window_animation_scale", "0"),
            ]),
        )
        .await;
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(
            record_path(&device.udid).exists(),
            "the originals SHALL be on disk while the settings are changed"
        );
        restore(std::slice::from_ref(&device.udid)).await;

        let calls = fake.recorded();
        for (before, after) in [(&get_touches, &put_touches), (&get_anim, &put_anim)] {
            let read = calls.iter().position(|c| c == before).expect("read");
            let write = calls.iter().position(|c| c == after).expect("write");
            assert!(
                read < write,
                "a key's original SHALL be read before it is written"
            );
        }
        assert!(
            calls.contains(&delete_touches),
            "a key with no value SHALL be deleted"
        );
        assert!(
            calls.contains(&reset_anim),
            "a key SHALL get its value back"
        );
        assert!(
            !record_path(&device.udid).exists(),
            "the record SHALL go once the settings are back"
        );
    }

    #[tokio::test]
    async fn a_key_is_read_once_per_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        records_in(dir.path());
        let fake = Arc::new(FakeCommandRunner::new());
        let get = adb(&["settings", "get", "system", "show_touches"]);
        let put = adb(&["settings", "put", "system", "show_touches", "1"]);
        fake.expect(&strs(&get), Canned::ok_stdout("0\n"));
        fake.expect(&strs(&put), Canned::ok_stdout(""));
        let _g = set_test_runner(fake.clone());
        let device = device(Platform::Android);
        let entries = map(&[("system.show_touches", "1")]);

        apply_android_settings(&device, &entries).await;
        apply_android_settings(&device, &entries).await;
        let reads = fake.recorded().iter().filter(|c| **c == get).count();
        assert_eq!(
            reads, 1,
            "a second apply SHALL NOT take golem's own value for the original"
        );
    }

    #[tokio::test]
    async fn a_crashed_runs_settings_are_put_back_before_reading_originals() {
        let dir = tempfile::tempdir().expect("tempdir");
        records_in(dir.path());
        let device = device(Platform::Android);
        let left = vec![Changed {
            store: Store::Android {
                namespace: "system".into(),
            },
            key: "show_touches".into(),
            original: Some(Original {
                value: "0".into(),
                ios_type: None,
            }),
        }];
        std::fs::write(
            record_path(&device.udid),
            serde_json::to_vec(&left).expect("json"),
        )
        .expect("write record");
        let fake = Arc::new(FakeCommandRunner::new());
        let heal_put = adb(&["settings", "put", "system", "show_touches", "0"]);
        let get = adb(&["settings", "get", "system", "show_touches"]);
        let put = adb(&["settings", "put", "system", "show_touches", "1"]);
        fake.expect(&strs(&heal_put), Canned::ok_stdout(""));
        fake.expect(&strs(&get), Canned::ok_stdout("0\n"));
        fake.expect(&strs(&put), Canned::ok_stdout(""));
        let _g = set_test_runner(fake.clone());

        apply_android_settings(&device, &map(&[("system.show_touches", "1")])).await;
        let calls = fake.recorded();
        assert_eq!(
            calls.first(),
            Some(&heal_put),
            "the crashed run's original SHALL be put back first"
        );
        let entries: Vec<Changed> =
            serde_json::from_slice(&std::fs::read(record_path(&device.udid)).expect("record"))
                .expect("json");
        assert_eq!(
            entries[0].original.as_ref().map(|o| o.value.as_str()),
            Some("0"),
            "the new record SHALL hold the user's value, not golem's"
        );
    }

    #[tokio::test]
    async fn ios_settings_keep_their_type_and_unset_keys_are_deleted() {
        let dir = tempfile::tempdir().expect("tempdir");
        records_in(dir.path());
        let fake = Arc::new(FakeCommandRunner::new());
        let d = "com.apple.Preferences";
        fake.expect(
            &strs(&simctl(&[
                "defaults",
                "read-type",
                d,
                "KeyboardAutocorrection",
            ])),
            Canned::ok_stdout("Type is boolean\n"),
        );
        fake.expect(
            &strs(&simctl(&["defaults", "read", d, "KeyboardAutocorrection"])),
            Canned::ok_stdout("1\n"),
        );
        fake.expect(
            &strs(&simctl(&["defaults", "read-type", d, "KeyboardPrediction"])),
            Canned::exit(1, "", "does not exist"),
        );
        let writes = [
            simctl(&["defaults", "write", d, "KeyboardAutocorrection", "0"]),
            simctl(&["defaults", "write", d, "KeyboardPrediction", "0"]),
            simctl(&[
                "defaults",
                "write",
                d,
                "KeyboardAutocorrection",
                "-bool",
                "1",
            ]),
            simctl(&["defaults", "delete", d, "KeyboardPrediction"]),
        ];
        for w in &writes {
            fake.expect(&strs(w), Canned::ok_stdout(""));
        }
        let _g = set_test_runner(fake.clone());
        let device = device(Platform::Ios);

        let warnings = apply_ios_settings(
            &device,
            &map(&[
                ("com_apple_Preferences.KeyboardAutocorrection", "0"),
                ("com_apple_Preferences.KeyboardPrediction", "0"),
            ]),
        )
        .await;
        assert!(warnings.is_empty(), "{warnings:?}");
        restore(std::slice::from_ref(&device.udid)).await;
        let calls = fake.recorded();
        assert!(
            calls.contains(&writes[2]),
            "a boolean SHALL go back as a boolean"
        );
        assert!(
            calls.contains(&writes[3]),
            "a key with no value SHALL be deleted"
        );
    }

    #[tokio::test]
    async fn an_ios_key_golem_cant_put_back_is_left_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        records_in(dir.path());
        let fake = Arc::new(FakeCommandRunner::new());
        let d = "com.apple.Preferences";
        fake.expect(
            &strs(&simctl(&["defaults", "read-type", d, "AppleLanguages"])),
            Canned::ok_stdout("Type is array\n"),
        );
        let _g = set_test_runner(fake.clone());

        let warnings = apply_ios_settings(
            &device(Platform::Ios),
            &map(&[("com_apple_Preferences.AppleLanguages", "en")]),
        )
        .await;
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("not applied") && warnings[0].contains("array"),
            "the warning SHALL say why the key was skipped: {warnings:?}"
        );
        assert!(
            !fake
                .recorded()
                .iter()
                .any(|c| c.iter().any(|a| a == "write")),
            "a key that can't be put back SHALL NOT be written"
        );
    }
}
