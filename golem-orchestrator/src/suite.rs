use std::path::{Path, PathBuf};
use std::time::Instant;

use std::sync::Arc;

use crate::{device_matches_slot, plan, CoverageGroup, DeviceSlot, FlowRun, InstallEntry};
use anyhow::Result;
use golem_devices::{DeviceInfo, DeviceState, Platform};
use golem_driver::android::AndroidDriver;
use golem_driver::ios::IosDriver;
use golem_driver::PlatformDriver;
use golem_parser::FlowFile;
use golem_report::{FlowReport, SuiteReport};
use golem_runner::capture::CaptureConfig;
use golem_runner::context::ExecutionContext;
use golem_runner::executor::execute_flow_with_teardown;
use golem_vars::VariableStore;

use crate::companion_paths::{find_android_apk, find_android_main_apk, find_companion_path};
use crate::install_cache::{evaluate_cache_gates, rank_by_install_cache, CacheVerdict};

/// Recognise transient install-script errors that warrant a single
/// retry. The artifact has already been built at this point; the retry
/// runs the script with `install-only` so only the install step (e.g.
/// `simctl install`, `adb install`) is re-attempted.
///
/// Conservative match list — only patterns observed in real flake reports
/// where retrying actually helped. Adding patterns liberally would mask
/// genuine failures behind a 3s delay; better to fail fast on unknowns
/// and add the pattern explicitly when a new transient is identified.
fn is_transient_install_error(err: &str) -> bool {
    if is_coresimulator_ipc_blip(err) {
        return true;
    }
    // adb's intermittent "device offline" race during emulator early boot.
    // Often clears within a couple seconds.
    if err.contains("error: device offline") || err.contains("error: device not found") {
        return true;
    }
    // Android package-manager service not yet ready during emu boot.
    // `adb install` hits the framework before `system_server`'s
    // `package` service has registered, surfaced as:
    //   "cmd: Can't find service: package"
    // Clears as soon as the service binds (a few seconds after
    // sys.boot_completed). The pre-install boot probe should catch
    // this at the source, but keep the classifier as a backstop.
    if err.contains("Can't find service: package") {
        return true;
    }
    false
}

/// Block until `device` can accept an install, whichever platform it is.
///
/// Exhaustive `match` on purpose — no `_` arm, so a third platform has to
/// state its own readiness gate rather than silently inheriting "ready".
async fn wait_for_install_readiness(device: &DeviceInfo) -> anyhow::Result<()> {
    match device.platform {
        Platform::Android => wait_for_android_package_service(&device.udid).await,
        Platform::Ios => wait_for_ios_installd(&device.udid).await,
    }
}

/// CoreSimulator's IPC pipe occasionally crashes while a freshly-booted
/// iOS sim is still settling. Two renderings seen in stderr tails:
///   "Mach error -308 - (ipc/mig) server died"
///   "domain=NSMachErrorDomain, code=-308"
/// Matching the canonical 308 token catches both.
///
/// Shared by the install-error classifier and the pre-install probe so
/// there is one spelling of -308 in the file: the probe treats the blip
/// as "not ready yet", the classifier as "worth one retry".
fn is_coresimulator_ipc_blip(err: &str) -> bool {
    err.contains("Mach error -308") || err.contains("NSMachErrorDomain, code=-308")
}

/// Poll a booted iOS simulator until `installd` answers a trivial query.
/// Cheap (~200ms per probe), caps at ~30s.
///
/// `simctl listapps` is the probe because it round-trips through the very
/// service `simctl install` uses. The obvious cheaper candidates do not
/// work: `simctl getenv` is answered from the device plist by
/// CoreSimulatorService and exits 0 even on a *shutdown* device, and
/// `get_app_container` exits 0 while printing "Unable to lookup in
/// current state: Shutdown" — both would pass before the sim could
/// install anything. `spawn <udid> /usr/bin/true` does prove the device
/// is up, but through launchd rather than installd, and costs twice as
/// much.
///
/// A probe that comes back with the -308 blip counts as not-ready rather
/// than an error: that is the failure we are here to absorb, and it costs
/// a 200ms retry instead of a multi-second install script that lands in
/// the cache as `FailedScript` for the rest of the suite. The classifier's
/// retry stays as the backstop for a blip that lands after the probe.
async fn wait_for_ios_installd(udid: &str) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let out = golem_common::command::output_argv("xcrun", &["simctl", "listapps", udid]).await;
        if let Ok(o) = out {
            let stderr = String::from_utf8_lossy(&o.stderr);
            if o.status.success() && !is_coresimulator_ipc_blip(&stderr) {
                return Ok(());
            }
        }
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("installd did not answer for {udid} within 30s");
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// Poll the Android emulator until `sys.boot_completed = 1` AND the
/// `package` service answers a trivial query. Cheap (~50ms per probe),
/// caps at ~30s — well above the typical 2-5s window between adb
/// returning `device` state and the package manager registering.
///
/// Failure modes targeted:
/// - `cmd: Can't find service: package` (package manager not yet
///   registered against `system_server`).
/// - `adb: device offline` (emu in transition).
///
/// Both clear within seconds; without this probe they poison the
/// install cache as `FailedScript` for the rest of the suite.
async fn wait_for_android_package_service(udid: &str) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let boot = golem_common::command::output_argv(
            "adb",
            &["-s", udid, "shell", "getprop", "sys.boot_completed"],
        )
        .await;
        let booted = matches!(&boot, Ok(o) if String::from_utf8_lossy(&o.stdout).trim() == "1");
        if booted {
            // `pm list packages -f android` is a tiny query that hits
            // the package service. Success means `package` service is
            // bound; failure surfaces the same `Can't find service`
            // string that would otherwise poison install_script.
            let pm = golem_common::command::output_argv(
                "adb",
                &[
                    "-s", udid, "shell", "pm", "list", "packages", "-f", "android",
                ],
            )
            .await;
            if let Ok(o) = pm {
                let stderr = String::from_utf8_lossy(&o.stderr);
                if o.status.success() && !stderr.contains("Can't find service") {
                    return Ok(());
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("package service / sys.boot_completed not ready for {udid} within 30s");
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// Format the human-readable target string used in install events:
/// `iPhone 16e (ios/v18/phone)`. Single-source so events emitted from
/// pre-install (`InstallStarted`/`Skipped`) and per-flow install paths
/// agree on every character.
fn format_install_target(device: &DeviceInfo, platform_str: &str) -> String {
    format!(
        "{} ({}/v{}/{})",
        device.name, platform_str, device.os_major, device.device_type
    )
}

/// Render a device's coverage axes — the human-readable axis-value list
/// that tells the user which tick boxes this run satisfied. Example:
/// `["ios", "v26", "tablet"]`. Populated onto `FlowReport.covered_axes`
/// so renderers can surface coverage without plumbing the slot through.
fn device_covered_axes(device: &DeviceInfo) -> Vec<String> {
    vec![
        device.platform.to_string(),
        format!("v{}", device.os_major),
        device.device_type.to_string(),
    ]
}

/// Execute-time coverage progress for one `CoverageGroup`.
///
/// - `ticked` — pool indices that at least one picked device has satisfied.
/// - `runs` — count of successful FlowRuns in the group (used by `One` /
///   any future JIT-N to cap runs independently of tick coverage).
///
/// The scheduler consults [`is_group_complete`] before each spawn; once
/// the stop condition is met, remaining group members short-circuit with
/// no FlowReport so they don't pollute suite results.
#[derive(Debug, Default)]
struct GroupProgress {
    ticked: std::collections::HashSet<usize>,
    runs: u32,
}

/// A group is done when either the run cap is hit or every pool box has
/// been ticked by a successful run. `max_runs = None` + empty pool → never
/// complete (defensive; the planner guards against empty pools).
fn is_group_complete(group: &CoverageGroup, progress: &GroupProgress) -> bool {
    if let Some(max) = group.max_runs {
        if progress.runs >= max {
            return true;
        }
    }
    if !group.boxes.is_empty() && progress.ticked.len() >= group.boxes.len() {
        return true;
    }
    false
}

/// Pool indices a device ticks — used to credit bonus coverage when a
/// picked device coincidentally satisfies other pool entries beyond the
/// ones the FlowRun pre-declared in `covers_boxes`.
fn pool_ticks_for_device(device: &DeviceInfo, group: &CoverageGroup) -> Vec<usize> {
    group
        .boxes
        .iter()
        .enumerate()
        .filter_map(|(i, b)| {
            if device_matches_slot(device, b) {
                Some(i)
            } else {
                None
            }
        })
        .collect()
}

/// A one-flow suite run that hands its device to a session instead of
/// ending: `execute_flow` without the teardown, stopping at `stop_at`, and
/// on a failure only when `break_on_failure` says to keep going.
#[derive(Clone)]
pub struct HandoffRequest {
    /// Where the run puts what the session takes over.
    pub slot: Arc<std::sync::Mutex<Option<Handoff>>>,
    pub stop_at: Option<golem_runner::context::StopAt>,
    pub break_on_failure: bool,
    /// The only device the run may use.
    pub pin_udid: Option<String>,
}

/// What a session takes over from a handed-off flow run.
pub struct Handoff {
    pub device: DeviceInfo,
    pub driver: Arc<dyn PlatformDriver>,
    pub leases: Vec<golem_devices::resource_manager::DeviceLease>,
    pub vars: golem_vars::VariableStore,
    pub rng: golem_vars::seed::FakeRng,
    pub step_count: u64,
    pub browser: Arc<tokio::sync::Mutex<golem_runner::browser::BrowserSlot>>,
    /// The flow as it ran: merged with the project config, mixins expanded.
    /// Its `teardown` runs when the session closes.
    pub flow: golem_parser::FlowFile,
    pub base_timeout_ms: u64,
    pub stopped_at: Option<golem_runner::context::StopAt>,
    /// The failed step, when the flow failed and `break_on_failure` kept
    /// the device.
    pub failure: Option<String>,
    /// Where it failed, as a step to insert before.
    pub failed_at: Option<golem_runner::context::StopAt>,
}

/// Configuration for a suite run.
pub struct SuiteConfig {
    /// Skip teardown steps after each flow.
    pub no_teardown: bool,
    /// Keep device connections alive across flows.
    pub keep_devices: bool,
    /// Fixed random seed to use for all flows. When `None`, each flow
    /// gets an independent random seed.
    pub seed: Option<u64>,
    /// Force a specific platform, overriding flow device constraints.
    pub platform: Option<Platform>,
    /// Disable automatic performance capture.
    pub no_perf: bool,
    /// Show substep detail in human output.
    pub verbose: bool,
    /// Show driver-level diagnostics (WebKit/CDP).
    pub debug: bool,
    /// Whether to stream human-readable output to stderr.
    pub stream_human: bool,
    /// Start execution at this named block (skip earlier blocks).
    /// Assumes app is already in the correct state for that block.
    pub start: Option<String>,
    /// CLI-injected variables (--var KEY=VALUE).
    pub vars: Vec<(String, String)>,
    /// Root output directory for results, screenshots, recordings.
    pub output_dir: PathBuf,
    /// Disable all file output (screenshots, recordings, reports).
    pub no_results: bool,
    /// Project root directory (where install scripts are resolved from).
    pub project_root: PathBuf,
    /// Project-level app definitions from golem.toml `[[apps]]`. Flows
    /// inherit bundle/install_script/install_timeout_ms/devices from
    /// matching entries by name.
    pub project_apps: Vec<golem_parser::ProjectAppConfig>,
    /// CLI `--coverage` override. When Some, every flow's coverage
    /// strategy is forced to this value regardless of `[flow.options]`.
    /// Useful for quick smoke runs: `--coverage one`.
    pub coverage_override: Option<golem_parser::CoverageStrategy>,
    /// CLI `--a11y` override. When Some, every flow's accessibility audit
    /// level is forced to this regardless of `[flow.options].a11y`.
    pub a11y_override: Option<golem_parser::A11yLevel>,
    /// CLI `--a11y-min-confidence` override. When Some, it wins over every
    /// flow's `[flow.options].a11y_min_confidence` and the level default —
    /// surface (`0.0`) or suppress heuristic findings for a whole run.
    pub a11y_min_confidence_override: Option<f32>,
    /// `--rebuild`: bypass the persistent install cache for this run
    /// (rebuild + reinstall every (device, bundle)). The cache is still
    /// written after a successful install.
    pub rebuild: bool,
    /// `--no-build`: skip build+install entirely. Devices that already
    /// have the bundle installed run flows; devices that don't fail
    /// loudly. The cache is untouched.
    pub no_build: bool,
    /// `--dev`: iterate against a developer-run JS dev server (Expo/Metro).
    /// Sets `no_build` at the CLI layer rather than being checked alongside
    /// it everywhere, so the install pipeline needs no dev-specific branch
    /// beyond the message it prints. What this flag itself governs is the
    /// dev-server preflight, the dev-flavoured skip reason, and the longer
    /// launch budget a first-bundle download needs.
    pub dev: bool,
    /// `--dev-port`: port the `--dev` dev server listens on (Metro: 8081).
    pub dev_port: u16,
    /// Per-platform OS-level tweaks from `golem.toml`'s
    /// `[device_settings]`. Applied once per device session before
    /// any flow runs.
    pub device_settings: crate::project::DeviceSettings,
    /// `--record`: default every block to record.
    pub record: bool,
    /// `--no-record`: force-disable recording everywhere.
    pub no_record: bool,
    /// `[options].record` from `golem.toml` — project-wide default.
    pub project_record: Option<bool>,
    /// `--trace`: per-step forensic capture (screenshot + tree at
    /// every boundary). Implies recording, but explicit `--no-record`
    /// still wins.
    pub trace: bool,
    /// With `viewer.on`: a frame after each step while a tab shows the run.
    pub live: Option<golem_runner::capture::LiveFrames>,
    /// `--browser-headed`: show the browser window. Wins over a flow's
    /// `[flow.options].browser_headless`.
    pub browser_headed: bool,
    /// `--repeat N`: run the whole suite N times. Plan-phase fans
    /// every FlowRun out N times, each tagged with a `repeat_index`.
    /// Each repeat writes to `{output_dir}/run_{i}/`. Capped 1..=100
    /// at the CLI layer.
    pub repeat: u32,
    /// `--max-wait`: optional hard cap on how long any single FlowRun
    /// will block in the device queue before bailing with a
    /// "no device available" failure. `None` (default) means
    /// unbounded — the per-flow `max_runtime` circuit breaker
    /// guarantees forward progress by freeing wedged devices.
    pub max_device_wait: Option<std::time::Duration>,
    /// `--stub <path>`: drive the suite against the device-free
    /// [`golem_driver::stub::StubDriver`] instead of a real device, for
    /// in-process integration tests. `Some(runs)` activates stub mode and
    /// carries the 1-based run indices scripted to fail (empty = every run
    /// passes); `None` = real devices. The flag is hidden and the stub
    /// driver is compiled out of release builds, so this is `None` in any
    /// shipped binary. A plain `Vec<u32>` (not the driver's `StubScript`)
    /// so this always-compiled struct stays free of the debug-only type.
    pub stub_fail_on_runs: Option<Vec<u32>>,
    /// `--max-concurrency N`: cap on FlowRuns executing at once. Caps —
    /// never raises: the shared `ResourceManager` still applies the host
    /// headroom guard (RAM, its own ceiling), so the effective parallelism
    /// is the lower of the two. `None` = whatever the host allows.
    pub max_concurrency: Option<usize>,
    /// `--profile <name>`: selects profile-scoped app definitions. Per app,
    /// the plan picks the `(name, profile)` entry, falling back to the
    /// profile-less catch-all. `None` = catch-all only.
    pub profile: Option<String>,
    /// The client's environment and working directory, for the processes
    /// golem starts for this suite (install scripts, `bash`, `run`). `None`
    /// inherits this process's own.
    pub child_env: Option<Arc<golem_common::command::ChildEnv>>,
    /// Hand the device of a one-flow run to a session (see [`HandoffRequest`]).
    pub handoff: Option<HandoffRequest>,
    /// The only devices the run may use (`--device`, `--os`, `--type`).
    /// `None`: any device that fits the flow.
    pub pin_udids: Option<Vec<String>>,
    /// Serves the updates of apps with `updates` set; the daemon shares one
    /// across runs.
    pub updates_servers: crate::updates::UpdatesServers,
}

impl Default for SuiteConfig {
    fn default() -> Self {
        Self {
            no_teardown: false,
            keep_devices: false,
            seed: None,
            platform: None,
            no_perf: false,
            verbose: false,
            debug: false,
            stream_human: false,
            start: None,
            vars: Vec::new(),
            output_dir: PathBuf::from(".golem/results"),
            no_results: false,
            project_root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            project_apps: Vec::new(),
            coverage_override: None,
            a11y_override: None,
            a11y_min_confidence_override: None,
            rebuild: false,
            no_build: false,
            dev: false,
            dev_port: 8081,
            device_settings: crate::project::DeviceSettings::default(),
            record: false,
            no_record: false,
            project_record: None,
            trace: false,
            live: None,
            browser_headed: false,
            repeat: 1,
            max_device_wait: None,
            stub_fail_on_runs: None,
            max_concurrency: None,
            profile: None,
            child_env: None,
            handoff: None,
            pin_udids: None,
            updates_servers: Default::default(),
        }
    }
}

/// The Android companions a suite asks to exit when it ends: those of its
/// devices that no other run or session holds now. Every flow of this suite
/// has released its devices by then, so a device still leased belongs to
/// another client, which is using its companion.
fn companions_to_shut_down(
    registered: Vec<crate::registration::RegisteredCompanion>,
    resource_mgr: &golem_devices::resource_manager::ResourceManager,
) -> Vec<crate::registration::RegisteredCompanion> {
    registered
        .into_iter()
        .filter(|c| c.platform == "android" && resource_mgr.port_for(&c.device_id).is_none())
        .collect()
}

/// A spawned task that is aborted when this handle is dropped. A task that
/// is itself aborted drops its locals, so its children go with it: an
/// aborted FlowRun never leaves a device task running on a device whose
/// lease it has released.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<T> std::future::Future for AbortOnDrop<T> {
    type Output = Result<T, tokio::task::JoinError>;
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.0).poll(cx)
    }
}

