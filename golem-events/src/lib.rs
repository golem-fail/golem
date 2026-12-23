//! Shared vocabulary for golem's live event stream: the `Event`/`EventKind`
//! hierarchy emitted as a suite runs (suite/flow/block/step/substep progress,
//! install lifecycle, device recovery, accessibility audits) plus the
//! `FailureCode`/`Domain`/`Severity` coded-error scheme used to classify
//! failures. `channel::event_channel` wires up the broadcast channel
//! (`EventSender` for producers, `EventSubscriptions` for consumers) that
//! carries these events from the runner to live renderers (human/JSON/TOON/
//! JUnit) and the orchestrator's remote-client forwarder; `emitter::DeviceEmitter`
//! is the per-device handle action code uses to emit them. Also defines
//! `WireEvent`, the serializable form of `Event` sent over sockets/IPC, and
//! the geometry (`Point`/`Rect`) and outcome (`StepOutcome`, `TreeStats`)
//! types events carry. This crate depends on nothing else in the workspace,
//! so producers (`golem-runner`, `golem-driver`) and consumers
//! (`golem-report`, `golem-orchestrator`, `golem-cli`) can all depend on it
//! without a cycle.
#![deny(clippy::unwrap_used)]

pub mod channel;
pub mod code;
pub mod emitter;

pub use code::{
    clean_msg, coded, extract_code, CodeExt, CodedError, Domain, FailureCode, Severity,
};

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

// ── Geometry ──

/// A point in 2D screen space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

/// A rectangle in screen space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

// ── Accessibility ──

/// One hit-test sample cell for `occluded_element`: a 3×3-lattice sub-region of
/// the control and whether a tap there is reachable (vs covered by an overlay).
/// The annotator draws only these cells (covered = solid, reachable = faint
/// outline), so untested zones make no claim.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcclusionCell {
    /// The cell's bounds in device coordinates.
    pub bounds: Rect,
    /// `true` = a tap here reaches the control; `false` = covered.
    pub reachable: bool,
}

/// A single accessibility finding from a block-boundary audit. Defined here
/// (the shared vocabulary crate) so it can travel both on the event stream
/// (`EventKind::A11yAudit`, for the live renderer) and on `FlowReport`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct A11yIssue {
    /// Stable check identifier, e.g. `touch_target_too_small`.
    pub check_id: String,
    /// Error or Warning — reuses the shipped step-severity enum.
    pub severity: Severity,
    /// Human-readable description.
    pub message: String,
    /// The offending element's type (e.g. `button`, `image`).
    pub element_type: String,
    /// The element's text or accessibility label, whichever is available.
    pub element_label: Option<String>,
    /// Element bounds for annotated-screenshot drawing (device coords).
    pub element_bounds: Option<Rect>,
    /// A sub-region of the element to anchor the measurement annotation to,
    /// when it differs from the whole box — e.g. the pixel text-size check
    /// puts the dimension line on the actual (padded / multi-line) text line,
    /// while the rectangle still marks the whole element. `None` ⇒ measure
    /// against `element_bounds`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measure_bounds: Option<Rect>,
    /// Additional related elements for findings that span more than one node
    /// (e.g. every other member of a `duplicate_labels` group, or the second
    /// element of an `overlapping_interactive` pair). The annotator draws a
    /// rectangle on each and connects the group; empty for single-element
    /// findings.
    #[serde(default)]
    pub related_bounds: Vec<Rect>,
    /// For `occluded_element`: the hit-test sample cells with their
    /// reachability — the annotator draws only these (covered = solid,
    /// reachable = faint outline), so untested zones make no claim. Empty for
    /// every other check.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub occlusion: Vec<OcclusionCell>,
    /// How sure we are this is a real finding (0.0–1.0). Deterministic checks
    /// (bounds/structure-derived) are 1.0; heuristic pixel checks score lower.
    /// `a11y_min_confidence` filters findings below a threshold.
    pub confidence: f32,
    /// Compact, self-documenting measurement for on-image annotation, e.g.
    /// `32dp` (touch target) or `3.5:1` (contrast). `None` for checks with no
    /// single scalar (missing_label, duplicate, overlap). Drawn semi-
    /// translucent in a corner of the finding's rectangle so the PNG reads
    /// standalone.
    pub detail: Option<String>,
}

impl A11yIssue {
    /// Whether this is a heuristic finding (confidence `< 1.0`). Deterministic
    /// checks (bounds/structure/hit-test) are exactly `1.0`. The single source
    /// of the threshold every report surface uses to decide whether to show a
    /// confidence annotation — keep them in agreement.
    pub fn is_heuristic(&self) -> bool {
        self.confidence < 1.0
    }
}

/// All accessibility findings from one block-boundary audit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct A11yAudit {
    /// `{block_name}:{device_name}:{iteration}` (mirrors perf snapshot labels).
    pub label: String,
    /// Findings in this audit; empty means the screen was clean.
    pub issues: Vec<A11yIssue>,
    /// Path to the annotated screenshot, when one was captured.
    pub screenshot_path: Option<String>,
}

impl A11yAudit {
    /// Number of error-severity findings.
    pub fn error_count(&self) -> usize {
        self.issues
            .iter()
            .filter(|i| i.severity == Severity::Error)
            .count()
    }

    /// Number of warning-severity findings.
    pub fn warning_count(&self) -> usize {
        self.issues
            .iter()
            .filter(|i| i.severity == Severity::Warning)
            .count()
    }
}

/// A flow run as `SuitePlanned` lists it: its `FlowStarted.flow_name`, and
/// its 0-based repeat when the suite repeats.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlannedFlow {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<u32>,
}

// ── Identity ──

/// Unique identifier for a device execution.
///
/// Canonical format: `{platform}/{device.name}` — e.g. `ios/iPhone 15 Pro`
/// or `android/Pixel_7_API_34`. Suite-level events (`SuitePlanned`,
/// `SuiteStarted`, `SuiteFinished`) use the sentinel `"suite"`.
///
/// Both pre-install (`InstallStarted` / `InstallFinished`) and per-flow
/// events share this scheme so downstream renderers can slot events into
/// the same device column without a platform/device lookup. Consumers that
/// display a human-readable device label render the string verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeviceId(pub String);

