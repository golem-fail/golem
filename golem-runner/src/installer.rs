//! App install via user-provided bash script.
//!
//! See `docs/roadmap.md` for the design. Summary:
//!
//! - User writes a bash script that builds and installs their app on a target device.
//! - Golem invokes the script before each flow's `launch_app` in the Reset lifecycle.
//! - Script is invoked once per `(device_udid, bundle_id)` across the whole suite,
//!   tracked via a shared `InstallCache`.
//! - Exit 0 = success. Nonzero = flow failure. Stderr is streamed via event system.

use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use golem_events::emitter::DeviceEmitter;
use golem_events::EventKind;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::fingerprint::Fingerprint;

/// Default install script timeout if none is configured.
pub const DEFAULT_INSTALL_TIMEOUT_MS: u64 = 1_800_000; // 30 min

/// Max stderr lines retained for the error-message tail when an install
/// script fails or times out.
const STDERR_TAIL_MAX_LINES: usize = 100;

/// How long a timed-out install waits, after the kill, for the last stderr
/// lines to arrive.
const STDERR_DRAIN_AFTER_KILL: Duration = Duration::from_secs(2);

/// `ms` as a person reads a timeout: `30 min`, `90 s` or `200 ms`.
fn timeout_text(ms: u64) -> String {
    if ms >= 60_000 && ms.is_multiple_of(60_000) {
        format!("{} min", ms / 60_000)
    } else if ms >= 1_000 && ms.is_multiple_of(1_000) {
        format!("{} s", ms / 1_000)
    } else {
        format!("{ms} ms")
    }
}

/// Cache key: `(device_udid, bundle_id)`.
pub type InstallKey = (String, String);

/// Outcome of a prior install attempt (cached across all flows in a suite).
#[derive(Debug, Clone)]
pub enum InstallOutcome {
    /// Script exited 0, OR no script configured but launch worked (back-fill).
    Succeeded,
    /// Script exited nonzero. Stderr captured.
    FailedScript(String),
    /// Launch failed AND no install_script was configured for this app.
    FailedNoScript,
}

/// Build-phase cache key: `(platform, bundle_id)`. Independent of device —
/// the first device for a given (platform, bundle) drives the build; later
/// devices skip straight to install-only.
pub type BuildKey = (String, String);

/// Shared map of project root + script path locks. Key is `(project_root, script_path)`;
/// value is a mutex that serialises concurrent installs sharing the same build tree.
pub type ProjectLockMap = Arc<Mutex<HashMap<(PathBuf, PathBuf), Arc<Mutex<()>>>>>;

/// Shared map of per-build locks. Key is `(platform, bundle)`;
/// value is a mutex that serialises build-winner selection under concurrency.
pub type BuildLockMap = Arc<Mutex<HashMap<BuildKey, Arc<tokio::sync::Mutex<()>>>>>;

/// Outcome of the one-time build performed by the first device for a
/// given `(platform, bundle)` pair.
#[derive(Debug, Clone)]
pub enum BuildOutcome {
    Succeeded,
    /// Full build failed. Every waiter for the same key short-circuits
    /// to a skip with this error attached.
    Failed(String),
}

/// Role handed out by [`InstallCache::acquire_build`]. The first caller
/// for a `(platform, bundle)` becomes the Builder and runs the full
/// script; subsequent callers wait for the outcome and then install-only.
pub enum BuildRole {
    /// Caller SHALL run the full install script (no `install-only` arg)
    /// and record the outcome via [`BuildSlot::record_success`] or
    /// [`BuildSlot::record_failure`] before dropping the slot.
    Build(BuildSlot),
    /// Build already finished. Caller uses the outcome: on `Succeeded`,
    /// invoke the script with `install-only`; on `Failed`, skip.
    Installed(BuildOutcome),
}

/// Held by the winning builder. Dropping without calling
/// `record_success`/`record_failure` is safe — no outcome is recorded
/// and the next waiter becomes the new builder (retry on panic).
pub struct BuildSlot {
    outcomes: Arc<Mutex<HashMap<BuildKey, BuildOutcome>>>,
    key: BuildKey,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

impl BuildSlot {
    pub async fn record_success(self) {
        self.outcomes
            .lock()
            .await
            .insert(self.key.clone(), BuildOutcome::Succeeded);
    }
    pub async fn record_failure(self, err: String) {
        self.outcomes
            .lock()
            .await
            .insert(self.key.clone(), BuildOutcome::Failed(err));
    }
}

/// Persisted install record. One per `(udid, bundle)` in the on-disk
/// cache. All three "integrity gates" come from this entry: the cache
/// `device_install_time` is compared against the device's current install
/// time to detect external reinstalls; the `fingerprint` is compared
/// against the current source fingerprint to detect source changes;
/// presence on the device is checked separately at gate time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedInstall {
    /// Source fingerprint at the time of the recorded install.
    pub fingerprint: Fingerprint,
    /// Device-reported install time at install. Compared against
    /// the current device value to detect external reinstalls.
    /// `None` when the platform doesn't expose it (e.g. iOS phys today).
    pub device_install_time: Option<DateTime<Utc>>,
    /// Best-effort device-reported version at install. For debugging /
    /// future CI scenarios; not used in cache decisions today.
    pub installed_version: Option<String>,
    /// Wall-clock time golem completed the install. For human inspection.
    pub installed_at: DateTime<Utc>,
    /// [`install_settings`] of the app at install. Empty in entries written
    /// before it was recorded, which then match no app.
    #[serde(default)]
    pub settings: String,
}

/// An identity for what an app's install builds besides the source: its
/// script and `install_env`. Two apps in golem.toml with one bundle id, such
/// as a default and a test profile, build different apps from the same
/// source, and must not take each other's install.
pub fn install_settings(script: &Path, install_env: &[(String, String)]) -> String {
    let mut h = Sha1::new();
    h.update(script.to_string_lossy().as_bytes());
    let mut env: Vec<&(String, String)> = install_env.iter().collect();
    env.sort();
    for (k, v) in env {
        h.update([0]);
        h.update(k.as_bytes());
        h.update([b'=']);
        h.update(v.as_bytes());
    }
    format!("{:x}", h.finalize())
}

/// On-disk cache file shape. Keyed by `<udid>:<bundle>`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CacheFile {
    /// Schema version. Bump on incompatible field changes; readers ignore
    /// unknown versions (treat as empty).
    version: u32,
    entries: HashMap<String, PersistedInstall>,
}

const CACHE_FILE_VERSION: u32 = 1;

fn entry_key(udid: &str, bundle: &str) -> String {
    format!("{udid}:{bundle}")
}

/// Shared install cache. Safe to clone (`Arc` inside).
#[derive(Clone, Default)]
pub struct InstallCache {
    inner: Arc<Mutex<HashMap<InstallKey, InstallOutcome>>>,
    /// Per-(project-root, script-path) locks. Serialises concurrent install
    /// scripts that drive the same build tree (e.g. iOS + Android tauri
    /// builds both using `src-tauri/`): parallel `cargo tauri` parents fight
    /// over shared target-dir locks and WS IPC, causing ECONNREFUSED panics.
    ///
    /// Keying by script path too means unrelated apps under one monorepo
    /// project root don't serialise with each other — only runs that share
    /// both root AND script collide.
    project_locks: ProjectLockMap,
    /// Per-(platform, bundle) build outcomes. Populated by the winning
    /// builder; read by waiters.
    build_outcomes: Arc<Mutex<HashMap<BuildKey, BuildOutcome>>>,
    /// Per-(platform, bundle) mutex that serialises build-winner selection.
    /// Held by the Builder across the full script run; waiters queue on it
    /// and re-check `build_outcomes` once they acquire.
    build_locks: BuildLockMap,
    /// In-memory snapshot of the on-disk persistent cache. Loaded from
    /// `persistent_path` at suite start, written back after each
    /// successful install. `None` until [`InstallCache::load_persistent`]
    /// is called — calls before that get/set treat the cache as empty.
    persistent: Arc<Mutex<HashMap<String, PersistedInstall>>>,
    /// Path to the JSON cache file. `None` disables persistence (loads /
    /// saves are no-ops).
    persistent_path: Arc<Mutex<Option<PathBuf>>>,
    /// The source fingerprint and install settings the in-memory outcomes
    /// above were reached under. The daemon shares one cache across runs, so
    /// a run whose source or settings differ must not reuse them.
    outcomes_fingerprint: Arc<Mutex<Option<(crate::fingerprint::Fingerprint, String)>>>,
}