/// Resolves once `cancel` reads `true`; never, without a receiver.
async fn cancelled(cancel: &mut Option<tokio::sync::watch::Receiver<bool>>) {
    match cancel {
        Some(rx) => {
            if rx.wait_for(|c| *c).await.is_err() {
                std::future::pending::<()>().await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

/// Orchestrates the execution of a suite of test flows.
pub struct SuiteRunner {
    pub config: SuiteConfig,
    /// Shared resource manager for device allocation across flows.
    pub resource_mgr: std::sync::Arc<golem_devices::resource_manager::ResourceManager>,
    /// Optional external event sender for forwarding events (e.g. to orchestrator client).
    pub event_forwarder: Option<golem_events::channel::EventSender>,
    /// Suite-level install cache, shared by all flows so a given
    /// `(device, bundle)` install script runs at most once per suite.
    pub install_cache: golem_runner::installer::InstallCache,
    /// Install matrix computed at `run_suite` start by `crate::plan()`.
    /// Only apps referenced by some flow appear here. Consumed by pre-install
    /// in the per-device setup loop. Empty until `run_suite` has been called.
    pub install_matrix: Arc<Vec<InstallEntry>>,
    /// Parsed-flow paths in the order the plan saw them — index is the
    /// `flow_idx` used by `flow_runs`. Consumed by per-flow device
    /// selection so execute can look up each FlowRun's slot requirements
    /// by flow path. Empty outside of `run_suite` (direct
    /// `run_single_flow_with_resources` test harnesses see an empty Arc
    /// and fall back to platform-only device filtering).
    pub flow_paths: Arc<Vec<PathBuf>>,
    /// FlowRuns emitted by `plan()`. Each carries `DeviceSlot`
    /// requirements the scheduler uses to pick a matching free device.
    /// Co-populated with `flow_paths`.
    pub flow_runs: Arc<Vec<FlowRun>>,
    /// One-shot `SuitePlanned` event cache. Populated in `run_suite` and
    /// `take()`-ed by whichever execute path first attaches subscribers
    /// (multi-flow: `suite_tx`; single-flow: per-flow `event_tx`). Used by
    /// the human stream renderer for the `Starting N flows…` header
    /// (always) plus a verbose plan/install dump under `--verbose`.
    ///
    /// Contract: set once per `run_suite` call, consumed at most once. After
    /// consumption subsequent emit paths see `None`. Callers that invoke
    /// `run_single_flow_with_resources` directly (test harnesses, future
    /// scheduler adapters) will not see the plan summary unless they
    /// populate `plan_event` themselves before the call.
    pub plan_event: Option<golem_events::EventKind>,
    /// Lint warnings collected during Plan parsing. Emitted as a
    /// `SuiteLint` event right before `plan_event` so renderers can
    /// surface them before the `Starting N flows…` header.
    pub lint_event: Option<golem_events::EventKind>,
    /// Set to `true` to cancel the suite: its flow tasks are aborted, their
    /// devices released, and the end-of-suite cleanup still runs. A daemon
    /// sets it when the client that submitted the suite disconnects.
    pub cancel: Option<tokio::sync::watch::Receiver<bool>>,
}

/// Resolve how long a FlowRun may wait for a device: `--max-device-wait`,
/// else the flow's own `[flow.options].max_device_wait`.
///
/// Only two levels appear here because the third is already folded in:
/// `merge_config` copies `golem.toml [options].max_device_wait` into the
/// flow's options when the flow doesn't state one, so a project value
/// arrives as a flow value by the time the plan hands it over.
///
/// An unparseable flow value degrades to unbounded rather than failing the
/// run — the CLI warns about its own flag, but one bad character in a
/// project file shouldn't sink every flow in the suite.
fn effective_device_wait(
    cli: Option<std::time::Duration>,
    flow: &golem_parser::FlowFile,
) -> Option<std::time::Duration> {
    cli.or_else(|| {
        flow.flow
            .options
            .as_ref()
            .and_then(|o| o.max_device_wait.as_deref())
            .and_then(golem_runner::executor::parse_duration)
    })
}

impl SuiteRunner {
    pub fn new(config: SuiteConfig) -> Self {
        Self {
            config,
            resource_mgr: std::sync::Arc::new(
                golem_devices::resource_manager::ResourceManager::new(
                    golem_devices::concurrency::ConcurrencyConfig::default(),
                ),
            ),
            event_forwarder: None,
            install_cache: golem_runner::installer::InstallCache::new(),
            install_matrix: Arc::new(Vec::new()),
            flow_paths: Arc::new(Vec::new()),
            flow_runs: Arc::new(Vec::new()),
            plan_event: None,
            lint_event: None,
            cancel: None,
        }
    }

    /// Create a runner with a shared ResourceManager and InstallCache
    /// (for orchestrator mode). The cache survives across submits to the
    /// same `OrchestratorServer`, so a second submit can reuse a prior
    /// submit's install work on the same device — the actual installs all
    /// happen in the server process, so clients pick up the hits
    /// transparently. Cache lifetime = server process lifetime.
    pub fn with_resource_manager(
        config: SuiteConfig,
        resource_mgr: std::sync::Arc<golem_devices::resource_manager::ResourceManager>,
        install_cache: golem_runner::installer::InstallCache,
    ) -> Self {
        Self {
            config,
            resource_mgr,
            event_forwarder: None,
            install_cache,
            install_matrix: Arc::new(Vec::new()),
            flow_paths: Arc::new(Vec::new()),
            flow_runs: Arc::new(Vec::new()),
            plan_event: None,
            lint_event: None,
            cancel: None,
        }
    }

    /// Run a suite of flow files and return aggregated results.
    ///
    /// JIT FlowRun scheduler: the Plan phase parses every flow, expands
    /// device coverage, and emits a list of `FlowRun` units. Each FlowRun
    /// is the smallest executable unit (one coverage point × one flow —
    /// single-slot usually, multi-slot for chat-test coordination). The
    /// scheduler spawns one worker task per FlowRun; the shared
    /// `ResourceManager` throttles concurrent device allocations by RAM +
    /// max-concurrency. Workers that can't get a device wait until one
    /// frees.
    ///
    /// Setup is lazy-per-FlowRun rather than global-phased: each worker
    /// does its own `find_available_device` → JIT install (reuses
    /// `install_cache` to avoid repeating work) → companion → allocate.
    /// A FlowRun for iOS can therefore start before an unrelated Android
    /// install finishes.
    ///
    /// Parse failures from Plan become failed `FlowReport`s (not a hard
    /// suite error) — one bad flow file does not abort the rest of the
    /// suite.
    pub async fn run_suite(&mut self, flow_paths: &[PathBuf]) -> Result<SuiteReport> {
        let start = Instant::now();

        // Zero host-queue congestion counters so the end-of-run summary
        // reflects only this suite (the counters are process-global).
        golem_common::host_queue::reset_queue_wait_stats();

        // Plan phase: parse + merge + expand coverage + build install matrix.
        // Only apps referenced by some flow end up in the matrix — apps declared
        // in `golem.toml [[apps]]` that no flow uses are dropped entirely.
        let parsed = plan(
            flow_paths,
            &self.config.project_apps,
            &self.config.project_root,
            self.config.platform,
            self.config.coverage_override,
            self.config.repeat,
            self.config.profile.as_deref(),
            self.config.stub_fail_on_runs.is_some(),
        )
        .await?;

        // Build the SuitePlanned event always — the human stream renderer
        // uses it for the non-verbose `Starting N flows…` header. Verbose
        // additionally renders the per-line plan + install matrix dump.
        self.plan_event = Some(build_suite_planned_event(&parsed, self.config.repeat));
        // A page shows a flow that waits for a device from its copy.
        if !self.config.no_results {
            keep_planned_flow_copies(&self.config.output_dir, &parsed, self.config.repeat);
        }

        // Under `--trace`, also persist the plan to disk so non-human
        // output modes (toon/json/junit) can audit what got planned vs
        // what actually ran. Useful for diffing "expected N flows" against
        // the final flake summary when `--coverage` + `--repeat` prune.
        if self.config.trace {
            write_plan_artifact(&self.config.output_dir, &parsed);
        }
        // SuiteLint goes out before SuitePlanned so warnings appear above
        // the `Starting N flows…` banner. Empty findings → no event.
        if !parsed.lint_warnings.is_empty() {
            self.lint_event = Some(golem_events::EventKind::SuiteLint {
                warnings: parsed.lint_warnings.clone(),
            });
        }

        self.install_matrix = Arc::new(parsed.install_matrix.clone());
        self.flow_paths = Arc::new(flow_paths.to_vec());
        self.flow_runs = Arc::new(parsed.flow_runs.clone());

        // Persistent install cache: load + fingerprint compute only when
        // there's at least one install entry to gate. Empty matrices
        // (test harnesses, flows with no `install_script`) skip the work
        // entirely so suite startup stays fast.
        let needs_cache = !parsed.install_matrix.is_empty() && !self.config.no_build;
        // Deferred so it emits after the stream subscribers attach below —
        // the broadcast drops events sent before any receiver exists.
        let mut cache_broken: Option<(String, String)> = None;
        if needs_cache {
            let cache_path = self.config.project_root.join(".golem/install-cache.json");
            let path_str = cache_path.display().to_string();
            match self.install_cache.load_persistent(cache_path).await {
                Ok(Some(reason)) => cache_broken = Some((path_str, reason)),
                Ok(None) => {}
                Err(e) => {
                    cache_broken =
                        Some((path_str, format!("load failed ({e}) — treating as empty")));
                }
            }
        }
        let fingerprint = Arc::new(if needs_cache {
            let output_dir = &self.config.output_dir;
            let output_dir = output_dir
                .strip_prefix(&self.config.project_root)
                .unwrap_or(output_dir);
            let excluded: Vec<&std::path::Path> = [output_dir]
                .into_iter()
                .filter(|p| p.is_relative())
                .collect();
            golem_runner::fingerprint::Fingerprint::compute_excluding(
                &self.config.project_root,
                &excluded,
            )
        } else {
            golem_runner::fingerprint::Fingerprint::None
        });
        let mut settings: Vec<String> = parsed
            .install_matrix
            .iter()
            .map(|e| format!("{}:{}", e.bundle_id, e.settings()))
            .collect();
        settings.sort();
        self.install_cache
            .begin_run(&fingerprint, &settings.join(","), self.config.rebuild)
            .await;
        if self.config.verbose && needs_cache {
            golem_common::diag::info(format!(
                "[install] source fingerprint: {}",
                fingerprint.short_label()
            ));
        }
        let device_settings = Arc::new(self.config.device_settings.clone());

        // Suite-level event channel — ONE sink for every FlowRun worker,
        // every setup-phase emitter, and the plan summary. Previously the
        // single-flow path created its own channel and the multi-flow path
        // another; JIT uses one so output ordering is deterministic.
        let resource_mgr = self.resource_mgr.clone();
        let (suite_tx, suite_rx) = golem_events::channel::event_channel();
        let verbose = self.config.verbose;
        let debug = self.config.debug;
        let stream_human_enabled = self.config.stream_human;
        if debug {
            golem_common::set_debug(true);
        }

        // multi_device=true gives device prefixes — right whenever we have
        // more than one device in play (coverage fan-out, chat coordination,
        // or multi-flow).
        let multi_device =
            parsed.flow_runs.len() > 1 || parsed.flow_runs.iter().any(|r| r.slots.len() > 1);

        let human_handle = if stream_human_enabled {
            let human_rx = suite_rx.subscribe();
            Some(golem_common::diag::spawn(async move {
                golem_report::stream::stream_human(human_rx, verbose, multi_device, debug).await;
            }))
        } else {
            None
        };

        let accumulator = std::sync::Arc::new(tokio::sync::Mutex::new(
            golem_report::accumulator::ReportAccumulator::new(),
        ));
        let acc_clone = accumulator.clone();
        let acc_rx = suite_rx.subscribe();
        let acc_handle = golem_common::diag::spawn(async move {
            golem_report::accumulator::accumulate_events(acc_rx, &acc_clone).await;
        });

        // Forward events to external sender (orchestrator client) if present.
        let fwd_handle = if let Some(ref fwd) = self.event_forwarder {
            let fwd_rx = suite_rx.subscribe();
            let fwd_tx = fwd.clone();
            Some(golem_common::diag::spawn(async move {
                let mut rx = fwd_rx;
                while let Ok(event) = rx.recv().await {
                    fwd_tx.emit(event.device_id.clone(), event.kind.clone());
                }
            }))
        } else {
            None
        };

        // Emit the lint summary (if any) before SuitePlanned so the
        // warnings appear above the `Starting N flows…` banner.
        if let Some(event) = self.lint_event.take() {
            suite_tx.emit(golem_events::DeviceId("suite".into()), event);
        }
        // Emit the Plan summary (if any) now that subscribers are attached.
        if let Some(event) = self.plan_event.take() {
            suite_tx.emit(golem_events::DeviceId("suite".into()), event);
        }
        if let Some((path, reason)) = cache_broken {
            suite_tx.emit(
                golem_events::DeviceId("suite".into()),
                golem_events::EventKind::InstallCacheFileBroken { path, reason },
            );
        }

        drop(suite_rx);

        // Start the registration server once, share across every worker.
        // Companions register here; workers look up the port post-registration.
        let (reg_state, _reg_rx) = crate::registration::RegistrationState::new();
        let (reg_port, reg_task) = match crate::registration::start_registration_server(
            reg_state.clone(),
            suite_tx.clone(),
        )
        .await
        {
            Ok((port, task)) => (port, Some(task)),
            Err(_) => (0, None),
        };

        // Parse failures become failed flow reports immediately — they don't
        // need a worker, they just need to appear in the output stream so
        // users see every flow file they asked to run.
        let mut flow_reports: Vec<FlowReport> = Vec::new();
        for pf in &parsed.parse_failures {
            suite_tx.emit(
                golem_events::DeviceId("suite".into()),
                golem_events::EventKind::FlowParseFailed {
                    path: pf.path.display().to_string(),
                    error: pf.error.clone(),
                },
            );
            let flow_name = pf
                .path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string();
            flow_reports.push(FlowReport {
                flow_name,
                success: false,
                step_results: Vec::new(),
                warnings: Vec::new(),
                duration_ms: 0,
                seed: self.config.seed,
                screenshot_path: None,
                device_name: None,
                os_major: None,
                perf_snapshots: vec![],
                skipped_reason: None,
                covered_axes: Vec::new(),
                recordings: Vec::new(),
                branches: Vec::new(),
                repeat: None,
                started_at: None,
                finished_at: None,
                first_failure_code: Some(golem_events::FailureCode::ParseFlowFile),
                flow_path: Some(pf.path.display().to_string()),
                rerun_command: None,
                error: Some(pf.error.clone()),
                a11y_audits: vec![],
            });
        }

        let updates_plan = Arc::new(crate::updates::plan(
            &self.config.project_apps,
            &self.config.project_root,
            self.config.profile.as_deref(),
        ));

        // Execute-time coverage tracker for `One` / `Smart` groups. The
        // scheduler consults this before each spawn: once a group's stop
        // condition is met (max_runs hit or all pool boxes ticked), every
        // remaining member short-circuits. Built once per suite.
        let coverage_groups = Arc::new(parsed.coverage_groups.clone());
        let coverage_progress: Arc<
            tokio::sync::Mutex<std::collections::HashMap<usize, GroupProgress>>,
        > = {
            let mut init = std::collections::HashMap::new();
            for idx in 0..parsed.coverage_groups.len() {
                init.insert(idx, GroupProgress::default());
            }
            Arc::new(tokio::sync::Mutex::new(init))
        };

        // Per-group dispatch locks: groups with a `max_runs` cap (today:
        // `one`) need sibling FlowRuns to run sequentially, otherwise
        // parallel spawns race past the gate and every group member
        // installs before the first success can update progress. Smart
        // groups (`max_runs = None`) don't need this — parallel is
        // faster since Smart wants every pool box ticked.
        let dispatch_locks: std::collections::HashMap<usize, Arc<tokio::sync::Mutex<()>>> = parsed
            .coverage_groups
            .iter()
            .enumerate()
            .filter(|(_, g)| g.max_runs.is_some())
            .map(|(idx, _)| (idx, Arc::new(tokio::sync::Mutex::new(()))))
            .collect();

        // Spawn one worker per FlowRun. The ResourceManager gates how many
        // run concurrently: `try_allocate` fails when the concurrency cap
        // would be exceeded, and workers retry on a 2s backoff.
        //
        // `--max-concurrency` narrows that further, per suite rather than in
        // the ResourceManager: the manager is shared by every client of an
        // orchestrator daemon, so reconfiguring it would let one submit
        // rewrite another's parallelism. A permit is taken before the worker
        // competes for a device and held for the whole FlowRun.
        let max_concurrency = self.config.max_concurrency.filter(|n| *n > 0);
        let run_gate = max_concurrency.map(|n| Arc::new(tokio::sync::Semaphore::new(n)));
        let mut handles = Vec::new();
        let mut handle_paths = Vec::new();
        let used_devices: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        for (run_number, run) in (1..).zip(parsed.flow_runs.iter()) {
            let Some(pf) = parsed.flows.get(run.flow_idx) else {
                continue;
            };
            let flow = pf.flow.clone();
            let path = pf.path.clone();
            handle_paths.push((path.clone(), run_number));
            let slots = run.slots.clone();

            let rm = resource_mgr.clone();
            let install_cache = self.install_cache.clone();
            let install_matrix = self.install_matrix.clone();
            let used_devices = used_devices.clone();
            let tx = suite_tx.clone();
            let reg_state = reg_state.clone();
            let seed = self.config.seed;
            let start_block = self.config.start.clone();
            let cli_vars = self.config.vars.clone();
            // Per-FlowRun output_dir override: when --repeat > 1 the
            // planner tags each FlowRun with its repeat_index and we
            // root the run into `{base}/run_{i+1}/`. At repeat = 1
            // every FlowRun shares the base dir (historical layout).
            let total_repeats = self.config.repeat.max(1);
            let output_dir = if total_repeats > 1 {
                self.config
                    .output_dir
                    .join(format!("run_{}", run.repeat_index + 1))
            } else {
                self.config.output_dir.clone()
            };
            let no_results = self.config.no_results;
            let no_perf = self.config.no_perf;
            let no_teardown = self.config.no_teardown;
            let browser_headed = self.config.browser_headed;
            let child_env = self.config.child_env.clone();
            let updates_plan = updates_plan.clone();
            let updates_servers = self.config.updates_servers.clone();
            let handoff = self.config.handoff.clone();
            let pin_udids = match handoff.as_ref().and_then(|h| h.pin_udid.clone()) {
                Some(udid) => Some(vec![udid]),
                None => self.config.pin_udids.clone(),
            };
            let a11y_override = self.config.a11y_override;
            let a11y_min_confidence_override = self.config.a11y_min_confidence_override;
            let debug = self.config.debug;
            let project_root = self.config.project_root.clone();
            let fingerprint = fingerprint.clone();
            let rebuild = self.config.rebuild;
            let no_build = self.config.no_build;
            let dev = self.config.dev;
            let dev_port = self.config.dev_port;
            let device_settings = device_settings.clone();
            let record = self.config.record;
            let no_record = self.config.no_record;
            let project_record = self.config.project_record;
            let trace = self.config.trace;
            let live = self.config.live.clone();
            let max_device_wait = effective_device_wait(self.config.max_device_wait, &flow);
            let min_free_ram_mb = flow.flow.options.as_ref().and_then(|o| o.min_free_ram_mb);
            let stub_fail_on_runs = self.config.stub_fail_on_runs.clone();
            // RepeatContext only attached when --repeat > 1 so default
            // event payloads are unchanged for single-run suites.
            let repeat_ctx = if total_repeats > 1 {
                Some(golem_events::RepeatContext {
                    index: run.repeat_index,
                    total: total_repeats,
                })
            } else {
                None
            };
            let coverage_groups_c = coverage_groups.clone();
            let coverage_progress_c = coverage_progress.clone();
            let coverage_group_idx = run.coverage_group;
            let covers_boxes = run.covers_boxes.clone();
            let dispatch_lock = run
                .coverage_group
                .and_then(|gi| dispatch_locks.get(&gi).cloned());
            // A multi-slot FlowRun occupies one device per slot, so it takes
            // that many permits — clamped to the cap itself, which lets a run
            // wider than the cap still execute (alone) instead of deadlocking
            // on permits that can never all exist.
            let gate = run_gate.clone();
            let gate_permits = max_concurrency
                .map(|cap| (run.slots.len() as u32).clamp(1, cap as u32))
                .unwrap_or(0);

            handles.push(AbortOnDrop(golem_common::diag::spawn(async move {
                let _permit = match gate {
                    Some(sem) => sem.acquire_many_owned(gate_permits).await.ok(),
                    None => None,
                };
                let reports = execute_flow_run(
                    FlowRunTarget {
                        path,
                        flow,
                        slots,
                        number: run_number,
                    },
                    FlowRunProvisioning {
                        resource_mgr: rm,
                        install_cache,
                        install_matrix,
                        used_devices,
                    },
                    FlowRunChannels {
                        event_tx: tx,
                        reg_port,
                        reg_state,
                    },
                    FlowRunConfig {
                        seed,
                        start_block,
                        cli_vars,
                        output_dir,
                        no_results,
                        no_perf,
                        a11y_override,
                        a11y_min_confidence_override,
                        debug,
                        project_root,
                        fingerprint,
                        rebuild,
                        no_build,
                        dev,
                        dev_port,
                        device_settings,
                        record,
                        no_record,
                        project_record,
                        trace,
                        live,
                        repeat_ctx,
                        max_device_wait,
                        min_free_ram_mb,
                        stub_fail_on_runs,
                        no_teardown,
                        browser_headed,
                        child_env,
                        handoff,
                        pin_udids,
                        updates_plan,
                        updates_servers,
                    },
                    CoverageCtx {
                        groups: coverage_groups_c,
                        progress: coverage_progress_c,
                        group_idx: coverage_group_idx,
                        covers_boxes,
                        dispatch_lock,
                    },
                )
                .await;
                (reports, coverage_group_idx)
            })));
        }

        // Collect per-FlowRun reports alongside their coverage-group idx so
        // the post-pass below can reclassify failed peers in `one`-strategy
        // groups whose goal was already met by another member.
        let mut reports_with_group: Vec<(FlowReport, Option<usize>)> = Vec::new();
        let mut cancel = self.cancel.clone();
        let mut handles = handles.into_iter();
        let mut handle_paths = handle_paths.into_iter();
        while let Some(mut handle) = handles.next() {
            let (handle_path, handle_run) = handle_paths.next().unzip();
            let joined = tokio::select! {
                joined = &mut handle => joined,
                () = cancelled(&mut cancel) => {
                    // Dropping the handles aborts every FlowRun still going.
                    drop(handle);
                    drop(handles);
                    break;
                }
            };
            match joined {
                Ok((reports, group_idx)) => {
                    for r in reports {
                        reports_with_group.push((r, group_idx));
                    }
                }
                Err(e) => {
                    let flow_name = handle_path
                        .as_deref()
                        .and_then(|p| p.file_stem())
                        .and_then(|s| s.to_str())
                        .unwrap_or("unknown")
                        .to_string();
                    // The client builds its report and exit code from
                    // events, so a failure it never hears of would pass.
                    suite_tx.emit(
                        golem_events::DeviceId("suite".into()),
                        golem_events::EventKind::FlowCouldNotRun {
                            flow_name: flow_name.clone(),
                            reason: format!("Task panicked: {e}"),
                            code: golem_events::FailureCode::Uncoded,
                            flow_run: handle_run,
                        },
                    );
                    reports_with_group.push((
                        FlowReport {
                            flow_name,
                            success: false,
                            step_results: Vec::new(),
                            warnings: Vec::new(),
                            duration_ms: 0,
                            seed: self.config.seed,
                            screenshot_path: None,
                            device_name: None,
                            os_major: None,
                            perf_snapshots: vec![],
                            skipped_reason: None,
                            covered_axes: Vec::new(),
                            recordings: Vec::new(),
                            branches: Vec::new(),
                            repeat: None,
                            started_at: None,
                            finished_at: None,
                            first_failure_code: Some(golem_events::FailureCode::Uncoded),
                            flow_path: None,
                            rerun_command: None,
                            error: Some(format!("Task panicked: {e}")),
                            a11y_audits: vec![],
                        },
                        None,
                    ));
                }
            }
        }

        // Skip-reclassify pass: in `coverage = "one"` groups, any failed
        // FlowRun whose peer already satisfied the group's max_runs cap is
        // reclassified as skipped — the user explicitly asked for "stop
        // after one success", so peer failures shouldn't pollute the
        // summary or fail the suite. Smart groups (max_runs=None) keep
        // failures visible since Smart's goal is *full* coverage.
        {
            let final_progress = coverage_progress.lock().await;
            for (report, group_idx) in &mut reports_with_group {
                if report.success {
                    continue;
                }
                let Some(gi) = group_idx else { continue };
                let Some(group) = coverage_groups.get(*gi) else {
                    continue;
                };
                if group.max_runs.is_none() {
                    continue;
                }
                let Some(p) = final_progress.get(gi) else {
                    continue;
                };
                if p.runs >= 1 {
                    report.success = true;
                    report.skipped_reason =
                        Some("coverage group satisfied by peer run".to_string());
                }
            }
        }

        flow_reports.extend(reports_with_group.into_iter().map(|(r, _)| r));

        // Emit suite summary and close suite channel.
        let passed = flow_reports.iter().filter(|r| r.is_passed()).count();
        let failed = flow_reports.iter().filter(|r| r.is_failed()).count();
        let skipped = flow_reports.iter().filter(|r| r.is_skipped()).count();
        suite_tx.emit(
            golem_events::DeviceId("suite".into()),
            golem_events::EventKind::SuiteFinished {
                duration_ms: start.elapsed().as_millis() as u64,
                passed,
                failed,
                skipped,
            },
        );
        // Stop the registration accept loop before draining: it owns a
        // clone of suite_tx, so the event consumers below never see the
        // channel close while it runs. All companions have registered by
        // now (every flow has finished), so aborting loses nothing.
        if let Some(t) = reg_task {
            t.abort();
        }
        drop(suite_tx);
        if let Some(h) = human_handle {
            let _ = h.await;
        }
        let _ = acc_handle.await;
        if let Some(h) = fwd_handle {
            let _ = h.await;
        }

        // Restore the original keyboard and the `[device_settings]` golem
        // changed on this suite's devices (primary in-session restore;
        // self-heal at next init is the crash fallback). Only this suite's:
        // another client of the daemon may be typing on its own device now.
        let handed: Option<String> = self.config.handoff.as_ref().and_then(|h| {
            h.slot
                .lock()
                .ok()
                .and_then(|s| s.as_ref().map(|h| h.device.udid.clone()))
        });
        let used: Vec<String> = used_devices
            .lock()
            .map(|u| {
                u.iter()
                    .filter(|d| Some(*d) != handed.as_ref())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        golem_driver::ime::restore(&used).await;
        golem_devices::settings::restore(&used).await;

        // Ask each Android companion to exit cleanly so its `am instrument`
        // parent tears down with it. A companion left running after golem
        // exits keeps a UiAutomation handle that goes stale once the
        // host-side driver is gone (getRootInActiveWindow → null forever),
        // wedging the next run until instrumentation self-restarts. The
        // `/shutdown` endpoint is Android-only (iOS is XCUITest-hosted, no
        // such handler); best-effort with a short timeout so a
        // already-wedged companion can't stall teardown.
        for comp in companions_to_shut_down(reg_state.all(), &self.resource_mgr) {
            let client = golem_driver::common::CompanionClient::new(comp.port);
            client.set_request_timeout(std::time::Duration::from_secs(2));
            let _ = client.post_json("/shutdown", "{}").await;
        }

        // Merge step data from suite-level accumulator into flow reports.
        let acc_report = {
            let taken = std::mem::replace(
                &mut *accumulator.lock().await,
                golem_report::accumulator::ReportAccumulator::new(),
            );
            taken.into_suite_report()
        };
        for report in &mut flow_reports {
            if let Some(acc_flow) = accumulated_run(&acc_report.flows, report) {
                merge_accumulated_run(report, acc_flow);
            }
        }

        Ok(SuiteReport {
            flows: flow_reports,
            installs: acc_report.installs,
            total_duration_ms: start.elapsed().as_millis() as u64,
            started_at: acc_report.started_at,
            finished_at: acc_report.finished_at,
        })
    }
}

/// Config bundle handed to `execute_flow_run` workers. Narrower than
/// `SuiteConfig` — only the fields a FlowRun worker actually needs.
struct FlowRunConfig {
    seed: Option<u64>,
    start_block: Option<String>,
    cli_vars: Vec<(String, String)>,
    output_dir: PathBuf,
    no_results: bool,
    no_perf: bool,
    /// CLI `--a11y` override forwarded to every flow.
    a11y_override: Option<golem_parser::A11yLevel>,
    /// CLI `--a11y-min-confidence` override forwarded to every flow.
    a11y_min_confidence_override: Option<f32>,
    debug: bool,
    project_root: PathBuf,
    /// Source-tree fingerprint computed once at suite start. Used by the
    /// persistent install cache to decide whether to skip build+install.
    fingerprint: Arc<golem_runner::fingerprint::Fingerprint>,
    /// CLI `--rebuild`: bypass cache read for this run; rebuild + write.
    rebuild: bool,
    /// CLI `--no-build`: skip build+install if device already has the bundle.
    no_build: bool,
    /// CLI `--dev`: iterating against a developer-run JS dev server.
    dev: bool,
    /// CLI `--dev-port`: the port that dev server listens on.
    dev_port: u16,
    /// Device settings to apply once per device session.
    device_settings: Arc<crate::project::DeviceSettings>,
    /// CLI `--record` — default every block to record.
    record: bool,
    /// CLI `--no-record` — force-disable recording everywhere.
    no_record: bool,
    /// `golem.toml` `[options].record` — project-wide default.
    project_record: Option<bool>,
    /// CLI `--trace` — per-step forensic capture (implies record).
    trace: bool,
    live: Option<golem_runner::capture::LiveFrames>,
    /// `--repeat` context for this FlowRun. `None` at N=1.
    repeat_ctx: Option<golem_events::RepeatContext>,
    /// `--max-wait` cap on queue-wait. `None` = unbounded.
    max_device_wait: Option<std::time::Duration>,
    /// `[flow.options].min_free_ram_mb`. `None` = golem's default.
    min_free_ram_mb: Option<u64>,
    /// Stub mode: `Some(fail_on_runs)` drives this FlowRun against the
    /// device-free `StubDriver` (see [`SuiteConfig::stub_fail_on_runs`]).
    stub_fail_on_runs: Option<Vec<u32>>,
    /// CLI `--no-teardown` — skip `[[teardown]]` execution after each flow.
    no_teardown: bool,
    /// CLI `--browser-headed` — show the browser window for `browse_*` steps.
    browser_headed: bool,
    /// See [`SuiteConfig::child_env`].
    child_env: Option<Arc<golem_common::command::ChildEnv>>,
    /// See [`SuiteConfig::handoff`].
    handoff: Option<HandoffRequest>,
    /// See [`SuiteConfig::pin_udids`]; a handoff's device when there is one.
    pin_udids: Option<Vec<String>>,
    /// The apps that take updates, by name.
    updates_plan: Arc<std::collections::HashMap<String, crate::updates::AppUpdates>>,
    updates_servers: crate::updates::UpdatesServers,
}

/// Build a synthetic `FlowReport` for a FlowRun short-circuited by the
/// coverage gate. No device was acquired, no steps ran. Success=true so
/// the suite exit code isn't polluted; skipped_reason carries the cause
/// so renderers surface it as `SKIP`. `covered_axes` is derived from the
/// first slot's shape — the axes this FlowRun *would* have ticked had it
/// run. Gives users visibility into which group members the scheduler
/// spared.
fn coverage_skip_report(
    flow_name: String,
    slots: &[DeviceSlot],
    seed: Option<u64>,
    start: Instant,
) -> FlowReport {
    let (device_name, covered_axes) = slots
        .first()
        .map(|s| {
            let label = crate::shape_label(s);
            let axes: Vec<String> = label.split('/').map(|p| p.to_string()).collect();
            (Some(label), axes)
        })
        .unwrap_or((None, Vec::new()));
    FlowReport {
        flow_name,
        success: true,
        step_results: Vec::new(),
        warnings: Vec::new(),
        duration_ms: start.elapsed().as_millis() as u64,
        seed,
        screenshot_path: None,
        device_name,
        os_major: None,
        perf_snapshots: Vec::new(),
        skipped_reason: Some("coverage group satisfied by peer run".to_string()),
        covered_axes,
        started_at: None,
        finished_at: None,
        first_failure_code: None,
        flow_path: None,
        rerun_command: None,
        error: None,
        a11y_audits: vec![],
        recordings: Vec::new(),
        branches: Vec::new(),
        repeat: None,
    }
}

/// Coverage-group context plumbed into every FlowRun worker. `group_idx`
/// is `None` for `Min` / `Full` (no group gating); `Some(i)` points at
/// `groups[i]`, and `covers_boxes` lists pool indices this run will tick
/// on success. `progress` is the shared live tracker.
///
/// `dispatch_lock` is `Some` only for groups with `max_runs = Some(_)`
/// (today: `coverage = "one"`). Every member of such a group shares one
/// `Mutex`; the worker acquires it before the pre-setup gate and drops it
/// after progress is updated. Siblings block until the first run fully
/// completes, so the second+ always sees an accurate gate state — no
/// parallel double-install on the losing devices. Groups with
/// `max_runs = None` (today: `smart`) get `None` here: parallel runs are
/// useful because Smart's stop condition is "every pool box ticked", which
/// is faster with concurrent progress.
struct CoverageCtx {
    groups: Arc<Vec<CoverageGroup>>,
    progress: Arc<tokio::sync::Mutex<std::collections::HashMap<usize, GroupProgress>>>,
    group_idx: Option<usize>,
    covers_boxes: Vec<usize>,
    dispatch_lock: Option<Arc<tokio::sync::Mutex<()>>>,
}

/// Outcome of the post-flow hierarchy probe used for ANR recovery.
/// Pure summary of the I/O result so the recovery decision can be
/// computed (and tested) without touching a driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HierarchyProbe {
    /// Hierarchy fetched; `detect_anr` returned this value.
    Fetched { anr_detected: bool },
    /// Hierarchy fetch errored — companion unresponsive at recovery time.
    FetchError,
}

/// Whether a flow's first failure code plausibly implicates the
/// device/companion (and so warrants the ANR/wedge recovery probe).
///
/// Recovery reboots are only useful for device-level problems. Gating on
/// the code's domain keeps spurious reboots from firing after ordinary
/// failures: an element-not-found / assertion-mismatch / app-timeout
/// (`Flow`), a bad install (`App`), or an invalid flow file (`Parsing`)
/// is the test's or app's fault — a reboot wastes time and adds CI noise.
///
/// Device/companion wedges surface as `Device`/`Host`-domain codes; the
/// `Unknown` domain (`Uncoded`, rendered `EX000`) covers transport drops
/// like "connection closed before message completed", which are the
/// genuine companion-dropped signal. `None` (e.g. a barrier-aborted
/// sibling) does not warrant recovery.
fn code_warrants_recovery(code: Option<golem_events::FailureCode>) -> bool {
    match code {
        Some(c) => matches!(
            c.domain(),
            golem_events::Domain::Device
                | golem_events::Domain::Host
                | golem_events::Domain::Unknown
        ),
        None => false,
    }
}

/// Decide whether a failed `FlowReport` warrants a device reboot, and the
/// human-readable reason to surface. Pure: takes the report's
/// `first_failure_code` and the (lazily computed) hierarchy probe.
///
/// `hierarchy` is `None` when the caller skipped the probe because the
/// wedge was already seen on the step — mirroring the short-circuit in
/// `execute_flow_run` (a wedged companion can race back to a transient
/// OK, so we trust the step's code rather than re-probing).
///
/// Three recovery triggers, all indicating the device needs a reboot:
/// 1. A failed step already carried `DeviceCompanionWedged`.
/// 2. ANR dialog visible in the hierarchy (system_ui "isn't responding").
/// 3. Hierarchy fetch itself errors at recovery time.
fn anr_recovery_decision(
    first_failure_code: Option<golem_events::FailureCode>,
    hierarchy: Option<HierarchyProbe>,
) -> (bool, &'static str) {
    let wedge_already_seen = matches!(
        first_failure_code,
        Some(golem_events::FailureCode::DeviceCompanionWedged)
    );
    if wedge_already_seen {
        return (true, "companion wedged during step");
    }
    match hierarchy {
        Some(HierarchyProbe::Fetched { anr_detected: true }) => {
            (true, "possible ANR (system dialog detected)")
        }
        Some(HierarchyProbe::Fetched {
            anr_detected: false,
        }) => (false, ""),
        Some(HierarchyProbe::FetchError) => (true, "companion unresponsive at recovery time"),
        None => (false, ""),
    }
}

/// Identity of the flow being executed: file path, parsed flow, and the
/// target device slots.
struct FlowRunTarget {
    path: PathBuf,
    flow: FlowFile,
    slots: Vec<DeviceSlot>,
    /// Numbered from 1, as `SuitePlanned` lists the flow runs.
    number: usize,
}

/// A flow that fails before it reaches a device.
struct CouldNotRun<'a> {
    flow_name: String,
    number: usize,
    path: &'a Path,
    seed: Option<u64>,
    start: Instant,
}

/// Report a flow that could not run. The client builds its report and exit
/// code from events, so a failure the stream never hears of would pass
/// there.
fn could_not_run(
    event_tx: &golem_events::channel::EventSender,
    flow: CouldNotRun<'_>,
    code: golem_events::FailureCode,
    reason: String,
) -> FlowReport {
    event_tx.emit(
        golem_events::DeviceId("suite".into()),
        golem_events::EventKind::FlowCouldNotRun {
            flow_name: flow.flow_name.clone(),
            reason: reason.clone(),
            code,
            flow_run: Some(flow.number),
        },
    );
    FlowReport {
        flow_name: flow.flow_name,
        success: false,
        step_results: Vec::new(),
        warnings: Vec::new(),
        duration_ms: flow.start.elapsed().as_millis() as u64,
        seed: flow.seed,
        screenshot_path: None,
        device_name: None,
        os_major: None,
        perf_snapshots: vec![],
        skipped_reason: None,
        covered_axes: Vec::new(),
        recordings: Vec::new(),
        branches: Vec::new(),
        repeat: None,
        first_failure_code: Some(code),
        flow_path: Some(flow.path.display().to_string()),
        rerun_command: None,
        error: Some(reason),
        a11y_audits: vec![],
        started_at: None,
        finished_at: None,
    }
}

/// An app of this flow that takes updates, and the server serving them.
#[derive(Clone)]
struct FlowUpdate {
    app: String,
    lease: Arc<crate::updates::UpdatesLease>,
}

/// Serve the updates of the flow's apps that take them. Before any device,
/// so a taken port fails the flow with its own code (H409).
async fn acquire_flow_updates(flow: &FlowFile, cfg: &FlowRunConfig) -> Result<Vec<FlowUpdate>> {
    let mut out: Vec<FlowUpdate> = Vec::new();
    for app in &flow.flow.apps {
        let Some(plan) = cfg.updates_plan.get(&app.name) else {
            continue;
        };
        if out.iter().any(|u| u.app == app.name) {
            continue;
        }
        std::fs::create_dir_all(&plan.dir)
            .map_err(|e| anyhow::anyhow!("creating {}: {e}", plan.dir.display()))?;
        let lease = cfg.updates_servers.acquire(plan.port, &plan.dir).await?;
        out.push(FlowUpdate {
            app: app.name.clone(),
            lease: Arc::new(lease),
        });
    }
    Ok(out)
}

/// Shared provisioning resources used to acquire/prepare devices for this run.
struct FlowRunProvisioning {
    resource_mgr: std::sync::Arc<golem_devices::resource_manager::ResourceManager>,
    install_cache: golem_runner::installer::InstallCache,
    install_matrix: Arc<Vec<InstallEntry>>,
    /// Every device this suite has set up, for the end-of-suite cleanup.
    used_devices: Arc<std::sync::Mutex<Vec<String>>>,
}

/// Event stream + companion registration handles shared across slots.
struct FlowRunChannels {
    event_tx: golem_events::channel::EventSender,
    reg_port: u16,
    reg_state: crate::registration::RegistrationState,
}

/// Execute a single `FlowRun`: set up each slot (device + preinstall +
/// companion + allocation), then spawn per-slot runners sharing a
/// `FailureBarrier`. Releases every device back to the `ResourceManager`
/// when the run finishes. Returns one `FlowReport` per slot that produced
/// a result.
///
/// This is the unit the JIT scheduler queues. Each worker calls this
/// directly on its assigned FlowRun; no further platform inference is
/// needed because the slots already carry platform + os_version +
/// device_type + other requirements from the Plan phase.
async fn execute_flow_run(
    target: FlowRunTarget,
    provisioning: FlowRunProvisioning,
    channels: FlowRunChannels,
    cfg: FlowRunConfig,
    coverage: CoverageCtx,
) -> Vec<FlowReport> {
    let FlowRunTarget {
        path,
        flow,
        slots,
        number,
    } = target;
    let FlowRunProvisioning {
        resource_mgr,
        install_cache,
        install_matrix,
        used_devices,
    } = provisioning;
    let FlowRunChannels {
        event_tx,
        reg_port,
        reg_state,
    } = channels;
    let start = Instant::now();
    let flow_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string();

    // Serialise within the coverage group when it has a run cap (today:
    // `coverage = "one"`). Hold the lock for the whole body so siblings
    // wait until this run's progress update is visible. Parallel groups
    // (`smart`, no group) pass `None` → no blocking.
    let _dispatch_guard = if let Some(lock) = coverage.dispatch_lock.clone() {
        Some(lock.lock_owned().await)
    } else {
        None
    };

    // Pre-setup coverage gate: if another FlowRun in this group already
    // satisfied the stop condition, skip entirely — don't acquire a
    // device, don't preinstall, don't start a companion. Emit a
    // `FlowSkipped` event (for live stream rendering) plus a synthetic
    // `SKIP` report (for summary counts + final output), so the user
    // sees the group member was deliberately spared — not silently
    // vanishing — while exit code stays 0.
    if coverage_group_done(&coverage).await {
        let reason = "coverage group satisfied by peer run".to_string();
        event_tx.emit(
            golem_events::DeviceId("suite".into()),
            golem_events::EventKind::FlowSkipped {
                flow_name: flow_name.clone(),
                reason: reason.clone(),
                flow_run: Some(number),
            },
        );
        return vec![coverage_skip_report(flow_name, &slots, cfg.seed, start)];
    }

    let create_if_missing = flow
        .flow
        .options
        .as_ref()
        .and_then(|o| o.create_if_missing)
        .unwrap_or(false);

    let flow_updates = match acquire_flow_updates(&flow, &cfg).await {
        Ok(updates) => updates,
        Err(e) => {
            let code = golem_events::extract_code(&e)
                .unwrap_or(golem_events::FailureCode::HostUpdatesPortInUse);
            return vec![could_not_run(
                &event_tx,
                CouldNotRun {
                    flow_name,
                    number,
                    path: &path,
                    seed: cfg.seed,
                    start,
                },
                code,
                format!("{e:#}"),
            )];
        }
    };

    // Per-slot setup: find device, preinstall apps for that slot's
    // platform, ensure companion, allocate. Setup runs sequentially
    // across slots — typical flow has one slot; chat-test flows have 2
    // slots on different platforms so sequential setup is fine
    // (installs serialize on `project_lock` anyway).
    let mut device_setups: Vec<(DeviceInfo, u16)> = Vec::new();
    // Held until the flow is done with its devices: dropping a lease, or
    // aborting this task, releases the device.
    let mut leases: Vec<golem_devices::resource_manager::DeviceLease> = Vec::new();
    let mut setup_error = None;
    for (slot_index, slot) in (0u32..).zip(&slots) {
        match setup_slot(
            slot,
            &SlotHandles {
                resource_mgr: &resource_mgr,
                install_cache: &install_cache,
                install_matrix: &install_matrix,
                event_tx: &event_tx,
                reg_port,
                reg_state: &reg_state,
            },
            &SlotBuildConfig {
                create_if_missing,
                project_root: &cfg.project_root,
                debug: cfg.debug,
                fingerprint: &cfg.fingerprint,
                rebuild: cfg.rebuild,
                no_build: cfg.no_build,
                dev: cfg.dev,
                dev_port: cfg.dev_port,
                device_settings: &cfg.device_settings,
                max_device_wait: cfg.max_device_wait,
                min_free_ram_mb: cfg.min_free_ram_mb,
                cli_vars: &cfg.cli_vars,
                child_env: cfg.child_env.as_deref(),
                pin_udids: cfg.pin_udids.as_deref(),
                updates_plan: &cfg.updates_plan,
            },
            cfg.stub_fail_on_runs.is_some(),
            // Each slot of a run is its own stub device, as it would be a
            // real one.
            cfg.repeat_ctx.map(|r| r.index).unwrap_or(0) + 1000 * slot_index,
        )
        .await
        {
            Ok((device, port, lease)) => {
                if let Ok(mut used) = used_devices.lock() {
                    used.push(device.udid.clone());
                }
                device_setups.push((device, port));
                leases.extend(lease);
            }
            Err(e) => {
                event_tx.emit(
                    golem_events::DeviceId("suite".into()),
                    golem_events::EventKind::SlotSetupFailed {
                        slot_label: crate::describe_slot(slot),
                        reason: format!("{e:#}"),
                    },
                );
                setup_error.get_or_insert(e);
            }
        }
    }

    if device_setups.is_empty() {
        let (code, message) = no_device_verdict(setup_error.as_ref());
        return vec![could_not_run(
            &event_tx,
            CouldNotRun {
                flow_name,
                number,
                path: &path,
                seed: cfg.seed,
                start,
            },
            code,
            message,
        )];
    }

    // Post-setup coverage gate: a concurrent group member may have
    // succeeded while we were booting / installing. Release our devices
    // and emit a SKIP — the setup work is wasted, but the flow itself
    // didn't run and the user sees why.
    if coverage_group_done(&coverage).await {
        drop(leases);
        let reason = "coverage group satisfied by peer run".to_string();
        event_tx.emit(
            golem_events::DeviceId("suite".into()),
            golem_events::EventKind::FlowSkipped {
                flow_name: flow_name.clone(),
                reason: reason.clone(),
                flow_run: Some(number),
            },
        );
        return vec![coverage_skip_report(flow_name, &slots, cfg.seed, start)];
    }

    // Clone the picked devices so we can compute bonus ticks + run ANR
    // recovery after the flow finishes (`device_setups` is moved into
    // the spawn loop below; we need (device, port) post-flow to probe
    // the device's hierarchy for ANR signals on failure).
    let picked_devices: Vec<DeviceInfo> = device_setups.iter().map(|(d, _)| d.clone()).collect();
    let picked_with_ports: Vec<(DeviceInfo, u16)> =
        device_setups.iter().map(|(d, p)| (d.clone(), *p)).collect();
    let recovery_bundle_id = |platform: golem_devices::Platform| {
        flow.flow
            .apps
            .first()
            .and_then(|a| a.bundle_for(&platform.to_string()).ok().flatten())
            .unwrap_or("fail.golem.test")
            .to_string()
    };

    // Per-FlowRun barrier: a device failing at step N aborts the other
    // slot(s) at step ≥ N. MUST stay per-FlowRun — step counts only compare
    // within one execution. See `golem-runner/src/barrier.rs`.
    let barrier = golem_runner::barrier::FailureBarrier::new();
    let flow_dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
    let mut handles = Vec::new();
    let mut runs_on = Vec::new();
    for (device, port) in device_setups {
        let platform = device.platform;
        runs_on.push((format!("{platform}/{}", device.name), device.os_major));
        let flow_c = flow.clone();
        let flow_name_c = flow_name.clone();
        let flow_dir_c = flow_dir.clone();
        let flow_path_c = path.display().to_string();
        let barrier_c = barrier.clone();
        let tx_c = event_tx.clone();
        let install_cache_c = install_cache.clone();
        let project_root_c = cfg.project_root.clone();
        let seed = cfg.seed;
        let start_block = cfg.start_block.clone();
        let rebuild = cfg.rebuild;
        let cli_vars = cfg.cli_vars.clone();
        let output_dir = cfg.output_dir.clone();
        let no_results = cfg.no_results;
        let no_perf = cfg.no_perf;
        let record = cfg.record;
        let no_record = cfg.no_record;
        let project_record = cfg.project_record;
        let trace = cfg.trace;
        let live = cfg.live.clone();
        let repeat_ctx = cfg.repeat_ctx;
        let a11y_override = cfg.a11y_override;
        let a11y_min_confidence_override = cfg.a11y_min_confidence_override;
        let stub_fail_on_runs_c = cfg.stub_fail_on_runs.clone();
        let child_env_c = cfg.child_env.clone();
        let handoff_c = cfg.handoff.clone();
        let updates_plan_c = cfg.updates_plan.clone();
        let flow_updates_c = flow_updates.clone();
        let reg_state_c = reg_state.clone();
        handles.push(AbortOnDrop(golem_common::diag::spawn(async move {
            run_flow_on_device(
                FlowDeviceRun {
                    flow: flow_c,
                    flow_name: flow_name_c,
                    flow_dir: flow_dir_c,
                    flow_path: flow_path_c,
                    number,
                },
                DeviceTarget {
                    device,
                    platform,
                    port,
                },
                FlowRunHandles {
                    install_cache: install_cache_c,
                    project_root: project_root_c,
                    barrier: barrier_c,
                    event_sender: Some(tx_c),
                    reg_state: reg_state_c,
                    reg_port,
                },
                FlowRunPolicy {
                    seed,
                    start_block,
                    rebuild,
                    cli_vars,
                    output_dir,
                    no_results,
                    no_perf,
                    record,
                    no_record,
                    project_record,
                    trace,
                    live,
                    repeat_ctx,
                    a11y_override,
                    a11y_min_confidence_override,
                    stub_fail_on_runs: stub_fail_on_runs_c,
                    no_teardown: cfg.no_teardown,
                    browser_headed: cfg.browser_headed,
                    dev: cfg.dev.then_some(cfg.dev_port),
                    child_env: child_env_c,
                    handoff: handoff_c,
                    updates_plan: updates_plan_c,
                    flow_updates: flow_updates_c,
                },
            )
            .await
        })));
    }

    let mut reports = Vec::new();
    for (h, (device_label, os_major)) in handles.into_iter().zip(runs_on) {
        match h.await {
            Ok(r) => reports.push(r),
            Err(e) => {
                // The flow's FlowStarted went out; without a FlowFinished the
                // client would count it as passed.
                event_tx.emit(
                    golem_events::DeviceId(device_label.clone()),
                    golem_events::EventKind::FlowFinished {
                        flow_name: flow_name.clone(),
                        success: false,
                        duration_ms: start.elapsed().as_millis() as u64,
                        seed: cfg.seed.unwrap_or_default(),
                        os_major,
                        code: Some(golem_events::FailureCode::Uncoded),
                        repeat: cfg.repeat_ctx,
                        reason: Some(format!("Task panicked: {e}")),
                    },
                );
                reports.push(FlowReport {
                    flow_name: flow_name.clone(),
                    success: false,
                    step_results: Vec::new(),
                    warnings: Vec::new(),
                    duration_ms: start.elapsed().as_millis() as u64,
                    seed: cfg.seed,
                    screenshot_path: None,
                    device_name: None,
                    os_major: None,
                    perf_snapshots: vec![],
                    skipped_reason: None,
                    covered_axes: Vec::new(),
                    recordings: Vec::new(),
                    branches: Vec::new(),
                    repeat: None,
                    started_at: None,
                    finished_at: None,
                    first_failure_code: Some(golem_events::FailureCode::Uncoded),
                    flow_path: Some(path.display().to_string()),
                    rerun_command: None,
                    error: Some(format!("Task panicked: {e}")),
                    a11y_audits: vec![],
                });
            }
        }
    }

    // ANR detection + reboot recovery. When a FlowReport failed *for a
    // reason that implicates the device/companion*, probe the device's
    // current hierarchy for the "isn't responding" system dialog. On
    // hit: annotate the last failed step, mark the device unhealthy so
    // no further FlowRuns get allocated to it, and fire-and-forget a
    // background reboot task that clears the flag once the device is
    // back. Cheap on success: never probes.
    //
    // Graceful loss (device gone, not wedged: user shut it down, adb
    // dropped, sim crashed) is handled by the reboot functions themselves
    // — `reboot_{android,ios}_device` fast-fail on a device that isn't
    // there rather than polling out their full boot deadline — and,
    // proactively, by the wait-loop discover snapshot below marking a
    // vanished allocated device unhealthy.
    // Stub runs never touch a real device: a stub failure is an assertion
    // failure by construction, so device recovery is meaningless — and the
    // probe/reboot below would build a real driver against a fake udid.
    // A handed-off device belongs to a session now: no probe, no reboot.
    let recover = cfg.stub_fail_on_runs.is_none() && cfg.handoff.is_none();
    for (idx, report) in reports.iter_mut().enumerate() {
        if report.success || !recover {
            continue;
        }
        // Only flow failures that plausibly indicate an unhealthy device
        // get the probe. Flow-logic / app / parse failures (element not
        // found, assertion mismatch, timeouts waiting on the app, bad
        // install, bad flow file) are the test's or app's fault — a
        // reboot can't fix them, and probing a slow device after an
        // ordinary failure can transiently error and trigger a spurious
        // reboot (CI noise + delay). Real device wedges surface as
        // Device/Host-domain codes (or Unknown/EX000 transport drops),
        // which still pass.
        if !code_warrants_recovery(report.first_failure_code) {
            continue;
        }
        let Some((device, port)) = picked_with_ports.get(idx) else {
            continue;
        };
        let driver: Box<dyn golem_driver::PlatformDriver> = match device.platform {
            golem_devices::Platform::Ios => Box::new(golem_driver::ios::IosDriver::new(
                device.udid.clone(),
                recovery_bundle_id(device.platform),
                *port,
                device.physical,
            )),
            golem_devices::Platform::Android => {
                Box::new(golem_driver::android::AndroidDriver::new(
                    device.udid.clone(),
                    recovery_bundle_id(device.platform),
                    *port,
                    device.physical,
                ))
            }
        };
        // `step_results` is populated by the suite-level merger after
        // execute_flow_run returns, so it's still empty here. The
        // `first_failure_code` field IS set on the report at this point
        // (run_flow_on_device populates it from result.failed_code).
        //
        // Probe the hierarchy only when the wedge wasn't already seen on
        // the step: a wedged companion can race back to a transient OK and
        // miss the underlying instability, so we trust the step's code.
        let wedge_already_seen = matches!(
            report.first_failure_code,
            Some(golem_events::FailureCode::DeviceCompanionWedged)
        );
        let hierarchy = if wedge_already_seen {
            None
        } else {
            Some(match driver.get_hierarchy().await {
                Ok((root, _)) => HierarchyProbe::Fetched {
                    anr_detected: golem_driver::common::detect_anr(&root),
                },
                Err(_) => HierarchyProbe::FetchError,
            })
        };
        let (recover, recovery_reason) =
            anr_recovery_decision(report.first_failure_code, hierarchy);
        if !recover {
            continue;
        }
        // Annotate the last failed step's error message so the JSON /
        // TOON / JUnit artifact carries the hint. Live stream already
        // emitted by this point; future improvement is to plumb the
        // annotation through the event stream.
        if let Some(last_failed) = report
            .step_results
            .iter_mut()
            .rev()
            .find(|s| matches!(s.outcome, golem_report::StepOutcome::Failed { .. }))
        {
            if let golem_report::StepOutcome::Failed {
                ref mut message, ..
            } = last_failed.outcome
            {
                message.push_str(&format!(" — hint: {recovery_reason}; rebooting device"));
            }
        }
        report.warnings.push(format!(
            "{recovery_reason} on {} — rebooting in background",
            device.udid
        ));
        let rm = resource_mgr.clone();
        let udid = device.udid.clone();
        let platform = device.platform;
        rm.mark_unhealthy(&udid);
        let event_tx = event_tx.clone();
        let reg_state = reg_state.clone();
        let recovery_reason = recovery_reason.to_string();
        golem_common::diag::spawn(async move {
            event_tx.emit(
                golem_events::DeviceId("suite".into()),
                golem_events::EventKind::DeviceRecovering {
                    device_id: udid.clone(),
                    reason: recovery_reason.clone(),
                },
            );
            // Capture host + device resource state up front: low disk
            // is a top silent cause of slow am instrument / slow reboot
            // symptoms that look like an internal recovery bug.
            // Surfacing it inline saves chasing the wrong cause.
            let resources =
                golem_devices::concurrency::ResourceSnapshot::capture_with_android_device(&udid)
                    .await;
            let reboot_started = std::time::Instant::now();
            let reboot_ok = match platform {
                golem_devices::Platform::Ios => reboot_ios_device(&udid).await,
                golem_devices::Platform::Android => reboot_android_device(&udid).await,
            };
            // Drop the stale registration — after reboot the companion
            // is gone and adb forwards are reset, so the cached port
            // is dead. The next setup_slot must do a fresh
            // `am instrument` spawn rather than reuse the cached port.
            reg_state.invalidate_companion(&udid);
            reg_state.remove(&udid);
            rm.mark_healthy(&udid);

            let elapsed_ms = reboot_started.elapsed().as_millis();
            let disk_tail = format_disk_summary(&resources);
            let reboot_success = reboot_ok.is_ok();
            let outcome_msg = match reboot_ok {
                Ok(()) => format!("rebooted in {elapsed_ms}ms"),
                Err(e) => format!("reboot failed after {elapsed_ms}ms: {e}"),
            };
            // Surface through the event channel rather than eprintln so
            // clients running against an external daemon see it too.
            event_tx.emit(
                golem_events::DeviceId("suite".into()),
                golem_events::EventKind::DeviceRecovered {
                    device_id: udid.clone(),
                    duration_ms: elapsed_ms as u64,
                    success: reboot_success,
                    detail: format!("{outcome_msg}{disk_tail}"),
                },
            );
        });
    }

    // A session that took the device holds its lease from now on.
    match cfg.handoff.as_ref().map(|h| h.slot.lock()) {
        Some(Ok(mut slot)) if slot.is_some() => {
            if let Some(h) = slot.as_mut() {
                h.leases.extend(leases);
            }
        }
        _ => drop(leases),
    }

    // If this run belongs to a coverage group and produced at least one
    // success, update the shared tracker: record the pre-declared
    // `covers_boxes` plus any bonus pool entries the picked devices
    // happen to tick. The next group member will see the updated
    // progress before it spawns.
    if let Some(gi) = coverage.group_idx {
        let any_success = reports.iter().any(|r| r.success);
        if any_success {
            let mut progress = coverage.progress.lock().await;
            if let (Some(group), Some(p)) = (coverage.groups.get(gi), progress.get_mut(&gi)) {
                p.runs += 1;
                for i in &coverage.covers_boxes {
                    p.ticked.insert(*i);
                }
                for d in &picked_devices {
                    for i in pool_ticks_for_device(d, group) {
                        p.ticked.insert(i);
                    }
                }
            }
        }
    }

    reports
}

/// Check whether the coverage group this FlowRun belongs to is already
/// complete. Returns `false` for runs with no group (`Min`, `Full`).
async fn coverage_group_done(coverage: &CoverageCtx) -> bool {
    let Some(gi) = coverage.group_idx else {
        return false;
    };
    let progress = coverage.progress.lock().await;
    match (coverage.groups.get(gi), progress.get(&gi)) {
        (Some(group), Some(p)) => is_group_complete(group, p),
        _ => false,
    }
}

/// Shared handles `setup_slot` uses to discover a device, install apps, and
/// register/health-check its companion.
#[derive(Clone, Copy)]
struct SlotHandles<'a> {
    resource_mgr: &'a std::sync::Arc<golem_devices::resource_manager::ResourceManager>,
    install_cache: &'a golem_runner::installer::InstallCache,
    install_matrix: &'a [InstallEntry],
    event_tx: &'a golem_events::channel::EventSender,
    reg_port: u16,
    reg_state: &'a crate::registration::RegistrationState,
}

/// Per-slot build/install policy knobs threaded through preinstall +
/// companion setup.
#[derive(Clone, Copy)]
struct SlotBuildConfig<'a> {
    create_if_missing: bool,
    project_root: &'a Path,
    debug: bool,
    fingerprint: &'a golem_runner::fingerprint::Fingerprint,
    rebuild: bool,
    no_build: bool,
    dev: bool,
    dev_port: u16,
    device_settings: &'a crate::project::DeviceSettings,
    max_device_wait: Option<std::time::Duration>,
    min_free_ram_mb: Option<u64>,
    /// CLI `--var` overrides, for interpolating apps' `install_env` at the
    /// device site (where `_platform`/`_udid`/`_app` builtins are known).
    cli_vars: &'a [(String, String)],
    child_env: Option<&'a golem_common::command::ChildEnv>,
    /// The only devices this slot may use.
    pin_udids: Option<&'a [String]>,
    updates_plan: &'a std::collections::HashMap<String, crate::updates::AppUpdates>,
}

/// Prepare one slot for flow execution:
/// 1. Claim a matching free device (auto-boot a shutdown one if the slot
///    has no booted match — single-shot, not boot-on-demand).
/// 2. Run the install matrix entries applicable to this device + platform.
/// 3. Find or spawn a companion for the device.
/// 4. Health-check the companion.
///
/// On any step's failure, releases anything we allocated and returns the
/// error so the caller can skip the slot.
async fn setup_slot(
    slot: &DeviceSlot,
    handles: &SlotHandles<'_>,
    build: &SlotBuildConfig<'_>,
    stub: bool,
    stub_suffix: u32,
) -> Result<(
    DeviceInfo,
    u16,
    Option<golem_devices::resource_manager::DeviceLease>,
)> {
    let SlotHandles {
        resource_mgr,
        install_cache,
        install_matrix,
        event_tx,
        reg_port,
        reg_state,
    } = *handles;
    let SlotBuildConfig {
        create_if_missing,
        project_root,
        debug,
        fingerprint,
        rebuild,
        no_build,
        dev,
        dev_port,
        device_settings,
        max_device_wait,
        min_free_ram_mb,
        cli_vars,
        child_env,
        pin_udids,
        updates_plan,
    } = *build;
    // Stub mode: no real device exists. Return a synthetic device and a
    // placeholder port, skipping discovery, allocation, boot, install, and
    // companion registration entirely — the StubDriver answers everything
    // in-process. This is the single upstream seam that keeps the rest of
    // the run pipeline (plan → execute → assert → report) intact.
    if stub {
        // A slot with no platform constraint defaults to Android; the stub
        // driver is platform-agnostic, so the choice only affects labelling.
        return Ok((
            stub_device(
                slot.platform.unwrap_or(Platform::Android),
                slot.device_type.unwrap_or(golem_devices::DeviceType::Phone),
                stub_suffix,
            ),
            0,
            None,
        ));
    }
    let (device, lease) = claim_device(
        slot,
        pin_udids,
        create_if_missing,
        event_tx,
        resource_mgr,
        &DeviceLookupCtx {
            resource_mgr,
            install_cache: Some(install_cache),
            install_matrix,
        },
        DeviceWait::new(max_device_wait),
        min_free_ram_mb,
    )
    .await?;
    let platform = device.platform;

    if debug {
        golem_common::diag::info(format!("Platform: {platform}"));
    }

    // `--dev` on Android: point the device's loopback at the host's bundler.
    // Not load-bearing on a stock emulator — React Native resolves the dev
    // server to `10.0.2.2` there and reaches the host without a tunnel
    // (`AndroidInfoHelpers`). It matters when the app was told to use
    // `localhost` instead (the dev menu's "Debug server host & port", or a
    // physical device), and costs one adb call, so it is done unconditionally
    // and best-effort: a failure here is not yet a reason to fail the slot.
    if dev && platform == Platform::Android {
        if let Err(e) = golem_devices::lifecycle::setup_adb_reverse(&device, dev_port).await {
            if debug {
                golem_common::diag::info(format!("[dev] adb reverse tcp:{dev_port} failed: {e:#}"));
            }
        }
    }

    preinstall_for_device_scoped(
        &device,
        platform,
        install_matrix,
        &PreinstallCtx {
            install_cache,
            event_tx,
            project_root,
            fingerprint,
            rebuild,
            no_build,
            dev,
            cli_vars,
            child_env,
            updates: updates_plan,
        },
    )
    .await;

    // Resolve the companion port via a per-UDID OnceCell. Whichever
    // flow arrives first drives the in-session cache check + spawn
    // pipeline; the rest await the same cell and resolve once it's
    // populated. Without this, N parallel flows would race past the
    // `reg_state.get()` early-return before any of them registered,
    // each calling `ensure_companion_with_reg`, and only one would
    // win the launch_guard — the others timed out probing a port
    // nobody answered on.
    let port = {
        let device_for_init = device.clone();
        let device_label_for_init = format!("{}/{}", device.platform, device.name);
        let reg_state_for_init = reg_state.clone();
        let event_tx_for_init = event_tx.clone();
        let android_settings = device_settings.android.clone();
        let ios_settings = device_settings.ios.clone();
        reg_state
            .ensure_companion_port(&device.udid, || async move {
                // First flow to reach this device-session applies the
                // [device_settings] block from golem.toml. Idempotent —
                // safe to re-apply even if some keys are already set.
                // OnceCell ensures we only do it once per UDID per
                // `golem run`.
                let setting_warnings = golem_devices::settings::apply_device_settings(
                    &device_for_init,
                    &android_settings,
                    &ios_settings,
                )
                .await;
                for w in setting_warnings {
                    event_tx_for_init.emit(
                        golem_events::DeviceId(device_label_for_init.clone()),
                        golem_events::EventKind::DeviceSettingsWarning {
                            device_name: device_for_init.name.clone(),
                            warning: w,
                        },
                    );
                }

                // Next-run self-heal: if a prior run left golem's IME
                // active on this device (e.g. crash / Ctrl-C before restore),
                // put the original keyboard back now. No-op unless golem's IME
                // is the current default.
                if platform == Platform::Android {
                    golem_driver::ime::self_heal(&device_for_init.udid).await;
                }

                // In-session cache: a winning flow already registered.
                if let Some(comp) = reg_state_for_init.get(&device_for_init.udid) {
                    if platform == Platform::Android {
                        let fwd = golem_devices::lifecycle::port_forward_command(
                            &device_for_init,
                            comp.port,
                        );
                        let _ = golem_devices::lifecycle::run_command_public(
                            &fwd,
                            "re-establish port forward",
                        )
                        .await;
                    }
                    let client = golem_driver::common::CompanionClient::new(comp.port);
                    if let Ok(health) = client.check_health().await {
                        if health.device_id == device_for_init.udid
                            && health.version == env!("CARGO_PKG_VERSION")
                        {
                            return Ok(comp.port);
                        }
                    }
                }
                // No cache hit: spawn fresh (cold — full install budget).
                ensure_companion_with_reg(
                    &device_for_init,
                    platform,
                    reg_port,
                    &reg_state_for_init,
                    &event_tx_for_init,
                    COLD_REG_DEADLINE,
                )
                .await
            })
            .await?
    };

    // Device already allocated atomically above (in the pick+allocate
    // loop) with placeholder port=0. The companion port is now known,
    // but resource_mgr only treats the allocation map as a presence
    // index (`port_for(udid).is_none()` is the only consumer), so we
    // don't bother updating the stored port — saves a release/re-allocate
    // race window.
    let device_label = format!("{platform}/{}", device.name);

    // Android: re-establish adb forward idempotently. Per-flow cleanup's
    // shutdown attempt against a user-booted (or otherwise persistent)
    // emulator can drop the forward without killing the device, so even
    // a freshly resolved port may be unreachable when the cleanup of a
    // prior flow ran while this one was waiting for resources.
    // A companion that registered earlier can die mid-suite — on iOS the
    // XCUITest host has been observed to exit under sustained load, leaving
    // its port refusing connections; every subsequent flow routed to that
    // device then failed ED404 in a cascade. Rather than fail, restart it:
    // on a health-check failure evict the stale registration + port cache,
    // relaunch the companion (self-guarded per-UDID; iOS serializes host-wide
    // via `CompanionLaunch`), and re-probe. Bounded — only bail after
    // `MAX_COMPANION_RESTARTS` attempts so a genuinely broken device still
    // fails fast instead of looping.
    const MAX_COMPANION_RESTARTS: u32 = 2;
    let mut current_port = port;
    let mut restarts = 0u32;
    loop {
        // Android: re-establish adb forward idempotently — per-flow cleanup
        // can drop the forward without killing the device, so even a freshly
        // resolved port may be unreachable until re-forwarded.
        if platform == Platform::Android {
            let fwd = golem_devices::lifecycle::port_forward_command(&device, current_port);
            let _ = golem_devices::lifecycle::run_command_public(&fwd, "re-establish port forward")
                .await;
        }
        let client = golem_driver::common::CompanionClient::new(current_port);
        match client.check_health().await {
            Ok(health) => {
                event_tx.emit(
                    golem_events::DeviceId(device_label.clone()),
                    golem_events::EventKind::CompanionReady {
                        platform: health.platform.clone(),
                        version: health.version.clone(),
                        device_name: health.device_name.clone(),
                        os_version: health.os_version.clone(),
                    },
                );
                return Ok((device, current_port, Some(lease)));
            }
            Err(e) => {
                if restarts >= MAX_COMPANION_RESTARTS {
                    anyhow::bail!(
                        "companion health check failed after {restarts} restart(s): {e:#}"
                    );
                }
                restarts += 1;
                event_tx.emit(
                    golem_events::DeviceId(device_label.clone()),
                    golem_events::EventKind::CompanionRestarting {
                        device_name: device.name.clone(),
                        attempt: restarts,
                        max: MAX_COMPANION_RESTARTS,
                    },
                );
                // Evict the dead companion so the relaunch spawns fresh rather
                // than routing back to the same dead port (both the port cache
                // and the registration must be cleared).
                reg_state.invalidate_companion(&device.udid);
                reg_state.remove(&device.udid);
                // Relaunch of an already-installed companion — tight budget so
                // a companion that won't stay up fails fast instead of burning
                // ~a minute per attempt (bounds the restart recovery tail).
                match ensure_companion_with_reg(
                    &device,
                    platform,
                    reg_port,
                    reg_state,
                    event_tx,
                    RELAUNCH_REG_DEADLINE,
                )
                .await
                {
                    Ok(p) => current_port = p,
                    Err(re) => anyhow::bail!("companion restart failed: {re:#}"),
                }
            }
        }
    }
}

/// Whether a `--dev` run installs an app missing from `device`: only where
/// golem can see that it is missing. Elsewhere (a physical iPhone) it trusts
/// the device, as `--no-build` does.
fn dev_installs_missing(dev: bool, device: &DeviceInfo) -> bool {
    dev && golem_runner::installed_state::queryable(device)
}

/// What to tell someone whose `--dev` run found no app on the device.
///
/// The suggested command is per-platform: golem's `ios`/`android` are also
/// Expo's subcommand names, so the message can name the one that would
/// actually help instead of a generic "build a dev build".
fn missing_dev_build_message(bundle_id: &str, device_name: &str, platform: &str) -> String {
    format!(
        "--dev: {bundle_id} not installed on {device_name}; build and install a \
         dev build first (e.g. `npx expo run:{platform}`)"
    )
}

/// Install one app on `device` as a run installs it: the install cache's
/// gates decide whether the build on the device is current, and the script
/// runs only when it is not.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn install_app(
    device: &DeviceInfo,
    entry: InstallEntry,
    install_cache: &golem_runner::installer::InstallCache,
    project_root: &Path,
    fingerprint: &golem_runner::fingerprint::Fingerprint,
    cli_vars: &[(String, String)],
    child_env: Option<&golem_common::command::ChildEnv>,
    event_tx: &golem_events::channel::EventSender,
) -> anyhow::Result<()> {
    use golem_runner::installer::InstallOutcome;
    let key = (device.udid.clone(), entry.bundle_id.clone());
    let ctx = PreinstallCtx {
        install_cache,
        event_tx,
        project_root,
        fingerprint,
        rebuild: false,
        no_build: false,
        dev: false,
        cli_vars,
        child_env,
        // Sessions serve no updates.
        updates: &std::collections::HashMap::new(),
    };
    preinstall_for_device_scoped(device, device.platform, std::slice::from_ref(&entry), &ctx).await;
    match install_cache.get(&key).await {
        Some(InstallOutcome::Succeeded) => Ok(()),
        Some(InstallOutcome::FailedScript(e)) => Err(golem_events::coded(
            golem_events::FailureCode::AppInstallFailed,
            anyhow::anyhow!("install_script failed for {}: {e}", entry.bundle_id),
        )),
        Some(InstallOutcome::FailedNoScript) | None => Err(golem_events::coded(
            golem_events::FailureCode::AppInstallFailed,
            anyhow::anyhow!("{} was not installed", entry.bundle_id),
        )),
    }
}

/// Shared config for installing matrix entries onto one device.
#[derive(Clone, Copy)]
struct PreinstallCtx<'a> {
    install_cache: &'a golem_runner::installer::InstallCache,
    event_tx: &'a golem_events::channel::EventSender,
    project_root: &'a Path,
    fingerprint: &'a golem_runner::fingerprint::Fingerprint,
    rebuild: bool,
    no_build: bool,
    /// CLI `--dev`. Rides alongside `no_build` (which `--dev` implies) purely
    /// so the skip and failure messages name the flag the user actually
    /// typed — pointing someone at `--no-build` they never passed is worse
    /// than no message at all.
    dev: bool,
    /// CLI `--var` overrides, for interpolating `install_env`.
    cli_vars: &'a [(String, String)],
    child_env: Option<&'a golem_common::command::ChildEnv>,
    /// The apps that take updates: their scripts get [`crate::updates::DIR_ENV`].
    updates: &'a std::collections::HashMap<String, crate::updates::AppUpdates>,
}