/// Which part of a block's branch decided where the flow went.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum BranchTaken {
    /// The arm at `index` (0-based, in `[[block.branch]]` order) matched.
    Arm { index: usize, condition: String },
    /// No arm matched; the else arm decided.
    Else,
    /// No arm matched and there is no else; the block's `next` decided.
    Next,
}

impl BranchTaken {
    /// `arm 1 if_visible "Home"`, `else` or `next`.
    pub fn describe(&self) -> String {
        match self {
            Self::Arm { index, condition } => format!("arm {index} {condition}"),
            Self::Else => "else".into(),
            Self::Next => "next".into(),
        }
    }
}

/// `--repeat` context attached to FlowStarted/FlowFinished. `index`
/// is 0-based; `total` is the value passed to `--repeat` (1..=100).
/// `Option<RepeatContext>` is `None` at the default `--repeat 1` so
/// existing logs/events are unchanged.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepeatContext {
    pub index: u32,
    pub total: u32,
}

impl std::fmt::Display for DeviceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

// ── Event envelope ──

/// Top-level event. Every event carries device identity and timing.
///
/// Two clocks on purpose:
/// - `timestamp: Instant` — monotonic, for durations between events. Not
///   serializable; only meaningful inside the emitting process.
/// - `wall_time: SystemTime` — wall-clock, for display (`HH:MM:SS.mmm`),
///   JSON ISO-8601, and TOON unix epoch. Not monotonic — may jump if the
///   system clock moves. Use `timestamp` for intervals, `wall_time` for
///   human-readable display.
#[derive(Debug, Clone)]
pub struct Event {
    pub seq: u64,
    pub device_id: DeviceId,
    pub timestamp: Instant,
    pub wall_time: SystemTime,
    pub kind: EventKind,
}

/// Wire-format event for serialization over sockets/IPC.
/// Same as `Event` but without `Instant` (not serializable). `wall_time`
/// crosses the wire as unix-epoch nanoseconds so the orchestrator client
/// renders the same time the server saw.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireEvent {
    pub seq: u64,
    pub device_id: DeviceId,
    pub wall_time_unix_nanos: u128,
    pub kind: EventKind,
}

impl From<&Event> for WireEvent {
    fn from(e: &Event) -> Self {
        Self {
            seq: e.seq,
            device_id: e.device_id.clone(),
            wall_time_unix_nanos: system_time_to_unix_nanos(e.wall_time),
            kind: e.kind.clone(),
        }
    }
}

impl WireEvent {
    /// Rehydrate into an `Event`. `timestamp` gets a fresh `Instant::now()`
    /// since the sender's monotonic clock isn't meaningful to us; `wall_time`
    /// is reconstructed from the unix-nanos wire value.
    pub fn into_event(self) -> Event {
        Event {
            seq: self.seq,
            device_id: self.device_id,
            timestamp: Instant::now(),
            wall_time: unix_nanos_to_system_time(self.wall_time_unix_nanos),
            kind: self.kind,
        }
    }
}

fn system_time_to_unix_nanos(t: SystemTime) -> u128 {
    // Pre-epoch timestamps shouldn't occur in practice; saturate to 0 so
    // we don't propagate a panic out of a serializer.
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn unix_nanos_to_system_time(nanos: u128) -> SystemTime {
    // Split into (secs, subsec-nanos) to avoid u128→u64 truncation that
    // `Duration::from_nanos` would cause post-2554.
    let secs = (nanos / 1_000_000_000) as u64;
    let subsec_nanos = (nanos % 1_000_000_000) as u32;
    UNIX_EPOCH + std::time::Duration::new(secs, subsec_nanos)
}

// ── Step outcome (shared between events and reports) ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum StepOutcome {
    Success,
    Warning {
        message: String,
        code: FailureCode,
    },
    Failed {
        message: String,
        code: FailureCode,
    },
    Skipped,
    /// A step that failed under `if_fail = "ignore"`. Carries the failure it
    /// swallowed so the reports can say WHY a step shows as skipped; `warn`
    /// and `ignore` differ in verdict, not in how much the reader gets told.
    Ignored {
        message: String,
        code: FailureCode,
    },
}

// ── Performance snapshot data ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerfSnapshotData {
    pub label: String,
    pub memory_mb: Option<f64>,
    pub cpu_percent: Option<f64>,
    pub threads: Option<u32>,
    pub file_descriptors: Option<u32>,
    pub disk_mb: Option<f64>,
    pub net_rx_kb: Option<f64>,
    pub net_tx_kb: Option<f64>,
    pub launch_ms: Option<u64>,
    pub timestamp: String,
}

// ── Event hierarchy ──