impl InstallCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a run's installs. Keeps the installs earlier runs made (an app
    /// installed by one run is not installed again by the next) only when
    /// the source and the run's `settings` (its apps' [`install_settings`])
    /// are the same, and never for `--rebuild`. Without this, a run whose
    /// source changed got a cache miss, then reused the earlier run's outcome
    /// and built nothing. A failure is never kept: the next run tries again.
    pub async fn begin_run(
        &self,
        fingerprint: &crate::fingerprint::Fingerprint,
        settings: &str,
        rebuild: bool,
    ) {
        let mut last = self.outcomes_fingerprint.lock().await;
        let current = (fingerprint.clone(), settings.to_string());
        let same = fingerprint.is_some() && last.as_ref() == Some(&current);
        let keep = same && !rebuild;
        self.inner
            .lock()
            .await
            .retain(|_, o| keep && matches!(o, InstallOutcome::Succeeded));
        self.build_outcomes
            .lock()
            .await
            .retain(|_, o| keep && matches!(o, BuildOutcome::Succeeded));
        *last = Some(current);
    }

    pub async fn get(&self, key: &InstallKey) -> Option<InstallOutcome> {
        self.inner.lock().await.get(key).cloned()
    }

    pub async fn set(&self, key: InstallKey, outcome: InstallOutcome) {
        self.inner.lock().await.insert(key, outcome);
    }

    /// Drop the outcome reached for `key`, so the next install runs.
    pub async fn forget(&self, key: &InstallKey) {
        self.inner.lock().await.remove(key);
    }

    /// Get (or create) the serialisation lock for a given (project_root,
    /// script_path) pair. Callers hold the returned guard for the duration
    /// of the install script run to prevent concurrent invocations that
    /// share the same build tree.
    pub async fn project_lock(&self, root: &Path, script: &Path) -> Arc<Mutex<()>> {
        let mut map = self.project_locks.lock().await;
        map.entry((root.to_path_buf(), script.to_path_buf()))
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Configure the on-disk persistent cache and load its contents.
    /// Subsequent [`Self::get_persistent`] / [`Self::set_persistent`] calls
    /// read from / write to `path`. Soft-fails on parse / IO errors —
    /// loads an empty cache and returns `Ok(Some(reason))` describing why,
    /// rather than blocking the suite from running. A corrupt cache should
    /// degrade to "every (udid, bundle) misses" not crash the suite. The
    /// caller surfaces `reason` as an `InstallCacheFileBroken` event so the
    /// warning reaches daemon clients too; a missing file (fresh project)
    /// and a clean load both return `Ok(None)`.
    pub async fn load_persistent(&self, path: PathBuf) -> Result<Option<String>> {
        let mut broken: Option<String> = None;
        let entries = match std::fs::read_to_string(&path) {
            Ok(s) => match serde_json::from_str::<CacheFile>(&s) {
                Ok(file) if file.version == CACHE_FILE_VERSION => file.entries,
                Ok(file) => {
                    broken = Some(format!(
                        "has unknown version {} — treating as empty",
                        file.version
                    ));
                    HashMap::new()
                }
                Err(e) => {
                    broken = Some(format!("unreadable ({e}) — treating as empty"));
                    HashMap::new()
                }
            },
            // Missing file is normal for a fresh project — quiet path.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => {
                broken = Some(format!("unreadable ({e}) — treating as empty"));
                HashMap::new()
            }
        };
        *self.persistent.lock().await = entries;
        *self.persistent_path.lock().await = Some(path);
        Ok(broken)
    }

    /// Get the persisted install entry for `(udid, bundle)`, if any.
    pub async fn get_persistent(&self, udid: &str, bundle: &str) -> Option<PersistedInstall> {
        self.persistent
            .lock()
            .await
            .get(&entry_key(udid, bundle))
            .cloned()
    }

    /// Insert / update the persisted entry for `(udid, bundle)` and write
    /// the whole cache file atomically (tmp + rename). When persistence
    /// is disabled (no `load_persistent` call), this is a no-op.
    pub async fn set_persistent(
        &self,
        udid: &str,
        bundle: &str,
        entry: PersistedInstall,
    ) -> Result<()> {
        let path_opt = self.persistent_path.lock().await.clone();
        let Some(path) = path_opt else {
            return Ok(());
        };
        {
            let mut map = self.persistent.lock().await;
            map.insert(entry_key(udid, bundle), entry);
        }
        self.flush_persistent(&path).await
    }

    /// Remove a persisted entry for `(udid, bundle)`. Used when external
    /// integrity checks fail and we want the cache to forget. Writes
    /// through to disk.
    pub async fn forget_persistent(&self, udid: &str, bundle: &str) -> Result<()> {
        let path_opt = self.persistent_path.lock().await.clone();
        let Some(path) = path_opt else {
            return Ok(());
        };
        let removed = {
            let mut map = self.persistent.lock().await;
            map.remove(&entry_key(udid, bundle)).is_some()
        };
        if removed {
            self.flush_persistent(&path).await?;
        }
        Ok(())
    }

    async fn flush_persistent(&self, path: &Path) -> Result<()> {
        let snapshot = self.persistent.lock().await.clone();
        let file = CacheFile {
            version: CACHE_FILE_VERSION,
            entries: snapshot,
        };
        let json = serde_json::to_string_pretty(&file).context("serialise install cache")?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create cache dir {}", parent.display()))?;
        }
        // Atomic write: tmp + rename so a crash mid-write can't corrupt
        // the cache file. The rename is atomic on the same filesystem.
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json).with_context(|| format!("write cache tmp {}", tmp.display()))?;
        std::fs::rename(&tmp, path)
            .with_context(|| format!("rename cache tmp -> {}", path.display()))?;
        Ok(())
    }

    /// Determine this caller's role in the (platform, bundle) build.
    ///
    /// Fast-path: if the build has already finished, return
    /// `BuildRole::Installed(outcome)` immediately.
    ///
    /// Otherwise acquire the per-key build mutex and re-check under the
    /// lock. If still no outcome, hand the caller a `BuildSlot` (Builder
    /// role). If a winner finished while we queued, return `Installed`.
    pub async fn acquire_build(&self, platform: &str, bundle: &str) -> BuildRole {
        let key: BuildKey = (platform.to_string(), bundle.to_string());

        // Fast-path: already resolved, no need to touch the build-lock map.
        if let Some(outcome) = self.build_outcomes.lock().await.get(&key).cloned() {
            return BuildRole::Installed(outcome);
        }

        // Get or create the per-key build mutex.
        let lock = {
            let mut locks = self.build_locks.lock().await;
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let guard = lock.lock_owned().await;

        // Re-check under the per-key lock — a winner may have finished
        // while we queued.
        if let Some(outcome) = self.build_outcomes.lock().await.get(&key).cloned() {
            return BuildRole::Installed(outcome);
        }

        BuildRole::Build(BuildSlot {
            outcomes: self.build_outcomes.clone(),
            key,
            _guard: guard,
        })
    }
}