/// Install every `InstallEntry` from the suite's install matrix that is
/// applicable to `(device, platform)`. Runs BEFORE companion usage so that
/// `simctl install` / `adb install` can't tear down an xctest /
/// instrumentation session mid-suite.
///
/// An entry is applicable when its `platform` matches, the
/// `(device.udid, entry.bundle_id)` pair is not already cached, and the
/// entry's `device_constraints` (from `[[flow.apps.devices]]`) don't
/// exclude the device. The device resolver normally prevents mismatches
/// upstream; this check is a safety net.
///
/// Outcomes are written to `install_cache`; a later per-flow install
/// check sees `Succeeded` / `FailedScript` and skips re-running or skips
/// the flow respectively.
async fn preinstall_for_device_scoped(
    device: &DeviceInfo,
    platform: Platform,
    install_matrix: &[InstallEntry],
    ctx: &PreinstallCtx<'_>,
) {
    let PreinstallCtx {
        install_cache,
        event_tx,
        project_root,
        fingerprint,
        rebuild,
        no_build,
        dev,
        cli_vars,
        child_env,
        updates,
    } = *ctx;
    let platform_str = platform.to_string();
    // Use the same device_label format as per-flow emission so
    // stream_human's circled-number mapping stays stable across
    // preinstall and flow events for the same physical device.
    let device_label = format!("{platform}/{}", device.name);
    let emitter = golem_events::emitter::DeviceEmitter::new(
        event_tx.clone(),
        golem_events::DeviceId(device_label),
    );
    for entry in install_matrix.iter() {
        if entry.platform != platform {
            continue;
        }
        if !device_matches_entry_constraints(device, entry) {
            continue;
        }

        let target = format_install_target(device, &platform_str);

        // --no-build path: trust the device. If the bundle is installed,
        // mark Succeeded and move on. If not, mark FailedScript with an
        // actionable message — the per-flow install check will turn that
        // into a loud flow failure. Under --dev a missing app is installed
        // instead (below), when the device can say it is missing.
        let mut dev_install = false;
        if no_build {
            let info = golem_runner::installed_state::query(device, &entry.bundle_id).await;
            let key = (device.udid.clone(), entry.bundle_id.clone());
            if !info.installed && dev_installs_missing(dev, device) {
                emitter.emit(golem_events::EventKind::InstallCacheMiss {
                    app_name: entry.app_name.clone(),
                    bundle_id: entry.bundle_id.clone(),
                    target: target.clone(),
                    reason: "dev: not installed on the device".to_string(),
                });
                // The daemon outlives a run: its outcome for this device can
                // still say "installed" for an app removed since.
                install_cache.forget(&key).await;
                dev_install = true;
            } else if info.installed {
                emitter.emit(golem_events::EventKind::InstallSkipped {
                    app_name: entry.app_name.clone(),
                    bundle_id: entry.bundle_id.clone(),
                    target: target.clone(),
                    reason: if dev {
                        "dev: bundle present on device".to_string()
                    } else {
                        "no-build: bundle present on device".to_string()
                    },
                });
                install_cache
                    .set(key, golem_runner::installer::InstallOutcome::Succeeded)
                    .await;
            } else {
                let msg = if dev {
                    missing_dev_build_message(&entry.bundle_id, &device.name, &platform_str)
                } else {
                    format!(
                        "--no-build: {} not installed on {}; drop --no-build or install manually",
                        entry.bundle_id, device.name
                    )
                };
                install_cache
                    .set(
                        key,
                        golem_runner::installer::InstallOutcome::FailedScript(msg),
                    )
                    .await;
            }
            if !dev_install {
                continue;
            }
        }

        // Strict cache gate (default): only consult on cache reads when
        // not --rebuild. `rebuild=true` skips the read but still writes
        // after a successful build, so the next run benefits.
        let no_export = updates
            .get(&entry.app_name)
            .is_some_and(|u| !u.has_export(&platform_str));
        if no_export {
            emitter.emit(golem_events::EventKind::InstallCacheMiss {
                app_name: entry.app_name.clone(),
                bundle_id: entry.bundle_id.clone(),
                target: target.clone(),
                reason: format!("no {platform_str} update export to serve"),
            });
        }
        if !rebuild && !dev_install && !no_export {
            match evaluate_cache_gates(
                install_cache,
                device,
                &entry.bundle_id,
                fingerprint,
                &entry.settings(),
            )
            .await
            {
                CacheVerdict::Hit { label: _ } => {
                    // On hit, the label (e.g. `git:abc1234`) is just the
                    // source-fingerprint identity — informational at best,
                    // not actionable. Misses are where the user needs
                    // detail; on a hit, just say so and move on.
                    emitter.emit(golem_events::EventKind::InstallSkipped {
                        app_name: entry.app_name.clone(),
                        bundle_id: entry.bundle_id.clone(),
                        target: target.clone(),
                        reason: "cache hit".into(),
                    });
                    install_cache
                        .set(
                            (device.udid.clone(), entry.bundle_id.clone()),
                            golem_runner::installer::InstallOutcome::Succeeded,
                        )
                        .await;
                    continue;
                }
                CacheVerdict::Miss {
                    reason,
                    device_differs,
                } => {
                    // The daemon outlives a run, so its outcome for this
                    // device can say "installed" for an app removed or
                    // replaced since, as by a `--dev` install. A device that
                    // cannot be queried (a physical iPhone) always looks
                    // empty: there the outcome is all that stops a reinstall
                    // on every run.
                    let key = (device.udid.clone(), entry.bundle_id.clone());
                    if device_differs
                        && golem_runner::installed_state::queryable(device)
                        && matches!(
                            install_cache.get(&key).await,
                            Some(golem_runner::installer::InstallOutcome::Succeeded)
                        )
                    {
                        install_cache.forget(&key).await;
                    }
                    // Skip the noisy "no prior cache entry" message — that's
                    // the normal first-run case, not a cache invalidation.
                    if !reason.starts_with("no prior cache entry") {
                        emitter.emit(golem_events::EventKind::InstallCacheMiss {
                            app_name: entry.app_name.clone(),
                            bundle_id: entry.bundle_id.clone(),
                            target: target.clone(),
                            reason,
                        });
                    }
                }
            }
        }

        // Resolve the app's install_env against install-time vars before the
        // script runs. A bad `${...}` (e.g. a flow/device var) fails the
        // install loudly rather than silently building a wrong artifact.
        let resolved_env = match resolve_install_env(
            &entry.install_env,
            cli_vars,
            &platform_str,
            &device.udid,
            &entry.app_name,
        ) {
            Ok(env) => env,
            Err(e) => {
                let key = (device.udid.clone(), entry.bundle_id.clone());
                let msg = format!("{e}");
                emitter.emit(golem_events::EventKind::InstallOutput {
                    app_name: entry.app_name.clone(),
                    line: msg.clone(),
                });
                install_cache
                    .set(
                        key,
                        golem_runner::installer::InstallOutcome::FailedScript(msg),
                    )
                    .await;
                continue;
            }
        };
        let resolved_env = with_updates_dir(resolved_env, updates.get(&entry.app_name));

        // Cache miss (or --rebuild): run the install script through the
        // build-once coordinator, then record the new persistent entry.
        let install_result = run_install_with_build_coord(
            &InstallTarget {
                script_path: &entry.script_path,
                bundle_id: &entry.bundle_id,
                app_name: &entry.app_name,
                timeout_ms: entry.timeout_ms,
                env: &resolved_env,
                rebuild,
            },
            &InstallRunCtx {
                project_root,
                platform_str: &platform_str,
                device,
                install_cache,
                emitter: Some(&emitter),
                child_env,
            },
        )
        .await;

        // A dev install is recorded nowhere: the persistent entry is keyed by
        // device and bundle, not by profile, so a later plain run would take
        // the dev build for its own. The entry it leaves stale fails that
        // run's install-time gate instead, and the run reinstalls.
        if install_result.is_ok() && !dev_install {
            // Capture device-side install state immediately after the
            // install — `device_install_time` lets the next run detect
            // an external reinstall that bumps the device's mtime.
            let info = golem_runner::installed_state::query(device, &entry.bundle_id).await;
            let persisted = golem_runner::installer::PersistedInstall {
                fingerprint: fingerprint.clone(),
                device_install_time: info.install_time,
                installed_version: info.version,
                installed_at: chrono::Utc::now(),
                settings: entry.settings(),
            };
            // Only write when the fingerprint is meaningful — a `None`
            // fingerprint matches no future read, so storing it is wasted
            // disk + risks confusion if the fingerprint becomes
            // computable later.
            if fingerprint.is_some() {
                if let Err(e) = install_cache
                    .set_persistent(&device.udid, &entry.bundle_id, persisted)
                    .await
                {
                    event_tx.emit(
                        golem_events::DeviceId(format!("{platform}/{}", device.name)),
                        golem_events::EventKind::InstallCacheWriteFailed {
                            reason: e.to_string(),
                        },
                    );
                }
            }
        }
    }
}