/// How much a [`EventKind::HostDiagnostic`] matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagLevel {
    Info,
    Warn,
    /// Sent only for a run with `--debug`.
    Debug,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum EventKind {
    // Suite level
    SuiteStarted {
        flow_count: usize,
    },
    SuiteFinished {
        duration_ms: u64,
        passed: usize,
        failed: usize,
        skipped: usize,
    },

    /// Diagnostic snapshot of the Plan phase output. Emitted once per suite
    /// when `--verbose` is on. All fields are pre-formatted `String`s:
    /// `stream_human` prints them verbatim and the orchestrator forwarder
    /// relays them unchanged. Other sinks (accumulator, JSON, TOON, JUnit)
    /// intentionally ignore this variant — it carries no structured data.
    ///
    /// If a machine-readable plan payload is ever needed (programmatic
    /// consumers, report tooling), add a separate structured sibling event
    /// rather than extending this one; its contract is "UI-only strings".
    /// Plan-phase lint findings — warnings about TOML that parses fine
    /// but won't behave as the author probably expects (e.g. `within`
    /// set on an action that doesn't consume it). Pre-formatted, one
    /// string per finding. Emitted once per suite before
    /// `SuitePlanned`; empty `warnings` means none, in which case the
    /// orchestrator omits the event entirely. UI-only — JSON/JUnit
    /// sinks intentionally ignore this variant.
    SuiteLint {
        warnings: Vec<String>,
    },

    /// The run viewer shows this run at `url`, as it goes and after.
    /// Sent before `SuitePlanned` when `viewer.on` is set.
    WatchUrl {
        url: String,
    },

    SuitePlanned {
        /// One line per FlowRun, e.g. `#1 tap.test: ios/v18 apps=[app]`.
        flow_runs: Vec<String>,
        /// One line per InstallEntry, e.g. `ios app → fail.golem.test`.
        install_entries: Vec<String>,
        /// Per-slot device availability against the plan-time snapshot.
        /// Each line: `<slot-shape> — <n> device(s) (<booted> booted[,
        /// <shutdown> shutdown][, <physical> physical])`. De-duplicated by
        /// shape. The `<n>` is *eligible* devices, not parallel-usable
        /// capacity — shutdown sims must boot first and physical devices
        /// are single-user. See `compute_device_availability` in
        /// `golem-orchestrator` for the semantics note.
        device_availability: Vec<String>,
        /// Per FlowRun, in `flow_runs` order: the flow and repeat its
        /// `FlowStarted` will carry, so a viewer can find the flow file the
        /// run kept before the flow starts.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        flows: Vec<PlannedFlow>,
    },

    // Flow level
    FlowStarted {
        flow_name: String,
        os_major: u32,
        /// `--repeat` context. `None` when N=1 (historical layout
        /// unchanged); `Some((index, total))` with 0-based index when
        /// the suite was fanned out across multiple runs. Carried on
        /// FlowStarted/FlowFinished only — Block/Step events inherit
        /// via the surrounding flow, so renderers and accumulators
        /// partition by (device_id, repeat_index) without bloating
        /// every event.
        repeat: Option<RepeatContext>,
        /// The flow file the run read, so a failure can say how to rerun it.
        #[serde(default)]
        path: Option<String>,
        /// The flow run this device is part of, numbered from 1 as in
        /// `SuitePlanned`: a flow run that drives several devices starts
        /// once on each, under one number.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flow_run: Option<usize>,
    },
    FlowFinished {
        flow_name: String,
        success: bool,
        duration_ms: u64,
        seed: u64,
        os_major: u32,
        /// Flow-level failure code (e.g. max_runtime EF504 / max_steps EF508).
        /// `None` on success, or when a failing step already carries the code
        /// (the stream surfaces that). Lets the human FAIL line show a code for
        /// flow-level aborts that have no owning step.
        code: Option<FailureCode>,
        repeat: Option<RepeatContext>,
        /// Why the flow failed, when no step carries it: an error outside a
        /// step, such as a block's branch check. Names where it happened.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },

    // Block level
    BlockStarted {
        block_name: String,
        block_index: usize,
        iteration: u32,
    },
    BlockFinished {
        block_name: String,
        block_index: usize,
        iteration: u32,
        /// Path to the screen recording for this block iteration, when
        /// recording was active. `None` when recording was off or the
        /// driver could not produce a file (e.g. iOS pre-recordVideo
        /// wiring still bails). Absolute or output-dir-relative — the
        /// renderer decides how to display.
        recording_path: Option<String>,
    },
    /// Where a block with branches went, after its `BlockFinished`. A
    /// `run_flow` block reports iteration 0.
    BranchTaken {
        block_name: String,
        iteration: u32,
        taken: BranchTaken,
        goto: String,
        /// From the first poll to the decision.
        waited_ms: u64,
    },
    /// Accessibility audit results for a completed block — emitted after
    /// `BlockFinished` so the live renderer can surface findings inline.
    A11yAudit {
        audit: A11yAudit,
    },

    // Step level
    StepStarted {
        global_step_index: u64,
        block_name: String,
        step_index_in_block: usize,
        action: String,
        selector_label: String,
    },
    StepFinished {
        global_step_index: u64,
        outcome: StepOutcome,
        duration_ms: u64,
        retry_count: u32,
        /// The screenshot a failed step's capture wrote.
        screenshot_path: Option<String>,
        /// The UI tree dump a failed step's capture wrote.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tree_path: Option<String>,
        tree_stats: TreeStats,
    },
    /// A `--trace` snapshot is on disk: the screen and the UI tree after
    /// step `after_step`, or before the flow's first step when `None`.
    /// Sent once the screenshot is written, which for a recorded block is
    /// after the block ends, when the frames are cut from its recording.
    /// A screenshot taken after step `after_step` because a viewer tab
    /// showed the run. Like `TraceCaptured`, without the tree.
    LiveFrame {
        after_step: u64,
        screenshot_path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        screen: Option<Rect>,
    },
    TraceCaptured {
        after_step: Option<u64>,
        screenshot_path: String,
        tree_path: String,
        /// The screen in the coordinates substeps use, so a viewer can lay
        /// them over the screenshot. `None` for a browser page.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        screen: Option<Rect>,
    },

    // Substep detail
    Substep(SubstepEvent),

    // Performance
    PerfSnapshot(PerfSnapshotData),

    // Install script (app install before flow starts)
    InstallStarted {
        app_name: String,
        bundle_id: String,
        script_path: String,
        /// Pre-formatted target: `iPhone 16e (ios/v18/phone)`.
        target: String,
        /// OS major version of the target device (e.g. 18, 26, 34). Plumbed
        /// to downstream reports + TOON/JSON/JUnit so consumers can
        /// distinguish ios/v26 from ios/v18 without parsing `target`.
        os_major: u32,
    },
    InstallOutput {
        app_name: String,
        /// A single line of the script's stderr.
        line: String,
    },
    InstallFinished {
        app_name: String,
        bundle_id: String,
        success: bool,
        duration_ms: u64,
        /// Exit code when nonzero, or `None` on success/timeout.
        exit_code: Option<i32>,
        /// Error detail when failed (timeout reason, exit code, or tail of stderr).
        error: Option<String>,
        /// Failure code when failed (A-domain).
        code: Option<FailureCode>,
        /// Pre-formatted target (same as InstallStarted.target).
        target: String,
        /// OS major version (same as InstallStarted.os_major).
        os_major: u32,
    },
    /// A flow did not run, and that is *not* a failure — a deliberate skip
    /// or an informational notice. Examples: a peer run satisfied a coverage
    /// group, or a device is being rebooted in the background for ANR
    /// recovery (the triggering flow's own failure is reported separately).
    /// Counts as success (exit 0).
    FlowSkipped {
        flow_name: String,
        reason: String,
        /// The flow run, numbered as in `SuitePlanned`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flow_run: Option<usize>,
    },
    /// A background device recovery (ANR / wedge) has begun — the
    /// triggering flow's own failure is reported separately on its own
    /// flow. This is purely the informational "reboot starting" notice;
    /// it is not a flow result and never affects the exit code. Pairs
    /// with `DeviceRecovered` once the reboot completes.
    DeviceRecovering {
        /// UDID/serial of the device being recovered.
        device_id: String,
        /// Why recovery triggered, e.g. `ANR detected`.
        reason: String,
    },
    /// A background device recovery finished. `success` reflects whether
    /// the reboot itself succeeded; `detail` carries the outcome message
    /// (`rebooted in {ms}ms` or the failure text) followed by the disk
    /// summary the reboot path already captures. Informational — the
    /// triggering failure is reported separately, so this never affects
    /// the exit code.
    DeviceRecovered {
        /// UDID/serial of the recovered device.
        device_id: String,
        /// Reboot duration in milliseconds.
        duration_ms: u64,
        /// Whether the reboot succeeded.
        success: bool,
        /// Outcome message + resource summary.
        detail: String,
    },
    /// A flow could not run because a precondition failed (missing bundle id,
    /// failed or absent install script). The flow never executed a step, so
    /// it counts as a failure (exit 1) and carries the responsible code.
    FlowCouldNotRun {
        flow_name: String,
        reason: String,
        code: FailureCode,
        /// The flow run, numbered as in `SuitePlanned`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flow_run: Option<usize>,
    },
    /// The persistent install cache decided no install was needed for
    /// this `(device, bundle)`. Emitted once per skipped install. Lets
    /// stream consumers tell the user why no `[install]` lines appeared.
    InstallSkipped {
        app_name: String,
        bundle_id: String,
        /// Same target string format as `InstallStarted.target`.
        target: String,
        /// Human-readable reason: e.g. `cache hit (git:abc1234)` or
        /// `no-build: bundle present on device`.
        reason: String,
    },
    /// The persistent install cache rejected a candidate hit. Emitted
    /// before `InstallStarted` so the user sees *why* a build was
    /// triggered. Only fires when there was a meaningful gate to fail
    /// against (i.e. an entry existed); fresh entries don't emit this.
    InstallCacheMiss {
        app_name: String,
        bundle_id: String,
        target: String,
        /// Specific gate that failed, e.g.
        /// `source fingerprint changed (git:abc → git:def)` or
        /// `device install-time differs (... — external reinstall?)`.
        reason: String,
    },

    // ── Setup narrative ──
    //
    // These cover the pre-flow diagnostic strings the scheduler and
    // per-slot setup used to write directly to stderr. Emitting them
    // as events lets the orchestrator forwarder relay them to remote
    // clients instead of swallowing them on the server terminal.
    //
    // Device identity on each variant: suite-level ones (Parse, AutoBoot,
    // SlotSetupFailed) use the sentinel `"suite"`; device-tied ones
    // (CompanionStarting, CompanionReady, ResourcesWaiting) use the
    // standard `{platform}/{device.name}` label so multi-device consumers
    // attribute them correctly.
    /// A flow file could not be read, parsed, or mixin-expanded.
    FlowParseFailed {
        path: String,
        error: String,
    },
    /// A line from host-side code (devices, drivers, the host queue) that
    /// ran for this run, for example a boot or a WebView setup failure.
    HostDiagnostic {
        level: DiagLevel,
        message: String,
    },
    /// No booted device matched a slot; scheduler is booting a shutdown
    /// one to satisfy it.
    DeviceAutoBoot {
        device_name: String,
        /// Pre-formatted slot shape, e.g. `ios/v26/phone`.
        slot_shape: String,
    },
    /// Auto-boot completed successfully. Lets streams render boot duration
    /// alongside install / companion timings.
    DeviceAutoBootFinished {
        device_name: String,
        slot_shape: String,
        duration_ms: u64,
    },
    /// A slot couldn't acquire a device, companion, or allocation and was
    /// skipped. The worker still emits a failed FlowReport; this event
    /// surfaces the reason to live consumers.
    SlotSetupFailed {
        /// Pre-formatted slot descriptor including apps.
        slot_label: String,
        reason: String,
    },
    /// Waiting for a device to come free, or for what it takes to use one:
    /// `reason` then says what is short.
    ResourcesWaiting {
        platform: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Companion binary has been launched and we're waiting for it to
    /// register + health-check.
    CompanionStarting {
        platform: String,
        device_name: String,
    },
    /// Companion finished health check and is ready to accept driver
    /// requests.
    CompanionReady {
        platform: String,
        version: String,
        device_name: String,
        os_version: String,
    },
    /// The persistent install cache file existed but couldn't be used
    /// (unknown schema version or unreadable/corrupt) and was treated as
    /// empty. Non-fatal — the suite proceeds with a cold cache. `reason`
    /// carries the specific cause. Suite-level (sentinel `"suite"`).
    InstallCacheFileBroken {
        path: String,
        reason: String,
    },
    /// Writing the persistent install cache back to disk failed after an
    /// install. Non-fatal — a later run just recomputes. Device-tied.
    InstallCacheWriteFailed {
        reason: String,
    },
    /// A device-settings adjustment (e.g. disabling animations) couldn't be
    /// applied. Non-fatal; the flow still runs. One event per warning,
    /// device-tied.
    DeviceSettingsWarning {
        device_name: String,
        warning: String,
    },
    /// A companion stopped answering health checks and is being relaunched.
    /// `attempt`/`max` track the bounded restart budget. Device-tied.
    CompanionRestarting {
        device_name: String,
        attempt: u32,
        max: u32,
    },
    /// A post-flow state-reset cleanup step produced a warning. Non-fatal;
    /// the flow result is unaffected. One event per warning, device-tied.
    DeviceCleanupWarning {
        warning: String,
    },
    /// No device matched a requested slot, so one is being created. Fires
    /// before the (slow) create. Suite-level (sentinel `"suite"`).
    DeviceBootRequested {
        platform: String,
    },
    /// A companion failed to register on the registration server (bad
    /// request or handler error). Server-side — lost to daemon clients
    /// without this event. Suite-level.
    RegistrationError {
        error: String,
    },
    /// A companion registered successfully and was assigned a driver port.
    /// Device-tied (`{platform}/{device_name}`).
    RegistrationCompleted {
        device_name: String,
        platform: String,
        port: u16,
    },
}

// ── Substep events ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SubstepEvent {
    // Element resolution
    ElementResolved {
        selector: String,
        bounds: Rect,
        tap_point: Point,
        /// How long the lookup polled before the element matched.
        #[serde(default)]
        duration_ms: u64,
    },
    /// A lookup that missed: the element never showed, showed off-screen, or
    /// an alert covered it, until the step gave up.
    ElementNotFound {
        selector: String,
        timeout_ms: u64,
        /// How long the step looked before it gave up.
        #[serde(default)]
        duration_ms: u64,
    },

    // Interactions
    Tap {
        point: Point,
        element_bounds: Option<Rect>,
    },
    DoubleTap {
        point: Point,
        element_bounds: Option<Rect>,
    },
    LongPress {
        point: Point,
        duration_ms: u64,
        element_bounds: Option<Rect>,
    },
    TextInput {
        text: String,
        field_bounds: Option<Rect>,
        /// How long typing the text took.
        #[serde(default)]
        duration_ms: u64,
    },
    Backspace {
        count: u32,
    },
    Swipe {
        from: Point,
        to: Point,
        duration_ms: Option<u64>,
        /// Every point of a swipe through more than two, `from` and `to`
        /// included; empty for a straight swipe.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        path: Vec<Point>,
    },
    /// A two-finger pinch about `center`: a `scale` above 1 spreads the
    /// fingers apart.
    Pinch {
        center: Point,
        scale: f64,
        element_bounds: Option<Rect>,
    },
    /// The path of each finger of a `gesture` or a `rotate`.
    Gesture {
        fingers: Vec<Vec<Point>>,
        element_bounds: Option<Rect>,
    },

    // Scroll (richest substep source)
    ScrollStarted {
        selector: String,
        direction: String,
    },
    ScrollAttempt {
        attempt: u32,
        direction: String,
        /// Page-scroll preset index. Meaningless for container scrolls
        /// (`container = true`), which use fixed container geometry, not presets.
        strategy_index: usize,
        /// True when scrolling inside a `within` container (fixed geometry),
        /// false for page-level preset scrolling. Drives label vocabulary.
        container: bool,
        from: Point,
        to: Point,
        result: ScrollAttemptResult,
        tree_stats: TreeStats,
    },
    ScrollFound {
        selector: String,
        position: Point,
        total_attempts: u32,
    },
    ScrollDirectionReversed {
        to_direction: String,
        reason: String,
    },
    ScrollStrategySwitch {
        to_index: usize,
        reason: String,
    },

    // Assertions. A passing `assert_visible` is an `ElementResolved`; a
    // failing one an `ElementNotFound`.
    /// An assertion that failed on what it found: the step as written, and
    /// what golem saw instead.
    AssertionMismatch {
        expected: String,
        actual: Option<String>,
    },
    /// The alert `assert_alert` found, by its texts.
    AlertFound {
        text: Option<String>,
    },

    // Retry
    RetryAttempt {
        attempt: u32,
        max: u32,
        delay_ms: u64,
        error: String,
    },

    // External
    HttpRequest {
        method: String,
        url: String,
        status: Option<u16>,
        duration_ms: u64,
    },
    BashCommand {
        command: String,
        exit_code: Option<i32>,
        duration_ms: u64,
    },

    // Post-action UI settle, emitted out-of-band (not inside any
    // step's timeout). Surfaces the wall-clock between an action
    // completing and the next step starting, so a slow settle is
    // visible when triaging intermittent failures on long sweeps.
    PostSettle {
        action: String,
        duration_ms: u64,
        stable: bool,
    },

    // App lifecycle
    AppLaunch {
        bundle: String,
        duration_ms: u64,
    },
    AppStop {
        bundle: String,
    },
    /// A warning surfaced inside a step that still passes: the iOS
    /// companion's launch settle-probe timed out (the WebView's first paint
    /// may not be ready), or a tap landed on a disabled element. A
    /// breadcrumb for a later failure.
    DriverWarning {
        message: String,
    },
    /// The companion died mid-step (force-quit by the simulator host) and was
    /// restarted + reconnected before retrying the step. `attempt`/`max` track
    /// the bounded restart budget; `reconnect_ms` is how long the
    /// restart-and-reconnect took. Verbose-only breadcrumb — the step itself
    /// still runs to its real verdict.
    CompanionRestarted {
        attempt: u32,
        max: u32,
        reconnect_ms: u64,
    },
    /// A request timed out, but the companion took requests again within
    /// `waited_ms`, so golem did not restart it.
    CompanionBusy {
        waited_ms: u64,
    },
    /// The selector matched `count` visible elements and the step acted on
    /// the first, `picked`; `others` describes up to three more, as
    /// `"label" @x,y (type)`. Shown in `act` results, not in `golem run`.
    AmbiguousMatch {
        count: usize,
        picked: String,
        others: Vec<String>,
        /// Where each of `others` is on screen, in the same order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        other_bounds: Vec<Rect>,
    },
    /// `accept_alert` / `dismiss_alert` answered an alert with the button
    /// `label`; `rule` names how it was picked (`buttons`, id, built-in
    /// label, only button), for verbose output only.
    AlertButton {
        label: String,
        rule: String,
    },

    // Media
    Screenshot {
        path: String,
    },

    // Barrier
    BarrierAborted {
        step_count: u64,
    },
}

/// Tree fetch statistics for a single operation (step or scroll iteration).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct TreeStats {
    pub fetches: u32,
    pub min_nodes: u32,
    pub max_nodes: u32,
}