/// The script to run and how to invoke it.
#[derive(Clone, Copy)]
pub struct InstallScriptSpec<'a> {
    pub script_path: &'a Path,
    pub working_dir: &'a Path,
    pub install_only: bool,
    /// Extra environment variables injected into the script's process (on top
    /// of the inherited parent env). Resolved from the app's `install_env`
    /// (with `${var}` already interpolated) at the call site. Empty = none.
    pub env: &'a [(String, String)],
    /// Whether this run is a `--rebuild` (golem's install cache was bypassed).
    /// Surfaced to the script as `GOLEM_REBUILD=0|1` so a script that manages
    /// its own remote/build cache (e.g. the Expo/EAS template) can force a
    /// fresh build instead of reusing a prior artifact. Scripts that ignore
    /// it are unaffected.
    pub rebuild: bool,
    /// The environment the script starts from in place of this process's
    /// own (a daemon passes its client's). `None` inherits.
    pub base_env: Option<&'a [(String, String)]>,
}

/// The device + app identity the script installs onto, plus event-labelling
/// fields (`target`, `os_major`).
#[derive(Clone, Copy)]
pub struct InstallDeviceTarget<'a> {
    pub platform: &'a str,
    pub device_udid: &'a str,
    pub bundle_id: &'a str,
    pub app_name: &'a str,
    pub target: &'a str,
    pub os_major: u32,
}