/// What to install: the script and the app identity it installs.
#[derive(Clone, Copy)]
struct InstallTarget<'a> {
    script_path: &'a Path,
    bundle_id: &'a str,
    app_name: &'a str,
    timeout_ms: u64,
    /// Resolved (`${var}`-interpolated) `install_env`, injected into the
    /// script process. Borrowed from a caller-owned Vec.
    env: &'a [(String, String)],
    /// The run's `--rebuild` flag, surfaced to the script as `GOLEM_REBUILD`.
    rebuild: bool,
}

/// Add [`crate::updates::DIR_ENV`] for an app that takes updates.
fn with_updates_dir(
    mut env: Vec<(String, String)>,
    updates: Option<&crate::updates::AppUpdates>,
) -> Vec<(String, String)> {
    if let Some(updates) = updates {
        env.push((
            crate::updates::DIR_ENV.to_string(),
            updates.dir.display().to_string(),
        ));
    }
    env
}

/// Resolve an app's `install_env` (raw `${var}` templates) into concrete
/// `KEY=VALUE` pairs for the install script's process.
///
/// Interpolation runs at **install time**, which is before any flow step, so
/// only install-time scopes exist: CLI `--var` overrides plus the builtins
/// known at the device site (`_platform`, `_udid`, `_app`). A `${...}`
/// referencing a flow-step, device-, or `each`-scoped var is unresolvable
/// here and **fails loudly** naming the offending key — never silently
/// interpolating to empty (a blank value building the wrong artifact is the
/// class of bug the Tauri stale-bundle guard exists to catch).
fn resolve_install_env(
    raw: &[(String, String)],
    cli_vars: &[(String, String)],
    platform_str: &str,
    udid: &str,
    app_name: &str,
) -> anyhow::Result<Vec<(String, String)>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut store = golem_vars::VariableStore::new();
    if !cli_vars.is_empty() {
        let mut scope = golem_vars::Scope::new(golem_vars::ScopeLevel::Cli);
        for (k, v) in cli_vars {
            scope.set(k.clone(), golem_vars::VarValue::String(v.clone()));
        }
        store.push_scope(scope);
    }
    let builtins: std::collections::HashMap<String, String> = [
        ("_platform".to_string(), platform_str.to_string()),
        ("_udid".to_string(), udid.to_string()),
        ("_app".to_string(), app_name.to_string()),
    ]
    .into_iter()
    .collect();
    let ctx = golem_vars::interpolation::InterpolationContext {
        store: &store,
        device: None,
        device_stores: None,
        global_store: None,
        each_vars: None,
        builtins: Some(&builtins),
        generator: None,
    };
    let mut out = Vec::with_capacity(raw.len());
    for (k, v) in raw {
        let resolved = golem_vars::interpolation::interpolate(v, &ctx).map_err(|e| {
            anyhow::anyhow!(
                "install_env `{k} = \"{v}\"` could not be resolved at install time: {e}. \
                 Only install-time vars are available here — CLI `--var` and the builtins \
                 `_platform`/`_udid`/`_app`. Flow-step, device-, and per-row `each` vars do \
                 not exist yet when the install script runs.",
            )
        })?;
        out.push((k.clone(), resolved));
    }
    Ok(out)
}

/// Where/how to run the install: project + device context, cache, and the
/// optional event emitter.
#[derive(Clone, Copy)]
struct InstallRunCtx<'a> {
    project_root: &'a Path,
    platform_str: &'a str,
    device: &'a DeviceInfo,
    install_cache: &'a golem_runner::installer::InstallCache,
    emitter: Option<&'a golem_events::emitter::DeviceEmitter>,
    child_env: Option<&'a golem_common::command::ChildEnv>,
}

/// Run the install script for one `(device, bundle)`, using a
/// per-`(platform, bundle)` build coordinator so only the first device
/// does a full build — subsequent devices pass `install-only` and reuse
/// the built artifact. Updates `install_cache` with the per-device
/// outcome. Returns `Err` when the script fails, a prior build for the
/// same `(platform, bundle)` already failed, or when a prior per-device
/// install is cached as failed.
/// Fill in what `report` lacks from the accumulator's report of the same
/// run, which it built from live events: wall-clock timestamps, os_major
/// and branches, which run_flow_on_device does not capture, and the steps.
fn merge_accumulated_run(report: &mut FlowReport, acc_flow: &FlowReport) {
    if report.started_at.is_none() {
        report.started_at = acc_flow.started_at.clone();
    }
    if report.finished_at.is_none() {
        report.finished_at = acc_flow.finished_at.clone();
    }
    if report.os_major.is_none() {
        report.os_major = acc_flow.os_major;
    }
    if report.branches.is_empty() {
        report.branches = acc_flow.branches.clone();
    }
    if report.step_results.is_empty() {
        report.step_results = acc_flow.step_results.clone();
    }
    if report.error.is_none() {
        report.error = acc_flow.error.clone();
    }
}

/// The accumulator's report for the same run as `report`: same flow, device
/// and `--repeat` index. Without the index, every repeat on one device took
/// the first run's steps.
fn accumulated_run<'a>(
    accumulated: &'a [golem_report::FlowReport],
    report: &golem_report::FlowReport,
) -> Option<&'a golem_report::FlowReport> {
    accumulated.iter().find(|f| {
        f.device_name.as_deref() == report.device_name.as_deref()
            && f.flow_name == report.flow_name
            && f.repeat.map(|r| r.index) == report.repeat.map(|r| r.index)
    })
}

async fn run_install_with_build_coord(
    install_target: &InstallTarget<'_>,
    ctx: &InstallRunCtx<'_>,
) -> anyhow::Result<()> {
    use golem_runner::installer::{BuildOutcome, BuildRole, InstallOutcome};

    let InstallTarget {
        script_path,
        bundle_id,
        app_name,
        timeout_ms,
        env,
        rebuild,
    } = *install_target;
    let InstallRunCtx {
        project_root,
        platform_str,
        device,
        install_cache,
        emitter,
        child_env,
    } = *ctx;
    let base_env = child_env.map(|e| e.vars.as_slice());

    let target = format_install_target(device, platform_str);
    let key = (device.udid.clone(), bundle_id.to_string());

    // Fast-path: per-device outcome already resolved.
    if let Some(outcome) = install_cache.get(&key).await {
        return match outcome {
            InstallOutcome::Succeeded => Ok(()),
            InstallOutcome::FailedScript(e) => Err(anyhow::anyhow!(e)),
            InstallOutcome::FailedNoScript => Err(anyhow::anyhow!("no install_script configured")),
        };
    }

    // Decide role. Builder runs the full script (no `install-only`) and
    // records the outcome; waiters re-install from the already-built
    // artifact. A prior build failure short-circuits without re-running.
    let (install_only, slot) = match install_cache.acquire_build(platform_str, bundle_id).await {
        BuildRole::Build(slot) => (false, Some(slot)),
        BuildRole::Installed(BuildOutcome::Succeeded) => (true, None),
        BuildRole::Installed(BuildOutcome::Failed(err)) => {
            install_cache
                .set(key, InstallOutcome::FailedScript(err.clone()))
                .await;
            return Err(anyhow::anyhow!(
                "build previously failed for {platform_str}/{bundle_id}: {err}"
            ));
        }
    };

    // Builder holds project_lock across the full build so concurrent
    // (platform, bundle) pairs sharing a build tree (monorepo `src-tauri/`)
    // don't corrupt each other. Install-only skips the lock — it doesn't
    // touch the build tree.
    let _proj_guard = match &slot {
        Some(_) => Some(
            install_cache
                .project_lock(project_root, script_path)
                .await
                .lock_owned()
                .await,
        ),
        None => None,
    };

    // Android boot probe: install scripts call `adb install`, which
    // talks to the device's `package` service. On freshly-booted
    // emulators, `package` registers a few seconds after
    // `sys.boot_completed` flips. Installing before that window
    // surfaces as `cmd: Can't find service: package` from adb. The
    // transient classifier retries once on this error, but a clean
    // probe-then-install avoids the failure entirely (and the
    // FailedScript cache poisoning that comes with it).
    //
    // iOS boot probe: the same shape for the same reason. `simctl install`
    // talks to the sim's `installd`, whose IPC pipe can still be crashing
    // and respawning moments after `bootstatus -b` returns, surfacing as
    // `Mach error -308`.
    if let Err(e) = wait_for_install_readiness(device).await {
        if let Some(em) = emitter {
            em.emit(golem_events::EventKind::InstallOutput {
                app_name: app_name.to_string(),
                line: format!("boot probe warning: {e}"),
            });
        }
        // Fall through — install attempt may still succeed, or the
        // transient classifier will retry. Probe is best-effort.
    }

    // Serialize the per-device install fan-out host-wide via `OpClass::Install`:
    // install-only invocations all shell out to `simctl install` / `adb install`,
    // which funnel through the one shared device daemon and thrash it when many
    // devices install at once. The builder (`install_only == false`) is excluded
    // — it's the sole builder under `project_lock`, and its multi-minute build
    // must not hold the install permit.
    let install_spec = golem_runner::installer::InstallScriptSpec {
        script_path,
        working_dir: project_root,
        install_only,
        env,
        rebuild,
        base_env,
    };
    let install_target = golem_runner::installer::InstallDeviceTarget {
        platform: platform_str,
        device_udid: &device.udid,
        bundle_id,
        app_name,
        target: &target,
        os_major: device.os_major,
    };
    let install_fut = golem_runner::installer::run_install_script(
        &install_spec,
        &install_target,
        timeout_ms,
        emitter,
    );
    let mut result = if install_only {
        golem_common::host_queue::acquire_then_run(
            golem_common::host_queue::OpClass::Install,
            install_fut,
        )
        .await
    } else {
        install_fut.await
    };

    // Transient-error retry: CoreSimulator's IPC pipe occasionally crashes
    // mid-install on freshly-booted iOS sims (`Mach error -308 (ipc/mig)
    // server died`). The artifact is already built; we just need to retry
    // the install step. Pass `install_only=true` so the script skips its
    // build phase. One retry only — if it fails twice, the issue is
    // probably real, not transient.
    if let Err(ref e) = result {
        if is_transient_install_error(&e.to_string()) {
            if let Some(em) = emitter {
                em.emit(golem_events::EventKind::InstallOutput {
                    app_name: app_name.to_string(),
                    line: "transient install error detected — sleeping 3s and retrying with install-only".into(),
                });
            }
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            let retry = golem_common::host_queue::acquire_then_run(
                golem_common::host_queue::OpClass::Install,
                golem_runner::installer::run_install_script(
                    &golem_runner::installer::InstallScriptSpec {
                        script_path,
                        working_dir: project_root,
                        install_only: true, // reuse the already-built artifact
                        env,
                        rebuild,
                        base_env,
                    },
                    &golem_runner::installer::InstallDeviceTarget {
                        platform: platform_str,
                        device_udid: &device.udid,
                        bundle_id,
                        app_name,
                        target: &target,
                        os_major: device.os_major,
                    },
                    timeout_ms,
                    emitter,
                ),
            )
            .await;
            if retry.is_ok() {
                result = retry;
            }
        }
    }

    let err_str: Option<String> = result.as_ref().err().map(|e| format!("{e}"));

    if let Some(slot) = slot {
        match &err_str {
            None => slot.record_success().await,
            Some(err) => slot.record_failure(err.clone()).await,
        }
    }

    // Cache writeback. Persist `FailedScript` only for permanent
    // failures — a transient (Mach -308, package-service race, adb
    // device-offline blip) that hasn't cleared after the in-suite
    // retry might still clear by the NEXT FlowRun's preinstall, so
    // leaving the cache empty gives those a fresh shot. Without
    // this gate, two consecutive transients poison the cache and
    // every subsequent flow on this (udid, bundle) SKIPs.
    match err_str {
        None => {
            install_cache.set(key, InstallOutcome::Succeeded).await;
        }
        Some(err) if is_transient_install_error(&err) => {
            if let Some(em) = emitter {
                em.emit(golem_events::EventKind::InstallOutput {
                    app_name: app_name.to_string(),
                    line: "install failed with transient marker — leaving cache empty so next FlowRun retries".into(),
                });
            }
            // Cache stays empty for this (udid, bundle). Next
            // preinstall_for_device call will re-run the script.
        }
        Some(err) => {
            install_cache
                .set(key, InstallOutcome::FailedScript(err))
                .await;
        }
    }

    result
}

/// Reboot an Android emulator/device and wait for it to become ready.
/// Used by the ANR recovery path. iOS recovery is not implemented yet
/// (system-dialog ANRs are an Android phenomenon).
///
/// Best-effort: success returns `Ok`, any adb error bubbles up.
/// Host: low if under 10240 MiB (10 GiB) free (CI runs many tests + caches).
const HOST_LOW_FREE_MIB: u64 = 10 * 1024;
/// Device: low if under 500 MiB free (an emulator is mostly idle aside
/// from our app + companion).
const DEVICE_LOW_FREE_MIB: u64 = 500;

/// Format a free-space figure (MiB) as a human string + low-flag tag.
/// Uses binary units (GiB above 1024 MiB, MiB below). Used for
/// recovery / setup messages: returns `("85.0GiB", false)` or
/// `("300MiB", true)`.
fn format_free_space_mib(mib: u64, low_threshold_mib: u64) -> (String, bool) {
    let s = if mib >= 1024 {
        let gib = mib as f64 / 1024.0;
        format!("{gib:.1}GiB")
    } else {
        format!("{mib}MiB")
    };
    (s, mib < low_threshold_mib)
}

/// Build the ` disk[host=X device=Y] — low disk may be contributing`
/// suffix from a captured snapshot. Empty when both readings failed
/// (don't pollute the message with no signal). Surfaces disk pressure
/// as a potential cause of slow installs / am instrument / reboots.
fn format_disk_summary(snap: &golem_devices::concurrency::ResourceSnapshot) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut any_low = false;
    if let Some(mib) = snap.host_free_disk_mb {
        let (s, low) = format_free_space_mib(mib, HOST_LOW_FREE_MIB);
        parts.push(format!("host={s}{}", if low { " LOW" } else { "" }));
        any_low |= low;
    }
    if let Some(mib) = snap.device_free_disk_mb {
        let (s, low) = format_free_space_mib(mib, DEVICE_LOW_FREE_MIB);
        parts.push(format!("device={s}{}", if low { " LOW" } else { "" }));
        any_low |= low;
    }
    if parts.is_empty() {
        return String::new();
    }
    let low_hint = if any_low {
        " — low disk may be contributing"
    } else {
        ""
    };
    format!(" disk[{}]{low_hint}", parts.join(" "))
}