impl TreeStats {
    pub fn record(&mut self, node_count: u32) {
        self.fetches += 1;
        if self.fetches == 1 {
            self.min_nodes = node_count;
            self.max_nodes = node_count;
        } else {
            self.min_nodes = self.min_nodes.min(node_count);
            self.max_nodes = self.max_nodes.max(node_count);
        }
    }

    pub fn merge(&mut self, other: &TreeStats) {
        if other.fetches == 0 {
            return;
        }
        self.fetches += other.fetches;
        if self.min_nodes == 0 || other.min_nodes < self.min_nodes {
            self.min_nodes = other.min_nodes;
        }
        self.max_nodes = self.max_nodes.max(other.max_nodes);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ScrollAttemptResult {
    PageScrolled,
    InnerScrollableDetected,
    /// Container content advanced — real progress for a `within` scroll
    /// (the inner list/carousel moved). Not a wasted swipe.
    ContainerAdvanced,
    Stall {
        count: u32,
        max: u32,
    },
    BoundaryReached,
}

#[cfg(test)]
mod tests {
    use super::*;

    // 1. DeviceId Display writes the inner string verbatim.
    #[test]
    fn device_id_display_is_verbatim() {
        assert_eq!(
            DeviceId("ios/iPhone 15 Pro".into()).to_string(),
            "ios/iPhone 15 Pro"
        );
        assert_eq!(DeviceId("suite".into()).to_string(), "suite");
        assert_eq!(DeviceId(String::new()).to_string(), "");
    }

    // 2. system_time_to_unix_nanos on a known epoch offset returns that
    //    offset in nanoseconds.
    #[test]
    fn system_time_to_unix_nanos_known_offset() {
        let t = UNIX_EPOCH + std::time::Duration::new(5, 123);
        assert_eq!(
            system_time_to_unix_nanos(t),
            5_000_000_123,
            "secs+subsec SHALL combine into total nanos"
        );
    }

    // 3. Pre-epoch SystemTime saturates to 0 rather than panicking.
    #[test]
    fn system_time_to_unix_nanos_pre_epoch_saturates_zero() {
        let pre = UNIX_EPOCH - std::time::Duration::from_secs(10);
        assert_eq!(
            system_time_to_unix_nanos(pre),
            0,
            "pre-epoch time SHALL saturate to 0"
        );
    }

    // 4. unix_nanos_to_system_time reconstructs the same SystemTime
    //    (round-trips with the forward conversion).
    #[test]
    fn unix_nanos_roundtrip_through_system_time() {
        let nanos = 1_700_000_000_987_654_321u128;
        let t = unix_nanos_to_system_time(nanos);
        assert_eq!(
            system_time_to_unix_nanos(t),
            nanos,
            "nanos SHALL round-trip through SystemTime"
        );
    }

    // 5. unix_nanos_to_system_time splits secs/subsec without u64
    //    truncation for a post-2554 value (> u64::MAX nanos).
    #[test]
    fn unix_nanos_to_system_time_handles_post_2554() {
        // A value larger than u64::MAX nanoseconds would truncate if the
        // split were done with Duration::from_nanos on the raw u128.
        let big = (u64::MAX as u128) + 2_000_000_000; // ~2 secs past u64 ns
        let t = unix_nanos_to_system_time(big);
        assert_eq!(
            system_time_to_unix_nanos(t),
            big,
            "post-2554 nanos SHALL survive without truncation"
        );
    }

    // 6. unix_nanos_to_system_time at exactly the epoch yields UNIX_EPOCH.
    #[test]
    fn unix_nanos_zero_is_epoch() {
        assert_eq!(unix_nanos_to_system_time(0), UNIX_EPOCH);
    }

    fn sample_event() -> Event {
        Event {
            seq: 42,
            device_id: DeviceId("android/Pixel_7_API_34".into()),
            timestamp: Instant::now(),
            wall_time: UNIX_EPOCH + std::time::Duration::new(1_700_000_000, 250),
            kind: EventKind::SuiteStarted { flow_count: 3 },
        }
    }

    // 7. WireEvent::from(&Event) copies seq/device_id/kind and encodes
    //    wall_time as unix nanos.
    #[test]
    fn wire_event_from_event_copies_fields() {
        let e = sample_event();
        let w = WireEvent::from(&e);
        assert_eq!(w.seq, 42);
        assert_eq!(w.device_id, DeviceId("android/Pixel_7_API_34".into()));
        assert_eq!(
            w.wall_time_unix_nanos,
            system_time_to_unix_nanos(e.wall_time),
            "wire wall_time SHALL be the unix-nanos encoding"
        );
        assert!(matches!(w.kind, EventKind::SuiteStarted { flow_count: 3 }));
    }

    // 8. WireEvent::into_event reconstructs wall_time from nanos and
    //    preserves seq/device_id/kind; timestamp is a fresh Instant.
    #[test]
    fn wire_event_into_event_reconstructs_wall_time() {
        let e = sample_event();
        let original_wall = e.wall_time;
        let w = WireEvent::from(&e);
        let back = w.into_event();
        assert_eq!(back.seq, 42);
        assert_eq!(back.device_id, DeviceId("android/Pixel_7_API_34".into()));
        assert_eq!(
            back.wall_time, original_wall,
            "rehydrated wall_time SHALL match the original"
        );
        assert!(matches!(
            back.kind,
            EventKind::SuiteStarted { flow_count: 3 }
        ));
    }

    // 9. WireEvent serializes to the exact wire schema: a flat object keyed
    //    `seq`/`device_id`/`wall_time_unix_nanos`/`kind`, with device_id as a
    //    bare string (newtype-transparent) and wall_time as a JSON number.
    //    Guards against schema drift (renamed keys, DeviceId gaining a wrapper
    //    object, wall_time becoming a quoted string), which a symmetric
    //    encode/decode would silently pass.
    #[test]
    fn wire_event_serde_roundtrip() {
        let w = WireEvent::from(&sample_event());
        let json = serde_json::to_string(&w).expect("serialize SHALL succeed");
        // wall_time of sample_event() is epoch + 1_700_000_000s + 250ns.
        assert_eq!(
            json,
            r#"{"seq":42,"device_id":"android/Pixel_7_API_34","wall_time_unix_nanos":1700000000000000250,"kind":{"SuiteStarted":{"flow_count":3}}}"#,
            "WireEvent JSON SHALL be the flat wire schema with a bare-string device_id and numeric wall_time"
        );
        let back: WireEvent = serde_json::from_str(&json).expect("deserialize SHALL succeed");
        assert_eq!(back.seq, 42);
        assert_eq!(back.device_id, DeviceId("android/Pixel_7_API_34".into()));
        assert_eq!(back.wall_time_unix_nanos, 1_700_000_000_000_000_250);
    }

    // 10. TreeStats::record on the first fetch seeds both min and max.
    #[test]
    fn tree_stats_record_first_fetch_seeds_min_max() {
        let mut s = TreeStats::default();
        s.record(57);
        assert_eq!(s.fetches, 1);
        assert_eq!(s.min_nodes, 57, "first fetch SHALL seed min_nodes");
        assert_eq!(s.max_nodes, 57, "first fetch SHALL seed max_nodes");
    }

    // 11. TreeStats::record tracks min and max across fetches, including a
    //     later smaller count than the first.
    #[test]
    fn tree_stats_record_tracks_min_and_max() {
        let mut s = TreeStats::default();
        s.record(50);
        s.record(80);
        s.record(30);
        assert_eq!(s.fetches, 3);
        assert_eq!(s.min_nodes, 30, "min SHALL fall to the smallest count");
        assert_eq!(s.max_nodes, 80, "max SHALL rise to the largest count");
    }

    // 12. TreeStats::record can seed min to 0 on the first fetch (0 is a
    //     legitimate first value, distinct from the merge sentinel).
    #[test]
    fn tree_stats_record_zero_first_fetch() {
        let mut s = TreeStats::default();
        s.record(0);
        s.record(10);
        assert_eq!(s.min_nodes, 0, "0 first count SHALL stay as min");
        assert_eq!(s.max_nodes, 10);
    }

    // 13. TreeStats::merge with a zero-fetch other is a no-op.
    #[test]
    fn tree_stats_merge_zero_fetch_is_noop() {
        let mut s = TreeStats {
            fetches: 2,
            min_nodes: 10,
            max_nodes: 40,
        };
        s.merge(&TreeStats::default());
        assert_eq!(s.fetches, 2);
        assert_eq!(s.min_nodes, 10);
        assert_eq!(s.max_nodes, 40);
    }

    // 14. TreeStats::merge into a fresh (min_nodes==0 sentinel) target adopts
    //     the other's min rather than keeping the 0 sentinel.
    #[test]
    fn tree_stats_merge_into_fresh_adopts_min() {
        let mut s = TreeStats::default();
        let other = TreeStats {
            fetches: 3,
            min_nodes: 12,
            max_nodes: 90,
        };
        s.merge(&other);
        assert_eq!(s.fetches, 3);
        assert_eq!(
            s.min_nodes, 12,
            "fresh target SHALL take other's min, not 0"
        );
        assert_eq!(s.max_nodes, 90);
    }

    // 15. TreeStats::merge combines fetch counts and takes the lower min /
    //     higher max across both.
    #[test]
    fn tree_stats_merge_combines_min_max() {
        let mut s = TreeStats {
            fetches: 2,
            min_nodes: 20,
            max_nodes: 50,
        };
        let other = TreeStats {
            fetches: 4,
            min_nodes: 15,
            max_nodes: 45,
        };
        s.merge(&other);
        assert_eq!(s.fetches, 6, "fetch counts SHALL add");
        assert_eq!(s.min_nodes, 15, "merge SHALL keep the lower min");
        assert_eq!(s.max_nodes, 50, "merge SHALL keep the higher max");
    }

    // 16. TreeStats::merge does not lower a nonzero min when other's min is
    //     larger.
    #[test]
    fn tree_stats_merge_keeps_smaller_existing_min() {
        let mut s = TreeStats {
            fetches: 1,
            min_nodes: 5,
            max_nodes: 5,
        };
        let other = TreeStats {
            fetches: 1,
            min_nodes: 100,
            max_nodes: 200,
        };
        s.merge(&other);
        assert_eq!(s.min_nodes, 5, "existing smaller min SHALL be preserved");
        assert_eq!(s.max_nodes, 200);
    }

    // 17. EventKind StepFinished serializes to the externally-tagged wire
    //     schema: `{"StepFinished":{...}}`, with the nested StepOutcome also
    //     externally tagged (`{"Failed":{...}}`) and FailureCode as its bare
    //     variant name (`"FlowElementNotFound"`). Asserting the literal shape
    //     catches an unintended enum-representation change (e.g. someone
    //     adding `#[serde(tag=...)]` or renaming a code) that a symmetric
    //     round-trip would not detect.
    #[test]
    fn step_finished_serde_roundtrip() {
        let kind = EventKind::StepFinished {
            global_step_index: 7,
            outcome: StepOutcome::Failed {
                message: "boom".into(),
                code: FailureCode::FlowElementNotFound,
            },
            duration_ms: 1234,
            retry_count: 2,
            screenshot_path: Some("/tmp/shot.png".into()),
            tree_path: None,
            tree_stats: TreeStats {
                fetches: 3,
                min_nodes: 10,
                max_nodes: 20,
            },
        };
        let json = serde_json::to_string(&kind).expect("serialize SHALL succeed");
        assert_eq!(
            json,
            r#"{"StepFinished":{"global_step_index":7,"outcome":{"Failed":{"message":"boom","code":"FlowElementNotFound"}},"duration_ms":1234,"retry_count":2,"screenshot_path":"/tmp/shot.png","tree_stats":{"fetches":3,"min_nodes":10,"max_nodes":20}}}"#,
            "EventKind SHALL be externally tagged with FailureCode as a bare variant name"
        );
        let back: EventKind = serde_json::from_str(&json).expect("deserialize SHALL succeed");
        match back {
            EventKind::StepFinished {
                global_step_index,
                retry_count,
                outcome,
                ..
            } => {
                assert_eq!(global_step_index, 7);
                assert_eq!(retry_count, 2);
                assert!(matches!(
                    outcome,
                    StepOutcome::Failed {
                        code: FailureCode::FlowElementNotFound,
                        ..
                    }
                ));
            }
            other => panic!("expected StepFinished, got {other:?}"),
        }
    }

    // 19. SubstepEvent ScrollAttempt serializes to the externally-tagged wire
    //     schema: `{"ScrollAttempt":{...}}`, with nested Point objects keyed
    //     `x`/`y` and ScrollAttemptResult externally tagged
    //     (`{"Stall":{"count":..,"max":..}}`). The literal guards the nested
    //     geometry + result enum representation against drift that a symmetric
    //     encode/decode would silently pass.
    #[test]
    fn substep_scroll_attempt_serde_roundtrip() {
        let s = SubstepEvent::ScrollAttempt {
            attempt: 1,
            direction: "down".into(),
            strategy_index: 0,
            container: false,
            from: Point { x: 10, y: 200 },
            to: Point { x: 10, y: 50 },
            result: ScrollAttemptResult::Stall { count: 2, max: 3 },
            tree_stats: TreeStats::default(),
        };
        let json = serde_json::to_string(&s).expect("serialize SHALL succeed");
        assert_eq!(
            json,
            r#"{"ScrollAttempt":{"attempt":1,"direction":"down","strategy_index":0,"container":false,"from":{"x":10,"y":200},"to":{"x":10,"y":50},"result":{"Stall":{"count":2,"max":3}},"tree_stats":{"fetches":0,"min_nodes":0,"max_nodes":0}}}"#,
            "SubstepEvent SHALL be externally tagged with x/y Points and a tagged Stall result"
        );
        let back: SubstepEvent = serde_json::from_str(&json).expect("deserialize SHALL succeed");
        match back {
            SubstepEvent::ScrollAttempt {
                from, to, result, ..
            } => {
                assert_eq!(from.x, 10);
                assert_eq!(to.y, 50);
                assert!(matches!(
                    result,
                    ScrollAttemptResult::Stall { count: 2, max: 3 }
                ));
            }
            other => panic!("expected ScrollAttempt, got {other:?}"),
        }
    }

    #[test]
    fn branch_taken_names_the_arm_by_index_and_condition() {
        let kind = EventKind::BranchTaken {
            block_name: "login".into(),
            iteration: 1,
            taken: BranchTaken::Arm {
                index: 1,
                condition: "if_visible \"Home\"".into(),
            },
            goto: "home".into(),
            waited_ms: 420,
        };
        let json = serde_json::to_string(&kind).expect("serialize");
        assert_eq!(
            json,
            r#"{"BranchTaken":{"block_name":"login","iteration":1,"taken":{"by":"arm","index":1,"condition":"if_visible \"Home\""},"goto":"home","waited_ms":420}}"#
        );
        assert_eq!(
            serde_json::to_string(&BranchTaken::Else).expect("serialize"),
            r#"{"by":"else"}"#
        );
        let back: EventKind = serde_json::from_str(&json).expect("deserialize");
        assert!(matches!(
            back,
            EventKind::BranchTaken {
                taken: BranchTaken::Arm { index: 1, .. },
                ..
            }
        ));
    }

    // 20. Device-recovery events serialize to the externally-tagged wire
    //     schema and round-trip. Guards the field set (device_id / duration_ms
    //     / success / detail) against drift, since these replaced the old
    //     FlowSkipped piggyback and consumers key on the variant name.
    #[test]
    fn device_recovered_serde_roundtrip() {
        let kind = EventKind::DeviceRecovered {
            device_id: "emulator-5554".into(),
            duration_ms: 17003,
            success: true,
            detail: "rebooted in 17003ms disk[host=42.0GiB device=12.3GiB]".into(),
        };
        let json = serde_json::to_string(&kind).expect("serialize SHALL succeed");
        assert_eq!(
            json,
            r#"{"DeviceRecovered":{"device_id":"emulator-5554","duration_ms":17003,"success":true,"detail":"rebooted in 17003ms disk[host=42.0GiB device=12.3GiB]"}}"#,
            "DeviceRecovered SHALL be externally tagged with its full field set"
        );
        let back: EventKind = serde_json::from_str(&json).expect("deserialize SHALL succeed");
        match back {
            EventKind::DeviceRecovered {
                device_id,
                duration_ms,
                success,
                ..
            } => {
                assert_eq!(device_id, "emulator-5554");
                assert_eq!(duration_ms, 17003);
                assert!(success);
            }
            other => panic!("expected DeviceRecovered, got {other:?}"),
        }
    }
}