/// Run an install script. Emits `InstallStarted`, `InstallOutput` (per stderr line),
/// and `InstallFinished` events via the provided emitter (when present).
///
/// Stdout is discarded. Stderr is streamed line-by-line via `InstallOutput` events.
///
/// Returns `Ok(())` on exit 0, `Err(...)` on nonzero exit, timeout, or spawn error.
/// The error's `Display` contains exit info + stderr tail (last ~100 lines).
pub async fn run_install_script(
    script: &InstallScriptSpec<'_>,
    device_target: &InstallDeviceTarget<'_>,
    timeout_ms: u64,
    emitter: Option<&DeviceEmitter>,
) -> Result<()> {
    let InstallScriptSpec {
        script_path,
        working_dir,
        install_only,
        env,
        rebuild,
        base_env,
    } = *script;
    let InstallDeviceTarget {
        platform,
        device_udid,
        bundle_id,
        app_name,
        target,
        os_major,
    } = *device_target;
    let start = Instant::now();
    if let Some(e) = emitter {
        e.emit(EventKind::InstallStarted {
            app_name: app_name.to_string(),
            bundle_id: bundle_id.to_string(),
            script_path: script_path.display().to_string(),
            target: target.to_string(),
            os_major,
        });
    }

    let mut args = vec![
        platform.to_string(),
        device_udid.to_string(),
        bundle_id.to_string(),
    ];
    if install_only {
        // Scripts that know the protocol SHALL skip their build step when
        // `$4 == "install-only"` and install the already-built artifact.
        // Scripts that don't check the arg fall back to a full rebuild —
        // correct, just miss the optimisation.
        args.push("install-only".to_string());
    }
    // App-declared `install_env` (already `${var}`-interpolated). Layered on
    // top of the inherited parent env — scripts that ignore unknown vars are
    // unaffected.
    let mut script_env: Vec<(String, String)> =
        env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    // golem-provided builtin: lets a script that owns a remote/build cache
    // (e.g. Expo/EAS) force a fresh build under `--rebuild`.
    script_env.push((
        "GOLEM_REBUILD".to_string(),
        if rebuild { "1" } else { "0" }.to_string(),
    ));
    let opts = golem_common::command::CommandOpts {
        env: script_env,
        current_dir: Some(working_dir.display().to_string()),
        base_env: base_env.map(<[(String, String)]>::to_vec),
        ..Default::default()
    };

    let spawn_result = golem_common::command::runner()
        .spawn_streaming(&script_path.display().to_string(), &args, &opts)
        .await;

    let golem_common::command::StreamingProcess {
        stderr: mut stderr_lines,
        mut child,
    } = match spawn_result {
        Ok(c) => c,
        Err(e) => {
            let err = format!(
                "failed to spawn install script {}: {e}",
                script_path.display()
            );
            if let Some(em) = emitter {
                em.emit(EventKind::InstallFinished {
                    app_name: app_name.to_string(),
                    bundle_id: bundle_id.to_string(),
                    success: false,
                    duration_ms: start.elapsed().as_millis() as u64,
                    exit_code: None,
                    error: Some(err.clone()),
                    code: Some(golem_events::FailureCode::AppInstallScriptNotFound),
                    target: target.to_string(),
                    os_major,
                });
            }
            return Err(golem_events::coded(
                golem_events::FailureCode::AppInstallScriptNotFound,
                anyhow!(err),
            ));
        }
    };

    // Stream stderr line-by-line via events; also keep a tail for error context.
    // Runs as its own task so build progress reaches the user WHILE the script
    // is still running, rather than after it exits.
    let emitter_for_task: Option<DeviceEmitter> = emitter.cloned();
    let app_name_for_task = app_name.to_string();
    // Shared rather than returned by the task: on a timeout, a grandchild
    // (a Gradle daemon, say) can hold stderr open after the script is killed,
    // so the task may never end and the tail must be readable without it.
    let tail: Arc<std::sync::Mutex<std::collections::VecDeque<String>>> = Arc::default();
    let tail_for_task = Arc::clone(&tail);
    let stderr_task = tokio::spawn(async move {
        while let Some(line) = stderr_lines.recv().await {
            if let Some(ref em) = emitter_for_task {
                em.emit(EventKind::InstallOutput {
                    app_name: app_name_for_task.clone(),
                    line: line.clone(),
                });
            }
            let mut tail = tail_for_task.lock().unwrap_or_else(|e| e.into_inner());
            tail.push_back(line);
            if tail.len() > STDERR_TAIL_MAX_LINES {
                tail.pop_front();
            }
        }
    });
    let tail_text = || {
        let tail = tail.lock().unwrap_or_else(|e| e.into_inner());
        tail.iter().cloned().collect::<Vec<_>>().join("\n")
    };

    let wait_result = tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait()).await;

    let (success, exit_code, error_msg, fail_code) = match wait_result {
        Ok(Ok(status)) => {
            let _ = stderr_task.await;
            if status.success {
                (
                    true,
                    status.code,
                    None,
                    golem_events::FailureCode::AppInstallFailed,
                )
            } else {
                let tail_str = tail_text();
                let code = status.code;
                let msg = format!(
                    "install script exited {} for {app_name} on {device_udid}:\n{tail_str}",
                    code.map(|c| c.to_string())
                        .unwrap_or_else(|| "signal".into()),
                );
                (
                    false,
                    code,
                    Some(msg),
                    golem_events::FailureCode::AppInstallFailed,
                )
            }
        }
        Ok(Err(e)) => {
            let _ = stderr_task.await;
            (
                false,
                None,
                Some(format!("install script wait failed: {e}")),
                golem_events::FailureCode::AppInstallFailed,
            )
        }
        Err(_elapsed) => {
            let _ = child.kill().await;
            let _ = tokio::time::timeout(STDERR_DRAIN_AFTER_KILL, stderr_task).await;
            (
                false,
                None,
                Some(format!(
                    "install script timed out after {} for {app_name} on {device_udid}; \
                     set install_timeout_ms on the app to allow longer:\n{}",
                    timeout_text(timeout_ms),
                    tail_text()
                )),
                golem_events::FailureCode::AppInstallTimeout,
            )
        }
    };

    if let Some(em) = emitter {
        em.emit(EventKind::InstallFinished {
            app_name: app_name.to_string(),
            bundle_id: bundle_id.to_string(),
            success,
            duration_ms: start.elapsed().as_millis() as u64,
            exit_code,
            error: error_msg.clone(),
            code: if success { None } else { Some(fail_code) },
            target: target.to_string(),
            os_major,
        });
    }

    if success {
        Ok(())
    } else {
        Err(golem_events::coded(
            fail_code,
            anyhow!(error_msg.unwrap_or_else(|| "install failed".into())),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn git_fp(porcelain: &str) -> crate::fingerprint::Fingerprint {
        crate::fingerprint::Fingerprint::Git {
            rev: "abc".into(),
            porcelain: porcelain.into(),
        }
    }

    async fn outcomes_after(
        first: &crate::fingerprint::Fingerprint,
        second: &crate::fingerprint::Fingerprint,
        rebuild: bool,
    ) -> (Option<InstallOutcome>, bool) {
        let cache = InstallCache::new();
        cache.begin_run(first, "s", false).await;
        let key = ("udid".to_string(), "app".to_string());
        cache.set(key.clone(), InstallOutcome::Succeeded).await;
        if let BuildRole::Build(slot) = cache.acquire_build("ios", "app").await {
            slot.record_success().await;
        }
        cache.begin_run(second, "s", rebuild).await;
        let built = matches!(
            cache.acquire_build("ios", "app").await,
            BuildRole::Installed(_)
        );
        (cache.get(&key).await, built)
    }

    #[tokio::test]
    async fn a_run_with_other_install_settings_installs_again() {
        let cache = InstallCache::new();
        cache.begin_run(&git_fp("x"), "default", false).await;
        let key = ("udid".to_string(), "app".to_string());
        cache.set(key.clone(), InstallOutcome::Succeeded).await;
        cache.begin_run(&git_fp("x"), "test", false).await;
        assert!(cache.get(&key).await.is_none());
    }

    #[tokio::test]
    async fn a_failed_install_is_not_kept_for_the_next_run() {
        let cache = InstallCache::new();
        cache.begin_run(&git_fp("x"), "s", false).await;
        let failed = ("udid".to_string(), "failed".to_string());
        let ok = ("udid".to_string(), "ok".to_string());
        cache
            .set(failed.clone(), InstallOutcome::FailedScript("no".into()))
            .await;
        cache.set(ok.clone(), InstallOutcome::Succeeded).await;
        if let BuildRole::Build(slot) = cache.acquire_build("ios", "failed").await {
            slot.record_failure("no".into()).await;
        }
        cache.begin_run(&git_fp("x"), "s", false).await;
        assert!(cache.get(&failed).await.is_none());
        assert!(matches!(
            cache.get(&ok).await,
            Some(InstallOutcome::Succeeded)
        ));
        assert!(matches!(
            cache.acquire_build("ios", "failed").await,
            BuildRole::Build(_)
        ));
    }

    #[test]
    fn install_settings_differ_by_script_and_env_not_env_order() {
        let a = [
            ("A".to_string(), "1".to_string()),
            ("B".to_string(), "2".to_string()),
        ];
        let b = [
            ("B".to_string(), "2".to_string()),
            ("A".to_string(), "1".to_string()),
        ];
        let s = Path::new("scripts/install.sh");
        assert_eq!(install_settings(s, &a), install_settings(s, &b));
        assert_ne!(install_settings(s, &a), install_settings(s, &a[..1]));
        assert_ne!(
            install_settings(s, &a),
            install_settings(Path::new("scripts/other.sh"), &a)
        );
    }

    #[tokio::test]
    async fn a_run_on_the_same_source_reuses_the_last_runs_installs() {
        let (outcome, built) = outcomes_after(&git_fp("x"), &git_fp("x"), false).await;
        assert!(matches!(outcome, Some(InstallOutcome::Succeeded)));
        assert!(built);
    }

    #[tokio::test]
    async fn a_run_on_changed_source_installs_again() {
        let (outcome, built) = outcomes_after(&git_fp("x"), &git_fp("y"), false).await;
        assert!(
            outcome.is_none(),
            "a cache miss SHALL NOT reuse the last run's install"
        );
        assert!(!built, "nor its build");
    }

    #[tokio::test]
    async fn rebuild_installs_again_on_the_same_source() {
        let (outcome, built) = outcomes_after(&git_fp("x"), &git_fp("x"), true).await;
        assert!(outcome.is_none());
        assert!(!built);
    }

    #[tokio::test]
    async fn no_fingerprint_never_reuses_an_install() {
        let none = crate::fingerprint::Fingerprint::None;
        let (outcome, _) = outcomes_after(&none, &none, false).await;
        assert!(outcome.is_none());
    }

    fn write_script(dir: &Path, body: &str) -> std::path::PathBuf {
        let path = dir.join("install.sh");
        std::fs::write(&path, body).expect("write() SHALL succeed");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path)
                .expect("metadata() SHALL succeed")
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).expect("set_permissions() SHALL succeed");
        }
        path
    }

    #[tokio::test]
    async fn project_lock_serialises_same_root_and_script() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let cache = InstallCache::new();
        let root = Path::new("/tmp/p1");
        let script = Path::new("/tmp/p1/install.sh");
        let in_flight = Arc::new(AtomicU32::new(0));
        let max_seen = Arc::new(AtomicU32::new(0));

        let mut handles = Vec::new();
        for _ in 0..5 {
            let cache = cache.clone();
            let in_flight = in_flight.clone();
            let max_seen = max_seen.clone();
            handles.push(tokio::spawn(async move {
                let lock = cache.project_lock(root, script).await;
                let _g = lock.lock().await;
                let n = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen.fetch_max(n, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for h in handles {
            h.await.expect("async operation SHALL succeed");
        }
        assert_eq!(
            max_seen.load(Ordering::SeqCst),
            1,
            "same (root, script) install SHALL be serialised (at most 1 in-flight)"
        );
    }

    #[tokio::test]
    async fn project_lock_independent_per_root() {
        let cache = InstallCache::new();
        let s = Path::new("/tmp/shared.sh");
        let a = cache.project_lock(Path::new("/tmp/a"), s).await;
        let b = cache.project_lock(Path::new("/tmp/b"), s).await;
        let _ga = a.lock().await;
        // Different root SHALL not block.
        let _gb = tokio::time::timeout(Duration::from_millis(100), b.lock())
            .await
            .expect("different-root locks SHALL be independent");
    }

    #[tokio::test]
    async fn project_lock_independent_per_script_within_same_root() {
        let cache = InstallCache::new();
        let root = Path::new("/tmp/monorepo");
        let a = cache
            .project_lock(root, Path::new("/tmp/monorepo/app-a.sh"))
            .await;
        let b = cache
            .project_lock(root, Path::new("/tmp/monorepo/app-b.sh"))
            .await;
        let _ga = a.lock().await;
        // Different script within same root SHALL NOT block (monorepo case).
        let _gb = tokio::time::timeout(Duration::from_millis(100), b.lock())
            .await
            .expect("locks for different scripts SHALL be independent");
    }

    #[tokio::test]
    async fn persistent_load_missing_file_is_empty_ok() {
        let tmp = tempdir().expect("tempdir() SHALL succeed");
        let path = tmp.path().join("install-cache.json");
        let cache = InstallCache::new();
        cache
            .load_persistent(path)
            .await
            .expect("async operation SHALL succeed");
        assert!(cache.get_persistent("u-1", "com.x").await.is_none());
    }

    #[tokio::test]
    async fn persistent_set_then_get_in_same_session() {
        let tmp = tempdir().expect("tempdir() SHALL succeed");
        let path = tmp.path().join("install-cache.json");
        let cache = InstallCache::new();
        cache
            .load_persistent(path.clone())
            .await
            .expect("async operation SHALL succeed");
        let entry = PersistedInstall {
            fingerprint: Fingerprint::Git {
                rev: "abc".into(),
                porcelain: "def".into(),
            },
            device_install_time: None,
            installed_version: Some("0.1.0".into()),
            installed_at: chrono::Utc::now(),
            settings: String::new(),
        };
        cache
            .set_persistent("u-1", "com.x", entry.clone())
            .await
            .expect("async operation SHALL succeed");
        let got = cache
            .get_persistent("u-1", "com.x")
            .await
            .expect("async operation SHALL succeed");
        assert_eq!(got, entry);
        // The file SHALL exist after a set.
        assert!(path.exists(), "set_persistent SHALL write the file");
    }

    #[tokio::test]
    async fn persistent_round_trip_across_caches() {
        let tmp = tempdir().expect("tempdir() SHALL succeed");
        let path = tmp.path().join("install-cache.json");

        let entry = PersistedInstall {
            fingerprint: Fingerprint::Content { hash: "abc".into() },
            device_install_time: None,
            installed_version: None,
            installed_at: chrono::Utc::now(),
            settings: String::new(),
        };

        let cache_a = InstallCache::new();
        cache_a
            .load_persistent(path.clone())
            .await
            .expect("async operation SHALL succeed");
        cache_a
            .set_persistent("u-9", "com.y", entry.clone())
            .await
            .expect("async operation SHALL succeed");

        let cache_b = InstallCache::new();
        cache_b
            .load_persistent(path)
            .await
            .expect("async operation SHALL succeed");
        let got = cache_b
            .get_persistent("u-9", "com.y")
            .await
            .expect("async operation SHALL succeed");
        assert_eq!(
            got, entry,
            "fresh cache SHALL load entries written by another"
        );
    }

    #[tokio::test]
    async fn persistent_corrupt_file_treated_as_empty() {
        let tmp = tempdir().expect("tempdir() SHALL succeed");
        let path = tmp.path().join("install-cache.json");
        std::fs::write(&path, "{not json").expect("write() SHALL succeed");
        let cache = InstallCache::new();
        let reason = cache
            .load_persistent(path)
            .await
            .expect("async operation SHALL succeed");
        assert!(
            matches!(&reason, Some(r) if r.contains("unreadable")),
            "corrupt cache SHALL report an unreadable reason, got {reason:?}"
        );
        assert!(
            cache.get_persistent("u-1", "com.x").await.is_none(),
            "corrupt cache SHALL not block startup"
        );
    }

    #[tokio::test]
    async fn persistent_unknown_version_treated_as_empty() {
        let tmp = tempdir().expect("tempdir() SHALL succeed");
        let path = tmp.path().join("install-cache.json");
        std::fs::write(&path, r#"{"version": 99, "entries": {}}"#).expect("write() SHALL succeed");
        let cache = InstallCache::new();
        let reason = cache
            .load_persistent(path)
            .await
            .expect("async operation SHALL succeed");
        assert!(
            matches!(&reason, Some(r) if r.contains("unknown version 99")),
            "unknown-version cache SHALL report the version, got {reason:?}"
        );
        assert!(cache.get_persistent("u-1", "com.x").await.is_none());
    }

    #[tokio::test]
    async fn persistent_missing_file_returns_no_warning() {
        let tmp = tempdir().expect("tempdir() SHALL succeed");
        // Never written — a fresh project's cache is simply absent.
        let path = tmp.path().join("install-cache.json");
        let cache = InstallCache::new();
        let reason = cache
            .load_persistent(path)
            .await
            .expect("async operation SHALL succeed");
        assert!(
            reason.is_none(),
            "a missing cache file is normal and SHALL NOT warn, got {reason:?}"
        );
    }

    #[tokio::test]
    async fn persistent_no_load_means_set_is_noop() {
        let cache = InstallCache::new();
        let entry = PersistedInstall {
            fingerprint: Fingerprint::None,
            device_install_time: None,
            installed_version: None,
            installed_at: chrono::Utc::now(),
            settings: String::new(),
        };
        // Should not error, just nothing happens.
        cache
            .set_persistent("u-1", "com.x", entry)
            .await
            .expect("async operation SHALL succeed");
        // get returns None because the in-memory map remains empty.
        assert!(cache.get_persistent("u-1", "com.x").await.is_none());
    }

    #[tokio::test]
    async fn persistent_forget_removes_entry() {
        let tmp = tempdir().expect("tempdir() SHALL succeed");
        let path = tmp.path().join("install-cache.json");
        let cache = InstallCache::new();
        cache
            .load_persistent(path)
            .await
            .expect("async operation SHALL succeed");
        let entry = PersistedInstall {
            fingerprint: Fingerprint::None,
            device_install_time: None,
            installed_version: None,
            installed_at: chrono::Utc::now(),
            settings: String::new(),
        };
        cache
            .set_persistent("u-1", "com.x", entry)
            .await
            .expect("async operation SHALL succeed");
        cache
            .forget_persistent("u-1", "com.x")
            .await
            .expect("async operation SHALL succeed");
        assert!(cache.get_persistent("u-1", "com.x").await.is_none());
    }

    #[tokio::test]
    async fn install_cache_basic() {
        let cache = InstallCache::new();
        let key = ("udid-1".to_string(), "com.x".to_string());
        assert!(cache.get(&key).await.is_none());
        cache.set(key.clone(), InstallOutcome::Succeeded).await;
        assert!(matches!(
            cache.get(&key).await,
            Some(InstallOutcome::Succeeded)
        ));
    }

    #[tokio::test]
    async fn script_exit_0_succeeds() {
        let script = std::path::Path::new("/does/not/need/to/exist.sh");
        let (fake, _guard) = faked(script, &["running"], Some(0));
        let _ = &fake;
        let result = run_install_script(&spec(script, &[]), &target(), 5_000, None).await;
        assert!(result.is_ok(), "exit 0 SHALL be ok: {result:?}");
    }

    #[tokio::test]
    async fn script_exit_nonzero_fails_with_stderr() {
        let script = std::path::Path::new("/does/not/need/to/exist.sh");
        let (fake, _guard) = faked(script, &["build failed: missing signing"], Some(1));
        let _ = &fake;
        let result = run_install_script(&spec(script, &[]), &target(), 5_000, None).await;
        assert!(result.is_err());
        let err = format!("{}", result.expect_err("operation SHALL fail"));
        assert!(
            err.contains("exited 1"),
            "error SHALL include exit code: {err}"
        );
        assert!(
            err.contains("missing signing"),
            "error SHALL include stderr tail: {err}"
        );
    }

    #[tokio::test]
    async fn script_timeout_kills_process() {
        let script = std::path::Path::new("/does/not/need/to/exist.sh");
        let key = stream_key(script);
        let fake = Arc::new(golem_common::command::FakeCommandRunner::new());
        // `None` = a child that never exits, so the caller's own timeout is
        // what ends the wait. A fake returning a canned exit status would let
        // this test pass without the timeout path ever running.
        fake.expect_stream(
            &key.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            &[],
            None,
        );
        let _guard = golem_common::command::set_test_runner(Arc::clone(&fake) as Arc<_>);

        let result = run_install_script(&spec(script, &[]), &target(), 200, None).await;

        let err = result.expect_err("a child that never exits SHALL time out");
        assert!(
            format!("{err}").contains("timed out after 200 ms"),
            "SHALL report a timeout: {err}"
        );
        assert!(
            fake.stream_was_killed(),
            "the timed-out child SHALL be killed, not left running"
        );
    }

    #[tokio::test]
    async fn a_timeout_names_the_setting_and_keeps_the_stderr_tail() {
        let script = std::path::Path::new("/does/not/need/to/exist.sh");
        let key = stream_key(script);
        let fake = Arc::new(golem_common::command::FakeCommandRunner::new());
        fake.expect_stream(
            &key.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            &["Waiting for build to complete", "build queued"],
            None,
        );
        let _guard = golem_common::command::set_test_runner(Arc::clone(&fake) as Arc<_>);

        let err = run_install_script(&spec(script, &[]), &target(), 200, None)
            .await
            .expect_err("a child that never exits SHALL time out");
        let msg = format!("{err}");
        assert!(msg.contains("install_timeout_ms"), "{msg}");
        assert!(
            msg.contains("Waiting for build to complete\nbuild queued"),
            "the timeout SHALL carry the stderr tail: {msg}"
        );
    }

    #[test]
    fn a_timeout_reads_in_the_largest_whole_unit() {
        assert_eq!(timeout_text(DEFAULT_INSTALL_TIMEOUT_MS), "30 min");
        assert_eq!(timeout_text(90_000), "90 s");
        assert_eq!(timeout_text(200), "200 ms");
    }

    fn spec<'a>(script: &'a std::path::Path, env: &'a [(String, String)]) -> InstallScriptSpec<'a> {
        InstallScriptSpec {
            script_path: script,
            working_dir: std::path::Path::new("/tmp/golem-test-wd"),
            install_only: false,
            env,
            rebuild: false,
            base_env: None,
        }
    }

    fn target() -> InstallDeviceTarget<'static> {
        InstallDeviceTarget {
            platform: "android",
            device_udid: "emulator-5554",
            bundle_id: "com.example.app",
            app_name: "app",
            target: "test target",
            os_major: 0,
        }
    }

    /// Install a fake scripted with `lines` then `exit`, keyed on this script.
    /// Returns the fake plus the restoring guard — bind the guard, or the
    /// override is dropped before the code under test runs.
    fn faked(
        script: &std::path::Path,
        lines: &[&str],
        exit: Option<i32>,
    ) -> (
        Arc<golem_common::command::FakeCommandRunner>,
        golem_common::command::TestRunnerGuard,
    ) {
        let key = stream_key(script);
        let fake = Arc::new(golem_common::command::FakeCommandRunner::new());
        fake.expect_stream(
            &key.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            lines,
            exit,
        );
        let guard = golem_common::command::set_test_runner(Arc::clone(&fake) as Arc<_>);
        (fake, guard)
    }

    /// Script path + the three positional args, as the fake keys on them.
    fn stream_key(script: &std::path::Path) -> Vec<String> {
        vec![
            script.display().to_string(),
            "android".to_string(),
            "emulator-5554".to_string(),
            "com.example.app".to_string(),
        ]
    }

    #[tokio::test]
    async fn install_env_and_rebuild_flag_are_composed_into_the_child_env() {
        let script = std::path::Path::new("/does/not/need/to/exist.sh");
        let key = stream_key(script);
        let fake = Arc::new(golem_common::command::FakeCommandRunner::new());
        fake.expect_stream(
            &key.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            &[],
            Some(0),
        );
        let _guard = golem_common::command::set_test_runner(Arc::clone(&fake) as Arc<_>);

        let env = vec![
            ("APP_ENV".to_string(), "staging".to_string()),
            ("SANDBOX_ID".to_string(), "12345".to_string()),
        ];
        let result = run_install_script(&spec(script, &env), &target(), 5_000, None).await;
        assert!(result.is_ok(), "SHALL succeed: {result:?}");

        let opts = fake.recorded_stream_opts();
        let env_got = &opts[0].env;
        assert!(
            env_got.contains(&("APP_ENV".to_string(), "staging".to_string())),
            "install_env SHALL reach the child env: {env_got:?}"
        );
        assert!(
            env_got.contains(&("SANDBOX_ID".to_string(), "12345".to_string())),
            "install_env SHALL reach the child env: {env_got:?}"
        );
        assert!(
            env_got.contains(&("GOLEM_REBUILD".to_string(), "0".to_string())),
            "GOLEM_REBUILD SHALL default to 0: {env_got:?}"
        );
    }

    #[tokio::test]
    async fn a_base_env_replaces_the_inherited_environment() {
        let script = std::path::Path::new("/does/not/need/to/exist.sh");
        let key = stream_key(script);
        let fake = Arc::new(golem_common::command::FakeCommandRunner::new());
        fake.expect_stream(
            &key.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            &[],
            Some(0),
        );
        let _guard = golem_common::command::set_test_runner(Arc::clone(&fake) as Arc<_>);

        let base = vec![("BUILD_TYPE".to_string(), "release".to_string())];
        let spec = InstallScriptSpec {
            base_env: Some(&base),
            ..spec(script, &[])
        };
        run_install_script(&spec, &target(), 5_000, None)
            .await
            .expect("SHALL succeed");

        assert_eq!(
            fake.recorded_stream_opts()[0].base_env.as_deref(),
            Some(base.as_slice()),
            "the client's environment SHALL reach the script as its base"
        );
    }

    #[tokio::test]
    async fn rebuild_sets_the_golem_rebuild_flag() {
        for (rebuild, want) in [(true, "1"), (false, "0")] {
            let script = std::path::Path::new("/does/not/need/to/exist.sh");
            let key = stream_key(script);
            let fake = Arc::new(golem_common::command::FakeCommandRunner::new());
            fake.expect_stream(
                &key.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
                &[],
                Some(0),
            );
            let _guard = golem_common::command::set_test_runner(Arc::clone(&fake) as Arc<_>);

            let mut spec = spec(script, &[]);
            spec.rebuild = rebuild;
            let result = run_install_script(&spec, &target(), 5_000, None).await;
            assert!(result.is_ok(), "SHALL succeed: {result:?}");

            let opts = fake.recorded_stream_opts();
            assert!(
                opts[0]
                    .env
                    .contains(&("GOLEM_REBUILD".to_string(), want.to_string())),
                "rebuild={rebuild} SHALL set GOLEM_REBUILD={want}: {:?}",
                opts[0].env
            );
        }
    }

    #[tokio::test]
    async fn the_script_is_run_in_the_configured_working_dir() {
        let script = std::path::Path::new("/does/not/need/to/exist.sh");
        let key = stream_key(script);
        let fake = Arc::new(golem_common::command::FakeCommandRunner::new());
        fake.expect_stream(
            &key.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            &[],
            Some(0),
        );
        let _guard = golem_common::command::set_test_runner(Arc::clone(&fake) as Arc<_>);

        let result = run_install_script(&spec(script, &[]), &target(), 5_000, None).await;
        assert!(result.is_ok(), "SHALL succeed: {result:?}");
        assert_eq!(
            fake.recorded_stream_opts()[0].current_dir.as_deref(),
            Some("/tmp/golem-test-wd"),
            "SHALL run in the configured working_dir"
        );
    }

    /// The fake proves golem composes args/env/cwd; only a real process proves
    /// the seam's real implementation DELIVERS them. One end-to-end spawn
    /// covers all three at once, so the rest of the suite need not spawn.
    #[tokio::test]
    async fn a_real_script_receives_the_args_env_and_working_dir() {
        let tmp = tempdir().expect("tempdir() SHALL succeed");
        let out_file = tmp.path().join("seen.txt");
        std::fs::write(tmp.path().join("marker.txt"), "hello").expect("write() SHALL succeed");
        let script = write_script(
            tmp.path(),
            &format!(
                "#!/bin/sh\ntest -f ./marker.txt || exit 9\necho \"$1|$2|$3|$APP_ENV|$GOLEM_REBUILD\" > {}\nexit 0\n",
                out_file.display()
            ),
        );
        let env = vec![("APP_ENV".to_string(), "staging".to_string())];
        let result = run_install_script(
            &InstallScriptSpec {
                script_path: &script,
                working_dir: tmp.path(),
                install_only: false,
                env: &env,
                rebuild: true,
                base_env: None,
            },
            &target(),
            5_000,
            None,
        )
        .await;
        assert!(result.is_ok(), "SHALL succeed: {result:?}");
        let seen = std::fs::read_to_string(&out_file).expect("read_to_string() SHALL succeed");
        assert_eq!(
            seen.trim(),
            "android|emulator-5554|com.example.app|staging|1",
            "the real seam SHALL deliver args, install_env, GOLEM_REBUILD and cwd"
        );
    }

    #[tokio::test]
    async fn script_install_only_passes_fourth_arg() {
        let script = std::path::Path::new("/does/not/need/to/exist.sh");
        let mut key = stream_key(script);
        key.push("install-only".to_string());
        let fake = Arc::new(golem_common::command::FakeCommandRunner::new());
        fake.expect_stream(
            &key.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            &[],
            Some(0),
        );
        let _guard = golem_common::command::set_test_runner(Arc::clone(&fake) as Arc<_>);

        let mut spec = spec(script, &[]);
        spec.install_only = true;
        // The fake is keyed on the exact argv, so an un-scripted invocation
        // errors — reaching Ok IS the assertion that `install-only` was $4.
        let result = run_install_script(&spec, &target(), 5_000, None).await;
        assert!(result.is_ok(), "SHALL pass install-only as $4: {result:?}");
        assert_eq!(fake.recorded()[0], key, "argv SHALL match exactly");
    }

    #[tokio::test]
    async fn script_full_build_omits_fourth_arg() {
        let script = std::path::Path::new("/does/not/need/to/exist.sh");
        let key = stream_key(script);
        let (fake, _guard) = faked(script, &[], Some(0));

        let result = run_install_script(&spec(script, &[]), &target(), 5_000, None).await;
        assert!(result.is_ok(), "SHALL succeed: {result:?}");
        assert_eq!(
            fake.recorded()[0],
            key,
            "a full build SHALL pass exactly three args, no install-only"
        );
    }

    #[tokio::test]
    async fn acquire_build_winner_selected_once_under_concurrency() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let cache = InstallCache::new();
        let builder_count = Arc::new(AtomicU32::new(0));
        let installed_count = Arc::new(AtomicU32::new(0));

        let mut handles = Vec::new();
        for _ in 0..5 {
            let cache = cache.clone();
            let bc = builder_count.clone();
            let ic = installed_count.clone();
            handles.push(tokio::spawn(async move {
                match cache.acquire_build("ios", "com.x").await {
                    BuildRole::Build(slot) => {
                        bc.fetch_add(1, Ordering::SeqCst);
                        // Simulate build work so waiters actually queue.
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        slot.record_success().await;
                    }
                    BuildRole::Installed(_) => {
                        ic.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }));
        }
        for h in handles {
            h.await.expect("async operation SHALL succeed");
        }

        assert_eq!(
            builder_count.load(Ordering::SeqCst),
            1,
            "exactly one Builder SHALL be elected"
        );
        assert_eq!(
            installed_count.load(Ordering::SeqCst),
            4,
            "other 4 callers SHALL see Installed"
        );
    }

    #[tokio::test]
    async fn acquire_build_failure_propagates_to_waiters() {
        let cache = InstallCache::new();

        // First caller is Builder; records failure.
        match cache.acquire_build("ios", "com.y").await {
            BuildRole::Build(slot) => slot.record_failure("build bust".into()).await,
            _ => panic!("first caller SHALL be Builder"),
        }

        // Second caller sees the failure.
        match cache.acquire_build("ios", "com.y").await {
            BuildRole::Installed(BuildOutcome::Failed(err)) => {
                assert_eq!(err, "build bust");
            }
            _ => panic!("second caller SHALL see Installed(Failed)"),
        }
    }

    #[tokio::test]
    async fn acquire_build_builder_drop_without_record_allows_retry() {
        let cache = InstallCache::new();

        // First caller becomes Builder but drops without recording
        // (simulates panic / early return).
        {
            match cache.acquire_build("ios", "com.z").await {
                BuildRole::Build(_slot) => { /* drop without recording */ }
                _ => panic!("first SHALL be Builder"),
            }
        }

        // Second caller SHALL also become Builder (no outcome stored).
        match cache.acquire_build("ios", "com.z").await {
            BuildRole::Build(slot) => slot.record_success().await,
            _ => panic!("second SHALL be Builder after drop without record"),
        }

        // Third sees the success.
        match cache.acquire_build("ios", "com.z").await {
            BuildRole::Installed(BuildOutcome::Succeeded) => {}
            _ => panic!("third SHALL see Installed(Succeeded)"),
        }
    }

    #[tokio::test]
    async fn spawn_failure_yields_script_not_found_code() {
        // 1. A nonexistent script SHALL fail to spawn and surface
        //    AppInstallScriptNotFound (not the generic install-failed code).
        let tmp = tempdir().expect("tempdir");
        let missing = tmp.path().join("does-not-exist.sh");
        let result = run_install_script(
            &InstallScriptSpec {
                script_path: &missing,
                working_dir: tmp.path(),
                install_only: false,
                env: &[],
                rebuild: false,
                base_env: None,
            },
            &InstallDeviceTarget {
                platform: "ios",
                device_udid: "udid-1",
                bundle_id: "com.x",
                app_name: "app",
                target: "test target",
                os_major: 0,
            },
            5_000,
            None,
        )
        .await;
        let err = result.expect_err("spawning a missing script SHALL fail");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(golem_events::FailureCode::AppInstallScriptNotFound),
            "spawn failure SHALL be coded AppInstallScriptNotFound: {err:#}"
        );
        assert!(
            format!("{err:#}").contains("failed to spawn install script"),
            "error SHALL mention the spawn failure: {err:#}"
        );
    }

    #[tokio::test]
    async fn nonzero_exit_is_coded_install_failed() {
        // 2. A nonzero script exit SHALL be coded AppInstallFailed.
        let tmp = tempdir().expect("tempdir");
        let script = write_script(tmp.path(), "#!/bin/sh\nexit 3\n");
        let result = run_install_script(
            &InstallScriptSpec {
                script_path: &script,
                working_dir: tmp.path(),
                install_only: false,
                env: &[],
                rebuild: false,
                base_env: None,
            },
            &InstallDeviceTarget {
                platform: "ios",
                device_udid: "udid-1",
                bundle_id: "com.x",
                app_name: "app",
                target: "test target",
                os_major: 0,
            },
            5_000,
            None,
        )
        .await;
        let err = result.expect_err("nonzero exit SHALL fail");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(golem_events::FailureCode::AppInstallFailed),
            "nonzero exit SHALL be coded AppInstallFailed: {err:#}"
        );
    }

    #[tokio::test]
    async fn timeout_is_coded_install_timeout() {
        // 3. A timed-out script SHALL be coded AppInstallTimeout (distinct
        //    from the plain exit-failure code).
        let tmp = tempdir().expect("tempdir");
        let script = write_script(tmp.path(), "#!/bin/sh\nsleep 10\n");
        let result = run_install_script(
            &InstallScriptSpec {
                script_path: &script,
                working_dir: tmp.path(),
                install_only: false,
                env: &[],
                rebuild: false,
                base_env: None,
            },
            &InstallDeviceTarget {
                platform: "ios",
                device_udid: "udid-1",
                bundle_id: "com.x",
                app_name: "app",
                target: "test target",
                os_major: 0,
            },
            200,
            None,
        )
        .await;
        let err = result.expect_err("timeout SHALL fail");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(golem_events::FailureCode::AppInstallTimeout),
            "timeout SHALL be coded AppInstallTimeout: {err:#}"
        );
    }

    #[tokio::test]
    async fn success_emits_started_and_finished_events() {
        // 4. On exit 0, an emitter SHALL receive InstallStarted (with the
        //    target/os_major fields plumbed) followed by a successful
        //    InstallFinished.
        use golem_events::channel::event_channel;
        use golem_events::DeviceId;
        let (sender, subs) = event_channel();
        let mut rx = subs.subscribe();
        let emitter = DeviceEmitter::new(sender, DeviceId("ios/sim".into()));

        let script = std::path::Path::new("/does/not/need/to/exist.sh");
        let (fake, _guard) = faked(script, &[], Some(0));
        let _ = &fake;
        let mut tgt = target();
        tgt.target = "iPhone 16e (ios/v18/phone)";
        tgt.os_major = 18;
        let result = run_install_script(&spec(script, &[]), &tgt, 5_000, Some(&emitter)).await;
        assert!(result.is_ok(), "exit 0 SHALL be ok: {result:?}");

        let first = rx.recv().await.expect("SHALL receive InstallStarted");
        match first.kind {
            EventKind::InstallStarted {
                app_name,
                bundle_id,
                target,
                os_major,
                ..
            } => {
                assert_eq!(app_name, "app", "InstallStarted SHALL carry app_name");
                assert_eq!(
                    bundle_id, "com.example.app",
                    "InstallStarted SHALL carry bundle_id"
                );
                assert_eq!(
                    target, "iPhone 16e (ios/v18/phone)",
                    "InstallStarted SHALL carry the target string verbatim"
                );
                assert_eq!(os_major, 18, "InstallStarted SHALL carry os_major");
            }
            other => panic!("first event SHALL be InstallStarted, got {other:?}"),
        }

        // The next event(s) may include InstallOutput; find InstallFinished.
        loop {
            let ev = rx.recv().await.expect("SHALL receive InstallFinished");
            if let EventKind::InstallFinished {
                success,
                exit_code,
                error,
                code,
                os_major,
                ..
            } = ev.kind
            {
                assert!(success, "exit 0 SHALL emit success=true");
                assert_eq!(exit_code, Some(0), "success SHALL report exit_code 0");
                assert!(error.is_none(), "success SHALL carry no error");
                assert!(code.is_none(), "success SHALL carry no failure code");
                assert_eq!(os_major, 18, "InstallFinished SHALL echo os_major");
                break;
            }
        }
    }

    #[tokio::test]
    async fn stderr_lines_are_streamed_as_install_output_events() {
        // 5. Each stderr line SHALL be emitted as an InstallOutput event,
        //    tagged with the app name, in order.
        use golem_events::channel::event_channel;
        use golem_events::DeviceId;
        let (sender, subs) = event_channel();
        let mut rx = subs.subscribe();
        let emitter = DeviceEmitter::new(sender, DeviceId("ios/sim".into()));

        let script = std::path::Path::new("/does/not/need/to/exist.sh");
        let (fake, _guard) = faked(script, &["line-one", "line-two"], Some(0));
        let _ = &fake;
        let mut tgt = target();
        tgt.app_name = "myapp";
        let result = run_install_script(&spec(script, &[]), &tgt, 5_000, Some(&emitter)).await;
        assert!(result.is_ok(), "exit 0 SHALL be ok: {result:?}");

        let mut output_lines = Vec::new();
        // Drain all events; collect the InstallOutput lines.
        while let Ok(ev) = rx.try_recv() {
            if let EventKind::InstallOutput { app_name, line } = ev.kind {
                assert_eq!(app_name, "myapp", "InstallOutput SHALL carry the app name");
                output_lines.push(line);
            }
        }
        assert_eq!(
            output_lines,
            vec!["line-one".to_string(), "line-two".to_string()],
            "every stderr line SHALL be streamed as InstallOutput in order"
        );
    }

    #[tokio::test]
    async fn failure_emits_finished_with_code_and_error() {
        // 6. On nonzero exit, the emitted InstallFinished SHALL carry
        //    success=false, the exit code, an error message, and the
        //    AppInstallFailed failure code.
        use golem_events::channel::event_channel;
        use golem_events::DeviceId;
        let (sender, subs) = event_channel();
        let mut rx = subs.subscribe();
        let emitter = DeviceEmitter::new(sender, DeviceId("ios/sim".into()));

        let tmp = tempdir().expect("tempdir");
        let script = write_script(tmp.path(), "#!/bin/sh\necho boom >&2\nexit 7\n");
        let result = run_install_script(
            &InstallScriptSpec {
                script_path: &script,
                working_dir: tmp.path(),
                install_only: false,
                env: &[],
                rebuild: false,
                base_env: None,
            },
            &InstallDeviceTarget {
                platform: "ios",
                device_udid: "udid-1",
                bundle_id: "com.x",
                app_name: "app",
                target: "test target",
                os_major: 0,
            },
            5_000,
            Some(&emitter),
        )
        .await;
        assert!(result.is_err(), "exit 7 SHALL fail");

        loop {
            let ev = rx.recv().await.expect("SHALL receive InstallFinished");
            if let EventKind::InstallFinished {
                success,
                exit_code,
                error,
                code,
                ..
            } = ev.kind
            {
                assert!(!success, "nonzero exit SHALL emit success=false");
                assert_eq!(
                    exit_code,
                    Some(7),
                    "InstallFinished SHALL report the exit code"
                );
                assert!(error.is_some(), "failure SHALL carry an error message");
                assert_eq!(
                    code,
                    Some(golem_events::FailureCode::AppInstallFailed),
                    "failure SHALL carry AppInstallFailed code"
                );
                break;
            }
        }
    }

    #[tokio::test]
    async fn forget_persistent_disabled_is_noop_ok() {
        // 7. With persistence never loaded, forget_persistent SHALL be a
        //    no-op that returns Ok (no path configured).
        let cache = InstallCache::new();
        cache
            .forget_persistent("u-1", "com.x")
            .await
            .expect("forget without a configured path SHALL be a no-op Ok");
    }

    #[tokio::test]
    async fn forget_persistent_missing_entry_is_ok() {
        // 8. Forgetting an entry that was never set SHALL be Ok and not
        //    create/alter the cache file (nothing removed -> no flush).
        let tmp = tempdir().expect("tempdir");
        let path = tmp.path().join("install-cache.json");
        let cache = InstallCache::new();
        cache.load_persistent(path.clone()).await.expect("load");
        cache
            .forget_persistent("u-1", "com.absent")
            .await
            .expect("forgetting an absent entry SHALL be Ok");
        assert!(
            !path.exists(),
            "forgetting an absent entry SHALL NOT write the cache file"
        );
    }

    #[tokio::test]
    async fn set_persistent_creates_missing_parent_dirs() {
        // 9. flush_persistent SHALL create missing parent directories so a
        //    set into a not-yet-existing cache dir succeeds.
        let tmp = tempdir().expect("tempdir");
        let path = tmp
            .path()
            .join("nested")
            .join("dir")
            .join("install-cache.json");
        let cache = InstallCache::new();
        cache.load_persistent(path.clone()).await.expect("load");
        let entry = PersistedInstall {
            fingerprint: Fingerprint::None,
            device_install_time: None,
            installed_version: None,
            installed_at: chrono::Utc::now(),
            settings: String::new(),
        };
        cache
            .set_persistent("u-1", "com.x", entry)
            .await
            .expect("set into a missing parent dir SHALL create it and succeed");
        assert!(
            path.exists(),
            "set_persistent SHALL create parent dirs and write the file"
        );
    }

    #[tokio::test]
    async fn acquire_build_fast_path_after_resolution() {
        // 10. Once an outcome is recorded, a fresh acquire SHALL take the
        //     fast path and return Installed without becoming a Builder.
        let cache = InstallCache::new();
        match cache.acquire_build("ios", "com.fast").await {
            BuildRole::Build(slot) => slot.record_success().await,
            _ => panic!("first caller SHALL be Builder"),
        }
        match cache.acquire_build("ios", "com.fast").await {
            BuildRole::Installed(BuildOutcome::Succeeded) => {}
            _ => panic!("resolved key SHALL return Installed(Succeeded) on fast path"),
        }
    }

    #[tokio::test]
    async fn acquire_build_keys_are_per_platform_and_bundle() {
        let cache = InstallCache::new();
        // iOS / com.a builds successfully.
        match cache.acquire_build("ios", "com.a").await {
            BuildRole::Build(slot) => slot.record_success().await,
            _ => panic!(),
        }
        // Android / com.a SHALL still be a fresh build (different platform).
        match cache.acquire_build("android", "com.a").await {
            BuildRole::Build(slot) => slot.record_success().await,
            _ => panic!("android/com.a SHALL be its own build"),
        }
        // iOS / com.b SHALL still be fresh (different bundle).
        match cache.acquire_build("ios", "com.b").await {
            BuildRole::Build(_) => {}
            _ => panic!("ios/com.b SHALL be its own build"),
        }
    }
}