async fn reboot_android_device(udid: &str) -> anyhow::Result<()> {
    // Graceful loss: a device that's gone (user shut it down, adb dropped
    // the connection) makes `adb reboot` exit non-zero right away
    // ("error: device '<udid>' not found"). Bail fast rather than polling
    // getprop against a device that isn't there for the full 180s deadline
    // — that's the wasted-reboot the graceful-loss path exists to avoid.
    // A healthy device's `adb reboot` returns 0.
    let reboot = golem_common::command::output_argv("adb", &["-s", udid, "reboot"]).await?;
    if !reboot.status.success() {
        anyhow::bail!(
            "reboot: adb reboot failed for {udid} (device disconnected?): {}",
            String::from_utf8_lossy(&reboot.stderr).trim()
        );
    }
    // Wait for sys.boot_completed=1 (cap ~3 min to avoid hanging the
    // background task forever if the emulator is fully wedged).
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
    loop {
        if tokio::time::Instant::now() > deadline {
            anyhow::bail!("reboot timeout: {udid} did not finish booting in 180s");
        }
        let out = golem_common::command::output_argv(
            "adb",
            &["-s", udid, "shell", "getprop", "sys.boot_completed"],
        )
        .await;
        if let Ok(o) = out {
            if String::from_utf8_lossy(&o.stdout).trim() == "1" {
                // Post-reboot validation: don't declare the device healthy
                // on a blind grace-sleep — the package service registers a
                // few seconds after `boot_completed` flips, so the first
                // post-reboot flow's install/launch can still hit "Can't
                // find service: package". Gate on the real probe instead.
                //
                // Companion/UiAutomation readiness is a separate layer and
                // is already gated: the recovery task drops this device's
                // registration (`invalidate_companion` + `remove`), so the
                // first post-reboot flow always takes the fresh-spawn path
                // in `ensure_companion_with_reg`, which blocks on
                // `wait_for_health` until `/health`'s `getRootInActiveWindow`
                // warm-up probe passes. No extra hierarchy probe needed here.
                return wait_for_android_package_service(udid).await;
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

/// Reboot an iOS simulator: `simctl shutdown` then `boot`, blocking on
/// `bootstatus -b` until services are up. Capped so a wedged sim can't hang
/// the background recovery task forever. A healthy sim reboots in well under
/// 30s — unlike the Android path, which no-ops on an iOS UUID and then waits
/// out its full deadline.
async fn reboot_ios_device(udid: &str) -> anyhow::Result<()> {
    // Shutdown (tolerate already-shutdown — exit code ignored).
    let _ = golem_common::command::output_argv("xcrun", &["simctl", "shutdown", udid]).await?;
    // Boot (tolerate already-booted races — bootstatus below confirms ready).
    let _ = golem_common::command::output_argv("xcrun", &["simctl", "boot", udid]).await?;
    // `bootstatus -b` blocks until the sim is fully booted; cap at 120s so a
    // wedged sim surfaces as an error rather than hanging the task.
    let status = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        golem_common::command::output_argv("xcrun", &["simctl", "bootstatus", udid, "-b"]),
    )
    .await
    .map_err(|_| anyhow::anyhow!("reboot timeout: {udid} bootstatus did not complete in 120s"))??;
    if !status.status.success() {
        anyhow::bail!("reboot: simctl bootstatus failed for {udid}");
    }
    // Gate on installd first: `bootstatus -b` returning does not mean the
    // sim can install yet.
    wait_for_ios_installd(udid).await?;
    // Then keep the grace sleep. The probe is NOT a replacement for it —
    // dropping it here made a post-recovery run fail with an unresponsive
    // companion, repeatably, where the sleep passes. installd answering
    // says the sim can install; it says nothing about the rest of the sim
    // being ready to host a companion.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    Ok(())
}

/// Copy the flow file into the run's folder as `<flow>/flow.toml`, so the
/// viewer shows the flow as it ran, not as the file reads later. Each
/// device of the flow writes the same bytes; a rename makes each write
/// whole.
fn keep_flow_copy(capture: &CaptureConfig, flow_path: &std::path::Path, device: &str) {
    let dir = capture
        .output_dir
        .join(golem_runner::capture::sanitize_filename(&capture.flow_name));
    keep_flow_copy_in(&dir, flow_path, device);
}

fn keep_flow_copy_in(dir: &std::path::Path, flow_path: &std::path::Path, writer: &str) {
    let copy = || -> std::io::Result<()> {
        let text = std::fs::read(flow_path)?;
        std::fs::create_dir_all(dir)?;
        let part = dir.join(format!(
            ".flow.toml.{}",
            golem_runner::capture::sanitize_filename(writer)
        ));
        std::fs::write(&part, text)?;
        std::fs::rename(&part, dir.join("flow.toml"))
    };
    if let Err(e) = copy() {
        golem_common::diag::warn(format!(
            "could not keep a copy of {} with the run: {e}",
            flow_path.display()
        ));
    }
}

/// Persist the planned FlowRun list to `<output_dir>/plan.json` for
/// post-hoc auditing. Always called under `--trace`. The file is the
/// orchestrator's view of intent — what was scheduled before any flow
/// started. Compare against the run reports (results.json) to see
/// which planned runs actually executed vs. were pruned / cascade-
/// skipped. Best-effort: errors print a warning but never fail the
/// suite.
fn write_plan_artifact(output_dir: &std::path::Path, parsed: &crate::ParsedSuite) {
    use serde_json::json;

    let runs: Vec<_> = parsed
        .flow_runs
        .iter()
        .enumerate()
        .map(|(i, run)| {
            let flow_name = parsed
                .flows
                .get(run.flow_idx)
                .map(|f| f.flow.flow.name.as_str())
                .unwrap_or("?");
            let slots: Vec<String> = run.slots.iter().map(crate::describe_slot).collect();
            json!({
                "index": i + 1,
                "flow_name": flow_name,
                "flow_idx": run.flow_idx,
                "repeat_index": run.repeat_index,
                "coverage_group": run.coverage_group,
                "slots": slots,
            })
        })
        .collect();

    let payload = json!({
        "total_flow_runs": parsed.flow_runs.len(),
        "flow_runs": runs,
        "device_availability": parsed.device_availability,
        "install_entries": parsed
            .install_matrix
            .iter()
            .map(|e| format!("{} {} → {}", e.platform, e.app_name, e.bundle_id))
            .collect::<Vec<_>>(),
    });

    if let Err(e) = std::fs::create_dir_all(output_dir) {
        golem_common::diag::warn(format!(
            "[trace] could not create output dir for plan.json: {e}"
        ));
        return;
    }
    let path = output_dir.join("plan.json");
    match serde_json::to_string_pretty(&payload) {
        Ok(s) => {
            if let Err(e) = std::fs::write(&path, s) {
                golem_common::diag::warn(format!("[trace] could not write plan.json: {e}"));
            }
        }
        Err(e) => golem_common::diag::warn(format!("[trace] could not serialize plan.json: {e}")),
    }
}

/// Build a `SuitePlanned` event payload from the parsed suite. Pre-formats
/// the per-run lines, install entries, and device availability as
/// human-readable strings so the stream renderer can print them verbatim
/// and the orchestrator forwarder can relay the same payload to clients.
fn build_suite_planned_event(parsed: &crate::ParsedSuite, repeat: u32) -> golem_events::EventKind {
    let flow_runs: Vec<String> = parsed
        .flow_runs
        .iter()
        .enumerate()
        .map(|(i, run)| {
            let flow_name = parsed
                .flows
                .get(run.flow_idx)
                .map(|f| f.flow.flow.name.as_str())
                .unwrap_or("?");
            let slots: Vec<String> = run.slots.iter().map(crate::describe_slot).collect();
            format!("#{} {}: {}", i + 1, flow_name, slots.join(" + "))
        })
        .collect();

    let install_entries: Vec<String> = parsed
        .install_matrix
        .iter()
        .map(|e| format!("{} {} → {}", e.platform, e.app_name, e.bundle_id))
        .collect();

    let flows = parsed
        .flow_runs
        .iter()
        .filter_map(|run| {
            let flow = parsed.flows.get(run.flow_idx)?;
            Some(golem_events::PlannedFlow {
                name: flow_stem(&flow.path),
                repeat: (repeat > 1).then_some(run.repeat_index),
            })
        })
        .collect();
    golem_events::EventKind::SuitePlanned {
        flow_runs,
        install_entries,
        device_availability: parsed.device_availability.clone(),
        flows,
    }
}

/// A flow's name as `FlowStarted` gives it: its file's stem.
fn flow_stem(path: &std::path::Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string()
}

/// Copy each planned flow's file where its run will keep it, before any
/// starts.
fn keep_planned_flow_copies(
    output_dir: &std::path::Path,
    parsed: &crate::ParsedSuite,
    repeat: u32,
) {
    for run in &parsed.flow_runs {
        let Some(flow) = parsed.flows.get(run.flow_idx) else {
            continue;
        };
        let mut dir = output_dir.to_path_buf();
        if repeat > 1 {
            dir = dir.join(format!("run_{}", run.repeat_index + 1));
        }
        let dir = dir.join(golem_runner::capture::sanitize_filename(&flow_stem(
            &flow.path,
        )));
        keep_flow_copy_in(&dir, &flow.path, "plan");
    }
}

/// Check whether an `InstallEntry`'s per-app `devices` constraints permit the
/// given device. Safety net — the device resolver already filters upstream,
/// but a stray call from a future code path shouldn't install onto a device
/// the app explicitly excludes.
///
/// A device matches the entry if it matches ANY one of the constraints.
/// Within one constraint, every set field (device_type, physical, name,
/// playstore) must match — unset fields are wildcards. `os` is not rechecked
/// here (the resolver owns version matching via `device_matches_slot`);
/// `accessibility_label` is a UI-element field with no `DeviceInfo` counterpart.
fn device_matches_entry_constraints(device: &DeviceInfo, entry: &InstallEntry) -> bool {
    if entry.device_constraints.is_empty() {
        return true;
    }
    entry.device_constraints.iter().any(|c| {
        // device_type: if set, device's type must appear in the requested list.
        if let Some(sv) = &c.device_type {
            let matches_type = sv.to_vec().iter().any(|t| {
                matches!(
                    (t.as_str(), device.device_type),
                    ("phone", golem_devices::DeviceType::Phone)
                        | ("tablet", golem_devices::DeviceType::Tablet)
                )
            });
            if !matches_type {
                return false;
            }
        }
        // `hardware` values: "virtual" (sim/emulator) or "real" (physical).
        // Array form = match any listed kind.
        if let Some(sv) = &c.hardware {
            let matches_hw = sv.to_vec().iter().any(|h| {
                matches!(
                    (h.as_str(), device.physical),
                    ("virtual", false) | ("real", true)
                )
            });
            if !matches_hw {
                return false;
            }
        } else if device.physical {
            // Default (no `hardware` key) = virtual-only.
            return false;
        }
        if let Some(name) = &c.name {
            if &device.name != name {
                return false;
            }
        }
        if let Some(ps) = c.playstore {
            if device.playstore != ps {
                return false;
            }
        }
        true
    })
}

/// Install and start a companion on `device`, then wait for it to answer
/// `/health`. Used by the interactive commands (`golem tree`), which bring
/// a companion up outside a suite run.
pub(crate) async fn start_companion_for_device(
    device: &golem_devices::DeviceInfo,
) -> Result<(u16, golem_driver::CompanionHealth)> {
    let platform = device.platform;
    let (reg_state, _rx) = crate::registration::RegistrationState::new();
    // The interactive commands render their own output, not the event
    // stream — no subscriber consumes registration narrative here, so a
    // detached sender is correct (the events are simply not displayed).
    let (tx, _subs) = golem_events::channel::event_channel();
    let (reg_port, _reg_task) =
        crate::registration::start_registration_server(reg_state.clone(), tx).await?;

    let companion_path = find_companion_path(platform)?;
    if platform == Platform::Android {
        if let Ok(apk) = find_android_apk() {
            let cmd = golem_devices::lifecycle::install_companion_command(device, &apk);
            let _ = golem_devices::lifecycle::run_command_public(&cmd, "install test APK").await;
        }
        if let Some(main) = find_android_main_apk() {
            let cmd = golem_devices::lifecycle::install_companion_command(device, &main);
            let _ = golem_devices::lifecycle::run_command_public(&cmd, "install main APK").await;
        }
    } else {
        let _ = golem_devices::lifecycle::build_companion(device, &companion_path).await;
    }

    let mut rx = reg_state.subscribe();
    golem_devices::lifecycle::spawn_companion_with_reg(device, &companion_path, 0, Some(reg_port))
        .await?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        tokio::select! {
            msg = rx.recv() => {
                let Ok(id) = msg else { continue };
                let Some(comp) = reg_state.get(&id) else { continue };
                if comp.device_id != device.udid {
                    continue;
                }
                if platform == Platform::Android {
                    let fwd = golem_devices::lifecycle::port_forward_command(device, comp.port);
                    let _ = golem_devices::lifecycle::run_command_public(&fwd, "port forward").await;
                }
                let client = golem_driver::common::CompanionClient::new(comp.port);
                let health = client
                    .wait_for_health(std::time::Duration::from_secs(15))
                    .await?;
                if health.device_id != device.udid {
                    anyhow::bail!(
                        "port {} answers for {} ({}), not {} ({})",
                        comp.port,
                        health.device_name,
                        health.device_id,
                        device.name,
                        device.udid
                    );
                }
                return Ok((comp.port, health));
            }
            _ = tokio::time::sleep_until(deadline) => {
                anyhow::bail!("companion startup timed out on {} ({})", device.name, device.udid);
            }
        }
    }
}

/// Scan ports for running companion servers.
///
/// Checks ports in the companion range concurrently for a responding
/// /health endpoint. Returns a list of (port, health) for all found.
/// Fast — unused ports return "connection refused" instantly.
pub(crate) async fn scan_companions() -> Vec<(u16, golem_driver::CompanionHealth)> {
    use golem_devices::resource_manager::{PORT_RANGE_END, PORT_RANGE_START};
    use golem_driver::common::CompanionClient;

    let mut handles = Vec::new();
    for port in PORT_RANGE_START..=PORT_RANGE_END {
        handles.push(golem_common::diag::spawn(async move {
            let client = CompanionClient::new(port);
            match client.check_health().await {
                Ok(health) => Some((port, health)),
                Err(_) => None,
            }
        }));
    }

    let mut found = Vec::new();
    for handle in handles {
        if let Ok(Some(result)) = handle.await {
            found.push(result);
        }
    }
    found
}

/// Hard ceiling on iOS companion bring-up while it holds the host-wide
/// `CompanionLaunch` permit. Set above the inner 90s registration wait so that
/// path fails first in the normal case; this backstops the sub-steps that lack
/// their own deadline (companion build / detached spawn) and guarantees the
/// permit is released even if a launch wedges — so the next iOS device can
/// proceed instead of the whole run hanging.
/// Registration-wait budget for a *cold* companion bring-up (fresh install +
/// first XCUITest launch). Generous: a cold `xcodebuild test-without-building`
/// + install can legitimately take most of a minute.
const COLD_REG_DEADLINE: std::time::Duration = std::time::Duration::from_secs(90);
/// Registration-wait budget for a *relaunch* (companion-restart recovery). The
/// companion is already installed, so a healthy relaunch re-registers in
/// seconds; a tight budget stops a chronically-dying companion from burning
/// ~a minute per restart attempt and dragging the recovery tail into minutes.
const RELAUNCH_REG_DEADLINE: std::time::Duration = std::time::Duration::from_secs(25);
/// Margin added to the registration budget for the iOS host-wide
/// `CompanionLaunch` deadline, covering the pre-registration steps (companion
/// build / detached spawn) not included in the inner registration wait.
const IOS_LAUNCH_DEADLINE_MARGIN: std::time::Duration = std::time::Duration::from_secs(30);

/// Launch a companion using the registration server.
/// Returns the port the companion registered on. `reg_deadline` bounds the
/// wait for the companion to register — [`COLD_REG_DEADLINE`] for a first
/// bring-up, [`RELAUNCH_REG_DEADLINE`] for a restart of an installed companion.
async fn ensure_companion_with_reg(
    device: &DeviceInfo,
    platform: Platform,
    reg_port: u16,
    reg_state: &crate::registration::RegistrationState,
    event_tx: &golem_events::channel::EventSender,
    reg_deadline: std::time::Duration,
) -> Result<u16> {
    // Serialize concurrent launches per UDID. When N flows want the
    // same sim, only one runs `xcodebuild test-without-building` (or
    // simctl launch) at a time. The rest queue, and once they take the
    // guard they short-circuit on `reg_state.get(udid)` — the harness
    // is already registered.
    let _launch_guard = reg_state.launch_guard(&device.udid).await;
    if let Some(comp) = reg_state.get(&device.udid) {
        return Ok(comp.port);
    }

    event_tx.emit(
        golem_events::DeviceId(format!("{platform}/{}", device.name)),
        golem_events::EventKind::CompanionStarting {
            platform: platform.to_string(),
            device_name: device.name.clone(),
        },
    );
    let companion_path = find_companion_path(platform)?;

    // iOS XCUITest bring-up is process-global on the host: serialize it
    // host-wide via the `CompanionLaunch` permit and bound it with a hard
    // deadline, so a wedged launch can neither hold the permit nor hang
    // forever (observed: a concurrent launch wedged with no forward progress).
    // Android `am instrument` bring-up is per-device over adb and runs
    // directly, unserialized (measured stable under concurrency).
    if platform == Platform::Ios {
        let launch_deadline = reg_deadline + IOS_LAUNCH_DEADLINE_MARGIN;
        let out = golem_common::host_queue::acquire_then_run(
            golem_common::host_queue::OpClass::CompanionLaunch,
            tokio::time::timeout(
                launch_deadline,
                bring_up_companion(
                    device,
                    platform,
                    reg_port,
                    reg_state,
                    &companion_path,
                    reg_deadline,
                ),
            ),
        )
        .await;
        return match out {
            Ok(res) => res,
            Err(_elapsed) => Err(golem_events::coded(
                golem_events::FailureCode::DeviceRegistrationTimeout,
                anyhow::anyhow!(
                    "iOS companion bring-up for {} exceeded {}s (serialized launch deadline)",
                    device.name,
                    launch_deadline.as_secs()
                ),
            )),
        };
    }
    bring_up_companion(
        device,
        platform,
        reg_port,
        reg_state,
        &companion_path,
        reg_deadline,
    )
    .await
}

/// Install/build the companion for `device`, launch it, and wait until it
/// registers and reports healthy on its assigned port. Returns the port.
///
/// Split out of [`ensure_companion_with_reg`] so iOS can run it under the
/// host-wide `CompanionLaunch` permit with a deadline while Android runs it
/// directly. Assumes the per-UDID launch guard is already held by the caller.
async fn bring_up_companion(
    device: &DeviceInfo,
    platform: Platform,
    reg_port: u16,
    reg_state: &crate::registration::RegistrationState,
    companion_path: &str,
    reg_deadline: std::time::Duration,
) -> Result<u16> {
    // Install/build companion
    if platform == Platform::Android {
        let apk_path = find_android_apk()?;
        let main_apk_path = find_android_main_apk();
        // Install APKs only (no port forward — that happens after registration)
        let install_main = golem_devices::lifecycle::install_companion_command(device, &apk_path);
        let _ =
            golem_devices::lifecycle::run_command_public(&install_main, "install test APK").await;
        if let Some(ref main_path) = main_apk_path {
            let install_app =
                golem_devices::lifecycle::install_companion_command(device, main_path);
            let _ = golem_devices::lifecycle::run_command_public(&install_app, "install main APK")
                .await;
        }
    } else {
        golem_devices::lifecycle::build_companion(device, companion_path).await?;
    }

    // Launch companion with registration port
    golem_devices::lifecycle::spawn_companion_with_reg(device, companion_path, 0, Some(reg_port))
        .await?;

    // Wait for the companion we just spawned to register (up to 60s).
    // We require two things to match before returning a port:
    //   1. The registered device_id matches `device.udid` (filters out
    //      other simulators' companions registering at the same time).
    //   2. A live `/health` on the assigned port also reports the
    //      expected device. This is the critical check: registration
    //      assigns a port based on a free-bind probe, but a stale
    //      companion from a previous golem run can already be bound
    //      to that port — the new companion then re-registers on a
    //      different port, and any code that trusted only the first
    //      registration would route to the wrong simulator.
    // (iOS and Android both report a canonical device id; Android via
    // the explicit `device_serial` env var, iOS via `UIDevice.current
    // .identifierForVendor`.)
    let mut rx = reg_state.subscribe();
    let deadline = tokio::time::Instant::now() + reg_deadline;
    // Concurrent flows all hit this path simultaneously when launching a
    // fresh companion — only one XCUITest harness can run per UDID, so
    // only one registration fires. Without this pre-check, every flow
    // after the winner waits for its own (never-arriving) event
    // (broadcast doesn't replay events to late subscribers, and the
    // event already fired before this flow subscribed).
    //
    // Trust the registration — caller validates health afterwards. We
    // intentionally don't health-check here because the harness might
    // still be in its `setUp()` between registering and binding the
    // HTTP socket; that's a few hundred ms gap that's fine for the
    // caller to absorb but not worth the 15s budget the wait_for_health
    // path used to spend (which then fell through to a 60s wait).
    if let Some(comp) = reg_state.get(&device.udid) {
        return Ok(comp.port);
    }
    loop {
        tokio::select! {
            msg = rx.recv() => {
                if let Ok(registered_id) = msg {
                    if let Some(comp) = reg_state.get(&registered_id) {
                        // Strict UDID match. `device_name` is shown to
                        // users but isn't unique (two iPhones can share
                        // a name) — UDID is canonical on both platforms.
                        if comp.device_id != device.udid {
                            continue;
                        }
                        // For Android, set up ADB forward for the assigned port
                        if platform == Platform::Android {
                            let fwd = golem_devices::lifecycle::port_forward_command(device, comp.port);
                            let _ = golem_devices::lifecycle::run_command_public(&fwd, "port forward").await;
                        }
                        // Wait briefly for the companion to start serving after registration
                        let client = golem_driver::common::CompanionClient::new(comp.port);
                        let health = match client
                            .wait_for_health(std::time::Duration::from_secs(15))
                            .await
                        {
                            Ok(h) => h,
                            Err(_) => continue, // companion never came up on this port; keep waiting
                        };
                        // Final cross-check: the live process on this
                        // port must report the same UDID we asked for.
                        // Without this, a stale companion bound to the
                        // assigned port would be silently routed to.
                        if health.device_id != device.udid {
                            continue;
                        }
                        return Ok(comp.port);
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                // Slow am instrument / instrumentation startup is often
                // disk-pressure-driven; surface free space so the reader
                // doesn't chase the wrong root cause.
                let resources = match platform {
                    Platform::Android => golem_devices::concurrency::ResourceSnapshot::
                        capture_with_android_device(&device.udid).await,
                    Platform::Ios => golem_devices::concurrency::ResourceSnapshot::
                        capture_with_ios_simulator().await,
                };
                let disk_tail = format_disk_summary(&resources);
                return Err(golem_events::coded(
                    golem_events::FailureCode::DeviceRegistrationTimeout,
                    anyhow::anyhow!(
                        "Companion did not register within {}s{disk_tail}",
                        reg_deadline.as_secs()
                    ),
                ));
            }
        }
    }
}

/// Map the parser's TOML-level `A11yLevel` onto the runner's audit
/// `A11yLevel` (which carries the threshold behaviour).
fn map_a11y_level(level: golem_parser::A11yLevel) -> golem_runner::accessibility::A11yLevel {
    use golem_runner::accessibility::A11yLevel as R;
    match level {
        golem_parser::A11yLevel::Off => R::Off,
        golem_parser::A11yLevel::Critical => R::Critical,
        golem_parser::A11yLevel::Relaxed => R::Relaxed,
        golem_parser::A11yLevel::Strict => R::Strict,
    }
}

/// Synthetic device for stub runs. No real UDID/boot — the StubDriver
/// ignores the udid/port. A generic phone shape so slot matching and
/// report labelling behave normally.
fn stub_device(
    platform: Platform,
    device_type: golem_devices::DeviceType,
    suffix: u32,
) -> DeviceInfo {
    DeviceInfo {
        // Unique name + udid per FlowRun. The report accumulator tracks at
        // most one active flow per device id at a time — an invariant real
        // devices uphold via exclusive allocation. Concurrent stub runs have
        // no allocator gating them, so each must present as a distinct
        // device (as real `--repeat` runs do when they spread across the
        // pool) or their flow-start/finish events collide and races drop
        // outcomes from the client report.
        name: format!("Stub Device {suffix}"),
        udid: format!("stub-device-{suffix}"),
        platform,
        // Honour the slot's shape like `platform` above: coverage boxes are
        // keyed on device type, so a stub that reported every slot as a phone
        // would let a phone run tick a tablet's box.
        device_type,
        os_major: 0,
        os_version: "stub".to_string(),
        state: golem_devices::DeviceState::Booted,
        physical: false,
        playstore: false,
        screen_width: Some(375),
        screen_height: Some(812),
        screen_scale: Some(1.0),
        last_booted: None,
        runtime_id: None,
        device_type_id: None,
    }
}

/// Construct the driver for a FlowRun. Normally a real
/// `IosDriver`/`AndroidDriver`; when `stub_fail_on_runs` is `Some`, the
/// device-free [`StubDriver`](golem_driver::stub::StubDriver) instead
/// (in-process integration tests only — compiled out of release builds).
fn make_driver(
    platform: Platform,
    udid: String,
    bundle_id: String,
    port: u16,
    physical: bool,
    stub_fail_on_runs: Option<Vec<u32>>,
    run_index: u32,
) -> Box<dyn PlatformDriver> {
    #[cfg(debug_assertions)]
    if let Some(fail_on_runs) = stub_fail_on_runs {
        return Box::new(golem_driver::stub::StubDriver::new(
            run_index,
            golem_driver::stub::StubScript { fail_on_runs },
        ));
    }
    #[cfg(not(debug_assertions))]
    let _ = (&stub_fail_on_runs, run_index);
    match platform {
        Platform::Ios => Box::new(IosDriver::new(udid, bundle_id, port, physical)),
        Platform::Android => Box::new(AndroidDriver::new(udid, bundle_id, port, physical)),
    }
}

/// Step-level [`CompanionRecovery`](golem_runner::recovery::CompanionRecovery)
/// for one flow slot: relaunch a force-quit companion and repoint the driver at
/// its new port, in place. Holds owned clones of everything the relaunch needs
/// (the slot's future is `'static`) plus an `Arc` to the SAME driver
/// `execute_flow` runs against, so the reconnect is visible to the running flow.
struct CompanionRecoveryImpl {
    device: DeviceInfo,
    platform: Platform,
    reg_port: u16,
    reg_state: crate::registration::RegistrationState,
    event_tx: golem_events::channel::EventSender,
    driver: Arc<dyn PlatformDriver>,
    /// App to re-target on the fresh companion (see `restart_and_reconnect`).
    bundle_id: String,
}

#[async_trait::async_trait]
impl golem_runner::recovery::CompanionRecovery for CompanionRecoveryImpl {
    async fn restart_and_reconnect(&self) -> anyhow::Result<()> {
        // Evict the dead companion so `ensure_companion_with_reg` spawns a
        // fresh one instead of routing back to the same dead port (both the
        // port cache and the registration must be cleared) — mirrors the
        // setup-phase relaunch in `bring_up_companion_with_health`.
        self.reg_state.invalidate_companion(&self.device.udid);
        self.reg_state.remove(&self.device.udid);
        let new_port = ensure_companion_with_reg(
            &self.device,
            self.platform,
            self.reg_port,
            &self.reg_state,
            &self.event_tx,
            RELAUNCH_REG_DEADLINE,
        )
        .await?;
        // Same driver object `execute_flow` holds — reconnect is seen in place.
        self.driver.reconnect(new_port);
        // Re-establish the target app on the fresh companion, then warm it.
        // A brand-new XCUITest runner has no `lastLaunchedBundle`, so its
        // `/hierarchy` would snapshot the wrong (default) app until a `/launch`
        // tells it which bundle to drive — the retried step would poll a tree
        // that never contains the target and burn its budget (spurious EF408).
        // The companion's `/launch` `activate()`s a running app WITHOUT
        // restarting it (so mid-flow state is preserved), sets the target, and
        // does a throwaway serialize that completes the framework's cold
        // accessibility warm-up (~10s+ on RN). Best-effort: if it fails (the
        // fresh companion died again), the retried step surfaces that and the
        // loop's budget drives another restart.
        //
        // NB: uses the flow's primary bundle. A mid-flow *app switch* (multi-app
        // iOS flow) could re-target the wrong app here — acceptable for now
        // (single-app is the norm); revisit if multi-app iOS recovery is needed.
        let _ = self.driver.launch_app(&self.bundle_id).await;
        Ok(())
    }
}

/// Which flow to run.
struct FlowDeviceRun {
    flow: FlowFile,
    flow_name: String,
    flow_dir: PathBuf,
    flow_path: String,
    /// The flow run's number, shared by its devices.
    number: usize,
}

/// Where to run it.
struct DeviceTarget {
    device: DeviceInfo,
    platform: Platform,
    port: u16,
}

/// Shared handles threaded through install-checking + execution + cleanup.
struct FlowRunHandles {
    install_cache: golem_runner::installer::InstallCache,
    project_root: PathBuf,
    barrier: golem_runner::barrier::FailureBarrier,
    event_sender: Option<golem_events::channel::EventSender>,
    /// Registration server handle + assigned port, so a mid-flow companion
    /// death can relaunch the companion (evict the dead registration, then
    /// `ensure_companion_with_reg`) and reconnect the driver in place.
    reg_state: crate::registration::RegistrationState,
    reg_port: u16,
}

/// Per-run config/policy knobs (CLI flags + flow-run bookkeeping).
struct FlowRunPolicy {
    seed: Option<u64>,
    start_block: Option<String>,
    rebuild: bool,
    cli_vars: Vec<(String, String)>,
    output_dir: PathBuf,
    no_results: bool,
    no_perf: bool,
    record: bool,
    no_record: bool,
    project_record: Option<bool>,
    trace: bool,
    live: Option<golem_runner::capture::LiveFrames>,
    repeat_ctx: Option<golem_events::RepeatContext>,
    a11y_override: Option<golem_parser::A11yLevel>,
    a11y_min_confidence_override: Option<f32>,
    stub_fail_on_runs: Option<Vec<u32>>,
    no_teardown: bool,
    browser_headed: bool,
    /// `--dev`: the dev server's port.
    dev: Option<u16>,
    child_env: Option<Arc<golem_common::command::ChildEnv>>,
    handoff: Option<HandoffRequest>,
    updates_plan: Arc<std::collections::HashMap<String, crate::updates::AppUpdates>>,
    /// The flow's apps that take updates, and their servers.
    flow_updates: Vec<FlowUpdate>,
}

/// The launch check for the flow's apps that take updates on `device`. An
/// Android device gets its own listener, which `adb reverse` points the
/// build's port at, so its requests are told apart from other devices'.
async fn device_updates(
    flow: &FlowFile,
    device: &DeviceInfo,
    platform: Platform,
    flow_updates: &[FlowUpdate],
) -> Option<Arc<dyn golem_runner::updates_check::UpdatesCheck>> {
    use crate::updates::server::Source;
    let source = match platform {
        Platform::Ios => Source::Host,
        Platform::Android => Source::Device(device.udid.clone()),
    };
    let mut apps = std::collections::HashMap::new();
    for update in flow_updates {
        let Some(bundle) = flow
            .flow
            .apps
            .iter()
            .find(|a| a.name == update.app)
            .and_then(|a| a.bundle_for(&platform.to_string()).ok().flatten())
        else {
            continue;
        };
        if platform == Platform::Android {
            let served = update.lease.served();
            // On failure the launch check fails, naming `adb reverse`.
            let reversed = match update.lease.device_port(&device.udid).await {
                Ok(host_port) => {
                    golem_devices::lifecycle::setup_adb_reverse_to(device, served.port(), host_port)
                        .await
                }
                Err(e) => Err(e),
            };
            if let Err(e) = reversed {
                golem_common::diag::info(format!(
                    "[updates] adb reverse tcp:{} on {} failed: {e:#}",
                    served.port(),
                    device.udid
                ));
            }
        }
        apps.insert(bundle.to_string(), update.lease.served().clone());
    }
    if apps.is_empty() {
        return None;
    }
    Some(Arc::new(crate::updates::check::DeviceUpdates::new(
        source, apps,
    )))
}

/// Whether this flow's browser runs headless.
///
/// `--browser-headed` wins over `[flow.options].browser_headless`: it's a
/// debugging switch, and someone who typed it is watching the screen right now,
/// which beats what the file asked for weeks ago. Headless otherwise — CI is
/// the common case and a window it can't show is a failure, not a feature.
fn resolve_browser_headless(browser_headed: bool, flow: &FlowFile) -> bool {
    if browser_headed {
        return false;
    }
    flow.flow
        .options
        .as_ref()
        .and_then(|o| o.browser_headless)
        .unwrap_or(true)
}

/// Execute a flow on a single device. This is a free function (not a method)
/// so it can be used with `tokio::spawn` which requires `'static` futures.
/// All parameters are owned values.
async fn run_flow_on_device(
    run: FlowDeviceRun,
    target: DeviceTarget,
    handles: FlowRunHandles,
    policy: FlowRunPolicy,
) -> FlowReport {
    let FlowDeviceRun {
        flow,
        flow_name,
        flow_dir,
        flow_path,
        number,
    } = run;
    let DeviceTarget {
        device,
        platform,
        port,
    } = target;
    let FlowRunHandles {
        install_cache,
        project_root,
        barrier,
        event_sender,
        reg_state,
        reg_port,
    } = handles;
    let FlowRunPolicy {
        seed,
        start_block,
        rebuild,
        cli_vars,
        output_dir,
        no_results,
        no_perf,
        record,
        no_record,
        project_record,
        trace,
        live,
        repeat_ctx,
        a11y_override,
        a11y_min_confidence_override,
        stub_fail_on_runs,
        no_teardown,
        browser_headed,
        dev,
        child_env,
        handoff,
        updates_plan,
        flow_updates,
    } = policy;
    let start = Instant::now();
    let device_name = device.name.clone();
    let device_label = format!("{platform}/{device_name}");

    let bundle_id = flow
        .flow
        .apps
        .first()
        .and_then(|a| a.bundle_for(&platform.to_string()).ok().flatten())
        .unwrap_or("fail.golem.test")
        .to_string();

    // 1-based run index for the stub script: repeat_index+1 (run 1 when
    // not repeating). Only consumed in stub mode.
    let stub_run_index = repeat_ctx.map(|r| r.index + 1).unwrap_or(1);
    // `Arc` (not `Box`) so the step-level recovery impl and `execute_flow` can
    // both hold the SAME driver — a reconnect on one is seen by the other (the
    // `CompanionClient` base URL is interior-mutable).
    let driver: Arc<dyn PlatformDriver> = Arc::from(make_driver(
        platform,
        device.udid.clone(),
        bundle_id.clone(),
        port,
        device.physical,
        stub_fail_on_runs,
        stub_run_index,
    ));

    // Step-level, commit-aware companion recovery. Gated to iOS: it is the iOS
    // XCUITest companion the simulator host force-quits mid-flow. Android's
    // `am instrument` companion can also be relaunched, but its adb-forward
    // reconnect path is untested here — TODO: extend recovery to Android.
    let recovery_impl: Option<CompanionRecoveryImpl> = match (platform, event_sender.clone()) {
        (Platform::Ios, Some(tx)) => Some(CompanionRecoveryImpl {
            device: device.clone(),
            platform,
            reg_port,
            reg_state: reg_state.clone(),
            event_tx: tx,
            driver: driver.clone(),
            bundle_id: bundle_id.clone(),
        }),
        _ => None,
    };

    // Resolve perf setting:
    // - Explicit CLI `--no-perf` always wins. The user opted out;
    //   don't sneak it back on under `--trace`.
    // - Otherwise `--trace` forces perf on (overrides `flow.options.perf
    //   = false`) so trace-mode never silently loses forensic data.
    // - Otherwise the flow's option wins (default true).
    let flow_perf = flow
        .flow
        .options
        .as_ref()
        .and_then(|o| o.perf)
        .unwrap_or(true);
    let perf_enabled = !no_perf && (trace || flow_perf);

    // Resolve the accessibility audit level: CLI `--a11y` override wins,
    // else the flow's `[flow.options].a11y`, else the default (relaxed).
    let a11y_level = {
        let setting = a11y_override
            .or_else(|| flow.flow.options.as_ref().and_then(|o| o.a11y))
            .unwrap_or(golem_parser::A11yLevel::Relaxed);
        map_a11y_level(setting)
    };

    let companion_port = if platform == Platform::Android {
        Some(port)
    } else {
        None
    };
    let apps: Vec<(String, String)> = flow
        .flow
        .apps
        .iter()
        .filter_map(|a| {
            let b = a.bundle_for(&platform.to_string()).ok().flatten()?;
            Some((a.name.clone(), b.to_string()))
        })
        .collect();
    let collector = if perf_enabled {
        Some(golem_runner::perf::PerfCollectorSet::new(
            &apps,
            platform,
            device.udid.clone(),
            companion_port,
        ))
    } else {
        None
    };

    let mut vars = VariableStore::new();

    // [flow.vars] are seeded by `execute_flow` itself (so `fake:` generators
    // are evaluated with the flow RNG, for both top-level and sub-flows).

    // Inject CLI --var overrides (higher priority than flow vars).
    if !cli_vars.is_empty() {
        let mut cli_scope = golem_vars::Scope::new(golem_vars::ScopeLevel::Cli);
        for (k, v) in &cli_vars {
            cli_scope.set(k.clone(), golem_vars::VarValue::String(v.clone()));
        }
        vars.push_scope(cli_scope);
    }

    // Create seeded RNG: `--seed` for deterministic replay, else a freshly
    // packed seed whose high bits encode the current time bucket (so time-based
    // generators track real "now") and whose low bits are random. Always
    // capture the actual seed for reproducibility in reports.
    let rng = golem_vars::seed::FakeRng::from_optional_seed(seed);
    let actual_seed: u64 = rng.seed();

    // Recording resolution is layered:
    //   * `cli_force_record` is a per-block override (forces effective
    //     true/false regardless of explicit block opts).
    //   * `project_record` is folded into the seed default below;
    //     `execute_flow` then refines per-flow + per-subflow.
    // Explicit `--no-record` always wins (mirrors `--no-perf`): the
    // user opted out, don't sneak it back on under `--trace`.
    // Otherwise `--trace` forces on, then explicit `--record`, then
    // unset.
    let cli_force_record = if no_record {
        Some(false)
    } else if trace || record {
        Some(true)
    } else {
        None
    };

    let capture_config = {
        let mut cfg = CaptureConfig {
            output_dir,
            flow_name: flow_name.clone(),
            device_name: device_name.clone(),
            write_to_disk: !no_results,
            cli_force_record,
            project_record,
            trace,
            live: live
                .as_ref()
                .map(golem_runner::capture::LiveFrames::for_device),
            ..CaptureConfig::default()
        };
        if let Some(ref opts) = flow.flow.options {
            if let Some(v) = opts.screenshot_on_failure {
                cfg.screenshot_on_failure = v;
            }
        }
        cfg
    };
    let device_emitter = event_sender.map(|sender| {
        golem_events::emitter::DeviceEmitter::new(
            sender,
            golem_events::DeviceId(device_label.clone()),
        )
    });
    let browser_options = golem_runner::browser::BrowserOptions {
        headless: resolve_browser_headless(browser_headed, &flow),
        // Only flows that drive WebMCP get the browser feature that serves it.
        webmcp: golem_browser::flow_uses_webmcp(&flow),
    };
    let updates = device_updates(&flow, &device, platform, &flow_updates).await;
    let mut ctx = ExecutionContext {
        device: Some(&device),
        perf_collector: collector.as_ref(),
        emitter: device_emitter.as_ref(),
        a11y_level,
        a11y_min_confidence: a11y_min_confidence_override,
        rng: std::sync::Mutex::new(rng),
        // Seed from project-level default; `execute_flow` refines from
        // the top-level flow's own `[flow.options].record`. Subflows
        // refine again from their own options.
        inherited_record_default: project_record.unwrap_or(false),
        browser: std::sync::Arc::new(tokio::sync::Mutex::new(
            golem_runner::browser::BrowserSlot::new(browser_options),
        )),
        dev,
        updates,
        recovery: recovery_impl
            .as_ref()
            .map(|r| r as &dyn golem_runner::recovery::CompanionRecovery),
        child_env: child_env.as_deref(),
        ..ExecutionContext::new(&flow_dir, &project_root, &capture_config, &flow_name)
    };

    // Run install scripts for all apps in this flow on this device (unless
    // already done or previously failed). If install fails or a prior install
    // for this (device, bundle) failed, skip the flow on this device.
    for app in &flow.flow.apps {
        let bundle_for_install = match app.bundle_for(&platform.to_string()) {
            Ok(Some(b)) => b.to_string(),
            resolved => {
                let reason = match resolved {
                    Err(e) => format!("{e:#}"),
                    _ => format!(
                        "app '{}' has no bundle id — add one to [[flow.apps]] or [[apps]] in golem.toml",
                        app.name
                    ),
                };
                ctx.emit(golem_events::EventKind::FlowCouldNotRun {
                    flow_name: flow_name.clone(),
                    reason: reason.clone(),
                    code: golem_events::FailureCode::ParseMissingParam,
                    flow_run: Some(number),
                });
                return FlowReport {
                    flow_name,
                    success: false,
                    step_results: Vec::new(),
                    warnings: Vec::new(),
                    duration_ms: start.elapsed().as_millis() as u64,
                    seed: Some(actual_seed),
                    screenshot_path: None,
                    device_name: Some(device_label.clone()),
                    os_major: None,
                    perf_snapshots: vec![],
                    skipped_reason: Some(reason),
                    covered_axes: Vec::new(),
                    recordings: Vec::new(),
                    branches: Vec::new(),
                    repeat: None,
                    started_at: None,
                    finished_at: None,
                    first_failure_code: Some(golem_events::FailureCode::ParseMissingParam),
                    flow_path: Some(flow_path.clone()),
                    rerun_command: None,
                    error: None,
                    a11y_audits: vec![],
                };
            }
        };
        let key = (device.udid.clone(), bundle_for_install.clone());
        match install_cache.get(&key).await {
            Some(golem_runner::installer::InstallOutcome::Succeeded) => continue,
            Some(golem_runner::installer::InstallOutcome::FailedScript(err)) => {
                let reason = format!(
                    "install_script failed earlier for {} on {device_name}: {err}",
                    bundle_for_install
                );
                ctx.emit(golem_events::EventKind::FlowCouldNotRun {
                    flow_name: flow_name.clone(),
                    reason: reason.clone(),
                    code: golem_events::FailureCode::AppInstallFailed,
                    flow_run: Some(number),
                });
                return FlowReport {
                    flow_name,
                    success: false,
                    step_results: Vec::new(),
                    warnings: Vec::new(),
                    duration_ms: start.elapsed().as_millis() as u64,
                    seed: Some(actual_seed),
                    screenshot_path: None,
                    device_name: Some(device_label.clone()),
                    os_major: None,
                    perf_snapshots: vec![],
                    skipped_reason: Some(reason),
                    covered_axes: Vec::new(),
                    recordings: Vec::new(),
                    branches: Vec::new(),
                    repeat: None,
                    started_at: None,
                    finished_at: None,
                    first_failure_code: Some(golem_events::FailureCode::AppInstallFailed),
                    flow_path: Some(flow_path.clone()),
                    rerun_command: None,
                    error: None,
                    a11y_audits: vec![],
                };
            }
            Some(golem_runner::installer::InstallOutcome::FailedNoScript) => {
                let reason = format!(
                    "{} not installed on {device_name} and no install_script configured. \
                     Add install_script to [[flow.apps]] or [install] in golem.toml.",
                    bundle_for_install
                );
                ctx.emit(golem_events::EventKind::FlowCouldNotRun {
                    flow_name: flow_name.clone(),
                    reason: reason.clone(),
                    code: golem_events::FailureCode::AppInstallScriptNotFound,
                    flow_run: Some(number),
                });
                return FlowReport {
                    flow_name,
                    success: false,
                    step_results: Vec::new(),
                    warnings: Vec::new(),
                    duration_ms: start.elapsed().as_millis() as u64,
                    seed: Some(actual_seed),
                    screenshot_path: None,
                    device_name: Some(device_label.clone()),
                    os_major: None,
                    perf_snapshots: vec![],
                    skipped_reason: Some(reason),
                    covered_axes: Vec::new(),
                    recordings: Vec::new(),
                    branches: Vec::new(),
                    repeat: None,
                    started_at: None,
                    finished_at: None,
                    first_failure_code: Some(golem_events::FailureCode::AppInstallScriptNotFound),
                    flow_path: Some(flow_path.clone()),
                    rerun_command: None,
                    error: None,
                    a11y_audits: vec![],
                };
            }
            None => {}
        }

        // Not cached yet — resolve the script for this platform.
        let platform_str = match platform {
            Platform::Ios => "ios",
            Platform::Android => "android",
        };
        let script_rel = app
            .install_script
            .as_ref()
            .and_then(|v| v.for_platform(platform_str))
            .map(|s| s.to_string());
        let timeout_ms = app
            .install_timeout_ms
            .unwrap_or(golem_runner::installer::DEFAULT_INSTALL_TIMEOUT_MS);

        if let Some(rel) = script_rel {
            let script_path = project_root.join(&rel);
            // install_env, key-sorted then `${var}`-interpolated. A resolve
            // error becomes the install error (handled below), so a bad
            // `${...}` fails the flow loudly instead of silently.
            let raw_env: Vec<(String, String)> = app
                .install_env
                .as_ref()
                .map(|m| {
                    let mut v: Vec<(String, String)> =
                        m.iter().map(|(k, val)| (k.clone(), val.clone())).collect();
                    v.sort_by(|a, b| a.0.cmp(&b.0));
                    v
                })
                .unwrap_or_default();
            let result = match resolve_install_env(
                &raw_env,
                &cli_vars,
                platform_str,
                &device.udid,
                &app.name,
            ) {
                Ok(resolved_env) => {
                    let resolved_env = with_updates_dir(resolved_env, updates_plan.get(&app.name));
                    run_install_with_build_coord(
                        &InstallTarget {
                            script_path: &script_path,
                            bundle_id: &bundle_for_install,
                            app_name: &app.name,
                            timeout_ms,
                            env: &resolved_env,
                            rebuild,
                        },
                        &InstallRunCtx {
                            project_root: &project_root,
                            platform_str,
                            device: &device,
                            install_cache: &install_cache,
                            emitter: device_emitter.as_ref(),
                            child_env: child_env.as_deref(),
                        },
                    )
                    .await
                }
                Err(e) => Err(e),
            };
            if let Err(e) = result {
                let err_str = format!("{e}");
                let reason = format!(
                    "install_script failed for {} on {device_name}: {err_str}",
                    bundle_for_install
                );
                ctx.emit(golem_events::EventKind::FlowCouldNotRun {
                    flow_name: flow_name.clone(),
                    reason: reason.clone(),
                    code: golem_events::FailureCode::AppInstallFailed,
                    flow_run: Some(number),
                });
                return FlowReport {
                    flow_name,
                    success: false,
                    step_results: Vec::new(),
                    warnings: Vec::new(),
                    duration_ms: start.elapsed().as_millis() as u64,
                    seed: Some(actual_seed),
                    screenshot_path: None,
                    device_name: Some(device_label.clone()),
                    os_major: None,
                    perf_snapshots: vec![],
                    skipped_reason: Some(reason),
                    covered_axes: Vec::new(),
                    recordings: Vec::new(),
                    branches: Vec::new(),
                    repeat: None,
                    started_at: None,
                    finished_at: None,
                    first_failure_code: Some(golem_events::FailureCode::AppInstallFailed),
                    flow_path: Some(flow_path.clone()),
                    rerun_command: None,
                    error: None,
                    a11y_audits: vec![],
                };
            }
        }
    }

    // Before FlowStarted: a page that sees the flow start asks for the copy.
    if capture_config.write_to_disk {
        keep_flow_copy(
            &capture_config,
            std::path::Path::new(&flow_path),
            &device_label,
        );
    }
    ctx.emit(golem_events::EventKind::FlowStarted {
        flow_name: flow_name.clone(),
        os_major: device.os_major,
        repeat: repeat_ctx,
        path: Some(flow_path.clone()),
        flow_run: Some(number),
    });
    // CLI --start takes precedence over flow-level start field.
    let effective_start = start_block.as_deref().or(flow.flow.start.as_deref());
    let base_timeout = flow
        .flow
        .options
        .as_ref()
        .and_then(|o| o.step_timeout)
        .unwrap_or(golem_runner::policy::DEFAULT_BASE_TIMEOUT_MS);
    // A handed-off run stops short of the teardown: the session that takes
    // the device runs it when it closes. It still ends as `golem run` would
    // when the flow fails and `break_on_failure` does not keep the device.
    let flow_result = match handoff.as_ref() {
        None => {
            execute_flow_with_teardown(
                &flow,
                driver.as_ref(),
                &mut vars,
                effective_start,
                base_timeout,
                &mut ctx,
                Some(&barrier),
                !no_teardown,
            )
            .await
        }
        Some(h) => {
            ctx.stop_at = h.stop_at.clone();
            let mut result = golem_runner::executor::execute_flow(
                &flow,
                driver.as_ref(),
                &mut vars,
                effective_start,
                base_timeout,
                &mut ctx,
                Some(&barrier),
            )
            .await;
            let passed = result.as_ref().is_ok_and(|r| r.success);
            if passed || h.break_on_failure {
                let failure = match &result {
                    Ok(r) if !r.success => Some(format!(
                        "{}:{} {} {}",
                        r.failed_block.as_deref().unwrap_or("?"),
                        r.failed_step.map_or(0, |i| i + 1),
                        r.failed_action.as_deref().unwrap_or("?"),
                        r.failed_reason.as_deref().unwrap_or_default()
                    )),
                    Err(e) => Some(format!("{e:#}")),
                    _ => None,
                };
                let failed_at = match &result {
                    Ok(r) if !r.success => {
                        r.failed_block
                            .clone()
                            .map(|block| golem_runner::context::StopAt {
                                block,
                                step: r.failed_step.map_or(1, |i| i + 1),
                            })
                    }
                    _ => None,
                };
                let rng = std::mem::replace(
                    &mut *ctx.rng.lock().unwrap_or_else(|e| e.into_inner()),
                    golem_vars::seed::FakeRng::from_optional_seed(None),
                );
                if let Ok(mut slot) = h.slot.lock() {
                    *slot = Some(Handoff {
                        device: device.clone(),
                        driver: driver.clone(),
                        leases: Vec::new(),
                        vars: std::mem::take(&mut vars),
                        rng,
                        step_count: ctx.global_step_index,
                        browser: ctx.browser.clone(),
                        flow: flow.clone(),
                        base_timeout_ms: base_timeout,
                        stopped_at: ctx.stopped_at.clone(),
                        failure,
                        failed_at,
                    });
                }
            } else {
                golem_runner::executor::finish_flow(
                    &flow,
                    driver.as_ref(),
                    &mut vars,
                    base_timeout,
                    &ctx,
                    !no_teardown,
                    &mut result,
                )
                .await;
            }
            result
        }
    };
    let handed_off = handoff
        .as_ref()
        .is_some_and(|h| h.slot.lock().is_ok_and(|s| s.is_some()));
    let mut report = match flow_result {
        Ok(result) => {
            // Barrier-abort and warning eprintlns removed here: the
            // FlowFinished event carries success+barrier_aborted, the
            // stream renderer surfaces a FAIL line, and the warnings
            // are already in FlowReport.warnings for downstream
            // formatters (json/junit/toon/human) to render.
            let duration_ms = start.elapsed().as_millis() as u64;
            let stepless_reason = result
                .failed_reason
                .clone()
                .filter(|_| !result.success && result.failed_step.is_none());
            ctx.emit(golem_events::EventKind::FlowFinished {
                flow_name: flow_name.clone(),
                success: result.success,
                duration_ms,
                seed: actual_seed,
                os_major: device.os_major,
                code: result.failed_code,
                repeat: repeat_ctx,
                reason: stepless_reason.clone(),
            });
            FlowReport {
                flow_name: flow_name.clone(),
                success: result.success,
                step_results: Vec::new(),
                warnings: result.warnings,
                duration_ms,
                seed: Some(actual_seed),
                screenshot_path: None,
                device_name: Some(device_label.clone()),
                os_major: None,
                perf_snapshots: result.perf_snapshots,
                skipped_reason: None,
                covered_axes: device_covered_axes(&device),
                recordings: result.recordings,
                branches: Vec::new(),
                repeat: repeat_ctx,
                started_at: None,
                finished_at: None,
                first_failure_code: result.failed_code,
                flow_path: Some(flow_path.clone()),
                rerun_command: None,
                error: stepless_reason,
                a11y_audits: result.a11y_audits,
            }
        }
        Err(e) => {
            // Flow execution error: surface as FlowFinished + warning
            // in FlowReport (consumed by client renderers). The
            // server-side eprintln was redundant with the stream FAIL
            // line and lost when running against an external daemon.
            let duration_ms = start.elapsed().as_millis() as u64;
            let flow_code =
                golem_events::extract_code(&e).unwrap_or(golem_events::FailureCode::Uncoded);
            ctx.emit(golem_events::EventKind::FlowFinished {
                flow_name: flow_name.clone(),
                success: false,
                duration_ms,
                seed: actual_seed,
                os_major: device.os_major,
                code: Some(flow_code),
                repeat: repeat_ctx,
                reason: Some(format!("{e:#}")),
            });
            FlowReport {
                flow_name: flow_name.clone(),
                success: false,
                step_results: Vec::new(),
                warnings: Vec::new(),
                duration_ms,
                seed: Some(actual_seed),
                screenshot_path: None,
                device_name: Some(device_label.clone()),
                os_major: None,
                perf_snapshots: vec![],
                skipped_reason: None,
                covered_axes: device_covered_axes(&device),
                recordings: Vec::new(),
                branches: Vec::new(),
                repeat: repeat_ctx,
                started_at: None,
                finished_at: None,
                first_failure_code: Some(flow_code),
                flow_path: Some(flow_path.clone()),
                rerun_command: None,
                error: Some(format!("{e:#}")),
                a11y_audits: vec![],
            }
        }
    };

    // The session works on from this state.
    if handed_off {
        return report;
    }

    // Reset device-level state between flows so the next flow starts
    // from a known baseline — dark mode off, location 0/0, no stale
    // recordings or port forwards. The actual device shutdown is
    // handled by `ResourceManager::shutdown_golem_booted` at suite end,
    // so we always pass `keep_devices: true` here (state-reset only).
    let cleanup_result = golem_runner::cleanup::auto_cleanup(
        driver.as_ref(),
        &device,
        &golem_runner::cleanup::CleanupOptions { keep_devices: true },
    )
    .await;
    for w in cleanup_result.warnings {
        if let Some(em) = &device_emitter {
            em.emit(golem_events::EventKind::DeviceCleanupWarning {
                warning: format!("Cleanup: {w}"),
            });
        }
        report.warnings.push(format!("Cleanup: {w}"));
    }

    report
}

fn is_pinned(device: &DeviceInfo, pin_udids: Option<&[String]>) -> bool {
    pin_udids.is_none_or(|p| p.contains(&device.udid))
}

/// Discover ALL devices for the given platform (booted and shutdown).
pub(crate) async fn discover_all_devices(platform: Option<Platform>) -> Result<Vec<DeviceInfo>> {
    let want_ios = matches!(platform, None | Some(Platform::Ios));
    let want_android = matches!(platform, None | Some(Platform::Android));

    let mut out = Vec::new();

    if want_ios {
        // Soft-fail on iOS when a slot is platform-agnostic — a host with
        // only Android tooling shouldn't block discovery on the iOS side.
        match (golem_devices::ios::discover_ios_devices().await, platform) {
            (Ok(ios), _) => out.extend(ios),
            (Err(e), Some(Platform::Ios)) => return Err(e),
            (Err(_), _) => {}
        }
    }

    if want_android {
        // `discover_android_devices` enumerates AVDs from
        // `~/.android/avd` (so shutdown emulators are visible for
        // auto-boot) and merges in any running devices not backed by an
        // AVD (physical devices, unparseable configs). Symmetric with
        // iOS where `discover_ios_devices` returns booted + shutdown.
        match golem_devices::android::discover_android_devices().await {
            Ok(android) => out.extend(android),
            Err(e) if platform == Some(Platform::Android) => return Err(e),
            Err(_) => {}
        }
    }

    Ok(out)
}

/// Shared device-discovery context: the resource allocator plus the
/// install-cache/matrix used to rank candidates by cache hits. Passed by
/// reference through `try_pick_free` and `find_available_device`.
#[derive(Clone, Copy)]
struct DeviceLookupCtx<'a> {
    resource_mgr: &'a golem_devices::resource_manager::ResourceManager,
    install_cache: Option<&'a golem_runner::installer::InstallCache>,
    install_matrix: &'a [InstallEntry],
}

/// What [`find_available_device`] came back with.
enum Lookup {
    Found(DeviceInfo),
    /// `device` would have to boot first, and the host is short of RAM.
    NoMemory {
        device: String,
        short: golem_devices::concurrency::RamShortage,
    },
}

/// Filter `booted` to those currently unallocated (per `ResourceManager`),
/// then rank the survivors by install-cache hits and return the best.
/// Returns `None` when every booted candidate is busy — caller decides
/// whether to wait, auto-boot a shutdown device, or fail.
async fn try_pick_free(
    booted: &[&DeviceInfo],
    platform: Option<Platform>,
    slot: Option<&DeviceSlot>,
    lookup: &DeviceLookupCtx<'_>,
) -> Option<DeviceInfo> {
    let DeviceLookupCtx {
        resource_mgr,
        install_cache,
        install_matrix,
    } = *lookup;
    let free: Vec<&DeviceInfo> = booted
        .iter()
        .copied()
        .filter(|d| resource_mgr.port_for(&d.udid).is_none())
        .filter(|d| !resource_mgr.is_unhealthy(&d.udid))
        .collect();
    if free.is_empty() {
        return None;
    }
    let free = prefer_virtual(&free);
    let pick = rank_by_install_cache(&free, platform, slot, install_cache, install_matrix).await;
    Some(pick.clone())
}

/// Narrow a free-candidate set to its virtual devices, when it has any.
///
/// A slot with `physical: None` (the default, since `hardware` is
/// unspecified on most flows) matches a connected phone as readily as a
/// simulator. Emulators are reproducible and disposable; somebody's phone
/// is neither, so it is the fallback rather than a coin toss.
///
/// Applied BEFORE `rank_by_install_cache`, so shape outranks install-cache
/// warmth: a cold sim is picked over a warm phone. Re-installing is
/// seconds; a surprise run on real hardware is a support ticket.
///
/// Not applied to the auto-boot path — `shutdown` cannot hold a physical
/// device (Android discovers phys only through `adb devices`, which lists
/// connected ones as booted; iOS discovers no physical devices at all), so
/// a filter there would never be false.
fn prefer_virtual<'a>(free: &[&'a DeviceInfo]) -> Vec<&'a DeviceInfo> {
    let virtual_only: Vec<&DeviceInfo> = free.iter().copied().filter(|d| !d.physical).collect();
    if virtual_only.is_empty() {
        free.to_vec()
    } else {
        virtual_only
    }
}

/// The failure of a flow that got no device: the first slot's own, when it is
/// coded, so that the verdict names what to fix.
fn no_device_verdict(first: Option<&anyhow::Error>) -> (golem_events::FailureCode, String) {
    match first.and_then(|e| golem_events::extract_code(e).map(|c| (c, format!("{e:#}")))) {
        Some(coded) => coded,
        None => (
            golem_events::FailureCode::DeviceNotFound,
            "No devices available for any target platform".to_string(),
        ),
    }
}

/// How long golem waits for memory while it uses no device, and so nothing it
/// runs can free any. Other programs' use still moves, hence not zero.
const IDLE_MEMORY_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// One FlowRun's wait for a device, over every reason it can have to wait.
struct DeviceWait {
    /// `--max-device-wait`, counted from the start of the claim.
    deadline: Option<tokio::time::Instant>,
    /// Since when memory has been short with no device in use.
    idle_short_since: Option<tokio::time::Instant>,
    /// The last kind of wait shown, so that each is shown once.
    shown: Option<&'static str>,
}

impl DeviceWait {
    fn new(max: Option<std::time::Duration>) -> Self {
        Self {
            deadline: max.map(|d| tokio::time::Instant::now() + d),
            idle_short_since: None,
            shown: None,
        }
    }

    fn expired(&self) -> bool {
        self.deadline
            .is_some_and(|d| tokio::time::Instant::now() >= d)
    }

    fn show(
        &mut self,
        event_tx: &golem_events::channel::EventSender,
        kind: &'static str,
        label: &str,
        reason: Option<String>,
    ) {
        if self.shown == Some(kind) {
            return;
        }
        self.shown = Some(kind);
        event_tx.emit(
            golem_events::DeviceId("suite".into()),
            golem_events::EventKind::ResourcesWaiting {
                platform: label.to_string(),
                reason,
            },
        );
    }
}

/// The error for a device that golem won't boot for lack of memory.
pub(crate) fn memory_low(
    device: &str,
    short: golem_devices::concurrency::RamShortage,
) -> anyhow::Error {
    golem_events::coded(
        golem_events::FailureCode::HostMemoryLow,
        anyhow::anyhow!(
            "Not booting {device}: {short}. Close other programs, boot the device yourself, or \
             lower [options].min_free_ram_mb"
        ),
    )
}

fn device_wait_expired(label: &str, why: &str) -> anyhow::Error {
    golem_events::coded(
        golem_events::FailureCode::DeviceBusy,
        anyhow::anyhow!(
            "Timed out waiting for a free {label} device — device-wait cap reached ({why}). \
             Raise or drop it with --max-device-wait, [flow.options].max_device_wait, or \
             [options].max_device_wait"
        ),
    )
}

/// Find a device for `slot` and lease it.
///
/// Finding and leasing are separate steps, so two FlowRuns can find the same
/// device and one then loses the lease: it looks again, and the lookup leaves
/// leased devices out. Leasing later, after the install, would let every
/// FlowRun install on the same device first.
#[allow(clippy::too_many_arguments)]
async fn claim_device(
    slot: &DeviceSlot,
    pin_udids: Option<&[String]>,
    create_if_missing: bool,
    event_tx: &golem_events::channel::EventSender,
    resource_mgr: &Arc<golem_devices::resource_manager::ResourceManager>,
    lookup: &DeviceLookupCtx<'_>,
    mut wait: DeviceWait,
    min_free_ram_mb: Option<u64>,
) -> Result<(DeviceInfo, golem_devices::resource_manager::DeviceLease)> {
    let label = slot
        .platform
        .map(|p| p.to_string())
        .unwrap_or_else(|| crate::shape_label(slot));
    loop {
        let found = find_available_device(
            slot.platform,
            Some(slot),
            pin_udids,
            create_if_missing,
            event_tx,
            lookup,
            &mut wait,
            min_free_ram_mb,
        )
        .await?;
        let candidate = match found {
            Lookup::Found(d) => d,
            Lookup::NoMemory { device, short } => {
                let now = tokio::time::Instant::now();
                if resource_mgr.active_count() > 0 {
                    wait.idle_short_since = None;
                } else if now.duration_since(*wait.idle_short_since.get_or_insert(now))
                    >= IDLE_MEMORY_WAIT
                {
                    return Err(memory_low(&device, short));
                }
                if wait.expired() {
                    return Err(memory_low(&device, short));
                }
                wait.show(event_tx, "memory", &label, Some(short.to_string()));
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                continue;
            }
        };
        wait.idle_short_since = None;
        // The companion's port is resolved later, and the lease only needs
        // the udid to mark the device as in use, hence port 0.
        let refused = match resource_mgr.try_lease(&candidate, 0) {
            Ok(lease) => return Ok((candidate, lease)),
            Err(e) => e,
        };
        if resource_mgr.port_for(&candidate.udid).is_some() {
            // Another FlowRun took it first.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            continue;
        }
        if wait.expired() {
            return Err(device_wait_expired(&label, &refused.to_string()));
        }
        let in_use = format!("devices in use: {}, the limit", resource_mgr.active_count());
        wait.show(event_tx, "limit", &label, Some(in_use));
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

/// Find the best available device for a platform, honouring slot
/// requirements if provided (os_version, device_type, physical, name).
///
/// Priority:
/// 1. Free booted device matching slot → return one, preferring candidates
///    with the most install-cache hits for this slot's apps (ranking only
///    within the free set, so busy devices never block parallelism)
/// 2. No matching booted → auto-boot the best shutdown device that
///    matches the slot (highest `os_major` tie-break among equally-matching
///    candidates, which naturally honours `Exact(N)` after filter)
/// 3. No compatible devices at all → auto-create if `create_if_missing`
/// 4. All matching booted busy → wait, up to `wait`'s deadline
/// 5. No compatible devices and `create_if_missing` false → fail
///
/// 2 and 3 return [`Lookup::NoMemory`] when the host is short of RAM. A booted
/// device is used whatever the RAM: refusing it would free nothing.
///
/// When `slot` is `None` (direct test harness, no plan phase) we fall
/// back to the pre-slot behaviour: match by platform only.
#[allow(clippy::too_many_arguments)]
async fn find_available_device(
    platform: Option<Platform>,
    slot: Option<&DeviceSlot>,
    pin_udids: Option<&[String]>,
    create_if_missing: bool,
    event_tx: &golem_events::channel::EventSender,
    lookup: &DeviceLookupCtx<'_>,
    wait: &mut DeviceWait,
    min_free_ram_mb: Option<u64>,
) -> Result<Lookup> {
    let DeviceLookupCtx {
        resource_mgr,
        install_cache,
        install_matrix,
    } = *lookup;
    let all_devices = discover_all_devices(platform).await?;

    let compatible: Vec<&DeviceInfo> = all_devices
        .iter()
        .filter(|d| platform.map(|p| d.platform == p).unwrap_or(true))
        .filter(|d| match slot {
            Some(s) => device_matches_slot(d, s),
            None => true,
        })
        .filter(|d| is_pinned(d, pin_udids))
        .collect();

    // Separate booted from shutdown
    let booted: Vec<&DeviceInfo> = compatible
        .iter()
        .filter(|d| d.state == DeviceState::Booted)
        .copied()
        .collect();

    let shutdown: Vec<&DeviceInfo> = compatible
        .iter()
        .filter(|d| d.state == DeviceState::Shutdown)
        .copied()
        .collect();

    // Step 1: Try to find a free booted device, preferring one whose install
    // cache already has `Succeeded` entries for the slot's apps — saves
    // re-running the install script. Ranking runs over *free* candidates only,
    // so a busy-but-hot device can't serialise a cold-free device (parallel
    // FlowRuns always grab a free one, picking cold over waiting).
    if !booted.is_empty() {
        // Booted count already reported via SuitePlanned/device_availability.
        if let Some(pick) = try_pick_free(
            &booted,
            platform,
            slot,
            &DeviceLookupCtx {
                resource_mgr,
                install_cache,
                install_matrix,
            },
        )
        .await
        {
            return Ok(Lookup::Found(pick));
        }
        // All booted are busy — fall through to wait loop below
    }

    // Step 2: No matching booted devices — auto-boot the best matching shutdown.
    // `compatible` is already slot-filtered, so `max_by_key(os_major)` picks
    // the highest version among matches; for `Exact(N)` every match has the
    // same major so the tie-break is a no-op.
    if booted.is_empty() && !shutdown.is_empty() {
        let best = shutdown
            .iter()
            .max_by_key(|d| d.os_major)
            .expect("shutdown non-empty");
        if let Some(short) = resource_mgr.boot_shortage(min_free_ram_mb) {
            return Ok(Lookup::NoMemory {
                device: best.name.clone(),
                short,
            });
        }
        let shape = slot
            .map(crate::shape_label)
            .unwrap_or_else(|| best.platform.to_string());
        event_tx.emit(
            golem_events::DeviceId("suite".into()),
            golem_events::EventKind::DeviceAutoBoot {
                device_name: best.name.clone(),
                slot_shape: shape.clone(),
            },
        );
        let boot_start = Instant::now();
        // Returned DeviceInfo carries the post-boot udid (Android: real
        // emulator-NNNN serial, not the AVD identifier). Subsequent
        // adb-based operations need that to address the device.
        let booted_device = golem_devices::lifecycle::boot_device(best, false).await?;
        event_tx.emit(
            golem_events::DeviceId("suite".into()),
            golem_events::EventKind::DeviceAutoBootFinished {
                device_name: best.name.clone(),
                slot_shape: shape,
                duration_ms: boot_start.elapsed().as_millis() as u64,
            },
        );
        resource_mgr.mark_golem_booted(booted_device.clone());
        return Ok(Lookup::Found(booted_device));
    }

    // Step 3: No compatible devices at all — auto-create or fail.
    // Honour the slot's `device_type` (phone vs tablet) and `os_version`
    // (specific iOS major / Android API) so a flow needing an iPad on
    // iOS 18 doesn't get a phone on latest.
    if compatible.is_empty() {
        if let Some(pins) = pin_udids {
            anyhow::bail!(
                "the run may use only {}, and none fits {}",
                pins.join(", "),
                slot.map(crate::describe_slot)
                    .unwrap_or_else(|| "the flow".to_string())
            );
        }
        if create_if_missing {
            // Guard: constraints auto-create can't satisfy. Bail fast with
            // actionable errors rather than silently creating a sim that
            // the scheduler will reject as non-matching.
            if let Some(s) = slot {
                if s.physical == Some(true) {
                    anyhow::bail!(
                        "slot requires physical device ({}); auto-create cannot \
                         provision real hardware. Connect a matching device or \
                         remove the `physical` constraint.",
                        crate::describe_slot(s)
                    );
                }
                if let Some(n) = &s.name {
                    anyhow::bail!(
                        "slot pins device name `{n}` which isn't connected/booted; \
                         auto-create cannot guess custom device configs. Either \
                         connect the named device or remove the `name` constraint."
                    );
                }
            }
            // Auto-create needs a concrete platform — we can't provision a
            // device without knowing iOS vs Android. A platform-None slot
            // (partial-axis emission with no os pin) reaching here means
            // neither platform has any matching device booted/shutdown.
            let target_platform = match platform.or_else(|| slot.and_then(|s| s.platform)) {
                Some(p) => p,
                None => anyhow::bail!(
                    "cannot auto-create a platform-agnostic slot ({}) — \
                     specify `os = \"ios:...\"` or `os = \"android:...\"` on the \
                     `[[flow.apps.devices]]` block, or boot a matching device \
                     manually.",
                    slot.map(crate::describe_slot)
                        .unwrap_or_else(|| "unconstrained".to_string())
                ),
            };
            if let Some(short) = resource_mgr.boot_shortage(min_free_ram_mb) {
                return Ok(Lookup::NoMemory {
                    device: format!("a new {target_platform} device"),
                    short,
                });
            }
            let requested_type = slot
                .and_then(|s| s.device_type)
                .unwrap_or(golem_devices::DeviceType::Phone);
            let requested_os = slot.and_then(|s| s.os_version.clone());
            let requested_playstore = slot.and_then(|s| s.playstore);
            event_tx.emit(
                golem_events::DeviceId("suite".into()),
                golem_events::EventKind::DeviceBootRequested {
                    platform: target_platform.to_string(),
                },
            );
            let config = golem_devices::concurrency::ConcurrencyConfig::default();
            let created = golem_devices::lifecycle::auto_create_device(
                target_platform,
                requested_type,
                requested_os,
                requested_playstore,
                &config,
            )
            .await?;
            resource_mgr.mark_golem_booted(created.clone());
            return Ok(Lookup::Found(created));
        } else {
            let label = platform
                .map(|p| p.to_string())
                .unwrap_or_else(|| "matching".to_string());
            anyhow::bail!(
                "No {label} devices found. Use create_if_missing = true to auto-create, \
                 or boot a simulator/emulator manually."
            );
        }
    }

    // Step 4: All booted devices are busy — wait for one to free up.
    // Unbounded by default — per-flow `max_runtime` guarantees forward
    // progress by freeing wedged devices. `--max-device-wait` opts into a
    // hard cap (CI usage where the whole suite has a wall-clock budget).
    let wait_label = platform
        .map(|p| p.to_string())
        .or_else(|| slot.map(crate::shape_label))
        .unwrap_or_else(|| "any".to_string());

    // Owned snapshot we can refresh inside the loop. Initial copy from
    // the booted refs we collected at function entry — equivalent
    // result, but `Vec<DeviceInfo>` so we can replace it after each
    // periodic re-discover. The 30s TTL means a mid-sweep boot of a
    // matching device is picked up within ~30s by any waiter in this
    // loop. Without this, the cached `booted` list stays fixed for
    // the whole wait — newly-booted devices stay invisible.
    let mut booted_owned: Vec<DeviceInfo> = booted.iter().map(|d| (*d).clone()).collect();
    let mut last_refresh = tokio::time::Instant::now();

    loop {
        let booted_refs: Vec<&DeviceInfo> = booted_owned.iter().collect();
        if let Some(pick) = try_pick_free(
            &booted_refs,
            platform,
            slot,
            &DeviceLookupCtx {
                resource_mgr,
                install_cache,
                install_matrix,
            },
        )
        .await
        {
            return Ok(Lookup::Found(pick));
        }

        if wait.expired() {
            return Err(device_wait_expired(
                &wait_label,
                &format!("{} in use", booted_owned.len()),
            ));
        }
        wait.show(event_tx, "busy", &wait_label, None);

        // Periodic device-list refresh — see comment above.
        if last_refresh.elapsed() > std::time::Duration::from_secs(30) {
            if let Ok(refreshed_all) = discover_all_devices(platform).await {
                booted_owned = refreshed_all
                    .into_iter()
                    .filter(|d| platform.map(|p| d.platform == p).unwrap_or(true))
                    .filter(|d| slot.map(|s| device_matches_slot(d, s)).unwrap_or(true))
                    .filter(|d| is_pinned(d, pin_udids))
                    .filter(|d| d.state == DeviceState::Booted)
                    .collect();
            }
            // On discover error, keep the prior list — better than
            // bailing the FlowRun for a transient adb hiccup.
            last_refresh = tokio::time::Instant::now();
        }

        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

/// Summary statistics for a completed suite run.
pub struct SuiteStats {
    /// Total number of flows in the suite.
    pub total: usize,
    /// Number of flows that passed.
    pub passed: usize,
    /// Number of flows that failed.
    pub failed: usize,
}

/// Compute aggregate statistics from a [`SuiteReport`].
pub fn suite_stats(report: &SuiteReport) -> SuiteStats {
    SuiteStats {
        total: report.flows.len(),
        passed: report.flows.iter().filter(|f| f.is_passed()).count(),
        failed: report.flows.iter().filter(|f| f.is_failed()).count(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_keeps_its_flow_file_as_it_was_beside_the_flows_device_folders() {
        let dir = tempfile::tempdir().expect("tempdir");
        let flow = dir.path().join("sign in.test.toml");
        std::fs::write(&flow, "[flow]\nname = \"x\"\n").expect("write flow");
        let capture = CaptureConfig {
            output_dir: dir.path().join("results"),
            flow_name: "sign in.test".into(),
            ..CaptureConfig::default()
        };
        keep_flow_copy(&capture, &flow, "android/Pixel 9");
        std::fs::write(&flow, "changed").expect("edit flow");
        let kept = dir.path().join("results/sign_in_test/flow.toml");
        assert_eq!(
            std::fs::read_to_string(&kept).expect("kept copy"),
            "[flow]\nname = \"x\"\n",
            "the copy is the file as the run read it"
        );
        let left: Vec<_> = std::fs::read_dir(kept.parent().expect("dir"))
            .expect("read dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(
            left,
            vec![std::ffi::OsString::from("flow.toml")],
            "no partial file stays"
        );
    }

    #[test]
    fn a_suite_leaves_the_companion_of_a_device_another_client_holds() {
        use golem_devices::resource_manager::ResourceManager;
        let rm = std::sync::Arc::new(ResourceManager::new(
            golem_devices::concurrency::ConcurrencyConfig::default(),
        ));
        let comp = |id: &str, platform: &str| crate::registration::RegisteredCompanion {
            platform: platform.into(),
            device_id: id.into(),
            device_name: id.into(),
            version: "0".into(),
            port: 8300,
        };
        let held = DeviceInfo {
            udid: "emulator-5556".into(),
            ..stub_device(Platform::Android, golem_devices::DeviceType::Phone, 0)
        };
        let _session = rm.try_lease(&held, 0).expect("lease");
        let ids: Vec<String> = companions_to_shut_down(
            vec![
                comp("emulator-5554", "android"),
                comp("emulator-5556", "android"),
                comp("SIM", "ios"),
            ],
            &rm,
        )
        .into_iter()
        .map(|c| c.device_id)
        .collect();
        assert_eq!(ids, ["emulator-5554"]);
    }

    // --- claiming a device: memory, limits and the wait cap ---------------
    mod claim {
        use super::super::*;
        use golem_common::command::{set_test_runner, Canned, FakeCommandRunner, TestRunnerGuard};
        use golem_devices::concurrency::{ConcurrencyConfig, RamProvider};
        use golem_devices::resource_manager::{DeviceLease, ResourceManager};
        use std::time::Duration;

        struct Ram(u64);
        impl RamProvider for Ram {
            fn available_ram_mb(&self) -> Result<u64> {
                Ok(self.0)
            }
        }

        const LIST: &[&str] = &["xcrun", "simctl", "list", "devices", "-j"];

        fn simulators(state: &str) -> (Arc<FakeCommandRunner>, TestRunnerGuard) {
            let fake = Arc::new(FakeCommandRunner::new());
            fake.expect(
                LIST,
                Canned::ok_stdout(format!(
                    r#"{{"devices":{{"com.apple.CoreSimulator.SimRuntime.iOS-26-2":[
                        {{"udid":"SIM","name":"iPhone 17","state":"{state}","isAvailable":true,
                          "deviceTypeIdentifier":"com.apple.CoreSimulator.SimDeviceType.iPhone-17"}}
                    ]}}}}"#
                )),
            );
            let guard = set_test_runner(fake.clone());
            (fake, guard)
        }

        fn manager(free_mb: u64, max_concurrency: usize) -> Arc<ResourceManager> {
            Arc::new(ResourceManager::with_ram_provider(
                ConcurrencyConfig {
                    max_concurrency,
                    ..ConcurrencyConfig::default()
                },
                Box::new(Ram(free_mb)),
            ))
        }

        fn hold(rm: &Arc<ResourceManager>, udid: &str) -> DeviceLease {
            let other = DeviceInfo {
                udid: udid.into(),
                ..stub_device(Platform::Android, golem_devices::DeviceType::Phone, 0)
            };
            rm.try_lease(&other, 0).expect("lease")
        }

        /// Claim an iOS device: the result, how long it took, and the reasons
        /// shown for waiting.
        async fn claim(
            rm: &Arc<ResourceManager>,
            max_wait: Option<Duration>,
        ) -> (
            Result<(DeviceInfo, DeviceLease)>,
            Duration,
            Vec<Option<String>>,
        ) {
            let (tx, subs) = golem_events::channel::event_channel();
            let mut rx = subs.subscribe();
            let slot = DeviceSlot {
                platform: Some(Platform::Ios),
                os_version: None,
                device_type: None,
                physical: None,
                name: None,
                playstore: None,
                accessibility_label: None,
                booted: None,
                apps: vec![],
            };
            let start = tokio::time::Instant::now();
            let got = claim_device(
                &slot,
                None,
                false,
                &tx,
                rm,
                &DeviceLookupCtx {
                    resource_mgr: rm,
                    install_cache: None,
                    install_matrix: &[],
                },
                DeviceWait::new(max_wait),
                None,
            )
            .await;
            let took = start.elapsed();
            let mut reasons = Vec::new();
            while let Ok(e) = rx.try_recv() {
                if let golem_events::EventKind::ResourcesWaiting { reason, .. } = e.kind {
                    reasons.push(reason);
                }
            }
            (got, took, reasons)
        }

        #[test]
        fn a_flow_without_a_device_fails_with_the_slots_own_code() {
            let short = golem_devices::concurrency::RamShortage {
                free_mb: 1,
                needed_mb: 2,
            };
            let (code, message) = no_device_verdict(Some(&memory_low("iPhone 17", short)));
            assert_eq!(code, golem_events::FailureCode::HostMemoryLow);
            assert!(message.starts_with("Not booting iPhone 17"), "{message}");

            let (code, _) = no_device_verdict(Some(&anyhow::anyhow!("no code")));
            assert_eq!(code, golem_events::FailureCode::DeviceNotFound);
        }

        #[tokio::test(start_paused = true)]
        async fn a_booted_device_is_claimed_at_once_when_memory_is_low() {
            let (_fake, _g) = simulators("Booted");
            let (got, took, reasons) = claim(&manager(1861, 4), None).await;
            assert_eq!(got.expect("claim").0.udid, "SIM");
            assert_eq!((took, reasons), (Duration::ZERO, vec![]));
        }

        #[tokio::test(start_paused = true)]
        async fn low_memory_fails_early_when_golem_uses_no_device() {
            let (fake, _g) = simulators("Shutdown");
            let (got, took, reasons) = claim(&manager(1861, 4), None).await;
            let err = got.err().expect("SHALL give up");
            assert_eq!(
                golem_events::extract_code(&err),
                Some(golem_events::FailureCode::HostMemoryLow)
            );
            assert!(format!("{err:#}").contains("1861 MB of memory free, 2048 MB needed"));
            assert_eq!(took, IDLE_MEMORY_WAIT);
            assert_eq!(reasons.len(), 1, "the wait SHALL be shown once");
            assert!(
                fake.recorded().iter().all(|c| c == LIST),
                "nothing SHALL boot"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn low_memory_waits_to_the_cap_while_a_device_is_in_use() {
            let (_fake, _g) = simulators("Shutdown");
            let rm = manager(1861, 4);
            let _held = hold(&rm, "emulator-5554");
            let cap = Duration::from_secs(600);
            let (got, took, _) = claim(&rm, Some(cap)).await;
            assert_eq!(
                golem_events::extract_code(&got.err().expect("SHALL give up")),
                Some(golem_events::FailureCode::HostMemoryLow)
            );
            assert_eq!(took, cap);
        }

        #[tokio::test(start_paused = true)]
        async fn the_device_limit_shows_its_reason_and_keeps_to_the_cap() {
            let (_fake, _g) = simulators("Booted");
            let rm = manager(8192, 1);
            let _held = hold(&rm, "emulator-5554");
            let cap = Duration::from_secs(60);
            let (got, took, reasons) = claim(&rm, Some(cap)).await;
            assert_eq!(
                golem_events::extract_code(&got.err().expect("SHALL give up")),
                Some(golem_events::FailureCode::DeviceBusy)
            );
            assert_eq!(took, cap);
            assert_eq!(
                reasons,
                vec![Some("devices in use: 1, the limit".to_string())]
            );
        }

        #[tokio::test(start_paused = true)]
        async fn a_busy_device_keeps_to_the_cap() {
            let (_fake, _g) = simulators("Booted");
            let rm = manager(8192, 4);
            let _held = hold(&rm, "SIM");
            let cap = Duration::from_secs(60);
            let (got, took, reasons) = claim(&rm, Some(cap)).await;
            assert_eq!(
                golem_events::extract_code(&got.err().expect("SHALL give up")),
                Some(golem_events::FailureCode::DeviceBusy)
            );
            assert_eq!((took, reasons), (cap, vec![None]));
        }
    }

    // --- device-wait precedence -------------------------------------------
    mod device_wait {
        use super::super::effective_device_wait;
        use std::time::Duration;

        fn flow_with_wait(value: Option<&str>) -> golem_parser::FlowFile {
            let toml = match value {
                Some(v) => {
                    format!("[flow]\nname = \"f\"\n[flow.options]\nmax_device_wait = \"{v}\"\n")
                }
                None => "[flow]\nname = \"f\"\n".to_string(),
            };
            golem_parser::parse_flow(&toml).expect("fixture flow SHALL parse")
        }

        #[test]
        fn cli_flag_wins_over_the_flow() {
            let got =
                effective_device_wait(Some(Duration::from_secs(60)), &flow_with_wait(Some("30m")));
            assert_eq!(
                got,
                Some(Duration::from_secs(60)),
                "--max-device-wait SHALL beat the flow's own cap"
            );
        }

        #[test]
        fn flow_value_applies_without_the_flag() {
            let got = effective_device_wait(None, &flow_with_wait(Some("90s")));
            assert_eq!(
                got,
                Some(Duration::from_secs(90)),
                "the flow's cap SHALL apply when the flag is absent"
            );
        }

        #[test]
        fn absent_everywhere_stays_unbounded() {
            assert_eq!(
                effective_device_wait(None, &flow_with_wait(None)),
                None,
                "no cap anywhere SHALL leave the wait unbounded"
            );
        }

        #[test]
        fn unparseable_flow_value_degrades_to_unbounded() {
            assert_eq!(
                effective_device_wait(None, &flow_with_wait(Some("soon"))),
                None,
                "a bad project/flow value SHALL NOT fail the run"
            );
        }
    }

    #[test]
    fn dev_installs_a_missing_app_only_where_the_device_can_say_it_is_missing() {
        let device = |platform, physical| DeviceInfo {
            physical,
            ..device("dev-target", platform, golem_devices::DeviceType::Phone, 26)
        };
        assert!(dev_installs_missing(
            true,
            &device(golem_devices::Platform::Ios, false)
        ));
        assert!(dev_installs_missing(
            true,
            &device(golem_devices::Platform::Android, false)
        ));
        assert!(dev_installs_missing(
            true,
            &device(golem_devices::Platform::Android, true)
        ));
        assert!(!dev_installs_missing(
            true,
            &device(golem_devices::Platform::Ios, true)
        ));
        assert!(!dev_installs_missing(
            false,
            &device(golem_devices::Platform::Ios, false)
        ));
    }

    // --- `--dev` messaging -----------------------------------------------
    mod dev_messages {
        use super::super::missing_dev_build_message;

        #[test]
        fn the_suggested_command_matches_the_device_platform() {
            let ios = missing_dev_build_message("fail.golem.teste", "iPhone 17", "ios");
            assert!(
                ios.contains("npx expo run:ios") && !ios.contains("run:android"),
                "an iOS device SHALL be told the iOS command, got: {ios}"
            );
            let android = missing_dev_build_message("fail.golem.teste", "Pixel 8 Pro", "android");
            assert!(
                android.contains("npx expo run:android") && !android.contains("run:ios"),
                "an Android device SHALL be told the Android command, got: {android}"
            );
        }

        #[test]
        fn the_message_names_the_flag_the_user_typed() {
            let m = missing_dev_build_message("fail.golem.teste", "iPhone 17", "ios");
            assert!(m.contains("--dev"), "got: {m}");
            // `--dev` implies --no-build internally; pointing someone at a
            // flag they never passed is a dead end.
            assert!(!m.contains("--no-build"), "got: {m}");
            assert!(
                m.contains("fail.golem.teste") && m.contains("iPhone 17"),
                "got: {m}"
            );
        }
    }

    // --- install_env interpolation (A1) ----------------------------------
    mod install_env {
        use super::super::resolve_install_env;

        #[test]
        fn interpolates_cli_var() {
            let raw = vec![("SANDBOX_ID".to_string(), "${sandbox_id}".to_string())];
            let cli = vec![("sandbox_id".to_string(), "12345".to_string())];
            let out = resolve_install_env(&raw, &cli, "ios", "udid-1", "app")
                .expect("SHALL resolve from --var");
            assert_eq!(out, vec![("SANDBOX_ID".to_string(), "12345".to_string())]);
        }

        #[test]
        fn interpolates_builtins() {
            let raw = vec![("TARGET".to_string(), "${_platform}:${_udid}".to_string())];
            let out = resolve_install_env(&raw, &[], "android", "emulator-5554", "app")
                .expect("SHALL resolve builtins");
            assert_eq!(
                out,
                vec![("TARGET".to_string(), "android:emulator-5554".to_string())]
            );
        }

        #[test]
        fn static_value_passes_through() {
            let raw = vec![("APP_ENV".to_string(), "staging".to_string())];
            let out = resolve_install_env(&raw, &[], "ios", "udid-1", "app")
                .expect("SHALL pass a literal through");
            assert_eq!(out, vec![("APP_ENV".to_string(), "staging".to_string())]);
        }

        #[test]
        fn empty_is_empty() {
            let out = resolve_install_env(&[], &[], "ios", "udid-1", "app").expect("SHALL be ok");
            assert!(out.is_empty());
        }

        #[test]
        fn undefined_var_errors_loudly() {
            let raw = vec![("SANDBOX_ID".to_string(), "${sandbox_id}".to_string())];
            let err = resolve_install_env(&raw, &[], "ios", "udid-1", "app")
                .expect_err("undefined var SHALL error, not interpolate to empty");
            let msg = format!("{err}");
            assert!(
                msg.contains("SANDBOX_ID") && msg.contains("install time"),
                "error SHALL name the key and the install-time constraint, got: {msg}"
            );
        }

        #[test]
        fn runtime_scoped_ref_errors() {
            // A device/each-scoped var doesn't exist at install time — must
            // fail loudly rather than build the wrong artifact.
            let raw = vec![("ROW".to_string(), "${_each.id}".to_string())];
            let err = resolve_install_env(&raw, &[], "ios", "udid-1", "app")
                .expect_err("runtime-scoped ref SHALL error at install time");
            assert!(format!("{err}").contains("ROW"));
        }
    }

    // --- Device recovery orchestration (hermetic via the command seam) ----
    // start_paused advances the reboot/wait timeouts instantly.
    mod recovery {
        use super::super::{
            reboot_android_device, reboot_ios_device, wait_for_android_package_service,
            wait_for_install_readiness, wait_for_ios_installd,
        };
        use golem_common::command::{set_test_runner, Canned, FakeCommandRunner};
        use golem_devices::DeviceInfo;
        use std::sync::Arc;

        #[tokio::test(start_paused = true)]
        async fn reboot_android_succeeds_once_boot_completed_and_package_ready() {
            let fake = Arc::new(FakeCommandRunner::new());
            fake.expect(
                &["adb", "-s", "emulator-5554", "reboot"],
                Canned::ok_stdout(""),
            );
            let getprop = [
                "adb",
                "-s",
                "emulator-5554",
                "shell",
                "getprop",
                "sys.boot_completed",
            ];
            fake.expect(&getprop, Canned::ok_stdout("0\n"));
            fake.expect(&getprop, Canned::ok_stdout("1\n"));
            // Post-reboot validation: reboot now gates on the package
            // service being bound (not a blind sleep) before returning.
            // getprop's last response repeats, so the probe's boot check
            // sees "1"; the pm query must answer cleanly.
            fake.expect(
                &[
                    "adb",
                    "-s",
                    "emulator-5554",
                    "shell",
                    "pm",
                    "list",
                    "packages",
                    "-f",
                    "android",
                ],
                Canned::ok_stdout("package:/system/framework/framework-res.apk=android\n"),
            );
            let _g = set_test_runner(fake);

            reboot_android_device("emulator-5554")
                .await
                .expect("reboot SHALL succeed once boot_completed=1 and package service is bound");
        }

        #[tokio::test(start_paused = true)]
        async fn reboot_android_times_out_if_never_boots() {
            let fake = Arc::new(FakeCommandRunner::new());
            fake.expect(
                &["adb", "-s", "emulator-5554", "reboot"],
                Canned::ok_stdout(""),
            );
            // getprop never flips to "1" — the last response repeats forever.
            fake.expect(
                &[
                    "adb",
                    "-s",
                    "emulator-5554",
                    "shell",
                    "getprop",
                    "sys.boot_completed",
                ],
                Canned::ok_stdout("0\n"),
            );
            let _g = set_test_runner(fake);

            let err = reboot_android_device("emulator-5554")
                .await
                .expect_err("a device that never boots SHALL time out");
            assert!(
                format!("{err:#}").contains("reboot timeout"),
                "got: {err:#}"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn reboot_android_fast_fails_on_disconnected_device() {
            // Graceful loss: a gone device makes `adb reboot` exit non-zero
            // immediately. reboot SHALL bail without ever polling getprop
            // (no getprop expectation is registered — a poll would panic on
            // the unexpected command in the fake runner).
            let fake = Arc::new(FakeCommandRunner::new());
            fake.expect(
                &["adb", "-s", "emulator-5554", "reboot"],
                Canned::exit(1, "", "error: device 'emulator-5554' not found"),
            );
            let _g = set_test_runner(fake.clone());

            let err = reboot_android_device("emulator-5554")
                .await
                .expect_err("a disconnected device SHALL fast-fail, not poll");
            assert!(
                format!("{err:#}").contains("device disconnected"),
                "got: {err:#}"
            );
            assert_eq!(
                fake.recorded().len(),
                1,
                "SHALL bail after the reboot command, never reaching getprop"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn reboot_ios_shuts_down_boots_and_confirms_bootstatus() {
            let fake = Arc::new(FakeCommandRunner::new());
            fake.expect(
                &["xcrun", "simctl", "shutdown", "SIM"],
                Canned::ok_stdout(""),
            );
            fake.expect(&["xcrun", "simctl", "boot", "SIM"], Canned::ok_stdout(""));
            fake.expect(
                &["xcrun", "simctl", "bootstatus", "SIM", "-b"],
                Canned::ok_stdout(""),
            );
            fake.expect(
                &["xcrun", "simctl", "listapps", "SIM"],
                Canned::ok_stdout("{ }\n"),
            );
            let _g = set_test_runner(fake.clone());

            reboot_ios_device("SIM")
                .await
                .expect("ios reboot SHALL succeed");
            assert_eq!(
                fake.recorded().len(),
                4,
                "SHALL run shutdown, boot, bootstatus, then gate on installd \
                 before the grace sleep"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn reboot_ios_bootstatus_failure_errors() {
            let fake = Arc::new(FakeCommandRunner::new());
            fake.expect(
                &["xcrun", "simctl", "shutdown", "SIM"],
                Canned::ok_stdout(""),
            );
            fake.expect(&["xcrun", "simctl", "boot", "SIM"], Canned::ok_stdout(""));
            fake.expect(
                &["xcrun", "simctl", "bootstatus", "SIM", "-b"],
                Canned::exit(1, "", "bootstatus failed"),
            );
            let _g = set_test_runner(fake);

            let err = reboot_ios_device("SIM")
                .await
                .expect_err("a failing bootstatus SHALL surface as an error");
            assert!(
                format!("{err:#}").contains("bootstatus failed"),
                "got: {err:#}"
            );
        }

        // ── wait_for_install_readiness — platform dispatch ──────────
        // The probes themselves are covered below; these cover the wiring.
        // Without them, pointing the iOS arm at `Ok(())` leaves the whole
        // suite green while no iOS device is ever probed.

        fn dev(platform: golem_devices::Platform, udid: &str) -> DeviceInfo {
            DeviceInfo {
                udid: udid.to_string(),
                platform,
                ..super::device(
                    "probe-target",
                    platform,
                    golem_devices::DeviceType::Phone,
                    26,
                )
            }
        }

        #[tokio::test(start_paused = true)]
        async fn readiness_probes_installd_on_ios() {
            let fake = Arc::new(FakeCommandRunner::new());
            fake.expect(
                &["xcrun", "simctl", "listapps", "SIM"],
                Canned::ok_stdout("{ }\n"),
            );
            let _g = set_test_runner(fake.clone());

            wait_for_install_readiness(&dev(golem_devices::Platform::Ios, "SIM"))
                .await
                .expect("ios readiness SHALL succeed when listapps answers");
            assert_eq!(
                fake.recorded(),
                vec![vec![
                    "xcrun".to_string(),
                    "simctl".into(),
                    "listapps".into(),
                    "SIM".into()
                ]],
                "an iOS device SHALL be gated on installd, not waved through"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn readiness_probes_the_package_service_on_android() {
            let fake = Arc::new(FakeCommandRunner::new());
            fake.expect(
                &[
                    "adb",
                    "-s",
                    "emulator-5554",
                    "shell",
                    "getprop",
                    "sys.boot_completed",
                ],
                Canned::ok_stdout("1\n"),
            );
            fake.expect(
                &[
                    "adb",
                    "-s",
                    "emulator-5554",
                    "shell",
                    "pm",
                    "list",
                    "packages",
                    "-f",
                    "android",
                ],
                Canned::ok_stdout("package:/system/framework/framework-res.apk=android\n"),
            );
            let _g = set_test_runner(fake.clone());

            wait_for_install_readiness(&dev(golem_devices::Platform::Android, "emulator-5554"))
                .await
                .expect("android readiness SHALL succeed when pm answers");
            assert!(
                fake.recorded().iter().all(|c| c[0] == "adb"),
                "an Android device SHALL take the adb path, never simctl: {:?}",
                fake.recorded()
            );
        }

        // ── wait_for_ios_installd ───────────────────────────────────
        // `simctl listapps` stands in for `simctl install`: same service,
        // a fraction of the cost. Virtual time (`start_paused`) means the
        // 500ms polls and the 30s cap cost nothing to exercise.

        #[tokio::test(start_paused = true)]
        async fn installd_ready_on_the_first_clean_listapps() {
            let fake = Arc::new(FakeCommandRunner::new());
            fake.expect(
                &["xcrun", "simctl", "listapps", "SIM"],
                Canned::ok_stdout("{ }\n"),
            );
            let _g = set_test_runner(fake.clone());

            wait_for_ios_installd("SIM")
                .await
                .expect("installd SHALL be ready when listapps answers cleanly");
            assert_eq!(
                fake.call_count(),
                1,
                "a ready sim SHALL cost exactly one probe, not a grace sleep"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn installd_retries_past_the_mach_308_blip() {
            let fake = Arc::new(FakeCommandRunner::new());
            // The blip, then a settled installd — the sequence the whole
            // change exists to absorb.
            fake.expect(
                &["xcrun", "simctl", "listapps", "SIM"],
                Canned::exit(1, "", "Mach error -308 - (ipc/mig) server died"),
            );
            fake.expect(
                &["xcrun", "simctl", "listapps", "SIM"],
                Canned::ok_stdout("{ }\n"),
            );
            let _g = set_test_runner(fake.clone());

            wait_for_ios_installd("SIM")
                .await
                .expect("a -308 blip SHALL be waited out, not surfaced");
            assert_eq!(
                fake.call_count(),
                2,
                "SHALL re-probe after the blip rather than accepting it"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn installd_rejects_a_zero_exit_that_names_the_blip() {
            let fake = Arc::new(FakeCommandRunner::new());
            // Exit 0 with -308 on stderr — the Android probe gates on the
            // same shape, because a command can report success while
            // naming the very transient that breaks the next install.
            fake.expect(
                &["xcrun", "simctl", "listapps", "SIM"],
                Canned::exit(0, "", "domain=NSMachErrorDomain, code=-308"),
            );
            let _g = set_test_runner(fake);

            let err = wait_for_ios_installd("SIM")
                .await
                .expect_err("a zero exit naming -308 SHALL NOT count as ready");
            assert!(format!("{err:#}").contains("installd"), "got: {err:#}");
        }

        #[tokio::test(start_paused = true)]
        async fn installd_times_out_when_listapps_never_answers() {
            let fake = Arc::new(FakeCommandRunner::new());
            fake.expect(
                &["xcrun", "simctl", "listapps", "SIM"],
                Canned::exit(149, "", "Bad or unknown session"),
            );
            let _g = set_test_runner(fake);

            let err = wait_for_ios_installd("SIM")
                .await
                .expect_err("a wedged sim SHALL time out rather than block forever");
            assert!(format!("{err:#}").contains("within 30s"), "got: {err:#}");
        }

        #[tokio::test(start_paused = true)]
        async fn package_service_ready_when_booted_and_pm_responds() {
            let fake = Arc::new(FakeCommandRunner::new());
            fake.expect(
                &[
                    "adb",
                    "-s",
                    "emulator-5554",
                    "shell",
                    "getprop",
                    "sys.boot_completed",
                ],
                Canned::ok_stdout("1\n"),
            );
            fake.expect(
                &[
                    "adb",
                    "-s",
                    "emulator-5554",
                    "shell",
                    "pm",
                    "list",
                    "packages",
                    "-f",
                    "android",
                ],
                Canned::ok_stdout("package:/system/framework/framework-res.apk=android\n"),
            );
            let _g = set_test_runner(fake);

            wait_for_android_package_service("emulator-5554")
                .await
                .expect("package service SHALL be ready when pm responds cleanly");
        }

        #[tokio::test(start_paused = true)]
        async fn package_service_times_out_when_service_unbound() {
            let fake = Arc::new(FakeCommandRunner::new());
            fake.expect(
                &[
                    "adb",
                    "-s",
                    "emulator-5554",
                    "shell",
                    "getprop",
                    "sys.boot_completed",
                ],
                Canned::ok_stdout("1\n"),
            );
            // pm reports the service isn't bound yet — the poisoning string.
            fake.expect(
                &[
                    "adb",
                    "-s",
                    "emulator-5554",
                    "shell",
                    "pm",
                    "list",
                    "packages",
                    "-f",
                    "android",
                ],
                Canned::exit(1, "", "Can't find service: package"),
            );
            let _g = set_test_runner(fake);

            let err = wait_for_android_package_service("emulator-5554")
                .await
                .expect_err(
                    "an unbound package service SHALL time out rather than poison the cache",
                );
            assert!(format!("{err:#}").contains("not ready"), "got: {err:#}");
        }
    }

    fn repeat_run(index: u32, duration_ms: u64) -> FlowReport {
        let mut r = passing_flow("f");
        r.device_name = Some("iPhone 17".into());
        r.repeat = Some(golem_events::RepeatContext { index, total: 2 });
        r.duration_ms = duration_ms;
        r
    }

    #[test]
    fn each_repeat_takes_its_own_runs_steps() {
        let accumulated = vec![repeat_run(0, 9168), repeat_run(1, 8412)];
        for (index, duration) in [(0, 9168), (1, 8412)] {
            let found = accumulated_run(&accumulated, &repeat_run(index, 0))
                .expect("the accumulator SHALL have this run");
            assert_eq!(
                found.duration_ms, duration,
                "repeat {index} SHALL take its own run's data, not the first run's"
            );
        }
    }

    #[test]
    fn a_merged_run_keeps_a_failed_steps_screenshot_and_tree() {
        let mut accumulated = passing_flow("f");
        accumulated.step_results = vec![golem_report::StepReport {
            skip_reason: None,
            global_step_index: 2,
            block_name: "main".into(),
            block_iteration: 0,
            step_index_in_block: 1,
            action: "tap".into(),
            target: "on_text \"Nope\"".into(),
            outcome: golem_report::StepOutcome::Failed {
                message: "No element found".into(),
                code: golem_events::FailureCode::Uncoded,
            },
            duration_ms: 3000,
            retry_count: 0,
            screenshot_path: Some("screenshots/2_main_0_1_error.png".into()),
            tree_path: Some("screenshots/2_main_0_1_error_tree.json".into()),
            substeps: Vec::new(),
            tree_stats: golem_events::TreeStats::default(),
            started_at: None,
            finished_at: None,
        }];
        let mut report = passing_flow("f");
        report.step_results.clear();
        merge_accumulated_run(&mut report, &accumulated);
        let step = &report.step_results[0];
        assert_eq!(
            step.screenshot_path.as_deref(),
            Some("screenshots/2_main_0_1_error.png")
        );
        assert_eq!(
            step.tree_path.as_deref(),
            Some("screenshots/2_main_0_1_error_tree.json"),
            "the report the outputs render SHALL name the failure's tree too"
        );
    }

    #[test]
    fn a_single_run_matches_without_a_repeat_index() {
        let mut single = passing_flow("f");
        single.device_name = Some("iPhone 17".into());
        assert!(accumulated_run(std::slice::from_ref(&single), &single).is_some());
        let mut other_device = single.clone();
        other_device.device_name = Some("Pixel 7a".into());
        assert!(accumulated_run(&[other_device], &single).is_none());
    }

    /// Helper to create a passing FlowReport with the given name.
    fn passing_flow(name: &str) -> FlowReport {
        FlowReport {
            flow_name: name.to_string(),
            success: true,
            step_results: Vec::new(),
            warnings: Vec::new(),
            duration_ms: 0,
            seed: None,
            screenshot_path: None,
            device_name: None,
            os_major: None,
            perf_snapshots: vec![],
            skipped_reason: None,
            covered_axes: Vec::new(),
            recordings: Vec::new(),
            branches: Vec::new(),
            repeat: None,
            started_at: None,
            finished_at: None,
            first_failure_code: None,
            flow_path: None,
            rerun_command: None,
            error: None,
            a11y_audits: vec![],
        }
    }

    /// Helper to create a failing FlowReport with the given name.
    fn failing_flow(name: &str) -> FlowReport {
        FlowReport {
            flow_name: name.to_string(),
            success: false,
            step_results: Vec::new(),
            warnings: Vec::new(),
            duration_ms: 0,
            seed: None,
            screenshot_path: None,
            device_name: None,
            os_major: None,
            perf_snapshots: vec![],
            skipped_reason: None,
            covered_axes: Vec::new(),
            recordings: Vec::new(),
            branches: Vec::new(),
            repeat: None,
            started_at: None,
            finished_at: None,
            first_failure_code: Some(golem_events::FailureCode::Uncoded),
            flow_path: None,
            rerun_command: None,
            error: None,
            a11y_audits: vec![],
        }
    }

    // ---------------------------------------------------------------
    // 1. SuiteConfig defaults are correct
    // ---------------------------------------------------------------
    #[test]
    fn suite_config_defaults() {
        let config = SuiteConfig::default();
        assert!(!config.no_teardown);
        assert!(!config.keep_devices);
        assert!(config.seed.is_none());
        assert!(!config.no_perf);
        assert!(!config.rebuild);
        assert!(!config.no_build);
    }

    // ---------------------------------------------------------------
    // is_transient_install_error — classifier for retry-on-transient
    // ---------------------------------------------------------------

    #[test]
    fn transient_classifier_matches_mach_308_text() {
        let err = "install script exited 204 for app-b on UDID:\n\
                   building GolemTestB (Debug) for UDID...\n\
                   installing ./build/...GolemTestB.app on UDID...\n\
                   An error was encountered processing the command \
                   (domain=NSMachErrorDomain, code=-308):\n\
                   The operation couldn’t be completed. (Mach error -308 \
                   - (ipc/mig) server died)";
        assert!(
            is_transient_install_error(err),
            "Mach -308 stderr SHALL be classified transient"
        );
    }

    #[test]
    fn transient_classifier_matches_adb_device_offline() {
        let err = "install script exited 1: error: device offline";
        assert!(is_transient_install_error(err));
    }

    #[test]
    fn transient_classifier_matches_android_package_service_race() {
        // `adb install` hits `package` before system_server has it
        // registered, on emulators where adb returns `device` state
        // a moment before the framework's services are up.
        let err = "install script exited 1: \
                   adb: failed to install app.apk: cmd: Can't find service: package";
        assert!(
            is_transient_install_error(err),
            "Android package-service boot race SHALL be classified transient"
        );
    }

    #[test]
    fn transient_classifier_rejects_genuine_failures() {
        // Compile errors, signing failures, missing schemes, etc. SHALL
        // NOT trigger a retry — they're real and would just waste 3s.
        assert!(!is_transient_install_error("error: scheme not found"));
        assert!(!is_transient_install_error("error: code signing required"));
        assert!(!is_transient_install_error(
            "xcodebuild: error: nothing to build"
        ));
        assert!(!is_transient_install_error(""));
    }

    // ---------------------------------------------------------------
    // 2. suite_stats counts passed flows
    // ---------------------------------------------------------------
    #[test]
    fn suite_stats_counts_passed() {
        let report = SuiteReport {
            flows: vec![passing_flow("a"), passing_flow("b"), passing_flow("c")],
            installs: Vec::new(),
            total_duration_ms: 100,
            started_at: None,
            finished_at: None,
        };
        let stats = suite_stats(&report);
        assert_eq!(stats.passed, 3);
    }

    // ---------------------------------------------------------------
    // 3. suite_stats counts failed flows
    // ---------------------------------------------------------------
    #[test]
    fn suite_stats_counts_failed() {
        let report = SuiteReport {
            flows: vec![failing_flow("a"), failing_flow("b")],
            installs: Vec::new(),
            total_duration_ms: 100,
            started_at: None,
            finished_at: None,
        };
        let stats = suite_stats(&report);
        assert_eq!(stats.failed, 2);
    }

    // ---------------------------------------------------------------
    // 4. suite_stats with mixed results
    // ---------------------------------------------------------------
    #[test]
    fn suite_stats_mixed_results() {
        let report = SuiteReport {
            flows: vec![
                passing_flow("a"),
                failing_flow("b"),
                passing_flow("c"),
                failing_flow("d"),
                passing_flow("e"),
            ],
            installs: Vec::new(),
            total_duration_ms: 500,
            started_at: None,
            finished_at: None,
        };
        let stats = suite_stats(&report);
        assert_eq!(stats.total, 5);
        assert_eq!(stats.passed, 3);
        assert_eq!(stats.failed, 2);
    }

    // ---------------------------------------------------------------
    // 5. Empty suite produces empty report
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn empty_suite_produces_empty_report() {
        let mut runner = SuiteRunner::new(SuiteConfig::default());
        let report = runner.run_suite(&[]).await.expect("run_suite");
        assert!(report.flows.is_empty());
    }

    // ---------------------------------------------------------------
    // 6. run_suite returns correct number of flow reports
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn run_suite_returns_correct_count() {
        let mut runner = SuiteRunner::new(SuiteConfig::default());
        let paths = vec![
            PathBuf::from("login.test.toml"),
            PathBuf::from("checkout.test.toml"),
            PathBuf::from("signup.test.toml"),
        ];
        let report = runner.run_suite(&paths).await.expect("run_suite");
        assert_eq!(report.flows.len(), 3);
    }

    // ---------------------------------------------------------------
    // 7. Suite duration is tracked
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn suite_duration_is_tracked() {
        let mut runner = SuiteRunner::new(SuiteConfig::default());
        let paths = vec![PathBuf::from("a.test.toml")];
        let report = runner.run_suite(&paths).await.expect("run_suite");
        // The suite ran and produced a report for the requested flow.
        assert_eq!(report.flows.len(), 1);
        // `total_duration_ms` is wall-clock — assert only a generous sanity
        // ceiling, never a tight bound. run_suite does real setup (plan +
        // registration server), so under parallel test load this can take
        // well over a second; a tight ceiling flakes (observed at ~1.8s).
        assert!(report.total_duration_ms < 600_000);
    }

    // ---------------------------------------------------------------
    // 8. Seed is propagated to flow reports
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn seed_propagated_to_flow_reports() {
        let config = SuiteConfig {
            seed: Some(42),
            ..SuiteConfig::default()
        };
        let mut runner = SuiteRunner::new(config);
        let paths = vec![PathBuf::from("a.test.toml"), PathBuf::from("b.test.toml")];
        let report = runner.run_suite(&paths).await.expect("run_suite");
        for flow in &report.flows {
            assert_eq!(flow.seed, Some(42));
        }
    }

    // ---------------------------------------------------------------
    // 9. SuiteStats with all passing
    // ---------------------------------------------------------------
    #[test]
    fn suite_stats_all_passing() {
        let report = SuiteReport {
            flows: vec![
                passing_flow("a"),
                passing_flow("b"),
                passing_flow("c"),
                passing_flow("d"),
            ],
            installs: Vec::new(),
            total_duration_ms: 200,
            started_at: None,
            finished_at: None,
        };
        let stats = suite_stats(&report);
        assert_eq!(stats.total, 4);
        assert_eq!(stats.passed, 4);
        assert_eq!(stats.failed, 0);
    }

    // ---------------------------------------------------------------
    // 10. SuiteStats with all failing
    // ---------------------------------------------------------------
    #[test]
    fn suite_stats_all_failing() {
        let report = SuiteReport {
            flows: vec![failing_flow("a"), failing_flow("b"), failing_flow("c")],
            installs: Vec::new(),
            total_duration_ms: 300,
            started_at: None,
            finished_at: None,
        };
        let stats = suite_stats(&report);
        assert_eq!(stats.total, 3);
        assert_eq!(stats.passed, 0);
        assert_eq!(stats.failed, 3);
    }

    // ---------------------------------------------------------------
    // 11. Flow names are extracted from file paths
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn flow_names_extracted_from_paths() {
        let mut runner = SuiteRunner::new(SuiteConfig::default());
        let paths = vec![
            PathBuf::from("flows/auth/login.test.toml"),
            PathBuf::from("checkout.test.toml"),
        ];
        let report = runner.run_suite(&paths).await.expect("run_suite");
        assert_eq!(report.flows[0].flow_name, "login.test");
        assert_eq!(report.flows[1].flow_name, "checkout.test");
    }

    // ---------------------------------------------------------------
    // 12. Empty suite stats
    // ---------------------------------------------------------------
    #[test]
    fn suite_stats_empty_suite() {
        let report = SuiteReport {
            flows: Vec::new(),
            installs: Vec::new(),
            total_duration_ms: 0,
            started_at: None,
            finished_at: None,
        };
        let stats = suite_stats(&report);
        assert_eq!(stats.total, 0);
        assert_eq!(stats.passed, 0);
        assert_eq!(stats.failed, 0);
    }

    // Parser + mixin expansion are covered by
    // `crate::plan::tests` (parse_one path) and
    // `golem_parser::mixin` unit tests — no need to re-test at this layer.

    // ---------------------------------------------------------------
    // 13. Missing flow file surfaces as a failed FlowReport
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn suite_reports_missing_flow_as_failed() {
        let mut runner = SuiteRunner::new(SuiteConfig::default());
        let path = PathBuf::from("nonexistent_flow.test.toml");
        let report = runner.run_suite(&[path]).await.expect("run_suite");

        assert_eq!(
            report.flows.len(),
            1,
            "missing file SHALL produce exactly one flow report",
        );
        assert!(!report.flows[0].success, "report SHALL indicate failure");
        assert!(
            report.flows[0].error.is_some(),
            "error SHALL carry the parse error",
        );
        assert!(
            report.flows[0].warnings.is_empty(),
            "the parse error SHALL not be filed as a warning",
        );
    }

    // ---------------------------------------------------------------
    // 14. Invalid TOML surfaces as a failed FlowReport
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn suite_reports_invalid_toml_as_failed() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let flow_path = tmp.path().join("bad.test.toml");
        std::fs::write(&flow_path, "this is not [[[valid toml").expect("write bad flow");

        let mut runner = SuiteRunner::new(SuiteConfig::default());
        let report = runner.run_suite(&[flow_path]).await.expect("run_suite");

        assert_eq!(
            report.flows.len(),
            1,
            "invalid TOML SHALL produce exactly one flow report",
        );
        assert!(!report.flows[0].success, "report SHALL indicate failure");
        assert!(
            report.flows[0].error.is_some(),
            "error SHALL carry the parse error",
        );
        assert!(
            report.flows[0].warnings.is_empty(),
            "the parse error SHALL not be filed as a warning",
        );
    }

    #[tokio::test]
    async fn with_resource_manager_shares_install_cache_across_runners() {
        use golem_runner::installer::{InstallCache, InstallOutcome};
        // Simulates how `OrchestratorServer` passes one cache into every
        // `handle_submit` call — prior submit's Succeeded entries must be
        // visible to the next runner's view.
        let rm = std::sync::Arc::new(golem_devices::resource_manager::ResourceManager::new(
            golem_devices::concurrency::ConcurrencyConfig::default(),
        ));
        let shared = InstallCache::new();
        let r1 =
            SuiteRunner::with_resource_manager(SuiteConfig::default(), rm.clone(), shared.clone());
        let r2 =
            SuiteRunner::with_resource_manager(SuiteConfig::default(), rm.clone(), shared.clone());

        r1.install_cache
            .set(("udid-x".into(), "com.y".into()), InstallOutcome::Succeeded)
            .await;

        let seen = r2
            .install_cache
            .get(&("udid-x".into(), "com.y".into()))
            .await;
        assert!(
            matches!(seen, Some(InstallOutcome::Succeeded)),
            "an entry written via runner1 SHALL be visible on runner2 sharing the same InstallCache",
        );
    }

    // ---------------------------------------------------------------
    // 15. Mixed good + bad paths: JIT scheduler emits one report per path
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn suite_mixes_parse_failures_with_unresolvable_flows() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let bad = tmp.path().join("bad.test.toml");
        std::fs::write(&bad, "broken [[[").expect("write bad");
        let missing = tmp.path().join("missing.test.toml");

        let mut runner = SuiteRunner::new(SuiteConfig::default());
        let report = runner
            .run_suite(&[bad, missing])
            .await
            .expect("run_suite SHALL succeed even when every flow fails to parse");
        assert_eq!(
            report.flows.len(),
            2,
            "one failed FlowReport per bad path SHALL appear in the suite report",
        );
        for flow in &report.flows {
            assert!(!flow.success);
        }
    }

    use golem_devices::concurrency::ResourceSnapshot;

    #[test]
    fn format_free_space_mib_uses_gib_above_one() {
        let (s, low) = format_free_space_mib(85 * 1024, HOST_LOW_FREE_MIB);
        assert_eq!(s, "85.0GiB");
        assert!(!low);
    }

    #[test]
    fn format_free_space_mib_uses_mib_below_one_gib() {
        let (s, low) = format_free_space_mib(300, DEVICE_LOW_FREE_MIB);
        assert_eq!(s, "300MiB");
        assert!(low, "300MiB SHALL trip the 500MiB device threshold");
    }

    #[test]
    fn format_free_space_mib_flags_low_host_below_10gib() {
        let (s, low) = format_free_space_mib(3 * 1024, HOST_LOW_FREE_MIB);
        assert_eq!(s, "3.0GiB");
        assert!(low, "3GiB SHALL trip the 10GiB host threshold");
    }

    #[test]
    fn format_disk_summary_empty_when_both_unknown() {
        let snap = ResourceSnapshot::default();
        assert_eq!(format_disk_summary(&snap), "");
    }

    #[test]
    fn format_disk_summary_includes_low_hint_when_either_low() {
        let snap = ResourceSnapshot {
            host_free_disk_mb: Some(3 * 1024),
            host_free_ram_mb: None,
            device_free_disk_mb: Some(2 * 1024),
        };
        let s = format_disk_summary(&snap);
        assert!(s.contains("host=3.0GiB LOW"), "got: {s}");
        assert!(s.contains("device=2.0GiB"), "got: {s}");
        assert!(s.contains("low disk may be contributing"), "got: {s}");
    }

    #[test]
    fn format_disk_summary_no_hint_when_all_healthy() {
        let snap = ResourceSnapshot {
            host_free_disk_mb: Some(85 * 1024),
            host_free_ram_mb: None,
            device_free_disk_mb: Some(20 * 1024),
        };
        let s = format_disk_summary(&snap);
        assert!(s.contains("host=85.0GiB"), "got: {s}");
        assert!(!s.contains("LOW"), "got: {s}");
        assert!(!s.contains("low disk"), "got: {s}");
    }

    // ---------------------------------------------------------------
    // Shared builders for the pure-function tests below.
    // ---------------------------------------------------------------
    fn device(
        name: &str,
        platform: Platform,
        device_type: golem_devices::DeviceType,
        os_major: u32,
    ) -> DeviceInfo {
        DeviceInfo {
            name: name.to_string(),
            udid: format!("udid-{name}"),
            platform,
            device_type,
            os_major,
            os_version: format!("{os_major}.0"),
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

    // ---------------------------------------------------------------
    // prefer_virtual — shape preference inside the free pool
    //
    // Covers the `hardware`-absent default (issue #30): the slot now
    // matches a connected phone as readily as a simulator, so the picker
    // is the only thing standing between an unsuspecting flow and
    // somebody's real device.
    // ---------------------------------------------------------------
    fn phys(name: &str) -> DeviceInfo {
        DeviceInfo {
            physical: true,
            ..device(
                name,
                Platform::Android,
                golem_devices::DeviceType::Phone,
                34,
            )
        }
    }

    fn virt(name: &str) -> DeviceInfo {
        device(
            name,
            Platform::Android,
            golem_devices::DeviceType::Phone,
            34,
        )
    }

    #[test]
    fn a_free_virtual_device_wins_over_a_free_phone() {
        let (p, v) = (phys("pixel"), virt("emu"));
        let free = vec![&p, &v];
        let kept = prefer_virtual(&free);
        assert_eq!(
            kept.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
            vec!["emu"],
            "a free simulator SHALL exclude the phone from ranking entirely, \
             not merely outrank it"
        );
    }

    #[test]
    fn a_phone_is_used_when_no_virtual_device_is_free() {
        let (a, b) = (phys("pixel"), phys("galaxy"));
        let free = vec![&a, &b];
        let kept = prefer_virtual(&free);
        assert_eq!(
            kept.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
            vec!["pixel", "galaxy"],
            "phys-only SHALL pass through untouched — preferring virtual must \
             not mean refusing hardware"
        );
    }

    #[test]
    fn an_all_virtual_pool_is_passed_through_in_order() {
        let (a, b) = (virt("emu-a"), virt("emu-b"));
        let free = vec![&a, &b];
        let kept = prefer_virtual(&free);
        assert_eq!(
            kept.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
            vec!["emu-a", "emu-b"],
            "order SHALL survive so install-cache ranking still breaks ties \
             by input order"
        );
    }

    fn empty_slot() -> DeviceSlot {
        DeviceSlot {
            platform: None,
            os_version: None,
            device_type: None,
            physical: None,
            name: None,
            playstore: None,
            accessibility_label: None,
            booted: None,
            apps: Vec::new(),
        }
    }

    fn group(boxes: Vec<DeviceSlot>, max_runs: Option<u32>) -> CoverageGroup {
        CoverageGroup {
            flow_idx: 0,
            strategy: golem_parser::CoverageStrategy::Smart,
            boxes,
            max_runs,
        }
    }

    /// Build a `DeviceConstraint` from a TOML fragment. Avoids naming the
    /// struct's many optional fields by hand and keeps tests resilient to
    /// field additions — only the keys under test are set.
    fn constraint(toml_src: &str) -> golem_parser::DeviceConstraint {
        toml::from_str(toml_src).expect("constraint TOML SHALL deserialize")
    }

    // ---------------------------------------------------------------
    // format_install_target — single-source target label
    // ---------------------------------------------------------------
    #[test]
    fn format_install_target_renders_name_platform_version_type() {
        let d = device(
            "iPhone 16e",
            Platform::Ios,
            golem_devices::DeviceType::Phone,
            18,
        );
        assert_eq!(
            format_install_target(&d, "ios"),
            "iPhone 16e (ios/v18/phone)",
            "install target SHALL be name (platform/vN/type)",
        );
    }

    #[test]
    fn format_install_target_uses_passed_platform_string_not_device_platform() {
        // The function takes an explicit platform_str so callers can pass a
        // pre-formatted value; it does NOT re-derive from device.platform.
        // 1. Device's real platform is Android; pass a DISAGREEING "ios"
        //    string so the two cannot coincide.
        let d = device(
            "Pixel 8",
            Platform::Android,
            golem_devices::DeviceType::Tablet,
            14,
        );
        let target = format_install_target(&d, "ios");
        // 2. Label SHALL reflect the passed string, proving device.platform
        //    (which would yield "android") is ignored.
        assert_eq!(
            target, "Pixel 8 (ios/v14/tablet)",
            "format_install_target SHALL use the passed platform_str, not device.platform",
        );
        assert!(
            !target.contains("android"),
            "label SHALL NOT re-derive platform from the Android device",
        );
    }

    // ---------------------------------------------------------------
    // device_covered_axes — [platform, vN, device_type]
    // ---------------------------------------------------------------
    #[test]
    fn device_covered_axes_lists_platform_version_type() {
        let d = device("iPad", Platform::Ios, golem_devices::DeviceType::Tablet, 26);
        assert_eq!(
            device_covered_axes(&d),
            vec!["ios".to_string(), "v26".to_string(), "tablet".to_string()],
        );
    }

    // ---------------------------------------------------------------
    // is_group_complete — stop-condition predicate
    // ---------------------------------------------------------------
    #[test]
    fn is_group_complete_true_when_run_cap_reached() {
        // max_runs = 1, one run done → complete regardless of ticks.
        let g = group(vec![empty_slot(), empty_slot()], Some(1));
        let progress = GroupProgress {
            ticked: Default::default(),
            runs: 1,
        };
        assert!(
            is_group_complete(&g, &progress),
            "run cap SHALL end the group"
        );
    }

    #[test]
    fn is_group_complete_false_when_runs_below_cap_and_boxes_unticked() {
        let g = group(vec![empty_slot(), empty_slot()], Some(2));
        let progress = GroupProgress {
            ticked: Default::default(),
            runs: 1,
        };
        assert!(!is_group_complete(&g, &progress));
    }

    #[test]
    fn is_group_complete_true_when_all_boxes_ticked() {
        // Smart group (max_runs = None): complete once every pool box ticked.
        let g = group(vec![empty_slot(), empty_slot()], None);
        let mut ticked = std::collections::HashSet::new();
        ticked.insert(0usize);
        ticked.insert(1usize);
        let progress = GroupProgress { ticked, runs: 1 };
        assert!(
            is_group_complete(&g, &progress),
            "all boxes ticked SHALL end the group"
        );
    }

    #[test]
    fn is_group_complete_false_when_some_boxes_unticked() {
        let g = group(vec![empty_slot(), empty_slot()], None);
        let mut ticked = std::collections::HashSet::new();
        ticked.insert(0usize);
        let progress = GroupProgress { ticked, runs: 1 };
        assert!(!is_group_complete(&g, &progress));
    }

    #[test]
    fn is_group_complete_false_for_empty_pool_with_no_cap() {
        // Defensive case from the docs: max_runs None + empty pool → never
        // complete (the !boxes.is_empty() guard blocks the tick branch).
        let g = group(Vec::new(), None);
        let progress = GroupProgress {
            ticked: Default::default(),
            runs: 99,
        };
        assert!(!is_group_complete(&g, &progress));
    }

    // ---------------------------------------------------------------
    // pool_ticks_for_device — bonus-coverage credit
    // ---------------------------------------------------------------
    #[test]
    fn pool_ticks_for_device_returns_matching_box_indices() {
        // Pool: [ios-phone, android-phone, ios (any type)]. An iOS phone
        // matches box 0 and the platform-only box 2, not the android box 1.
        let ios_phone = DeviceSlot {
            platform: Some(Platform::Ios),
            device_type: Some(golem_devices::DeviceType::Phone),
            ..empty_slot()
        };
        let android_phone = DeviceSlot {
            platform: Some(Platform::Android),
            device_type: Some(golem_devices::DeviceType::Phone),
            ..empty_slot()
        };
        let ios_any = DeviceSlot {
            platform: Some(Platform::Ios),
            ..empty_slot()
        };
        let g = group(vec![ios_phone, android_phone, ios_any], None);
        let d = device(
            "iPhone",
            Platform::Ios,
            golem_devices::DeviceType::Phone,
            18,
        );
        assert_eq!(
            pool_ticks_for_device(&d, &g),
            vec![0usize, 2usize],
            "device SHALL tick every pool box it satisfies",
        );
    }

    #[test]
    fn pool_ticks_for_device_empty_when_nothing_matches() {
        let android_box = DeviceSlot {
            platform: Some(Platform::Android),
            ..empty_slot()
        };
        let g = group(vec![android_box], None);
        let d = device(
            "iPhone",
            Platform::Ios,
            golem_devices::DeviceType::Phone,
            18,
        );
        assert!(pool_ticks_for_device(&d, &g).is_empty());
    }

    // ---------------------------------------------------------------
    // coverage_skip_report — synthetic SKIP report
    // ---------------------------------------------------------------
    #[test]
    fn coverage_skip_report_marks_success_with_skip_reason_and_axes() {
        let slot = DeviceSlot {
            platform: Some(Platform::Ios),
            device_type: Some(golem_devices::DeviceType::Phone),
            ..empty_slot()
        };
        let r = coverage_skip_report("login".to_string(), &[slot], Some(7), Instant::now());
        assert!(
            r.success,
            "skip report SHALL keep success=true so exit code stays 0"
        );
        assert_eq!(r.flow_name, "login");
        assert_eq!(r.seed, Some(7));
        assert_eq!(
            r.skipped_reason.as_deref(),
            Some("coverage group satisfied by peer run"),
        );
        // covered_axes is derived from shape_label's `/`-split of the slot.
        assert_eq!(r.covered_axes, vec!["ios".to_string(), "phone".to_string()]);
        assert_eq!(r.device_name.as_deref(), Some("ios/phone"));
        assert!(r.step_results.is_empty(), "no steps ran on a skipped run");
    }

    #[test]
    fn coverage_skip_report_handles_no_slots() {
        let r = coverage_skip_report("orphan".to_string(), &[], None, Instant::now());
        assert!(r.success);
        assert!(
            r.device_name.is_none(),
            "no slot SHALL yield no device_name"
        );
        assert!(r.covered_axes.is_empty());
    }

    // ---------------------------------------------------------------
    // device_matches_entry_constraints — install-matrix safety net
    // ---------------------------------------------------------------
    fn entry_with(constraints: Vec<golem_parser::DeviceConstraint>) -> InstallEntry {
        InstallEntry {
            platform: Platform::Ios,
            app_name: "app".to_string(),
            bundle_id: "com.x".to_string(),
            script_path: PathBuf::from("install.sh"),
            timeout_ms: 1000,
            device_constraints: constraints,
            install_env: Vec::new(),
        }
    }

    #[test]
    fn entry_constraints_empty_matches_any_device() {
        let d = device(
            "Pixel",
            Platform::Android,
            golem_devices::DeviceType::Phone,
            14,
        );
        assert!(device_matches_entry_constraints(
            &d,
            &entry_with(Vec::new())
        ));
    }

    #[test]
    fn entry_constraints_device_type_must_match() {
        let phone = entry_with(vec![constraint(r#"type = "phone""#)]);
        let tablet_dev = device("iPad", Platform::Ios, golem_devices::DeviceType::Tablet, 18);
        let phone_dev = device(
            "iPhone",
            Platform::Ios,
            golem_devices::DeviceType::Phone,
            18,
        );
        assert!(!device_matches_entry_constraints(&tablet_dev, &phone));
        assert!(device_matches_entry_constraints(&phone_dev, &phone));
    }

    #[test]
    fn entry_constraints_default_excludes_physical_devices() {
        // No `hardware` key = virtual-only. A physical device SHALL NOT match.
        let e = entry_with(vec![constraint(r#"type = "phone""#)]);
        let mut phys = device(
            "iPhone",
            Platform::Ios,
            golem_devices::DeviceType::Phone,
            18,
        );
        phys.physical = true;
        assert!(!device_matches_entry_constraints(&phys, &e));
    }

    #[test]
    fn entry_constraints_hardware_real_matches_physical() {
        let e = entry_with(vec![constraint(r#"hardware = "real""#)]);
        let mut phys = device(
            "iPhone",
            Platform::Ios,
            golem_devices::DeviceType::Phone,
            18,
        );
        phys.physical = true;
        let virt = device(
            "iPhone",
            Platform::Ios,
            golem_devices::DeviceType::Phone,
            18,
        );
        assert!(device_matches_entry_constraints(&phys, &e));
        assert!(
            !device_matches_entry_constraints(&virt, &e),
            "virtual SHALL NOT match hardware=real"
        );
    }

    #[test]
    fn entry_constraints_hardware_array_matches_either() {
        let e = entry_with(vec![constraint(r#"hardware = ["virtual", "real"]"#)]);
        let mut phys = device(
            "iPhone",
            Platform::Ios,
            golem_devices::DeviceType::Phone,
            18,
        );
        phys.physical = true;
        let virt = device(
            "iPhone",
            Platform::Ios,
            golem_devices::DeviceType::Phone,
            18,
        );
        assert!(device_matches_entry_constraints(&phys, &e));
        assert!(device_matches_entry_constraints(&virt, &e));
    }

    #[test]
    fn entry_constraints_name_must_match_exactly() {
        let e = entry_with(vec![constraint(r#"name = "Pixel 8""#)]);
        let pixel = device(
            "Pixel 8",
            Platform::Android,
            golem_devices::DeviceType::Phone,
            14,
        );
        let other = device(
            "Pixel 7a",
            Platform::Android,
            golem_devices::DeviceType::Phone,
            14,
        );
        assert!(device_matches_entry_constraints(&pixel, &e));
        assert!(!device_matches_entry_constraints(&other, &e));
    }

    #[test]
    fn entry_constraints_playstore_flag_must_match() {
        let e = entry_with(vec![constraint("playstore = true")]);
        let mut with_ps = device(
            "Pixel",
            Platform::Android,
            golem_devices::DeviceType::Phone,
            14,
        );
        with_ps.playstore = true;
        let without_ps = device(
            "Pixel",
            Platform::Android,
            golem_devices::DeviceType::Phone,
            14,
        );
        assert!(device_matches_entry_constraints(&with_ps, &e));
        assert!(!device_matches_entry_constraints(&without_ps, &e));
    }

    #[test]
    fn entry_constraints_any_of_multiple_matches() {
        // A device matches the entry if it matches ANY one constraint.
        let e = entry_with(vec![
            constraint(r#"name = "Other""#),
            constraint(r#"type = "phone""#),
        ]);
        let phone = device(
            "iPhone",
            Platform::Ios,
            golem_devices::DeviceType::Phone,
            18,
        );
        assert!(
            device_matches_entry_constraints(&phone, &e),
            "matching any single constraint SHALL admit the device"
        );
    }

    // ---------------------------------------------------------------
    // build_suite_planned_event — pre-formatted SuitePlanned payload
    // ---------------------------------------------------------------
    #[test]
    fn build_suite_planned_event_empty_parsed_yields_empty_lists() {
        let parsed = crate::ParsedSuite {
            flows: Vec::new(),
            flow_runs: Vec::new(),
            coverage_groups: Vec::new(),
            install_matrix: Vec::new(),
            device_availability: Vec::new(),
            parse_failures: Vec::new(),
            lint_warnings: Vec::new(),
        };
        match build_suite_planned_event(&parsed, 1) {
            golem_events::EventKind::SuitePlanned {
                flow_runs,
                install_entries,
                device_availability,
                ..
            } => {
                assert!(flow_runs.is_empty());
                assert!(install_entries.is_empty());
                assert!(device_availability.is_empty());
            }
            other => panic!("SHALL build a SuitePlanned event, got {other:?}"),
        }
    }

    #[test]
    fn a_plan_names_each_flow_and_repeat_as_its_flow_will_start_and_keeps_its_file() {
        let flow = golem_parser::parse_flow("[flow]\nname = \"Tap\"\n[[block]]\nname = \"b\"\n")
            .expect("flow");
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tap.test.toml");
        std::fs::write(&path, "[flow]\nname = \"Tap\"\n").expect("write");
        let run = |repeat_index| FlowRun {
            flow_idx: 0,
            slots: vec![empty_slot()],
            coverage_group: None,
            covers_boxes: Vec::new(),
            repeat_index,
        };
        let parsed = crate::ParsedSuite {
            flows: vec![crate::plan::ParsedFlow {
                path: path.clone(),
                flow,
            }],
            flow_runs: vec![run(0), run(1)],
            coverage_groups: Vec::new(),
            install_matrix: Vec::new(),
            device_availability: Vec::new(),
            parse_failures: Vec::new(),
            lint_warnings: Vec::new(),
        };
        let golem_events::EventKind::SuitePlanned { flows, .. } =
            build_suite_planned_event(&parsed, 2)
        else {
            panic!("SHALL build a SuitePlanned event");
        };
        let planned = |repeat| golem_events::PlannedFlow {
            name: "tap.test".into(),
            repeat,
        };
        assert_eq!(flows, vec![planned(Some(0)), planned(Some(1))]);

        let out = dir.path().join("out");
        keep_planned_flow_copies(&out, &parsed, 2);
        for n in [1, 2] {
            let copy = out
                .join(format!("run_{n}"))
                .join("tap_test")
                .join("flow.toml");
            assert_eq!(
                std::fs::read_to_string(&copy).expect("copy"),
                "[flow]\nname = \"Tap\"\n"
            );
        }
    }

    #[test]
    fn build_suite_planned_event_formats_install_entries() {
        let parsed = crate::ParsedSuite {
            flows: Vec::new(),
            flow_runs: Vec::new(),
            coverage_groups: Vec::new(),
            install_matrix: vec![InstallEntry {
                platform: Platform::Android,
                app_name: "MyApp".to_string(),
                bundle_id: "com.example.my.app".to_string(),
                script_path: PathBuf::from("i.sh"),
                timeout_ms: 1000,
                device_constraints: Vec::new(),
                install_env: Vec::new(),
            }],
            device_availability: vec!["ios/v26/phone: 1 booted".to_string()],
            parse_failures: Vec::new(),
            lint_warnings: Vec::new(),
        };
        match build_suite_planned_event(&parsed, 1) {
            golem_events::EventKind::SuitePlanned {
                install_entries,
                device_availability,
                ..
            } => {
                assert_eq!(
                    install_entries,
                    vec!["android MyApp → com.example.my.app".to_string()]
                );
                assert_eq!(
                    device_availability,
                    vec!["ios/v26/phone: 1 booted".to_string()]
                );
            }
            other => panic!("SHALL build a SuitePlanned event, got {other:?}"),
        }
    }

    // ---------------------------------------------------------------
    // anr_recovery_decision — pure ANR-recovery decision
    // ---------------------------------------------------------------

    // 1. A wedge already seen on the step recovers without probing.
    #[test]
    fn anr_recovery_wedge_already_seen_recovers_without_probe() {
        // hierarchy is None: the caller SHALL NOT probe when wedged.
        let (recover, reason) =
            anr_recovery_decision(Some(golem_events::FailureCode::DeviceCompanionWedged), None);
        assert!(recover, "SHALL recover when the step already saw a wedge");
        assert_eq!(reason, "companion wedged during step");
    }

    // 2. An ANR dialog detected in the fetched hierarchy recovers.
    #[test]
    fn anr_recovery_anr_dialog_detected_recovers() {
        let (recover, reason) = anr_recovery_decision(
            Some(golem_events::FailureCode::Uncoded),
            Some(HierarchyProbe::Fetched { anr_detected: true }),
        );
        assert!(recover, "SHALL recover when an ANR dialog is detected");
        assert_eq!(reason, "possible ANR (system dialog detected)");
    }

    // 3. A clean fetched hierarchy with no ANR does not recover.
    #[test]
    fn anr_recovery_clean_hierarchy_does_not_recover() {
        let (recover, reason) = anr_recovery_decision(
            Some(golem_events::FailureCode::Uncoded),
            Some(HierarchyProbe::Fetched {
                anr_detected: false,
            }),
        );
        assert!(
            !recover,
            "SHALL NOT recover when the hierarchy is clean of ANR signals"
        );
        assert_eq!(reason, "");
    }

    // 4. A hierarchy fetch error recovers — companion unresponsive.
    #[test]
    fn anr_recovery_fetch_error_recovers() {
        let (recover, reason) = anr_recovery_decision(
            Some(golem_events::FailureCode::Uncoded),
            Some(HierarchyProbe::FetchError),
        );
        assert!(
            recover,
            "SHALL recover when the hierarchy fetch errors at recovery time"
        );
        assert_eq!(reason, "companion unresponsive at recovery time");
    }

    // 5. The wedge code wins over the hierarchy probe even if a probe
    //    was somehow supplied (wedge check is first).
    #[test]
    fn anr_recovery_wedge_code_takes_priority_over_probe() {
        let (recover, reason) = anr_recovery_decision(
            Some(golem_events::FailureCode::DeviceCompanionWedged),
            Some(HierarchyProbe::Fetched {
                anr_detected: false,
            }),
        );
        assert!(recover, "SHALL recover on a wedge code regardless of probe");
        assert_eq!(reason, "companion wedged during step");
    }

    // 6. A non-wedge failure with no probe (None) does not recover —
    //    nothing signalled the need for a reboot.
    #[test]
    fn anr_recovery_non_wedge_without_probe_does_not_recover() {
        let (recover, reason) =
            anr_recovery_decision(Some(golem_events::FailureCode::Uncoded), None);
        assert!(
            !recover,
            "SHALL NOT recover for a non-wedge failure with no probe result"
        );
        assert_eq!(reason, "");
    }

    // ---------------------------------------------------------------
    // code_warrants_recovery — gate the probe on failure-code domain
    // ---------------------------------------------------------------

    // 7. Flow-logic failures don't warrant recovery — a reboot can't fix
    //    a missing element / assertion mismatch / app-timeout, and the
    //    probe after such a failure is the spurious-reboot source.
    #[test]
    fn recovery_gate_skips_flow_logic_failures() {
        use golem_events::FailureCode::*;
        for code in [
            FlowElementNotFound,     // EF404
            FlowElementOffscreen,    // EF405
            FlowStepTimeout,         // EF408
            FlowUnexpectedlyPresent, // EF409
            FlowAssertionMismatch,   // EF412
            FlowExplicitFail,        // EF400
            FlowMaxRuntime,          // EF504
            FlowMaxSteps,            // EF508
            FlowMaxIterations,       // EF509
        ] {
            assert!(
                !code_warrants_recovery(Some(code)),
                "{code:?} is flow-logic and SHALL NOT trigger recovery"
            );
        }
    }

    // 8. App-install / parse failures don't warrant recovery either.
    #[test]
    fn recovery_gate_skips_app_and_parse_failures() {
        use golem_events::FailureCode::*;
        assert!(!code_warrants_recovery(Some(AppInstallFailed)));
        assert!(!code_warrants_recovery(Some(AppLifecycleFailed)));
        assert!(!code_warrants_recovery(Some(ParseUnknownAction)));
        assert!(!code_warrants_recovery(Some(ParseFlowFile)));
    }

    // 9. Device/host-domain codes DO warrant recovery.
    #[test]
    fn recovery_gate_allows_device_and_host_failures() {
        use golem_events::FailureCode::*;
        assert!(code_warrants_recovery(Some(DeviceCompanionWedged)));
        assert!(code_warrants_recovery(Some(DeviceDriverOpFailed)));
        assert!(code_warrants_recovery(Some(DeviceRegistrationTimeout)));
        assert!(code_warrants_recovery(Some(HostOrchestratorIpc)));
    }

    // 10. Uncoded (Unknown domain, EX000) covers transport drops like a
    //     dropped companion connection — these DO warrant recovery.
    #[test]
    fn recovery_gate_allows_uncoded_transport_drops() {
        assert!(
            code_warrants_recovery(Some(golem_events::FailureCode::Uncoded)),
            "EX000/Uncoded (e.g. connection closed) SHALL trigger recovery"
        );
    }

    // 11. No code at all (e.g. a barrier-aborted sibling) does not recover.
    #[test]
    fn recovery_gate_skips_none() {
        assert!(
            !code_warrants_recovery(None),
            "a failure with no code SHALL NOT trigger recovery"
        );
    }
    // ── browser headless precedence ──

    fn flow_with_headless(headless: Option<bool>) -> FlowFile {
        let mut flow: FlowFile = toml::from_str(
            r#"
            [flow]
            name = "web"
            "#,
        )
        .expect("fixture SHALL parse");
        flow.flow.options = Some(golem_parser::FlowOptions {
            browser_headless: headless,
            ..Default::default()
        });
        flow
    }

    // 1. Nothing said anywhere: headless. CI is the common case, and a window
    //    it can't display is a failure rather than a feature.
    #[test]
    fn browser_is_headless_by_default() {
        assert!(resolve_browser_headless(false, &flow_with_headless(None)));
    }

    // 2. A flow can ask to be watched.
    #[test]
    fn flow_option_can_request_a_window() {
        assert!(!resolve_browser_headless(
            false,
            &flow_with_headless(Some(false))
        ));
    }

    // 3. `--browser-headed` wins over the flow, including over a flow that
    //    explicitly asked for headless — whoever typed the flag is watching now.
    #[test]
    fn cli_headed_flag_overrides_the_flow() {
        assert!(!resolve_browser_headless(true, &flow_with_headless(None)));
        assert!(!resolve_browser_headless(
            true,
            &flow_with_headless(Some(true))
        ));
    }
}
