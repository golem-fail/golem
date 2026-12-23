//! An interactive session: one device and one driver that stay alive
//! across many operations, for an LLM or a person working step by step.
//!
//! A session holds a lease on its device, so no suite run takes the device
//! while the session is open. It keeps what separate one-step commands
//! would lose between calls: the driver (with its WebView inspector connection and IME state), the
//! variables, the step counter and the seeded RNG.
//!
//! A session runs one operation at a time. While one runs, [`Session::begin`]
//! refuses another with [`Begin::Busy`]; [`Session::wait`],
//! [`Session::status`] and [`Session::cancel`] still work. The outcome of
//! the last operation stays readable after it ends.
//!
//! Who owns a session is up to the caller: the daemon ties one to the
//! connection that opened it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use golem_devices::resource_manager::{DeviceLease, ResourceManager};
use golem_devices::DeviceInfo;
use golem_driver::PlatformDriver;
use golem_element::toon::{encode_tree, TreeHeader};
use tokio::time::Instant;

use crate::target::{self, TargetQuery};

/// How long a session waits with no operation before it ends.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// What to open a session on.
#[derive(Debug, Clone)]
pub struct OpenRequest {
    pub query: TargetQuery,
    pub project_root: PathBuf,
    pub child_env: Option<golem_common::command::ChildEnv>,
    /// Ends the session after this long with no operation.
    pub idle_timeout: Duration,
    /// What the steps an LLM writes may do. `None` for a session a person
    /// drives from the shell.
    pub policy: Option<golem_parser::policy::Policy>,
    /// Run this flow first, and open the session where it stops.
    pub flow: Option<FlowOpen>,
    /// Boot a shut-down device when no booted device fits.
    pub boot: bool,
    /// Seed the fake data, as `golem run --seed` does, to replay a run.
    pub seed: Option<u64>,
    /// Variables, as `golem run --var` sets them: above the flow's own.
    pub vars: Vec<(String, String)>,
    /// Open on the device-free stub driver. Debug builds only, for the
    /// tests of session clients.
    pub stub: bool,
    /// Whether the open runs the app's `install_script`.
    pub install: InstallMode,
    /// Where the session's token is indexed for the run viewer; none in
    /// tests.
    pub runs: Option<Arc<crate::viewer::Runs>>,
    /// The run viewer, which shows the session with `viewer.on`; none in
    /// tests.
    pub viewer: Option<Arc<crate::viewer::server::Viewer>>,
    /// Show the device and the browser in windows, for someone watching.
    pub headed: bool,
    /// The `[[apps]]` profile to use, as `golem run --profile`.
    pub profile: Option<String>,
}

/// Whether a session open installs its app.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InstallMode {
    /// Install an app that is not on the device; leave one that is, since
    /// it may hold state the user set up.
    #[default]
    Auto,
    /// Make sure the build on the device is the working tree's: the install
    /// cache decides whether to build and install.
    Always,
    /// Use the device as it is.
    Never,
}

impl std::str::FromStr for InstallMode {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "auto" => Ok(InstallMode::Auto),
            "always" => Ok(InstallMode::Always),
            "never" => Ok(InstallMode::Never),
            other => anyhow::bail!("install is \"auto\", \"always\" or \"never\", not {other:?}"),
        }
    }
}

/// The daemon-wide cap on the devices that sessions hold.
///
/// Several MCP servers can share one daemon and one host, for example
/// subagents or parallel worktrees. Each session takes a slot before it
/// picks a device, and holds it until the session ends. An open past the
/// cap waits: an LLM handles `pending`, while a refusal makes it retry or
/// give up.
pub struct Slots {
    permits: Arc<tokio::sync::Semaphore>,
    max: usize,
    /// What each held slot is for, by slot id: the device, once picked.
    holders: Arc<Mutex<Vec<(u64, String)>>>,
    next: AtomicU64,
}

/// One held slot, released on drop.
pub struct Slot {
    _permit: tokio::sync::OwnedSemaphorePermit,
    id: u64,
    holders: Arc<Mutex<Vec<(u64, String)>>>,
}

/// The default cap, when `GOLEM_SESSION_MAX_DEVICES` is not set.
pub const DEFAULT_MAX_SESSION_DEVICES: usize = 3;

impl Slots {
    pub fn new(max: usize) -> Slots {
        let max = max.max(1);
        Slots {
            permits: Arc::new(tokio::sync::Semaphore::new(max)),
            max,
            holders: Arc::default(),
            next: AtomicU64::new(1),
        }
    }

    /// The cap from `GOLEM_SESSION_MAX_DEVICES`, else the default.
    pub fn from_env() -> Slots {
        Slots::new(
            std::env::var("GOLEM_SESSION_MAX_DEVICES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(DEFAULT_MAX_SESSION_DEVICES),
        )
    }

    /// Take a slot, waiting while every slot is held. `waiting` gets the
    /// phase to show, again whenever the holders change.
    pub async fn take(&self, waiting: &(dyn Fn(String) + Send + Sync)) -> Slot {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let permit = loop {
            if let Ok(p) = self.permits.clone().try_acquire_owned() {
                break p;
            }
            waiting(self.waiting_phase());
            tokio::select! {
                p = self.permits.clone().acquire_owned() => {
                    break p.unwrap_or_else(|_| unreachable!("the slot semaphore is never closed"));
                }
                () = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        };
        self.holders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, "a session that is opening".into()));
        Slot {
            _permit: permit,
            id,
            holders: self.holders.clone(),
        }
    }

    fn waiting_phase(&self) -> String {
        let holders = self.holders.lock().unwrap_or_else(|e| e.into_inner());
        let names: Vec<&str> = holders.iter().map(|(_, h)| h.as_str()).collect();
        format!(
            "waiting for a device: {} of {} held by sessions ({}); GOLEM_SESSION_MAX_DEVICES sets the cap",
            names.len(),
            self.max,
            names.join(", ")
        )
    }
}

impl Slot {
    /// Name what the slot holds, for the phase of an open that waits.
    fn hold(&self, what: String) {
        if let Some(h) = self
            .holders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter_mut()
            .find(|(id, _)| *id == self.id)
        {
            h.1 = what;
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.holders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(id, _)| *id != self.id);
    }
}

/// A flow to run before the session takes over its device.
#[derive(Debug, Clone)]
pub struct FlowOpen {
    pub path: PathBuf,
    /// Stop before this step; without it, the session opens where the flow
    /// ends.
    pub stop_at: Option<golem_runner::context::StopAt>,
    /// Keep the session open at a failed step. Without it, a failure ends
    /// the flow as `golem run` would, teardown included, and no session
    /// opens.
    pub break_on_failure: bool,
    /// Skip the flow's `[[teardown]]` on every way the session ends.
    pub no_teardown: bool,
    /// Run the flow on the device-free stub driver. Debug builds only, for
    /// the tests.
    pub stub: bool,
}

/// One operation.
#[derive(Debug, Clone)]
pub enum Op {
    /// Run a step, given in the canonical notation; with `tree`, also read
    /// the visible tree after it. A step that passes goes into the draft,
    /// with `comment` above it.
    Act {
        step: String,
        tree: bool,
        comment: Option<String>,
    },
    /// Read the tree: the visible one, or the full one as a hint; as TOON,
    /// or with `json` as the element tree.
    Tree { full: bool, json: bool },
    /// Report what a selector matches, polling up to `timeout_ms`.
    Probe { selector: String, timeout_ms: u64 },
    /// Capture the screen as PNG.
    Screenshot,
    /// The flow draft as TOML.
    DraftShow,
    /// The draft's steps, each with its address and status.
    DraftSteps(crate::draft::StepsQuery),
    /// Run the draft on the device: from the start with `restart`, else
    /// from the cursor; stop before `stop_at` (`block` or `block:step`).
    DraftRun {
        restart: bool,
        stop_at: Option<String>,
    },
    /// Change the draft without touching the device.
    Edit(DraftEdit),
    /// Check the draft and write it to `path`.
    Export {
        path: PathBuf,
        overwrite: bool,
        /// Put a `load_mixin` step in place of each run of steps that
        /// starts at `at` (`main:3`) and matches the mixin.
        mixins: Vec<(String, String)>,
        /// Put `${x.key}` in place of the value of fixture key `qa.key` in
        /// the step at `at`.
        fixtures: Vec<(String, String)>,
    },
}

impl Op {
    pub fn name(&self) -> &'static str {
        match self {
            Op::Act { .. } => "act",
            Op::Tree { .. } => "tree",
            Op::Probe { .. } => "probe",
            Op::Screenshot => "screenshot",
            Op::DraftShow => "draft_show",
            Op::DraftSteps(_) => "draft_steps",
            Op::DraftRun { .. } => "draft_run",
            Op::Edit(e) => e.name(),
            Op::Export { .. } => "export_flow",
        }
    }
}

/// A change to the flow draft that does not touch the device.
#[derive(Debug, Clone)]
pub enum DraftEdit {
    FlowSet(crate::draft::FlowSet),
    AppSet(serde_json::Map<String, serde_json::Value>),
    BlockBegin {
        name: String,
        next: Option<String>,
    },
    BlockLink {
        block: String,
        next: Option<String>,
        branches: Option<Vec<serde_json::Value>>,
    },
    BlockSplit {
        at: String,
        name: String,
    },
    TeardownAdd {
        step: String,
        comment: Option<String>,
    },
    DataAdd(serde_json::Map<String, serde_json::Value>),
    /// A step that does not run, for a path the live session does not take.
    RecordOnly {
        step: String,
        comment: Option<String>,
    },
    /// Replace the step at `at` (`block:step`), its comment, or both; or,
    /// with `inline`, put a `load_mixin` step's own steps in its place.
    StepEdit {
        at: String,
        step: Option<String>,
        comment: Option<String>,
        inline: bool,
    },
    StepDelete {
        at: String,
    },
    /// Move the step at `from` so that it becomes step `to`.
    StepMove {
        from: String,
        to: String,
    },
    BlockRename {
        name: String,
        to: String,
    },
    BlockDelete {
        name: String,
    },
    /// Set `[flow.options]` keys; a null removes one.
    OptionsSet(serde_json::Map<String, serde_json::Value>),
    /// Set a block's own fields (`for_each`, `where` …); a null removes one.
    BlockSet {
        name: String,
        fields: serde_json::Map<String, serde_json::Value>,
    },
    /// Remove `[[teardown]]` step `n`, from 1.
    TeardownDelete(usize),
}

impl DraftEdit {
    fn name(&self) -> &'static str {
        match self {
            DraftEdit::FlowSet(_) => "flow_set",
            DraftEdit::AppSet(_) => "apps_set",
            DraftEdit::BlockBegin { .. } => "block_begin",
            DraftEdit::BlockLink { .. } => "block_link",
            DraftEdit::BlockSplit { .. } => "block_split",
            DraftEdit::TeardownAdd { .. } => "teardown_add",
            DraftEdit::DataAdd(_) => "data_add",
            DraftEdit::RecordOnly { .. } => "record_only",
            DraftEdit::StepEdit { .. } => "step_edit",
            DraftEdit::StepDelete { .. } => "step_delete",
            DraftEdit::StepMove { .. } => "step_move",
            DraftEdit::BlockRename { .. } => "block_rename",
            DraftEdit::BlockDelete { .. } => "block_delete",
            DraftEdit::OptionsSet(_) => "options_set",
            DraftEdit::BlockSet { .. } => "block_set",
            DraftEdit::TeardownDelete(_) => "teardown_delete",
        }
    }

    /// Apply the edit. An edit to a step returns the listing around it.
    fn apply(&self, draft: &mut crate::draft::Draft) -> Result<Option<String>> {
        let near =
            |draft: &crate::draft::Draft, (b, i): (usize, usize)| Some(draft.listing_near(b, i));
        let line = |step: &str| golem_parser::inline::parse_step_inline(step).map(|p| p.line);
        match self {
            DraftEdit::StepEdit {
                at, step, comment, ..
            } => {
                let step = step.as_deref().map(line).transpose()?;
                let shorter = match &step {
                    Some(s) => draft.shorter_timeout(at, s)?,
                    None => None,
                };
                let place = draft.step_edit(at, step.as_deref(), comment.as_deref())?;
                let listing = near(draft, place);
                return Ok(match shorter {
                    Some((before, after)) => Some(format!(
                        "note: {at} is unverified: its timeout went from {before}ms to {after}ms, shorter, so run it again\n{}",
                        listing.unwrap_or_default()
                    )),
                    None => listing,
                });
            }
            DraftEdit::StepDelete { at } => {
                let place = draft.step_delete(at)?;
                return Ok(near(draft, place));
            }
            DraftEdit::StepMove { from, to } => {
                let place = draft.step_move(from, to)?;
                return Ok(near(draft, place));
            }
            DraftEdit::BlockRename { name, to } => {
                let b = draft.block_rename(name, to)?;
                return Ok(near(draft, (b, 0)));
            }
            DraftEdit::BlockDelete { name } => {
                draft.block_delete(name)?;
                return Ok(None);
            }
            DraftEdit::BlockSplit { at, name } => {
                let b = draft.block_split_at(at, name)?;
                let old = at.split_once(':').map_or(at.as_str(), |(block, _)| block);
                return Ok(Some(format!(
                    "note: {old:?} now has next = {name:?}, and {name:?} took over {old:?}'s next and branches; block_link changes either\n{}",
                    draft.listing_near(b, 0)
                )));
            }
            _ => {}
        }
        self.apply_add(draft).map(|()| None)
    }

    fn apply_add(&self, draft: &mut crate::draft::Draft) -> Result<()> {
        // A step that will not run is still checked as one.
        let line = |step: &str| golem_parser::inline::parse_step_inline(step).map(|p| p.line);
        match self {
            DraftEdit::FlowSet(set) => draft.flow_set(set),
            DraftEdit::AppSet(app) => draft.app_set(app),
            DraftEdit::BlockBegin { name, next } => draft.block_begin(name, next.as_deref()),
            DraftEdit::BlockLink {
                block,
                next,
                branches,
            } => draft.block_link(block, next.as_deref(), branches.as_deref()),
            DraftEdit::TeardownAdd { step, comment } => {
                draft.teardown_add(&line(step)?, comment.as_deref())
            }
            DraftEdit::DataAdd(row) => draft.data_add(row),
            DraftEdit::RecordOnly { step, comment } => {
                draft.record_unverified(&line(step)?, comment.as_deref())
            }
            DraftEdit::OptionsSet(options) => draft.options_set(options),
            DraftEdit::BlockSet { name, fields } => draft.block_set(name, fields),
            DraftEdit::TeardownDelete(n) => draft.teardown_delete(*n),
            DraftEdit::StepEdit { .. }
            | DraftEdit::StepDelete { .. }
            | DraftEdit::StepMove { .. }
            | DraftEdit::BlockRename { .. }
            | DraftEdit::BlockDelete { .. }
            | DraftEdit::BlockSplit { .. } => Ok(()),
        }
    }
}

/// What an operation produced.
#[derive(Debug, Clone)]
pub enum OpResult {
    Act {
        passed: bool,
        /// The step's TOON line.
        toon: String,
        /// The step as `results.json` records it.
        step: serde_json::Value,
        tree: Option<String>,
    },
    Tree(String),
    Probe {
        toon: String,
        json: serde_json::Value,
    },
    Screenshot {
        png: Vec<u8>,
    },
    Draft(String),
    /// A draft edit applied; where the next step goes.
    Edited(String),
    Exported {
        path: PathBuf,
        steps: usize,
        /// The count of steps with each status, as text.
        counts: String,
        unverified: Vec<String>,
        warnings: Vec<String>,
        /// Each run of steps in the file that a mixin holds.
        hints: Vec<String>,
    },
    /// The session holds its device now.
    Opened {
        device: String,
        udid: String,
        bundle: String,
        /// For a flow open: the flow run's TOON report, and where it stopped.
        flow: Option<String>,
        /// The fake data's seed: pass it to `seed` to replay this session.
        seed: u64,
        /// What the open did about installing the app, or why the build
        /// on the device may be old.
        install: Option<String>,
        /// The URL that shows the session in a browser, with `viewer.on`.
        watch: Option<String>,
    },
    /// The operation could not run, or the driver failed under it.
    Failed(String),
    Cancelled,
}

/// A finished operation.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub op_id: u64,
    pub op: &'static str,
    pub result: OpResult,
}

/// The operation in progress.
#[derive(Debug, Clone)]
pub struct Running {
    pub op_id: u64,
    pub op: &'static str,
    /// What it is doing now, for example `act tap:on_text="OK"`.
    pub phase: String,
    pub started: Instant,
}

/// What a session is doing.
#[derive(Debug, Clone)]
pub enum Status {
    Idle {
        since: Instant,
        last: Option<Outcome>,
    },
    Busy(Running),
    /// The session ended; operations are refused.
    Ended(String),
}

/// The answer to [`Session::begin`].
#[derive(Debug)]
pub enum Begin {
    Started(u64),
    Busy(Running),
    Ended(String),
}

/// The answer to [`Session::wait`].
#[derive(Debug, Clone)]
pub enum Waited {
    Done(Outcome),
    /// Still running when the wait ran out.
    Pending(Running),
    /// Nothing ran: the session is idle with no outcome to report.
    Nothing,
    Ended(String),
}

/// A step log entry.
#[derive(Debug, Clone)]
pub struct LogEntry {
    pub op_id: u64,
    pub op: &'static str,
    pub summary: String,
    pub at: std::time::SystemTime,
}

/// The state an operation works on. One operation holds it at a time.
struct Work {
    /// The app the session names, as `--bundle` gave it; empty when the
    /// session names it through `apps`, or names none.
    bundle: String,
    device: DeviceInfo,
    driver: Arc<dyn PlatformDriver>,
    leases: Vec<DeviceLease>,
    /// The flow the session opened from: its teardown runs on close.
    flow: Option<golem_parser::FlowFile>,
    /// The `.test.toml` being written from the steps that pass.
    draft: crate::draft::Draft,
    base_timeout_ms: u64,
    teardown_on_close: bool,
    project_root: PathBuf,
    capture: golem_runner::capture::CaptureConfig,
    apps: Vec<golem_parser::AppConfig>,
    child_env: Option<golem_common::command::ChildEnv>,
    vars: golem_vars::VariableStore,
    step_count: u64,
    rng: golem_vars::seed::FakeRng,
    browser: Arc<tokio::sync::Mutex<golem_runner::browser::BrowserSlot>>,
    log: Vec<LogEntry>,
    /// The session's place under the device cap.
    slot: Option<Slot>,
    /// Restarts the companion when it dies. `None` on the stub driver.
    recovery: Option<Arc<dyn golem_runner::recovery::CompanionRecovery>>,
    /// What the steps an LLM writes may do; `None` allows everything.
    policy: Option<golem_parser::policy::Policy>,
    approvals: Approvals,
    /// The mixin hints already given, so each shows once.
    hinted: std::collections::HashSet<String>,
    /// The mixins and fixture values the draft can load, and when golem
    /// read them: finding them walks the project, which is too slow for
    /// every `act`.
    reusable: Option<(Instant, Reusable)>,
    /// The session's folder in the run history, with its event log.
    record: Record,
}

/// A session's folder in the run history: its `events.jsonl`, and the
/// screenshots of the steps that fail. Held until the session ends, so the
/// folder shows as open and pruning leaves it alone.
#[derive(Default)]
struct Record {
    dir: Option<PathBuf>,
    log: Arc<Mutex<Option<golem_report::event_log::EventLog>>>,
    _lock: Option<golem_report::history::RunLock>,
    _live: Option<crate::viewer::LiveRun>,
    /// The viewer that shows the session, and its token, with `viewer.on`.
    watched: Option<(Arc<crate::viewer::server::Viewer>, String)>,
}

impl Drop for Record {
    fn drop(&mut self) {
        if let Some((viewer, token)) = &self.watched {
            viewer.detach(std::slice::from_ref(token), crate::viewer::AFTER_RUN);
        }
    }
}

impl Record {
    /// A new folder under the project's results, or none when it cannot be
    /// created, which does not stop the session.
    fn begin(project_root: &Path, runs: Option<&Arc<crate::viewer::Runs>>) -> Record {
        let root = project_root.join(".golem/results");
        let token = golem_report::history::new_token(SystemTime::now());
        let (dir, lock) = match golem_report::history::begin_session(&root, &token) {
            Ok(made) => made,
            Err(e) => {
                eprintln!(
                    "  [session] could not create the session's folder under {}: {e}",
                    root.display()
                );
                return Record::default();
            }
        };
        let log = match golem_report::event_log::EventLog::create(&dir) {
            Ok(log) => Some(log),
            Err(e) => {
                eprintln!(
                    "  [session] could not create the event log in {}: {e}",
                    dir.display()
                );
                None
            }
        };
        let live = runs.and_then(|runs| match runs.begin(&dir, &token) {
            Ok(live) => Some(live),
            Err(e) => {
                eprintln!(
                    "  [session] could not write the session's token in {}: {e}",
                    dir.display()
                );
                None
            }
        });
        Record {
            dir: Some(dir),
            log: Arc::new(Mutex::new(log)),
            _lock: Some(lock),
            _live: live,
            watched: None,
        }
    }

    /// Write the events of `subs` to the log until its senders are dropped.
    /// Subscribe before the first event: a later subscriber misses it.
    fn follow(
        &self,
        subs: &golem_events::channel::EventSubscriptions,
    ) -> tokio::task::JoinHandle<()> {
        let mut events = subs.subscribe();
        let log = self.log.clone();
        tokio::spawn(async move {
            let mut missed = 0;
            while let Some(event) =
                golem_events::channel::recv_lossy(&mut events, &mut missed).await
            {
                let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(Err(e)) = log.as_mut().map(|l| l.write(&event)) {
                    eprintln!("  [session] stopped writing the event log: {e}");
                    *log = None;
                }
            }
        })
    }
}

/// Wait for `writer` to write what its channel still holds. Bounded: a
/// sender that outlives the operation would otherwise hold it forever.
async fn finish_writing(writer: tokio::task::JoinHandle<()>) {
    let mut writer = writer;
    if tokio::time::timeout(Duration::from_secs(5), &mut writer)
        .await
        .is_err()
    {
        writer.abort();
    }
}

/// The `ask` steps of a session, by [`step_key`]: refused once, then
/// allowed until the session ends.
#[derive(Default)]
struct Approvals {
    asked: std::collections::HashSet<u64>,
    approved: std::collections::HashSet<u64>,
}

/// Restart a dead companion on the session's device, and point the
/// session's driver at the new one. The suite's `CompanionRecoveryImpl`
/// does the same with the suite's registration server; a session has
/// none, so it starts the companion as `golem tree` does.
struct SessionRecovery {
    device: DeviceInfo,
    driver: Arc<dyn PlatformDriver>,
    /// The app to re-target on iOS, where a new companion drives no app
    /// until one is launched. Empty when the session names none.
    bundle: String,
}

#[async_trait::async_trait]
impl golem_runner::recovery::CompanionRecovery for SessionRecovery {
    async fn restart_and_reconnect(&self) -> Result<()> {
        let (port, _) = crate::suite::start_companion_for_device(&self.device).await?;
        self.driver.reconnect(port);
        // `launch_app` on the iOS companion activates a running app without
        // restarting it. Android's tree covers the whole screen, and its
        // launch could restart the app, so it is left alone.
        if self.device.platform == golem_devices::Platform::Ios && !self.bundle.is_empty() {
            let _ = self.driver.launch_app(&self.bundle).await;
        }
        Ok(())
    }
}

/// An open session.
pub struct Session {
    idle_timeout: Duration,
    status: Arc<Mutex<Status>>,
    changed: Arc<tokio::sync::Notify>,
    /// `None` until the session holds a device.
    work: Arc<tokio::sync::Mutex<Option<Work>>>,
    /// Set with `work`, apart from it: an operation holds `work` while it
    /// runs, and a stuck operation is when the app's log matters most.
    logs: Arc<Mutex<Option<LogSource>>>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    next_op: AtomicU64,
}

/// What `app_logs` reads the device log with, and what `device` reports.
#[derive(Clone)]
struct LogSource {
    driver: Arc<dyn PlatformDriver>,
    apps: Vec<golem_parser::AppConfig>,
    opened: SystemTime,
    device: String,
    platform: String,
}

impl LogSource {
    fn of(work: &Work, opened: SystemTime) -> LogSource {
        LogSource {
            driver: work.driver.clone(),
            apps: work.apps.clone(),
            opened,
            device: format!("{}/{}", work.device.platform, work.device.name),
            platform: work.device.platform.to_string(),
        }
    }
}

/// What `app_logs` shows.
#[derive(Debug, Clone, Default)]
pub struct LogsRequest {
    /// Seconds back from now; by default, from when the session opened.
    pub since_secs: Option<u64>,
    /// Only lines whose tag or message contains this, in any case.
    pub filter: Option<String>,
    /// The most lines to show besides crash lines.
    pub limit: Option<usize>,
    /// The app's name or bundle; by default, the session's target app.
    pub app: Option<String>,
}

impl Session {
    /// Start opening a session. The open is the session's first operation,
    /// so `wait`, `status` and `cancel` work while it runs: a flow open can
    /// build, install and boot for minutes.
    pub fn start(
        req: OpenRequest,
        resource_mgr: Arc<ResourceManager>,
        install_cache: golem_runner::installer::InstallCache,
        slots: Arc<Slots>,
    ) -> Session {
        let session = Session::empty(req.idle_timeout);
        let phase = session.status.clone();
        let logs = session.logs.clone();
        let opened = SystemTime::now();
        session.run(
            "session_open",
            match &req.flow {
                Some(f) => format!("opening from {}", f.path.display()),
                None => "opening".to_string(),
            },
            move |slot| {
                Box::pin(async move {
                    open(
                        req,
                        resource_mgr,
                        install_cache,
                        &slots,
                        slot,
                        phase,
                        (logs, opened),
                    )
                    .await
                })
            },
        );
        session
    }

    /// A session on an already-resolved device and driver.
    pub fn from_parts(parts: Parts, idle_timeout: Duration) -> Session {
        let session = Session::empty(idle_timeout);
        let bundle = parts.bundle.clone();
        let work = Work::from_parts(parts);
        let mut source = LogSource::of(&work, SystemTime::now());
        if source.apps.is_empty() && !bundle.is_empty() {
            source.apps.push(bundle_app(&bundle));
        }
        *session.logs.lock().unwrap_or_else(|e| e.into_inner()) = Some(source);
        *session
            .work
            .try_lock()
            .unwrap_or_else(|_| unreachable!("a new session's work is unlocked")) = Some(work);
        session
    }

    fn empty(idle_timeout: Duration) -> Session {
        Session {
            idle_timeout,
            status: Arc::new(Mutex::new(Status::Idle {
                since: Instant::now(),
                last: None,
            })),
            changed: Arc::new(tokio::sync::Notify::new()),
            work: Arc::new(tokio::sync::Mutex::new(None)),
            logs: Arc::new(Mutex::new(None)),
            task: Mutex::new(None),
            next_op: AtomicU64::new(1),
        }
    }

    pub fn idle_timeout(&self) -> Duration {
        self.idle_timeout
    }

    /// Start `op` unless another is running or the session has ended.
    pub fn begin(&self, op: Op) -> Begin {
        let name = op.name();
        let phase = phase_of(&op);
        let status = self.status.clone();
        self.run_checked(name, phase, move |slot| {
            Box::pin(async move {
                let mut slot = slot;
                let Some(work) = slot.as_mut() else {
                    return OpResult::Failed("the session holds no device".into());
                };
                let result = run_op(work, &op, &status).await;
                work.log.push(LogEntry {
                    op_id: 0,
                    op: op.name(),
                    summary: summary_of(&op, &result),
                    at: std::time::SystemTime::now(),
                });
                result
            })
        })
    }

    fn run<F>(&self, name: &'static str, phase: String, body: F) -> u64
    where
        F: FnOnce(tokio::sync::OwnedMutexGuard<Option<Work>>) -> OpFuture + Send + 'static,
    {
        match self.run_checked(name, phase, body) {
            Begin::Started(id) => id,
            _ => unreachable!("a new session is idle"),
        }
    }

    fn run_checked<F>(&self, name: &'static str, phase: String, body: F) -> Begin
    where
        F: FnOnce(tokio::sync::OwnedMutexGuard<Option<Work>>) -> OpFuture + Send + 'static,
    {
        let op_id = {
            let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
            match &*status {
                Status::Busy(running) => return Begin::Busy(running.clone()),
                Status::Ended(reason) => return Begin::Ended(reason.clone()),
                Status::Idle { .. } => {}
            }
            let op_id = self.next_op.fetch_add(1, Ordering::Relaxed);
            *status = Status::Busy(Running {
                op_id,
                op: name,
                phase,
                started: Instant::now(),
            });
            op_id
        };
        let status = self.status.clone();
        let changed = self.changed.clone();
        let work = self.work.clone();
        let task = tokio::spawn(async move {
            let slot = work.lock_owned().await;
            let result = body(slot).await;
            finish(
                &status,
                &changed,
                Outcome {
                    op_id,
                    op: name,
                    result,
                },
            );
        });
        *self.task.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
        Begin::Started(op_id)
    }

    /// Wait up to `timeout` for the running operation, or report the last
    /// outcome when none is running.
    pub async fn wait(&self, timeout: Duration) -> Waited {
        let deadline = Instant::now() + timeout;
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.status() {
                Status::Idle { last: Some(o), .. } => return Waited::Done(o),
                Status::Idle { last: None, .. } => return Waited::Nothing,
                Status::Ended(reason) => return Waited::Ended(reason),
                Status::Busy(running) => {
                    if Instant::now() >= deadline {
                        return Waited::Pending(running);
                    }
                    // On the deadline, loop to answer with the current phase,
                    // which may have changed without a notify.
                    tokio::select! {
                        () = notified => {}
                        () = tokio::time::sleep_until(deadline) => {}
                    }
                }
            }
        }
    }

    pub fn status(&self) -> Status {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Stop the running operation, if any, and record it as cancelled.
    /// Returns once the operation has stopped, so its driver calls are
    /// over before anything else uses the device.
    pub async fn cancel(&self) -> bool {
        let Status::Busy(running) = self.status() else {
            return false;
        };
        let task = self.task.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
        finish(
            &self.status,
            &self.changed,
            Outcome {
                op_id: running.op_id,
                op: running.op,
                result: OpResult::Cancelled,
            },
        );
        true
    }

    /// End the session: stop any operation, run the flow's teardown when
    /// `run_teardown` (an explicit close) and the session opened from a flow,
    /// close its browser, then release the device. The device is not shut
    /// down: the daemon does that when it exits.
    pub async fn close(&self, reason: &str, run_teardown: bool) -> Option<String> {
        self.cancel().await;
        {
            let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(&*status, Status::Ended(_)) {
                return None;
            }
            *status = Status::Ended(reason.to_string());
        }
        *self.logs.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.changed.notify_waiters();
        let mut slot = self.work.lock().await;
        let mut notes = None;
        if let Some(work) = slot.as_mut() {
            notes = finish_work(work, run_teardown).await;
            golem_driver::ime::restore(std::slice::from_ref(&work.device.udid)).await;
            golem_devices::settings::restore(std::slice::from_ref(&work.device.udid)).await;
        }
        *slot = None;
        notes
    }

    /// How long the session has had no operation running. Zero while one
    /// runs, so a long operation never counts toward the idle timeout.
    pub fn idle_for(&self) -> Duration {
        match self.status() {
            Status::Idle { since, .. } => since.elapsed(),
            _ => Duration::ZERO,
        }
    }

    /// Whether the idle timeout has passed.
    pub fn expired(&self) -> bool {
        self.idle_for() >= self.idle_timeout
    }

    /// The device the session holds, as `platform/name`; `None` while it
    /// opens and after it ends.
    pub fn device(&self) -> Option<String> {
        self.logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|s| s.device.clone())
    }

    /// The app's device log lines as TOON, crash lines first. Runs beside
    /// any operation: it reads the device log from the host, not through
    /// the companion.
    pub async fn app_logs(&self, req: &LogsRequest) -> Result<String> {
        let source = self.logs.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(source) = source else {
            if let Status::Ended(reason) = self.status() {
                anyhow::bail!("the session ended: {reason}");
            }
            anyhow::bail!("the session holds no device yet");
        };
        let id = |a: &golem_parser::AppConfig| {
            a.bundle_for(&source.platform)
                .map(|b| b.map(str::to_string))
        };
        let bundle = match &req.app {
            None => source.apps.first().map(id).transpose()?.flatten(),
            Some(app) => Some(
                match source.apps.iter().find(|a| &a.name == app) {
                    Some(a) => id(a)?,
                    None => None,
                }
                .unwrap_or_else(|| app.clone()),
            ),
        }
        .filter(|b| !b.is_empty())
        .ok_or_else(|| anyhow::anyhow!("the session targets no app; pass `app`"))?;
        let since = match req.since_secs {
            Some(secs) => SystemTime::now()
                .checked_sub(Duration::from_secs(secs))
                .unwrap_or(SystemTime::UNIX_EPOCH),
            None => source.opened,
        };
        let lines = source.driver.app_logs(&bundle, since).await?;
        let selection = golem_driver::logs::select(
            lines,
            req.filter.as_deref(),
            req.limit.unwrap_or(golem_driver::logs::DEFAULT_LIMIT),
        );
        Ok(golem_driver::logs::render(
            &bundle,
            &selection,
            &chrono::Local,
        ))
    }

    /// The operations so far, oldest first.
    pub async fn log(&self) -> Vec<LogEntry> {
        self.work
            .lock()
            .await
            .as_ref()
            .map(|w| w.log.clone())
            .unwrap_or_default()
    }
}

type OpFuture = std::pin::Pin<Box<dyn std::future::Future<Output = OpResult> + Send>>;

/// What [`Session::from_parts`] takes.
pub struct Parts {
    pub device: DeviceInfo,
    pub bundle: String,
    pub driver: Arc<dyn PlatformDriver>,
    pub lease: Option<DeviceLease>,
    pub project_root: PathBuf,
    pub apps: Vec<golem_parser::AppConfig>,
    pub child_env: Option<golem_common::command::ChildEnv>,
}

/// The stub driver's bundle, for a session on it.
fn stub_bundle(stub: bool) -> Option<String> {
    #[cfg(debug_assertions)]
    if stub {
        return Some(golem_driver::stub::STUB_BUNDLE_ID.to_string());
    }
    let _ = stub;
    None
}

/// The parts of a session on the device-free stub driver. Debug builds
/// only, as the stub driver is.
#[cfg(debug_assertions)]
fn stub_parts(project_root: PathBuf) -> Parts {
    let device = DeviceInfo {
        name: "Stub Device".into(),
        udid: "stub-session".into(),
        platform: golem_devices::Platform::Android,
        device_type: golem_devices::DeviceType::Phone,
        os_major: 0,
        os_version: "0".into(),
        state: golem_devices::DeviceState::Booted,
        physical: false,
        playstore: false,
        screen_width: None,
        screen_height: None,
        screen_scale: None,
        last_booted: None,
        runtime_id: None,
        device_type_id: None,
    };
    Parts {
        device,
        bundle: golem_driver::stub::STUB_BUNDLE_ID.into(),
        driver: Arc::new(golem_driver::stub::StubDriver::new(1, Default::default())),
        lease: None,
        project_root,
        apps: Vec::new(),
        child_env: None,
    }
}

impl Work {
    /// The session's app: its bundle, else the first app's.
    fn app_bundle(&self) -> Option<&str> {
        Some(self.bundle.as_str())
            .filter(|b| !b.is_empty())
            .or_else(|| {
                self.apps.first().and_then(|a| {
                    a.bundle_for(&self.device.platform.to_string())
                        .ok()
                        .flatten()
                })
            })
    }
}

impl Work {
    fn from_parts(parts: Parts) -> Work {
        let mut vars = golem_vars::VariableStore::new();
        vars.push_scope(golem_vars::Scope::new(golem_vars::ScopeLevel::Flow));
        let draft = new_draft(&parts.device, &parts.apps);
        Work {
            bundle: parts.bundle,
            capture: capture_for(
                &parts.project_root.join(".golem/results"),
                &parts.device.name,
                None,
            ),
            device: parts.device,
            driver: parts.driver,
            leases: parts.lease.into_iter().collect(),
            flow: None,
            draft,
            base_timeout_ms: golem_runner::policy::DEFAULT_BASE_TIMEOUT_MS,
            teardown_on_close: false,
            project_root: parts.project_root,
            apps: parts.apps,
            child_env: parts.child_env,
            vars,
            step_count: 0,
            rng: golem_vars::seed::FakeRng::from_optional_seed(None),
            browser: Default::default(),
            log: Vec::new(),
            slot: None,
            recovery: None,
            policy: None,
            approvals: Approvals::default(),
            hinted: Default::default(),
            reusable: None,
            record: Record::default(),
        }
    }
}

/// A new draft for a session on `device`, with the session's first app.
/// Its bundle is written only for an app `golem.toml` does not register:
/// `bundle_app` names such an app by its bundle.
fn new_draft(device: &DeviceInfo, apps: &[golem_parser::AppConfig]) -> crate::draft::Draft {
    let os = format!("{}:latest", device.platform);
    let app = apps.first().and_then(|a| {
        let bundle = a.bundle_for(&device.platform.to_string()).ok().flatten()?;
        let unregistered = (a.name == bundle).then_some(bundle);
        Some((a.name.as_str(), unregistered))
    });
    crate::draft::Draft::new("New flow", app.map(|(n, b)| (n, b, os.as_str())))
}

/// A failed step's screenshot and tree go to `session/<device>/` in
/// `output_dir`, so the step's result can name them as a run's does.
fn capture_for(
    output_dir: &Path,
    device_name: &str,
    live: Option<golem_runner::capture::LiveFrames>,
) -> golem_runner::capture::CaptureConfig {
    golem_runner::capture::CaptureConfig {
        output_dir: output_dir.to_path_buf(),
        flow_name: "session".into(),
        device_name: device_name.into(),
        live,
        ..Default::default()
    }
}

/// Run the teardown when asked and there is one, then close the browser.
/// Returns the teardown's notes.
async fn finish_work(work: &mut Work, run_teardown: bool) -> Option<String> {
    let Work {
        device,
        driver,
        project_root,
        capture,
        child_env,
        vars,
        step_count,
        browser,
        flow,
        base_timeout_ms,
        teardown_on_close,
        ..
    } = work;
    let empty = golem_parser::FlowFile {
        flow: golem_parser::FlowMeta {
            name: "session".into(),
            start: None,
            seed: None,
            tags: Vec::new(),
            explicit_only: false,
            vars: Default::default(),
            apps: Vec::new(),
            options: None,
        },
        block: Vec::new(),
        data: Vec::new(),
        teardown: Vec::new(),
    };
    let flow = flow.as_ref().unwrap_or(&empty);
    let ctx = golem_runner::context::ExecutionContext {
        device: Some(device),
        child_env: child_env.as_ref(),
        global_step_index: *step_count,
        browser: browser.clone(),
        ..golem_runner::context::ExecutionContext::new(
            project_root,
            project_root,
            capture,
            "session",
        )
    };
    let mut result = Ok(golem_runner::executor::FlowResult {
        success: true,
        warnings: Vec::new(),
        failed_step: None,
        failed_block: None,
        failed_action: None,
        failed_reason: None,
        failed_code: None,
        barrier_aborted: false,
        perf_snapshots: Vec::new(),
        recordings: Vec::new(),
        a11y_audits: Vec::new(),
    });
    let teardown = run_teardown && *teardown_on_close && !flow.teardown.is_empty();
    golem_runner::executor::finish_flow(
        flow,
        driver.as_ref(),
        vars,
        *base_timeout_ms,
        &ctx,
        teardown,
        &mut result,
    )
    .await;
    let warnings = result.map(|r| r.warnings).unwrap_or_default();
    match (teardown, warnings.is_empty()) {
        (false, _) => None,
        (true, true) => Some("teardown ran".into()),
        (true, false) => Some(format!("teardown ran: {}", warnings.join("; "))),
    }
}

/// The session open: select, lease, connect; or for a flow, run it as a
/// one-flow suite that hands its device over.
async fn open(
    req: OpenRequest,
    resource_mgr: Arc<ResourceManager>,
    install_cache: golem_runner::installer::InstallCache,
    slots: &Slots,
    mut slot: tokio::sync::OwnedMutexGuard<Option<Work>>,
    status: Arc<Mutex<Status>>,
    (logs, opened): (Arc<Mutex<Option<LogSource>>>, SystemTime),
) -> OpResult {
    let phase = status.clone();
    let held = slots
        .take(&move |text| {
            if let Ok(mut s) = phase.lock() {
                if let Status::Busy(r) = &mut *s {
                    r.phase = text;
                }
            }
        })
        .await;
    #[cfg(debug_assertions)]
    let stubbed = req
        .stub
        .then(|| Work::from_parts(stub_parts(req.project_root.clone())));
    #[cfg(not(debug_assertions))]
    let stubbed: Option<Work> = None;
    let mut record = Record::begin(&req.project_root, req.runs.as_ref());
    let watch = match &req.viewer {
        Some(viewer) => {
            crate::ipc::watch(viewer, record._live.as_ref())
                .await
                .map(|(url, token)| {
                    record.watched = Some((viewer.clone(), token));
                    url
                })
        }
        None => None,
    };
    let result = match stubbed {
        Some(work) => Ok((work, None, None)),
        None => match req.flow.clone() {
            None => open_device(&req, &resource_mgr, &install_cache, &status, &record).await,
            Some(f) => open_flow(&req, f, resource_mgr, install_cache, &status, &record)
                .await
                .map(|(work, report)| (work, report, None)),
        },
    };
    match result {
        Ok((mut work, flow_report, install)) => {
            work.policy = req.policy.clone();
            if let Some(dir) = &record.dir {
                let live = record.watched.as_ref().map(|(viewer, token)| {
                    let holds = viewer.holds().clone();
                    let token = token.clone();
                    golem_runner::capture::LiveFrames::new(Arc::new(move || holds.watched(&token)))
                });
                work.capture = capture_for(dir, &work.device.name, live);
            }
            work.record = record;
            if req.flow.is_none() {
                work.rng = golem_vars::seed::FakeRng::from_optional_seed(req.seed);
                for (k, v) in &req.vars {
                    work.vars.set_in_scope(
                        golem_vars::ScopeLevel::Cli,
                        k.clone(),
                        golem_vars::VarValue::String(v.clone()),
                    );
                }
            }
            let bundle = stub_bundle(req.stub).unwrap_or_else(|| {
                work.apps
                    .first()
                    .and_then(|a| {
                        a.bundle_for(&work.device.platform.to_string())
                            .ok()
                            .flatten()
                    })
                    .map(str::to_string)
                    .unwrap_or_default()
            });
            let out = OpResult::Opened {
                device: format!("{}/{}", work.device.platform, work.device.name),
                udid: work.device.udid.clone(),
                bundle: bundle.clone(),
                flow: flow_report,
                seed: work.rng.seed(),
                install,
                watch,
            };
            held.hold(format!("{} ({})", work.device.name, work.device.udid));
            work.slot = Some(held);
            if !req.stub {
                work.recovery = Some(Arc::new(SessionRecovery {
                    device: work.device.clone(),
                    driver: work.driver.clone(),
                    bundle: bundle.clone(),
                }));
            }
            let mut source = LogSource::of(&work, opened);
            if source.apps.is_empty() && !bundle.is_empty() {
                source.apps.push(bundle_app(&bundle));
            }
            *logs.lock().unwrap_or_else(|e| e.into_inner()) = Some(source);
            *slot = Some(work);
            out
        }
        Err(e) => OpResult::Failed(format!("{e:#}")),
    }
}

/// Show the boot of `device` as the open's phase.
fn boot_phase(status: &Arc<Mutex<Status>>) -> impl Fn(&golem_devices::DeviceInfo) + Send + Sync {
    let status = status.clone();
    move |device| {
        if let Ok(mut s) = status.lock() {
            if let Status::Busy(r) = &mut *s {
                r.phase = format!("booting {} ({})", device.name, device.udid);
            }
        }
    }
}

const BRING_TO_FRONT_TIMEOUT: Duration = Duration::from_secs(60);

async fn open_device(
    req: &OpenRequest,
    resource_mgr: &Arc<ResourceManager>,
    install_cache: &golem_runner::installer::InstallCache,
    status: &Arc<Mutex<Status>>,
    record: &Record,
) -> Result<(Work, Option<String>, Option<String>)> {
    let (project, _) = crate::project::ProjectConfig::load_from(&req.project_root)?;
    let apps = crate::plan::pick_project_apps(
        &project.apps,
        req.profile.as_deref(),
        target_app(&req.query, &project.apps).as_deref(),
    )?;
    let selection = target::select_for_session(
        &req.query,
        &apps,
        resource_mgr,
        req.boot,
        req.headed,
        project.options.min_free_ram_mb,
        &boot_phase(status),
    )
    .await?;
    let lease = crate::interactive::lease(resource_mgr, &selection.device)?;
    // Before the companion starts: installing the app can end a running
    // XCTest session.
    let install = install_on_open(
        req,
        &apps,
        &project.apps,
        &selection.device,
        &selection.bundle,
        install_cache,
        status,
        record,
    )
    .await?;
    let target = target::connect(selection).await?;
    let mut apps = crate::interactive::app_configs(&apps);
    // The app the session targets first, so its bundle is the one reported.
    if let Some(i) = apps
        .iter()
        .position(|a| a.bundle.as_ref().is_some_and(|b| b.names(&target.bundle)))
    {
        apps.swap(0, i);
    } else if !target.bundle.is_empty() {
        apps.insert(0, bundle_app(&target.bundle));
    }
    let driver: Arc<dyn PlatformDriver> = Arc::from(target.driver());
    // `launch_app` activates a running app; it does not restart it.
    if !target.bundle.is_empty() {
        tokio::time::timeout(BRING_TO_FRONT_TIMEOUT, driver.launch_app(&target.bundle))
            .await
            .map_err(|_| anyhow::anyhow!("bringing {} to the front timed out", target.bundle))?
            .with_context(|| format!("could not bring {} to the front", target.bundle))?;
    }
    let mut work = Work::from_parts(Parts {
        device: target.device,
        bundle: target.bundle,
        driver,
        lease: Some(lease),
        project_root: req.project_root.clone(),
        apps,
        child_env: req.child_env.clone(),
    });
    work.browser = Arc::new(tokio::sync::Mutex::new(
        golem_runner::browser::BrowserSlot::new(golem_runner::browser::BrowserOptions {
            headless: !req.headed,
            ..Default::default()
        }),
    ));
    Ok((work, None, install))
}

/// Install the session's app as `req.install` says, when golem.toml gives
/// it an install script for the device's platform. Returns what to tell the
/// caller: that it installed the app, or that the build on the device was
/// made from other source. Fails, before any companion starts, for an app
/// that is not on the device when nothing will install it.
#[allow(clippy::too_many_arguments)]
async fn install_on_open(
    req: &OpenRequest,
    apps: &[golem_parser::ProjectAppConfig],
    all_apps: &[golem_parser::ProjectAppConfig],
    device: &golem_devices::DeviceInfo,
    bundle: &str,
    install_cache: &golem_runner::installer::InstallCache,
    status: &Arc<Mutex<Status>>,
    record: &Record,
) -> Result<Option<String>> {
    if bundle.is_empty() {
        return Ok(None);
    }
    let platform = device.platform.to_string();
    let app = apps
        .iter()
        .find(|a| a.bundle_for(&platform).ok().flatten() == Some(bundle));
    let script = app.and_then(|a| {
        a.install_script
            .as_ref()
            .and_then(|s| s.for_platform(&platform))
    });
    let installs = script.is_some() && req.install != InstallMode::Never;
    let on_device = if golem_runner::installed_state::queryable(device)
        && !(installs && req.install == InstallMode::Always)
    {
        Some(
            golem_runner::installed_state::query(device, bundle)
                .await
                .installed,
        )
    } else {
        None
    };
    let (Some(app), Some(script), true) = (app, script, installs) else {
        if on_device == Some(false) {
            let fix = if script.is_some() {
                "open with install \"auto\" to install it"
            } else {
                "give it an install_script in golem.toml (golem install-script writes one), \
                 or install it yourself"
            };
            return Err(golem_events::coded(
                golem_events::FailureCode::AppInstallScriptNotFound,
                anyhow::anyhow!(
                    "{bundle} is not installed on {} ({}); {fix}",
                    device.name,
                    device.udid
                ),
            ));
        }
        return Ok(None);
    };
    let root = req.project_root.clone();
    let fingerprint =
        tokio::task::spawn_blocking(move || golem_runner::fingerprint::Fingerprint::compute(&root))
            .await?;
    // A broken cache file reads as empty: every gate misses, so the
    // install runs, as `golem run` does.
    let _ = install_cache
        .load_persistent(req.project_root.join(".golem/install-cache.json"))
        .await;
    let mut install_env: Vec<(String, String)> = app
        .install_env
        .iter()
        .flatten()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    install_env.sort();
    let entry = crate::InstallEntry {
        platform: device.platform,
        app_name: app.name.clone(),
        bundle_id: bundle.to_string(),
        script_path: req.project_root.join(script),
        timeout_ms: app
            .install_timeout_ms
            .unwrap_or(golem_runner::installer::DEFAULT_INSTALL_TIMEOUT_MS),
        device_constraints: Vec::new(),
        install_env,
    };
    let settings = entry.settings();
    let recorded = install_cache.get_persistent(&device.udid, bundle).await;
    let built_from = recorded.as_ref().map(|e| e.fingerprint.clone());
    // Another profile of the app installs the same bundle from the same
    // source; its build is not this one's.
    let other_settings = recorded.is_some_and(|e| e.settings != settings);
    match install_step(
        req.install,
        on_device,
        built_from.as_ref(),
        &fingerprint,
        other_settings,
    ) {
        InstallStep::Leave => return Ok(None),
        InstallStep::LeaveStale => {
            return Ok(Some(format!(
                "{} on the device was built from other source than the working tree, or \
                 for another app entry (profile, install script or install_env); \
                 open with install \"always\" to rebuild it (golem's install templates \
                 keep the app's data)",
                app.name
            )))
        }
        InstallStep::Install => {}
    }
    if let Ok(mut s) = status.lock() {
        if let Status::Busy(r) = &mut *s {
            r.phase = format!("installing {} (a build can take minutes)", app.name);
        }
    }
    install_cache
        .begin_run(&fingerprint, &format!("{bundle}:{settings}"), false)
        .await;
    let (events, subs) = golem_events::channel::event_channel();
    let writer = record.follow(&subs);
    drop(subs);
    let installed = crate::suite::install_app(
        device,
        entry,
        install_cache,
        &req.project_root,
        &fingerprint,
        &req.vars,
        req.child_env.as_ref(),
        &events,
    )
    .await;
    drop(events);
    finish_writing(writer).await;
    installed?;
    Ok(Some(installed_note(
        &app.name,
        req.profile.as_deref(),
        all_apps,
    )))
}

/// What an install on open reports. When it built an app's default entry
/// and the app has profiles, it says so: an open that should have named
/// one has just spent a build.
fn installed_note(
    name: &str,
    profile: Option<&str>,
    all_apps: &[golem_parser::ProjectAppConfig],
) -> String {
    let profiles: Vec<&str> = all_apps
        .iter()
        .filter(|a| a.name == name)
        .filter_map(|a| a.profile.as_deref())
        .collect();
    match profile {
        None if !profiles.is_empty() => format!(
            "installed {name} (no profile; {} exists)",
            profiles.join(", ")
        ),
        _ => format!("installed {name}"),
    }
}

/// The golem.toml app a session open without a flow targets: the one it
/// names, the one whose bundle it gives, or the only one.
fn target_app(query: &TargetQuery, apps: &[golem_parser::ProjectAppConfig]) -> Option<String> {
    if let Some(name) = &query.app {
        return Some(name.clone());
    }
    if let Some(bundle) = &query.bundle {
        return apps
            .iter()
            .find(|a| {
                a.bundle
                    .as_ref()
                    .is_some_and(|b| b.ids().contains(&bundle.as_str()))
            })
            .map(|a| a.name.clone());
    }
    let mut names = apps.iter().map(|a| a.name.as_str());
    let first = names.next()?;
    names.all(|n| n == first).then(|| first.to_string())
}

/// What a session open does about an app that has an install script.
#[derive(Debug, PartialEq, Eq)]
enum InstallStep {
    Leave,
    /// Leave it, and say its build came from other source.
    LeaveStale,
    /// Install it, unless the install cache finds its build current.
    Install,
}

/// `on_device`: whether the app is on the device, `None` where golem can't
/// tell (a physical iPhone), which leaves it. `built_from`: the source the
/// install cache recorded for the build there, when golem installed it.
fn install_step(
    mode: InstallMode,
    on_device: Option<bool>,
    built_from: Option<&golem_runner::fingerprint::Fingerprint>,
    current: &golem_runner::fingerprint::Fingerprint,
    other_settings: bool,
) -> InstallStep {
    match (mode, on_device) {
        (InstallMode::Never, _) | (InstallMode::Auto, None) => InstallStep::Leave,
        (InstallMode::Always, _) | (InstallMode::Auto, Some(false)) => InstallStep::Install,
        (InstallMode::Auto, Some(true)) => {
            let stale = other_settings
                || current.is_some() && built_from.is_some_and(|b| b.is_some() && b != current);
            if stale {
                InstallStep::LeaveStale
            } else {
                InstallStep::Leave
            }
        }
    }
}

fn bundle_app(bundle: &str) -> golem_parser::AppConfig {
    golem_parser::AppConfig {
        name: bundle.into(),
        bundle: Some(bundle.into()),
        devices: Vec::new(),
        install_script: None,
        install_timeout_ms: None,
        install_env: None,
        profile: None,
        permissions: Default::default(),
    }
}

async fn open_flow(
    req: &OpenRequest,
    f: FlowOpen,
    resource_mgr: Arc<ResourceManager>,
    install_cache: golem_runner::installer::InstallCache,
    status: &Arc<Mutex<Status>>,
    record: &Record,
) -> Result<(Work, Option<String>)> {
    let path = if f.path.is_absolute() {
        f.path.clone()
    } else {
        req.child_env
            .as_ref()
            .and_then(|e| e.cwd.clone())
            .unwrap_or_else(|| req.project_root.clone())
            .join(&f.path)
    };
    let (project, _) = crate::project::ProjectConfig::load_from(&req.project_root)?;
    let stub = cfg!(debug_assertions) && f.stub;
    let (slot, warnings) = check_flow(
        &path,
        &project.apps,
        req.profile.as_deref(),
        &req.project_root,
        if stub {
            Some(
                req.query
                    .platform()
                    .unwrap_or(golem_devices::Platform::Android),
            )
        } else {
            req.query.platform()
        },
        f.stop_at.as_ref(),
    )
    .await?;
    let (platform, pin_udid) = if stub {
        (
            req.query
                .platform()
                .unwrap_or(golem_devices::Platform::Android),
            None,
        )
    } else {
        let selection = target::select_for_session(
            &flow_query(&req.query, &slot),
            &project.apps,
            &resource_mgr,
            req.boot,
            req.headed,
            project.options.min_free_ram_mb,
            &boot_phase(status),
        )
        .await?;
        (selection.device.platform, Some(selection.device.udid))
    };

    let slot: Arc<std::sync::Mutex<Option<crate::suite::Handoff>>> = Arc::default();
    let config = crate::suite::SuiteConfig {
        platform: Some(platform),
        stub_fail_on_runs: stub.then(Vec::new),
        seed: req.seed,
        vars: req.vars.clone(),
        output_dir: req.project_root.join(".golem/results"),
        project_root: req.project_root.clone(),
        project_apps: project.apps.clone(),
        device_settings: project.device_settings.clone(),
        no_teardown: f.no_teardown,
        record: false,
        no_record: true,
        trace: false,
        no_results: true,
        stream_human: false,
        child_env: req.child_env.clone().map(Arc::new),
        handoff: Some(crate::suite::HandoffRequest {
            slot: slot.clone(),
            stop_at: f.stop_at.clone(),
            break_on_failure: f.break_on_failure,
            pin_udid,
        }),
        no_build: req.install == InstallMode::Never,
        browser_headed: req.headed,
        profile: req.profile.clone(),
        ..crate::suite::SuiteConfig::default()
    };
    let (events, subs) = golem_events::channel::event_channel();
    let mut runner =
        crate::suite::SuiteRunner::with_resource_manager(config, resource_mgr, install_cache);
    runner.event_forwarder = Some(events);
    let passed: Passed = Arc::default();
    let mut phase = tokio::spawn(follow_phase(
        subs.subscribe(),
        status.clone(),
        passed.clone(),
        Arc::default(),
    ));
    let writer = record.follow(&subs);
    drop(subs);
    let report = runner.run_suite(std::slice::from_ref(&path)).await;
    drop(runner);
    finish_writing(writer).await;
    // The last step events can still be in the channel: give the follower
    // a moment to read them before it stops.
    let _ = tokio::time::timeout(Duration::from_millis(500), &mut phase).await;
    phase.abort();
    let report = report?;
    // The legend lines (`# …`) explain TOON to a first-time reader; a
    // session client reads many of these.
    let toon = golem_report::output::render(&report, &golem_report::output::OutputFormat::Toon)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.starts_with("# "))
        .map(|l| format!("{l}\n"))
        .collect::<String>();
    let handoff = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some(h) = handoff else {
        anyhow::bail!("the flow did not reach the session, so no session opened:\n{toon}");
    };
    let mut summary = toon;
    for w in &warnings {
        summary.push_str(&format!("warning: {w}\n"));
    }
    match (&h.failure, &h.stopped_at) {
        (Some(failure), _) => {
            summary.push_str(&format!("session open at the failed step: {failure}\n"))
        }
        (None, Some(stop)) => summary.push_str(&format!("session open before {stop}\n")),
        (None, None) => summary.push_str("session open at the end of the flow\n"),
    }
    let apps = h.flow.flow.apps.clone();
    let mut work = Work::from_parts(Parts {
        device: h.device,
        bundle: String::new(),
        driver: h.driver,
        lease: None,
        project_root: req.project_root.clone(),
        apps,
        child_env: req.child_env.clone(),
    });
    work.leases = h.leases;
    work.vars = h.vars;
    work.rng = h.rng;
    work.step_count = h.step_count;
    work.browser = h.browser;
    work.base_timeout_ms = h.base_timeout_ms;
    work.teardown_on_close = !f.no_teardown;
    work.flow = Some(h.flow);
    work.draft = crate::draft::Draft::from_file(&path)?;
    let passed = std::mem::take(&mut *passed.lock().unwrap_or_else(|e| e.into_inner()));
    if let Some(flow) = &work.flow {
        work.draft.mark_ran(flow, &passed)?;
    }
    let placed = match (h.stopped_at.as_ref().or(h.failed_at.as_ref()), &work.flow) {
        (Some(at), Some(flow)) => work.draft.place_cursor(flow, &at.block, at.step),
        _ => false,
    };
    // Blocks a mixin added are not in the file; record at the end then.
    if !placed {
        work.draft.insert_at_end();
    }
    Ok((work, Some(summary)))
}

/// The session's query, with the flow's device constraint filling each
/// field the session left open.
fn flow_query(query: &TargetQuery, slot: &crate::plan::DeviceSlot) -> TargetQuery {
    let mut q = query.clone();
    if q.os.is_none() {
        q.os = slot
            .platform
            .map(|p| target::OsQuery::of(p, slot.os_version.clone()));
    }
    q.device_type = q.device_type.or(slot.device_type);
    if q.device.is_none() {
        q.device = slot.name.clone();
    }
    q
}

/// Refuse a flow that would not run as one session on one device, that
/// fails the check `export_flow` runs, or that has no `stop_at`, before any
/// device work. Returns the flow's one device slot, and the warnings that
/// `golem run` would print.
async fn check_flow(
    path: &std::path::Path,
    apps: &[golem_parser::ProjectAppConfig],
    profile: Option<&str>,
    project_root: &std::path::Path,
    platform: Option<golem_devices::Platform>,
    stop_at: Option<&golem_runner::context::StopAt>,
) -> Result<(crate::plan::DeviceSlot, Vec<String>)> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let warnings = crate::plan::check_flow_text(&text, path, project_root)
        .with_context(|| path.display().to_string())?;
    if let Some(p) = profile {
        crate::plan::check_profile_known(p, &crate::plan::flow_app_summaries(path, apps)?)?;
    }
    let planned = crate::plan::plan(
        &[path.to_path_buf()],
        apps,
        project_root,
        platform,
        None,
        1,
        profile,
        false,
    )
    .await?;
    if let Some(failure) = planned.parse_failures.first() {
        anyhow::bail!("{}: {}", failure.path.display(), failure.error);
    }
    let slot = match planned.flow_runs.as_slice() {
        [run] if run.slots.len() == 1 => run.slots[0].clone(),
        [run] => anyhow::bail!(
            "the flow drives {} devices at once; a session holds one",
            run.slots.len()
        ),
        runs if platform.is_none() => anyhow::bail!(
            "the flow expands to {} runs; set os (for example os = \"ios\") so that it runs once on one device",
            runs.len()
        ),
        runs => anyhow::bail!(
            "the flow expands to {} runs on {}; a session runs it once on one device",
            runs.len(),
            platform.map_or_else(String::new, |p| p.to_string())
        ),
    };
    let Some(stop) = stop_at else {
        return Ok((slot, warnings));
    };
    let flow = &planned.flows[0].flow;
    let Some(block) = flow
        .block
        .iter()
        .find(|b| b.name.as_deref() == Some(stop.block.as_str()))
    else {
        let names: Vec<&str> = flow
            .block
            .iter()
            .filter_map(|b| b.name.as_deref())
            .collect();
        anyhow::bail!(
            "stop_at {stop}: no block named {:?}; blocks: {}",
            stop.block,
            names.join(", ")
        );
    };
    if block.for_each.is_some() {
        anyhow::bail!("stop_at {stop}: {:?} is a for_each block, whose row values would not reach the session", stop.block);
    }
    if stop.step > block.steps.len() {
        anyhow::bail!(
            "stop_at {stop}: block {:?} has {} step(s)",
            stop.block,
            block.steps.len()
        );
    }
    Ok((slot, warnings))
}

/// The steps a flow run passed, as (block label, 0-based step).
type Passed = Arc<std::sync::Mutex<Vec<(String, usize)>>>;

/// Where each block's branch went, one line per decision.
type Branches = Arc<std::sync::Mutex<Vec<String>>>;

/// Keep the open's phase current from the flow run's events, and collect
/// the steps that pass and the branches taken.
async fn follow_phase(
    mut events: tokio::sync::broadcast::Receiver<golem_events::Event>,
    status: Arc<Mutex<Status>>,
    passed: Passed,
    branches: Branches,
) {
    let mut running: Option<(String, usize)> = None;
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        };
        if let golem_events::EventKind::StepFinished { outcome, .. } = &event.kind {
            let ok = matches!(
                outcome,
                golem_events::StepOutcome::Success | golem_events::StepOutcome::Warning { .. }
            );
            if let (true, Some(step)) = (ok, running.take()) {
                passed.lock().unwrap_or_else(|e| e.into_inner()).push(step);
            }
            continue;
        }
        if let golem_events::EventKind::BranchTaken {
            block_name,
            taken,
            goto,
            waited_ms,
            ..
        } = &event.kind
        {
            branches
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(format!(
                    "branch: {block_name} → {goto} ({}, {waited_ms}ms)",
                    taken.describe()
                ));
            continue;
        }
        if let golem_events::EventKind::StepStarted {
            block_name,
            step_index_in_block,
            ..
        } = &event.kind
        {
            running = Some((block_name.clone(), *step_index_in_block));
        }
        let phase = match &event.kind {
            golem_events::EventKind::InstallStarted { app_name, .. } => {
                format!("installing {app_name}")
            }
            golem_events::EventKind::StepStarted {
                block_name,
                step_index_in_block,
                action,
                ..
            } => format!(
                "running flow, {block_name}:{} {action}",
                step_index_in_block + 1
            ),
            _ => continue,
        };
        if let Ok(mut s) = status.lock() {
            if let Status::Busy(r) = &mut *s {
                r.phase = phase;
            }
        }
    }
}

fn finish(status: &Mutex<Status>, changed: &tokio::sync::Notify, outcome: Outcome) {
    {
        let mut status = status.lock().unwrap_or_else(|e| e.into_inner());
        // A cancel or a close got here first.
        if !matches!(&*status, Status::Busy(r) if r.op_id == outcome.op_id) {
            return;
        }
        *status = Status::Idle {
            since: Instant::now(),
            last: Some(outcome),
        };
    }
    changed.notify_waiters();
}

/// Put the steps of the `load_mixin` step at `at` in its place, and return
/// the listing around them.
fn inline_mixin(work: &mut Work, at: &str) -> Result<String> {
    let (b, i) = work.draft.address_of(at)?;
    let lines = work.draft.mixin_steps(b, i, &work.project_root)?;
    let (b, i) = work.draft.step_inline(at, &lines)?;
    Ok(work.draft.listing_near(b, i))
}

/// Refuse a step that the session's policy does not allow. Golem checks a
/// step where it enters the session or the draft, so `draft_run` runs only
/// steps that passed here or came from the user's files.
fn check_policy(work: &mut Work, step: &str) -> Result<(), String> {
    use golem_parser::policy::{ActionClass, Mode};
    let Some(policy) = &work.policy else {
        return Ok(());
    };
    // A step that does not parse fails later, with the parse error.
    let Ok(parsed) = golem_parser::inline::parse_step_inline(step) else {
        return Ok(());
    };
    let action = parsed.step.action.as_str();
    let class = ActionClass::of(action).map_or("unknown", ActionClass::name);
    match policy.mode(action) {
        Mode::Allow => Ok(()),
        Mode::Deny => Err(format!(
            "ES001 {action}: denied by user policy ({class})\nfix: {}",
            golem_events::FailureCode::PolicyDenied.fix()
        )),
        Mode::Ask => {
            let key = step_key(&parsed.line, &work.vars);
            if work.approvals.approved.contains(&key) {
                return Ok(());
            }
            if work.approvals.asked.remove(&key) {
                work.approvals.approved.insert(key);
                return Ok(());
            }
            work.approvals.asked.insert(key);
            Err(format!(
                "ES002 {action}: needs the user's permission ({class})\nfix: {}",
                golem_events::FailureCode::PolicyAsk.fix()
            ))
        }
    }
}

/// The step as it would run: its keys in order, its `${var}`s resolved
/// where they have a value. Two calls are the same step when this is.
fn step_key(line: &str, vars: &golem_vars::VariableStore) -> u64 {
    use std::hash::{Hash, Hasher};
    let canonical = format!("s = {line}")
        .parse::<toml::Table>()
        .ok()
        .and_then(|t| t.get("s").cloned())
        .map_or_else(|| line.to_string(), |v| v.to_string());
    let ctx = golem_vars::interpolation::InterpolationContext::new(vars);
    let resolved = golem_vars::interpolation::interpolate(&canonical, &ctx).unwrap_or(canonical);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    resolved.hash(&mut hasher);
    hasher.finish()
}

fn phase_of(op: &Op) -> String {
    match op {
        Op::Act { step, .. } => match golem_parser::inline::parse_step_inline(step) {
            Ok(parsed) => format!("act {}", parsed.line),
            Err(_) => "act".to_string(),
        },
        Op::Tree { full, .. } => format!("tree{}", if *full { " (full)" } else { "" }),
        Op::Probe { selector, .. } => format!("probe {selector}"),
        Op::Screenshot => "screenshot".to_string(),
        Op::DraftShow => "draft_show".to_string(),
        Op::DraftSteps(_) => "draft_steps".to_string(),
        Op::DraftRun { restart, .. } => {
            format!(
                "draft_run{}",
                if *restart {
                    " from the start"
                } else {
                    " from the cursor"
                }
            )
        }
        Op::Edit(e) => e.name().to_string(),
        Op::Export { path, .. } => format!("export_flow {}", path.display()),
    }
}

fn summary_of(op: &Op, result: &OpResult) -> String {
    match result {
        OpResult::Act { toon, .. } => toon.clone(),
        OpResult::Failed(e) => format!("{} failed: {e}", op.name()),
        OpResult::Cancelled => format!("{} cancelled", op.name()),
        _ => op.name().to_string(),
    }
}

async fn run_op(work: &mut Work, op: &Op, status: &Arc<Mutex<Status>>) -> OpResult {
    let written = match op {
        Op::Act { step, .. } => Some(step.as_str()),
        Op::Edit(
            DraftEdit::TeardownAdd { step, .. }
            | DraftEdit::RecordOnly { step, .. }
            | DraftEdit::StepEdit {
                step: Some(step), ..
            },
        ) => Some(step.as_str()),
        _ => None,
    };
    if let Some(Err(refusal)) = written.map(|step| check_policy(work, step)) {
        return OpResult::Failed(refusal);
    }
    let result = run_op_checked(work, op, status).await;
    with_reuse_hints(work, op, result)
}

/// Add a hint for each new run of steps that a mixin holds, after an
/// operation that changed the draft's steps.
fn with_reuse_hints(work: &mut Work, op: &Op, result: OpResult) -> OpResult {
    let changes_steps = matches!(
        op,
        Op::Act { .. }
            | Op::Edit(
                DraftEdit::RecordOnly { .. }
                    | DraftEdit::StepEdit { .. }
                    | DraftEdit::StepDelete { .. }
                    | DraftEdit::StepMove { .. }
                    | DraftEdit::TeardownAdd { .. }
            )
    );
    let changed = match &result {
        OpResult::Act { passed, .. } => *passed,
        OpResult::Edited(_) => true,
        _ => false,
    };
    if !changes_steps || !changed {
        return result;
    }
    let hints = reuse_hints(work, matches!(op, Op::Act { .. }));
    if hints.is_empty() {
        return result;
    }
    let lines = hints.join("\n");
    match result {
        OpResult::Act {
            passed,
            mut toon,
            step,
            tree,
        } => {
            if !toon.ends_with('\n') {
                toon.push('\n');
            }
            toon.push_str(&lines);
            toon.push('\n');
            OpResult::Act {
                passed,
                toon,
                step,
                tree,
            }
        }
        OpResult::Edited(mut text) => {
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&lines);
            text.push('\n');
            OpResult::Edited(text)
        }
        other => other,
    }
}

/// How long the session keeps the list of mixins before it reads them
/// again: a person can add a mixin while the session runs.
const MIXINS_FRESH: Duration = Duration::from_secs(30);

/// What the draft can reuse.
#[derive(Clone, Default)]
struct Reusable {
    mixins: Vec<crate::draft::Mixin>,
    fixtures: Vec<crate::draft::FixtureValue>,
}

/// The mixins and fixture values this draft can load: from the flow's
/// directory up, or every one of the project for a draft that is not a
/// file yet.
fn draft_reusable(work: &mut Work) -> Reusable {
    if let Some((read, reusable)) = &work.reusable {
        if read.elapsed() < MIXINS_FRESH {
            return reusable.clone();
        }
    }
    let reusable = Reusable {
        mixins: read_draft_mixins(work),
        fixtures: match work.draft.source_dir() {
            Some(dir) => crate::draft::fixtures_for(dir, &work.project_root),
            None => crate::draft::all_fixtures(&work.project_root),
        },
    };
    work.reusable = Some((Instant::now(), reusable.clone()));
    reusable
}

fn read_draft_mixins(work: &Work) -> Vec<crate::draft::Mixin> {
    match work.draft.source_dir() {
        Some(dir) => crate::draft::mixins_for(dir, &work.project_root),
        None => crate::draft::mixins_for(&work.project_root, &work.project_root)
            .into_iter()
            .chain(crate::draft::all_mixins(&work.project_root))
            .fold(Vec::new(), |mut seen: Vec<crate::draft::Mixin>, m| {
                if !seen.iter().any(|s| s.name == m.name) {
                    seen.push(m);
                }
                seen
            }),
    }
}

/// The hint line for a match.
fn match_hint(draft: &crate::draft::Draft, m: &crate::draft::MixinMatch) -> String {
    let first = draft.place_address(m.place, m.start);
    let last = draft.place_address(m.place, m.start + m.len - 1);
    let last_step = last.rsplit(':').next().unwrap_or_default();
    let vars = if m.vars.is_empty() {
        "no vars".to_string()
    } else {
        format!(
            "vars: {}",
            m.vars.keys().cloned().collect::<Vec<_>>().join(", ")
        )
    };
    format!(
        "hint: {first}–{last_step} match mixin {:?} ({vars}) · export_flow(mixins = [{{ at = \"{first}\", mixin = \"{}\" }}]) replaces them",
        m.mixin, m.mixin
    )
}

/// The hint line for a fixture value: it names the fixture and the key,
/// never the value.
fn fixture_hint(draft: &crate::draft::Draft, m: &crate::draft::FixtureMatch) -> String {
    let at = draft.place_address(m.place, m.step);
    let key = format!("{}.{}", m.value.fixture, m.value.key);
    let secret = if m.value.secret { " (a secret)" } else { "" };
    format!(
        "hint: {at} {} equals fixture {key}{secret} · export_flow(fixtures = [{{ at = \"{at}\", key = \"{key}\" }}]) replaces it",
        m.field
    )
}

/// New hints: each run of steps a mixin holds whole, each literal that
/// equals a fixture value, and after an `act`, a mixin whose first steps
/// the block's last steps are.
fn reuse_hints(work: &mut Work, early: bool) -> Vec<String> {
    let Reusable { mixins, fixtures } = draft_reusable(work);
    let mut out = Vec::new();
    for m in work.draft.fixture_matches(&fixtures) {
        let key = format!(
            "fixture|{}|{}.{}",
            work.draft.place_address(m.place, m.step),
            m.value.fixture,
            m.value.key
        );
        if work.hinted.insert(key) {
            out.push(fixture_hint(&work.draft, &m));
        }
    }
    if mixins.is_empty() {
        return out;
    }
    for m in work.draft.mixin_matches(&mixins) {
        let key = format!("{}|{}", work.draft.place_address(m.place, m.start), m.mixin);
        if work.hinted.insert(key) {
            out.push(match_hint(&work.draft, &m));
        }
    }
    if early {
        if let Some(ins) = work.draft.insertion().cloned() {
            let before = ins
                .at
                .unwrap_or_else(|| work.draft.steps_in_block(ins.block));
            for (start, k, name, total) in work.draft.mixin_starts(ins.block, before, &mixins) {
                let first = work
                    .draft
                    .place_address(crate::draft::Place::Block(ins.block), start);
                let key = format!("start|{first}|{name}");
                if work.hinted.insert(key) {
                    let last = start + k;
                    out.push(format!(
                        "hint: {first}–{last} start mixin {name:?} ({total} steps) · reuse_list(name = \"{name}\") shows them; a load_mixin step runs them all"
                    ));
                }
            }
        }
    }
    out
}

/// Put a `load_mixin` step in place of each requested run, after checking
/// that the run still matches: the model can edit steps after a hint.
fn apply_mixins(
    draft: &mut crate::draft::Draft,
    requested: &[(String, String)],
    mixins: &[crate::draft::Mixin],
) -> Result<()> {
    let current = draft.mixin_matches(mixins);
    let listing = || {
        let shown: Vec<String> = current
            .iter()
            .map(|m| format!("{} {:?}", draft.place_address(m.place, m.start), m.mixin))
            .collect();
        if shown.is_empty() {
            "none".to_string()
        } else {
            shown.join(", ")
        }
    };
    let mut chosen: Vec<crate::draft::MixinMatch> = Vec::new();
    for (at, mixin) in requested {
        let (place, start) = draft.parse_place(at)?;
        let Some(m) = current
            .iter()
            .find(|m| m.place == place && m.start == start && &m.mixin == mixin)
        else {
            anyhow::bail!(
                "{at} does not match mixin {mixin:?}; current matches: {}",
                listing()
            );
        };
        if chosen
            .iter()
            .any(|c| c.place == m.place && c.start < m.start + m.len && m.start < c.start + c.len)
        {
            anyhow::bail!("{at}: the mixins overlap");
        }
        chosen.push(m.clone());
    }
    chosen.sort_by_key(|m| std::cmp::Reverse((m.place, m.start)));
    for m in chosen {
        draft.replace_run(m.place, m.start, m.len, &m.load_mixin_line())?;
    }
    Ok(())
}

/// Put `${x.key}` in place of each requested fixture value, after checking
/// that the step still holds it, with a `load_fixture` step where the
/// block has none before it.
fn apply_fixtures(
    draft: &mut crate::draft::Draft,
    requested: &[(String, String)],
    values: &[crate::draft::FixtureValue],
) -> Result<()> {
    let current = draft.fixture_matches(values);
    let listing = || {
        let shown: Vec<String> = current
            .iter()
            .map(|m| {
                format!(
                    "{} {}.{}",
                    draft.place_address(m.place, m.step),
                    m.value.fixture,
                    m.value.key
                )
            })
            .collect();
        if shown.is_empty() {
            "none".to_string()
        } else {
            shown.join(", ")
        }
    };
    let mut chosen = Vec::new();
    for (at, key) in requested {
        let (place, step) = draft.parse_place(at)?;
        let Some(m) = current.iter().find(|m| {
            m.place == place
                && m.step == step
                && format!("{}.{}", m.value.fixture, m.value.key) == *key
        }) else {
            anyhow::bail!(
                "{at} does not hold the value of fixture {key}; current matches: {}",
                listing()
            );
        };
        chosen.push(m.clone());
    }
    // In file order: a load_fixture golem adds serves the later steps too,
    // and moves them one down.
    chosen.sort_by_key(|m| (m.place, m.step));
    let mut moved: std::collections::HashMap<crate::draft::Place, usize> = Default::default();
    for m in chosen {
        let shift = moved.entry(m.place).or_default();
        let added = draft.use_fixture(m.place, m.step + *shift, &m.value)?;
        *shift += added;
    }
    Ok(())
}

async fn run_op_checked(work: &mut Work, op: &Op, status: &Arc<Mutex<Status>>) -> OpResult {
    match op {
        Op::DraftRun { restart, stop_at } => draft_run(work, *restart, stop_at.as_deref(), status)
            .await
            .unwrap_or_else(|e| OpResult::Failed(format!("{e:#}"))),
        Op::Act {
            step,
            tree,
            comment,
        } => act(work, step, *tree, comment.as_deref()).await,
        // The status as a comment, so the text stays the file export writes.
        Op::DraftShow => OpResult::Draft(format!(
            "# {}; draft_steps lists each step's status\n{}",
            work.draft.summary(),
            work.draft.text()
        )),
        Op::DraftSteps(q) => match work.draft.steps_with_mixins(q, &work.project_root) {
            Ok(text) => OpResult::Draft(text),
            Err(e) => OpResult::Failed(format!("{e:#}")),
        },
        Op::Edit(DraftEdit::StepEdit {
            at, inline: true, ..
        }) => match inline_mixin(work, at) {
            Ok(listing) => OpResult::Edited(format!("draft updated\n{listing}")),
            Err(e) => OpResult::Failed(format!("{e:#}")),
        },
        Op::Edit(edit) => match edit
            .apply(&mut work.draft)
            .and_then(|r| set_flow_vars(work, edit).map(|()| r))
        {
            Ok(None) => OpResult::Edited(format!(
                "draft updated · next step goes at {}",
                work.draft.describe_insertion()
            )),
            Ok(Some(listing)) => OpResult::Edited(format!("draft updated\n{listing}")),
            Err(e) => OpResult::Failed(format!("{e:#}")),
        },
        Op::Export {
            path,
            overwrite,
            mixins,
            fixtures,
        } => {
            let path = if path.is_absolute() {
                path.clone()
            } else {
                work.child_env
                    .as_ref()
                    .and_then(|e| e.cwd.clone())
                    .unwrap_or_else(|| work.project_root.clone())
                    .join(path)
            };
            // Changed on a copy: a failed export leaves the draft as it was.
            let mut draft = work.draft.clone();
            let available = draft_reusable(work);
            if !mixins.is_empty() && !fixtures.is_empty() {
                return OpResult::Failed(
                    "export_flow takes mixins or fixtures, not both: the places of one move with the other; export with one, then the other".into(),
                );
            }
            let applied = apply_mixins(&mut draft, mixins, &available.mixins)
                .and_then(|()| apply_fixtures(&mut draft, fixtures, &available.fixtures));
            if let Err(e) = applied {
                return OpResult::Failed(format!("{e:#}"));
            }
            match draft.export(&path, *overwrite, &work.project_root) {
                Ok(done) => {
                    let mut hints: Vec<String> = draft
                        .mixin_matches(&available.mixins)
                        .iter()
                        .map(|m| match_hint(&draft, m))
                        .chain(
                            draft
                                .fixture_matches(&available.fixtures)
                                .iter()
                                .map(|m| fixture_hint(&draft, m)),
                        )
                        .collect();
                    let mut own = draft.own_files().to_vec();
                    own.push(done.path.clone());
                    hints.extend(draft.repeated_runs(&work.project_root, &own));
                    work.draft = draft;
                    OpResult::Exported {
                        path: done.path,
                        steps: done.steps,
                        counts: done.counts.to_string(),
                        unverified: done.unverified,
                        warnings: done.warnings,
                        hints,
                    }
                }
                Err(e) => OpResult::Failed(format!("{e:#}")),
            }
        }
        Op::Tree { .. } | Op::Probe { .. } | Op::Screenshot => {
            let first = read(work, op).await;
            let result = match (first, &work.recovery) {
                (Err(e), Some(recovery)) if golem_runner::recovery::is_companion_death_err(&e) => {
                    if let Err(restart) = recovery.restart_and_reconnect().await {
                        return OpResult::Failed(format!(
                            "{e:#}; restarting the companion failed: {restart:#}"
                        ));
                    }
                    read(work, op).await.map(|done| match done {
                        OpResult::Tree(text) => OpResult::Tree(format!("{RESTARTED}\n{text}")),
                        OpResult::Probe { toon, json } => OpResult::Probe {
                            toon: format!("{RESTARTED}\n{toon}"),
                            json,
                        },
                        other => other,
                    })
                }
                (result, _) => result,
            };
            result.unwrap_or_else(|e| OpResult::Failed(format!("{e:#}")))
        }
    }
}

/// The first line of a read that restarted a dead companion.
const RESTARTED: &str = "companion restarted: it had stopped answering";

/// A read-only operation: the tree, a probe or a screenshot.
async fn read(work: &Work, op: &Op) -> Result<OpResult> {
    match op {
        Op::Tree { full, json } => {
            let tree = match read_tree(work.driver.as_ref(), *full, *json).await {
                Ok(t) => t,
                Err(e) => {
                    return Err(match work.app_bundle() {
                        Some(b) => {
                            crate::interactive::explain_tree_error(work.driver.as_ref(), b, e).await
                        }
                        None => e,
                    })
                }
            };
            let warning = match (work.app_bundle(), json) {
                (Some(bundle), false) => {
                    crate::interactive::foreground_warning(work.driver.as_ref(), bundle).await
                }
                _ => None,
            };
            Ok(OpResult::Tree(match warning {
                Some(w) => format!("{w}\n{tree}"),
                None => tree,
            }))
        }
        Op::Probe {
            selector,
            timeout_ms,
        } => {
            let parsed = golem_parser::inline::parse_selector_inline(selector)?;
            let report = golem_runner::probe::probe(
                work.driver.as_ref(),
                &parsed.step,
                &parsed.line,
                *timeout_ms,
            )
            .await?;
            Ok(OpResult::Probe {
                toon: golem_runner::probe::render_toon(&report),
                json: golem_runner::probe::render_json(&report),
            })
        }
        Op::Screenshot => Ok(OpResult::Screenshot {
            png: work.driver.screenshot().await?.data,
        }),
        _ => unreachable!("read() takes only read-only operations"),
    }
}

async fn act(work: &mut Work, step: &str, tree: bool, comment: Option<&str>) -> OpResult {
    let (step, line) = match golem_parser::inline::parse_step_inline(step) {
        Ok(parsed) => (parsed.step, parsed.line),
        Err(e) => return OpResult::Failed(format!("{e:#}")),
    };
    // `load_mixin` is a parse-time action, so the runner never sees it: run
    // the mixin's steps in its place, as `golem run` does.
    let mixin = (step.action == "load_mixin").then(|| {
        step.params
            .get("mixin")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    });
    let steps = if mixin.is_some() {
        let flow_dir = work
            .draft
            .source_dir()
            .map_or_else(|| work.project_root.clone(), Path::to_path_buf);
        match golem_parser::mixin::expand_mixins(
            std::slice::from_ref(&step),
            &flow_dir,
            &work.project_root,
        ) {
            Ok(steps) => steps,
            Err(e) => return OpResult::Failed(format!("{e:#}")),
        }
    } else {
        vec![step]
    };
    // Read before the step runs: after a tap the element may be gone. A
    // mixin's steps live in the mixin file, so the hint would not fit there.
    let text_alternative = match steps.as_slice() {
        [step] if mixin.is_none() && step.on_accessibility_label.is_some() => {
            match work.driver.get_hierarchy().await {
                Ok((root, meta)) => {
                    golem_runner::probe::text_alternative(&root, meta.keyboard_height, step)
                }
                Err(_) => None,
            }
        }
        _ => None,
    };
    let (events, subs) = golem_events::channel::event_channel();
    let writer = work.record.follow(&subs);
    drop(subs);
    let emitter = golem_events::emitter::DeviceEmitter::new(
        events,
        golem_events::DeviceId(work.device.name.clone()),
    );
    let Work {
        device,
        driver,
        project_root,
        capture,
        apps,
        child_env,
        vars,
        step_count,
        rng,
        browser,
        recovery,
        base_timeout_ms,
        ..
    } = work;
    // The context lives for one act; what must outlast it (step counter,
    // RNG, browser) moves in and back out.
    let mut ctx = golem_runner::context::ExecutionContext {
        device: Some(device),
        child_env: child_env.as_ref(),
        global_step_index: *step_count,
        rng: std::sync::Mutex::new(std::mem::replace(
            rng,
            golem_vars::seed::FakeRng::from_optional_seed(None),
        )),
        browser: browser.clone(),
        recovery: recovery.as_deref(),
        emitter: Some(&emitter),
        ..golem_runner::context::ExecutionContext::new(
            project_root,
            project_root,
            capture,
            "session",
        )
    };
    let mut reports = Vec::with_capacity(steps.len());
    for step in &steps {
        let timeout_ms = golem_runner::policy::effective_timeout(step, *base_timeout_ms);
        let report = golem_runner::single_step::execute_single_step(
            step,
            driver.as_ref(),
            vars,
            &mut ctx,
            apps,
            *base_timeout_ms,
        )
        .await;
        let failed = matches!(report.outcome, golem_report::StepOutcome::Failed { .. });
        reports.push((report, timeout_ms));
        if failed {
            break;
        }
    }
    *step_count = ctx.global_step_index;
    *rng = ctx.rng.into_inner().unwrap_or_else(|e| e.into_inner());
    drop(emitter);
    finish_writing(writer).await;
    let tree = if tree {
        read_tree(driver.as_ref(), false, false).await.ok()
    } else {
        None
    };
    let passed = reports.len() == steps.len()
        && reports
            .iter()
            .all(|(r, _)| !matches!(r.outcome, golem_report::StepOutcome::Failed { .. }));
    // Only a step that passed belongs in the flow; it goes in as written,
    // so a `${var}` stays a reference and a mixin stays one `load_mixin`.
    if passed {
        if let Err(e) = work.draft.record(&line, comment) {
            return OpResult::Failed(format!("the step passed, but the draft refused it: {e:#}"));
        }
    }
    let mut toon = String::new();
    if let Some(name) = &mixin {
        let ms: u64 = reports.iter().map(|(r, _)| r.duration_ms).sum();
        let ran = reports.len();
        toon.push_str(&if passed {
            format!("+load_mixin:{name} {ran} steps d:{ms}\n")
        } else {
            format!(
                "!load_mixin:{name} failed at step {ran} of {} d:{ms}\n",
                steps.len()
            )
        });
    }
    let indent = if mixin.is_some() { "  " } else { "" };
    for (report, timeout_ms) in &reports {
        let step_passed = !matches!(report.outcome, golem_report::StepOutcome::Failed { .. });
        let line = golem_report::toon::format_step_toon(report);
        toon.push_str(indent);
        toon.push_str(line.trim_start());
        toon.push('\n');
        let (restart_ms, stalled) = golem_report::recovery(&report.substeps);
        let notes = [
            recovery_note(restart_ms, stalled),
            step_passed
                .then(|| slow_warning(report.duration_ms.saturating_sub(restart_ms), *timeout_ms))
                .flatten(),
            fix_line(&report.outcome),
        ];
        for note in notes.into_iter().flatten() {
            toon.push_str(indent);
            toon.push_str(&note);
            toon.push('\n');
        }
    }
    if let Some(text) = passed.then_some(text_alternative).flatten() {
        toon.push_str(&label_hint(&text));
        toon.push('\n');
    }
    if mixin.is_none() {
        // A single step's line stands alone, as before mixins ran here.
        toon = toon.trim_end_matches('\n').to_string();
        if toon.contains('\n') {
            toon.push('\n');
        }
    }
    let step = match (&mixin, reports.as_slice()) {
        (None, [(report, _)]) => golem_report::json::step_json(report),
        _ => serde_json::json!({
            "action": "load_mixin",
            "mixin": mixin,
            "outcome": if passed { "success" } else { "failed" },
            "steps": reports.iter().map(|(r, _)| golem_report::json::step_json(r)).collect::<Vec<_>>(),
        }),
    };
    OpResult::Act {
        passed,
        toon,
        step,
        tree,
    }
}

/// Run the draft on the session's device, as `golem run` runs a flow but
/// without its setup or teardown. The steps that pass become passed, and
/// the cursor goes where the run stops or fails.
async fn draft_run(
    work: &mut Work,
    restart: bool,
    stop_at: Option<&str>,
    status: &Arc<Mutex<Status>>,
) -> Result<OpResult> {
    let text = work.draft.text();
    let mut flow = golem_parser::parse_flow(&text).context("the draft does not parse as a flow")?;
    let flow_dir = work
        .draft
        .source_dir()
        .map_or_else(|| work.project_root.clone(), Path::to_path_buf);
    crate::plan::check_flow_text(&text, &flow_dir.join("draft.test.toml"), &work.project_root)?;
    for block in &mut flow.block {
        block.steps =
            golem_parser::mixin::expand_mixins(&block.steps, &flow_dir, &work.project_root)?;
    }
    // The draft's apps can lack what golem.toml adds (a bundle, a profile):
    // the run drives the apps the session resolved, as `act` does.
    if !work.apps.is_empty() {
        flow.flow.apps = work.apps.clone();
    }
    // A place in the draft as the run numbers it, through `load_mixin`.
    let run_place = |draft: &crate::draft::Draft,
                     block: &str,
                     index: usize|
     -> Result<golem_runner::context::StopAt> {
        let ran = flow
            .block
            .iter()
            .find(|b| b.name.as_deref() == Some(block))
            .with_context(|| format!("the draft has no block named {block:?}"))?;
        let b = draft
            .block_position(block)
            .with_context(|| format!("the draft has no block named {block:?}"))?;
        let step = draft.run_step(b, index, ran.steps.len()).with_context(|| {
            format!("block {block:?} has more than one load_mixin, so a place in it is unclear; run from the start")
        })?;
        Ok(golem_runner::context::StopAt {
            block: block.to_string(),
            step: step + 1,
        })
    };
    let stop = match stop_at {
        Some(s) => {
            let at = golem_runner::context::StopAt::parse(s)?;
            Some(run_place(&work.draft, &at.block, at.step - 1)?)
        }
        None => None,
    };
    let start = if restart {
        None
    } else {
        let (block, index) = work
            .draft
            .cursor()
            .context("the draft has no steps to run from")?;
        Some(run_place(&work.draft, &block, index)?)
    };
    let start_block = match &start {
        Some(s) => Some(s.block.clone()),
        None => flow.flow.start.clone(),
    };
    let base_timeout = flow
        .flow
        .options
        .as_ref()
        .and_then(|o| o.step_timeout)
        .unwrap_or(work.base_timeout_ms);

    let (events, subs) = golem_events::channel::event_channel();
    let passed: Passed = Arc::default();
    let branches: Branches = Arc::default();
    let mut follow = tokio::spawn(follow_phase(
        subs.subscribe(),
        status.clone(),
        passed.clone(),
        branches.clone(),
    ));
    let writer = work.record.follow(&subs);
    drop(subs);
    let emitter = golem_events::emitter::DeviceEmitter::new(
        events,
        golem_events::DeviceId(work.device.name.clone()),
    );
    let Work {
        device,
        driver,
        project_root,
        capture,
        child_env,
        vars,
        step_count,
        rng,
        browser,
        recovery,
        ..
    } = work;
    let flow_name = flow.flow.name.clone();
    let mut ctx = golem_runner::context::ExecutionContext {
        device: Some(device),
        child_env: child_env.as_ref(),
        global_step_index: *step_count,
        rng: std::sync::Mutex::new(std::mem::replace(
            rng,
            golem_vars::seed::FakeRng::from_optional_seed(None),
        )),
        browser: browser.clone(),
        recovery: recovery.as_deref(),
        emitter: Some(&emitter),
        stop_at: stop,
        start_at: start,
        ..golem_runner::context::ExecutionContext::new(&flow_dir, project_root, capture, &flow_name)
    };
    let result = golem_runner::executor::execute_flow(
        &flow,
        driver.as_ref(),
        vars,
        start_block.as_deref(),
        base_timeout,
        &mut ctx,
        None,
    )
    .await;
    *step_count = ctx.global_step_index;
    let stopped = ctx.stopped_at.take();
    *rng = ctx.rng.into_inner().unwrap_or_else(|e| e.into_inner());
    drop(emitter);
    finish_writing(writer).await;
    let _ = tokio::time::timeout(Duration::from_millis(500), &mut follow).await;
    follow.abort();

    let passed = std::mem::take(&mut *passed.lock().unwrap_or_else(|e| e.into_inner()));
    work.draft.mark_ran(&flow, &passed)?;
    let (outcome, at) = match &result {
        Ok(r) if !r.success => (
            format!(
                "failed at {}:{} {}: {}{}",
                r.failed_block.as_deref().unwrap_or("?"),
                r.failed_step.map_or(0, |i| i + 1),
                r.failed_action.as_deref().unwrap_or("?"),
                r.failed_code
                    .map(|c| format!("{} ", c.render(golem_events::Severity::Error)))
                    .unwrap_or_default(),
                r.failed_reason.as_deref().unwrap_or_default()
            ),
            r.failed_block
                .clone()
                .map(|b| (b, r.failed_step.map_or(1, |i| i + 1))),
        ),
        Ok(_) => match &stopped {
            Some(s) => (
                format!("stopped before {s}"),
                Some((s.block.clone(), s.step)),
            ),
            None => (ran_to_the_end(&work.draft), None),
        },
        // A failure outside a step, as in a branch check: right after the
        // last step that passed, where the flow stopped.
        Err(e) => (
            format!("failed: {e:#}"),
            passed.last().map(|(block, i)| (block.clone(), i + 2)),
        ),
    };
    let placed = at.is_some_and(|(block, step)| work.draft.place_cursor(&flow, &block, step));
    if !placed {
        work.draft.insert_at_end();
    }
    let listing = work.draft.steps(&crate::draft::StepsQuery {
        context: Some(3),
        ..crate::draft::StepsQuery::default()
    })?;
    let mut taken = std::mem::take(&mut *branches.lock().unwrap_or_else(|e| e.into_inner()));
    taken.push(listing);
    Ok(OpResult::Edited(format!(
        "draft_run · {} step{} passed · {outcome}\n{}",
        passed.len(),
        if passed.len() == 1 { "" } else { "s" },
        taken.join("\n")
    )))
}

/// A run that reached the end of its path. Steps it did not pass stay
/// as they were: a branch the run did not take skips them.
fn ran_to_the_end(draft: &crate::draft::Draft) -> String {
    let c = draft.counts();
    match c.not_run + c.unverified + c.stale {
        0 => "ran to the end".to_string(),
        1 => "ran to the end; 1 step is not on the path it took".to_string(),
        n => format!("ran to the end; {n} steps are not on the path it took"),
    }
}

/// A warning for a step that passed in half its timeout or more: on a
/// slower device or a busy host the same step can time out in `golem run`.
/// It suggests about twice the time taken, rounded up to a second.
/// `flow_set(vars)` also sets the variables in the session, as the flow's
/// own, so that `act` resolves them at once; a `${fake:…}` value draws
/// from the session's seed, as `[flow.vars]` does in a run.
fn set_flow_vars(work: &mut Work, edit: &DraftEdit) -> Result<()> {
    let DraftEdit::FlowSet(crate::draft::FlowSet {
        vars: Some(vars), ..
    }) = edit
    else {
        return Ok(());
    };
    let mut pairs: Vec<(String, String)> = vars
        .iter()
        .map(|(k, v)| {
            (
                k.clone(),
                v.as_str().map_or_else(|| v.to_string(), str::to_string),
            )
        })
        .collect();
    pairs.sort();
    for (k, v) in golem_vars::evaluate::evaluate_generators(&pairs, &mut work.rng)? {
        work.vars.set_in_scope(golem_vars::ScopeLevel::Flow, k, v);
    }
    Ok(())
}

/// A step that selected by `on_accessibility_label` where the visible
/// text selects the same element.
fn label_hint(text: &str) -> String {
    format!(
        "hint: on_text = {text:?} selects the same element; prefer it unless the test checks the accessibility label"
    )
}

/// The usual fix for a failed or warned step's code.
fn fix_line(outcome: &golem_report::StepOutcome) -> Option<String> {
    let code = match outcome {
        golem_report::StepOutcome::Failed { code, .. }
        | golem_report::StepOutcome::Warning { code, .. } => *code,
        _ => return None,
    };
    (code != golem_events::FailureCode::Uncoded).then(|| format!("fix: {}", code.fix()))
}

/// A note for a step whose time includes getting the companion back, which
/// its timeout does not count.
fn recovery_note(restart_ms: u64, stalled: bool) -> Option<String> {
    if restart_ms > 0 {
        return Some(format!(
            "note: {:.1}s of it went on restarting golem's companion; the timeout does not count that",
            restart_ms as f64 / 1000.0
        ));
    }
    stalled.then(|| {
        "note: golem's companion stalled and then answered; the timeout does not count the wait"
            .to_string()
    })
}

fn slow_warning(duration_ms: u64, timeout_ms: u64) -> Option<String> {
    if timeout_ms == 0 || duration_ms.saturating_mul(2) < timeout_ms {
        return None;
    }
    let suggest = (duration_ms.saturating_mul(2).max(timeout_ms + 1)).div_ceil(1000) * 1000;
    let secs = |ms: u64| {
        if ms.is_multiple_of(1000) {
            format!("{}s", ms / 1000)
        } else {
            format!("{:.1}s", ms as f64 / 1000.0)
        }
    };
    Some(format!(
        "warning: took {} of its {} timeout · consider timeout = {suggest}",
        secs(duration_ms),
        secs(timeout_ms)
    ))
}

async fn read_tree(driver: &dyn PlatformDriver, full: bool, json: bool) -> Result<String> {
    if !full && !json {
        return crate::interactive::visible_tree(driver).await;
    }
    let (root, meta) = golem_runner::resolution::get_hierarchy_bounded(driver).await?;
    if json {
        let tree = if full {
            root
        } else {
            let mut viewport = golem_element::Viewport::from_root(&root);
            viewport.height -= meta.keyboard_height;
            golem_element::filter_viewport(&root, &viewport)
        };
        return Ok(serde_json::to_string_pretty(&tree)?);
    }
    Ok(encode_tree(
        &root,
        &TreeHeader {
            full: true,
            keyboard_height: meta.keyboard_height,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_driver::MockPlatformDriver;
    use golem_element::{Bounds, Element};

    fn el(t: &str, text: Option<&str>, b: (i32, i32, i32, i32)) -> Element {
        Element {
            element_type: t.into(),
            text: text.map(str::to_string),
            accessibility_label: None,
            accessibility_id: None,
            placeholder: None,
            enabled: true,
            checked: false,
            clickable: text.is_some(),
            focused: false,
            bounds: Bounds::new(b.0, b.1, b.2, b.3),
            visible_bounds: None,
            hit_points: vec![],
            drawing_order: None,
            children: vec![],
        }
    }

    fn screen() -> Element {
        let mut root = el("View", None, (0, 0, 400, 800));
        root.children
            .push(el("Label", Some("Total"), (20, 100, 200, 40)));
        root.children
            .push(el("Label", Some("42"), (20, 160, 200, 40)));
        root.children
            .push(el("Button", Some("Pay 42"), (20, 300, 360, 60)));
        root
    }

    fn device() -> DeviceInfo {
        DeviceInfo {
            name: "Mock".into(),
            udid: "mock-1".into(),
            platform: golem_devices::Platform::Android,
            device_type: golem_devices::DeviceType::Phone,
            os_major: 16,
            os_version: "16".into(),
            state: golem_devices::DeviceState::Booted,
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

    // block_split SHALL say that it set the old block's next, which a
    // block_link that follows has to know.
    #[test]
    fn block_split_says_what_it_did_to_next() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("f.test.toml");
        std::fs::write(
            &path,
            "[flow]\nname = \"f\"\n\n[[block]]\nname = \"main\"\nsteps = [\n  { action = \"tap\", on_text = \"A\" },\n  { action = \"tap\", on_text = \"B\" },\n]\n",
        )
        .expect("write");
        let mut draft = crate::draft::Draft::from_file(&path).expect("draft");
        let reply = DraftEdit::BlockSplit {
            at: "main:2".into(),
            name: "tail".into(),
        }
        .apply(&mut draft)
        .expect("split")
        .expect("a reply");
        assert!(
            reply.starts_with("note: \"main\" now has next = \"tail\", and \"tail\" took over \"main\"'s next and branches"),
            "{reply}"
        );
        assert!(reply.contains("tail:1"), "{reply}");
    }

    // A run that reached its end SHALL say when steps of the draft did not
    // run, as on a branch it did not take: the draft lists them as not run.
    #[test]
    fn ran_to_the_end_counts_the_steps_it_did_not_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("f.test.toml");
        std::fs::write(
            &path,
            "[flow]\nname = \"f\"\n\n[[block]]\nname = \"main\"\nsteps = [\n  { action = \"tap\", on_text = \"A\" },\n]\n",
        )
        .expect("write");
        let draft = crate::draft::Draft::from_file(&path).expect("draft");
        assert_eq!(
            ran_to_the_end(&draft),
            "ran to the end; 1 step is not on the path it took"
        );
        assert_eq!(ran_to_the_end(&new_draft(&device(), &[])), "ran to the end");
    }

    // A registered app's draft names it only; its bundle stays in
    // golem.toml. A session opened with only a bundle keeps it (#444).
    #[test]
    fn a_draft_copies_a_bundle_only_golem_toml_does_not_set() {
        let registered = toml::from_str::<golem_parser::AppConfig>(
            "name = \"app-b\"\nbundle = \"fail.golem.testb\"",
        )
        .expect("app");
        let text = new_draft(&device(), &[registered]).text();
        assert!(text.contains("name = \"app-b\""), "{text}");
        assert!(!text.contains("bundle"), "{text}");

        let text = new_draft(&device(), &[bundle_app("com.example.only")]).text();
        assert!(text.contains("bundle = \"com.example.only\""), "{text}");
    }

    /// An empty project directory, shared by the tests that need no
    /// project files: the system temp root holds other tests' files.
    fn empty_project() -> PathBuf {
        let dir = std::env::temp_dir().join("golem-session-tests-empty-project");
        std::fs::create_dir_all(&dir).expect("empty project");
        dir
    }

    fn session_on(
        driver: Arc<dyn PlatformDriver>,
        lease: Option<DeviceLease>,
        idle: Duration,
    ) -> Session {
        Session::from_parts(
            Parts {
                device: device(),
                bundle: "fail.golem.test".into(),
                driver,
                lease,
                project_root: empty_project(),
                apps: Vec::new(),
                child_env: None,
            },
            idle,
        )
    }

    #[tokio::test]
    async fn the_tree_reads_again_when_the_companion_gave_up_on_a_read() {
        for (full, json) in [(false, false), (true, true)] {
            let d = MockPlatformDriver::new(screen());
            d.set_frees_up(Some(true));
            d.set_error_on_calls(
                "get_hierarchy",
                golem_events::FailureCode::DeviceCompanionWedged,
                &format!(
                    "{}: hierarchy timed out on main thread",
                    golem_driver::common::COMPANION_WATCHDOG
                ),
                &[1],
            );
            let s = session_on(Arc::new(d), None, Duration::from_secs(60));
            let r = run(&s, Op::Tree { full, json }).await.result;
            assert!(matches!(r, OpResult::Tree(_)), "full={full}: {r:?}");
        }
    }

    #[tokio::test]
    async fn the_tree_warns_when_the_session_app_is_not_on_screen() {
        let tree_of = |driver: MockPlatformDriver| async move {
            let s = session_on(Arc::new(driver), None, Duration::from_secs(60));
            match run(
                &s,
                Op::Tree {
                    full: false,
                    json: false,
                },
            )
            .await
            .result
            {
                OpResult::Tree(t) => t,
                other => panic!("{other:?}"),
            }
        };
        let d = MockPlatformDriver::new(screen());
        d.set_foreground_app(Some("com.other"));
        let t = tree_of(d).await;
        assert!(
            t.starts_with(
                "warning: the app in the foreground is com.other, not fail.golem.test\ntree "
            ),
            "{t}"
        );

        // iOS: no foreground app to compare, and the tree read itself
        // brings the session's app to the front.
        for (fg, running) in [
            (Some("fail.golem.test"), Some(true)),
            (None, Some(false)),
            (None, None),
        ] {
            let d = MockPlatformDriver::new(screen());
            d.set_foreground_app(fg);
            d.set_app_running(running);
            let t = tree_of(d).await;
            assert!(t.starts_with("tree "), "{fg:?} {running:?}: {t}");
        }
    }

    #[tokio::test]
    async fn a_tree_that_fails_because_the_app_exited_says_so() {
        let d = MockPlatformDriver::new(screen());
        d.set_error(
            "get_hierarchy",
            "hierarchy (app init) timed out on main thread",
        );
        d.set_app_running(Some(false));
        let s = session_on(Arc::new(d), None, Duration::from_secs(60));
        let op = Op::Tree {
            full: false,
            json: false,
        };
        match run(&s, op).await.result {
            OpResult::Failed(e) => assert!(
                e.contains("fail.golem.test is not running") && e.contains("app_logs"),
                "{e}"
            ),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn app_logs_shows_crashes_first_and_filters() {
        let s = session_on(
            Arc::new(golem_driver::stub::StubDriver::new(1, Default::default())),
            None,
            Duration::from_secs(60),
        );
        let all = s.app_logs(&LogsRequest::default()).await.expect("logs");
        assert!(
            all.starts_with("app_logs fail.golem.test · 3 of 3 lines"),
            "{all}"
        );
        let crash = all.find("crash[1]:").expect("crash section");
        assert!(
            crash < all.find("lines[2]:").expect("lines section"),
            "{all}"
        );
        let marker = s
            .app_logs(&LogsRequest {
                filter: Some("MARKER".into()),
                ..Default::default()
            })
            .await
            .expect("logs");
        assert!(marker.contains("1 of 1 lines"), "{marker}");
        assert!(marker.contains("golem-marker stub"), "{marker}");
        let other = s
            .app_logs(&LogsRequest {
                app: Some("other.app".into()),
                ..Default::default()
            })
            .await
            .expect("logs");
        assert!(other.starts_with("app_logs other.app"), "{other}");
    }

    #[tokio::test]
    async fn app_logs_runs_while_an_operation_is_busy() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let s = session_on(
            Arc::new(golem_driver::stub::StubDriver::new(1, Default::default())),
            None,
            Duration::from_secs(60),
        );
        let held = gate.clone();
        let Begin::Started(_) = s.run_checked("act", "stuck".into(), move |slot| {
            Box::pin(async move {
                held.notified().await;
                drop(slot);
                OpResult::Cancelled
            })
        }) else {
            panic!("SHALL start");
        };
        assert!(matches!(s.status(), Status::Busy(_)));
        let logs =
            tokio::time::timeout(Duration::from_secs(5), s.app_logs(&LogsRequest::default()))
                .await
                .expect("app_logs SHALL not wait for the busy operation")
                .expect("logs");
        assert!(logs.contains("FATAL EXCEPTION"), "{logs}");
        gate.notify_one();
    }

    #[tokio::test]
    async fn app_logs_refuses_after_close() {
        let s = session_on(
            Arc::new(golem_driver::stub::StubDriver::new(1, Default::default())),
            None,
            Duration::from_secs(60),
        );
        s.close("closed", false).await;
        let err = s
            .app_logs(&LogsRequest::default())
            .await
            .expect_err("closed");
        assert!(
            err.to_string().contains("the session ended: closed"),
            "{err}"
        );
    }

    async fn run(s: &Session, op: Op) -> Outcome {
        match s.begin(op) {
            Begin::Started(_) => {}
            other => panic!("SHALL start: {other:?}"),
        }
        match s.wait(Duration::from_secs(10)).await {
            Waited::Done(o) => o,
            other => panic!("SHALL finish: {other:?}"),
        }
    }

    /// Counts restarts. The mock driver's call after a scripted death
    /// succeeds, so a restart needs to change nothing.
    struct CountingRecovery(std::sync::atomic::AtomicU32);

    #[async_trait::async_trait]
    impl golem_runner::recovery::CompanionRecovery for CountingRecovery {
        async fn restart_and_reconnect(&self) -> Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// A mock session whose companion dies on the first `method` call.
    async fn dying_session(
        method: &str,
    ) -> (Session, Arc<MockPlatformDriver>, Arc<CountingRecovery>) {
        let driver = Arc::new(MockPlatformDriver::new(screen()));
        driver.set_error_on_calls(
            method,
            golem_events::FailureCode::DeviceCompanionUnreachable,
            "connection refused",
            &[1],
        );
        let s = session_on(driver.clone(), None, DEFAULT_IDLE_TIMEOUT);
        let recovery = Arc::new(CountingRecovery(Default::default()));
        s.work.lock().await.as_mut().expect("work").recovery = Some(recovery.clone());
        (s, driver, recovery)
    }

    #[tokio::test]
    async fn an_act_whose_companion_dies_restarts_it_and_passes_on_the_retry() {
        let (s, driver, recovery) = dying_session("tap").await;
        let done = run(&s, act(r#"{ action = "tap", on_text = "Pay 42" }"#)).await;
        match &done.result {
            OpResult::Act { passed, toon, .. } => {
                assert!(passed, "{toon}");
                assert!(toon.contains("restart:companion 1/"), "{toon}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(recovery.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            driver.get_calls().iter().filter(|c| c.0 == "tap").count(),
            2
        );
    }

    #[tokio::test]
    async fn a_tree_whose_companion_dies_restarts_it_and_says_so() {
        let (s, _, recovery) = dying_session("get_hierarchy").await;
        let done = run(
            &s,
            Op::Tree {
                full: false,
                json: false,
            },
        )
        .await;
        match &done.result {
            OpResult::Tree(text) => assert!(text.starts_with(RESTARTED), "{text}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(recovery.0.load(Ordering::SeqCst), 1);
    }

    fn act(step: &str) -> Op {
        Op::Act {
            step: step.into(),
            tree: false,
            comment: None,
        }
    }

    /// A session on the mock screen under `policy` (a `[mcp.policy]` TOML).
    async fn session_with_policy(policy: &str) -> Session {
        let s = session_on(
            Arc::new(MockPlatformDriver::new(screen())),
            None,
            DEFAULT_IDLE_TIMEOUT,
        );
        let config = golem_parser::policy::PolicyConfig::from_toml(policy).expect("policy");
        s.work.lock().await.as_mut().expect("work").policy =
            Some(golem_parser::policy::Policy::from_user(&config));
        s
    }

    fn failed(done: &Outcome) -> &str {
        match &done.result {
            OpResult::Failed(e) => e,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_denied_action_is_refused_wherever_a_step_enters() {
        let s = session_with_policy("[mcp.policy]\nshell = \"deny\"\n").await;
        let bash = r#"{ action = "bash", run = "echo hi" }"#;
        let refused = run(&s, act(bash)).await;
        assert!(
            failed(&refused).starts_with("ES001 bash: denied by user policy (shell)"),
            "{refused:?}"
        );
        for edit in [
            DraftEdit::RecordOnly {
                step: bash.into(),
                comment: None,
            },
            DraftEdit::TeardownAdd {
                step: bash.into(),
                comment: None,
            },
        ] {
            let done = run(&s, Op::Edit(edit)).await;
            assert!(failed(&done).starts_with("ES001"), "{done:?}");
        }
        let tapped = run(&s, act(r#"{ action = "tap", on_text = "Pay 42" }"#)).await;
        assert!(matches!(tapped.result, OpResult::Act { passed: true, .. }));
        let edited = run(
            &s,
            Op::Edit(DraftEdit::StepEdit {
                at: "main:1".into(),
                step: Some(bash.into()),
                comment: None,
                inline: false,
            }),
        )
        .await;
        assert!(
            failed(&edited).starts_with("ES001"),
            "an edit SHALL NOT turn a tap into bash: {edited:?}"
        );
        match run(&s, Op::DraftShow).await.result {
            OpResult::Draft(text) => assert!(!text.contains("bash"), "{text}"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn an_ask_step_is_refused_once_then_runs() {
        let s = session_with_policy("").await;
        let first = run(
            &s,
            act(r#"{ action = "bash", run = "echo hi", save_to = "out" }"#),
        )
        .await;
        let text = failed(&first);
        assert!(
            text.starts_with("ES002 bash: needs the user's permission (shell)"),
            "{text}"
        );
        assert!(text.contains("fix: Ask the user"), "{text}");
        // The same step: other key order, spaces and a comment.
        let again = run(
            &s,
            Op::Act {
                step: r#"{ save_to = "out",  run = "echo hi", action = "bash" }"#.into(),
                tree: false,
                comment: Some("asked the user".into()),
            },
        )
        .await;
        assert!(
            matches!(again.result, OpResult::Act { passed: true, .. }),
            "{again:?}"
        );
        let third = run(
            &s,
            act(r#"{ action = "bash", run = "echo hi", save_to = "out" }"#),
        )
        .await;
        assert!(
            matches!(third.result, OpResult::Act { passed: true, .. }),
            "an approval SHALL last the session: {third:?}"
        );
        let changed = run(
            &s,
            act(r#"{ action = "bash", run = "echo bye", save_to = "out" }"#),
        )
        .await;
        assert!(failed(&changed).starts_with("ES002"), "{changed:?}");
    }

    #[tokio::test]
    async fn an_ask_step_asks_again_when_its_variable_resolves_to_another_value() {
        let s = session_with_policy("").await;
        let set = |v: &'static str| {
            let s = &s;
            async move {
                s.work
                    .lock()
                    .await
                    .as_mut()
                    .expect("work")
                    .vars
                    .set_in_scope(
                        golem_vars::ScopeLevel::Flow,
                        "cmd",
                        golem_vars::VarValue::string(v),
                    );
            }
        };
        let step = r#"{ action = "bash", run = "${cmd}" }"#;
        set("echo one").await;
        assert!(failed(&run(&s, act(step)).await).starts_with("ES002"));
        assert!(matches!(
            run(&s, act(step)).await.result,
            OpResult::Act { passed: true, .. }
        ));
        set("echo two").await;
        assert!(
            failed(&run(&s, act(step)).await).starts_with("ES002"),
            "a different resolved command SHALL ask again"
        );
    }

    #[tokio::test]
    async fn a_session_without_a_policy_allows_every_action() {
        let s = session_on(
            Arc::new(MockPlatformDriver::new(screen())),
            None,
            DEFAULT_IDLE_TIMEOUT,
        );
        let done = run(&s, act(r#"{ action = "bash", run = "echo hi" }"#)).await;
        assert!(
            matches!(done.result, OpResult::Act { passed: true, .. }),
            "{done:?}"
        );
    }

    async fn draft_of(s: &Session) -> String {
        match run(s, Op::DraftShow).await.result {
            OpResult::Draft(text) => text,
            other => panic!("{other:?}"),
        }
    }

    /// A session on the mock screen whose project holds the mixin `pay`:
    /// tap `${what}`, then assert `${then}`.
    fn session_with_mixin() -> (Session, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("__mixins__")).expect("mixins");
        std::fs::write(
            dir.path().join("__mixins__/pay.toml"),
            "[[step]]\naction = \"tap\"\non_text = \"${what}\"\n\n[[step]]\naction = \"assert_visible\"\non_text = \"${then}\"\ntimeout = 300\n",
        )
        .expect("mixin");
        let s = Session::from_parts(
            Parts {
                device: device(),
                bundle: "fail.golem.test".into(),
                driver: Arc::new(MockPlatformDriver::new(screen())),
                lease: None,
                project_root: dir.path().to_path_buf(),
                apps: Vec::new(),
                child_env: None,
            },
            DEFAULT_IDLE_TIMEOUT,
        );
        (s, dir)
    }

    #[tokio::test]
    async fn an_act_on_load_mixin_runs_the_mixin_steps_and_records_one_step() {
        let (s, _dir) = session_with_mixin();
        let done = run(
            &s,
            act(r#"{ action = "load_mixin", mixin = "pay", vars = { what = "Pay 42", then = "Total" } }"#),
        )
        .await;
        match &done.result {
            OpResult::Act {
                passed, toon, step, ..
            } => {
                assert!(passed, "{toon}");
                let lines: Vec<&str> = toon.lines().collect();
                assert!(lines[0].starts_with("+load_mixin:pay 2 steps"), "{toon}");
                assert!(lines[1].starts_with("  +tap:on_text=\"Pay 42\""), "{toon}");
                assert!(
                    lines[2].starts_with("  +assert_visible:on_text=\"Total\""),
                    "{toon}"
                );
                assert_eq!(step["steps"].as_array().map(Vec::len), Some(2), "{step}");
            }
            other => panic!("{other:?}"),
        }
        let draft = draft_of(&s).await;
        assert!(
            draft.contains(r#"{ action = "load_mixin", mixin = "pay", vars = { what = "Pay 42", then = "Total" } }"#),
            "the draft SHALL record the load_mixin step, not its steps:\n{draft}"
        );
        assert!(!draft.contains("assert_visible"), "{draft}");
    }

    #[tokio::test]
    async fn a_mixin_step_lists_its_steps_refuses_edits_inside_and_inlines() {
        let (s, dir) = session_with_mixin();
        let step = r#"{ action = "load_mixin", mixin = "pay", vars = { what = "Pay 42", then = "Total" } }"#;
        assert!(matches!(
            run(&s, act(step)).await.result,
            OpResult::Act { passed: true, .. }
        ));
        let listing = match run(&s, Op::DraftSteps(crate::draft::StepsQuery::default()))
            .await
            .result
        {
            OpResult::Draft(text) => text,
            other => panic!("{other:?}"),
        };
        assert!(
            listing.contains(r#"    main:1.1   { action = "tap", on_text = "Pay 42" }"#),
            "{listing}"
        );
        assert!(
            listing.contains(
                r#"    main:1.2   { action = "assert_visible", on_text = "Total", timeout = 300 }"#
            ),
            "{listing}"
        );
        let refused = run(
            &s,
            Op::Edit(DraftEdit::StepDelete {
                at: "main:1.2".into(),
            }),
        )
        .await;
        match &refused.result {
            OpResult::Failed(e) => assert!(
                e.contains(r#"main:1.2 is inside a mixin · step_edit("main:1", inline = true)"#),
                "{e}"
            ),
            other => panic!("{other:?}"),
        }
        let mixin_file =
            std::fs::read_to_string(dir.path().join("__mixins__/pay.toml")).expect("read");
        let inlined = run(
            &s,
            Op::Edit(DraftEdit::StepEdit {
                at: "main:1".into(),
                step: None,
                comment: None,
                inline: true,
            }),
        )
        .await;
        match &inlined.result {
            OpResult::Edited(text) => {
                assert!(
                    text.contains(r#"main:1 ✓ { action = "tap", on_text = "Pay 42" }"#),
                    "{text}"
                );
                assert!(
                    text.contains(r#"main:2 ✓ { action = "assert_visible""#),
                    "{text}"
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(!draft_of(&s).await.contains("load_mixin"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("__mixins__/pay.toml")).expect("read"),
            mixin_file,
            "inline SHALL NOT change the mixin file"
        );
    }

    fn act_toon(done: &Outcome) -> &str {
        match &done.result {
            OpResult::Act { passed, toon, .. } => {
                assert!(passed, "{toon}");
                toon
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn steps_that_match_a_mixin_get_a_hint_once_and_an_early_hint() {
        let (s, dir) = session_with_mixin();
        std::fs::write(
            dir.path().join("__mixins__/pay3.toml"),
            "[[step]]\naction = \"tap\"\non_text = \"${what}\"\n\n[[step]]\naction = \"assert_visible\"\non_text = \"${then}\"\ntimeout = 300\n\n[[step]]\naction = \"assert_visible\"\non_text = \"42\"\ntimeout = 300\n",
        )
        .expect("mixin");
        let tap = run(&s, act(r#"{ action = "tap", on_text = "Pay 42" }"#)).await;
        assert!(!act_toon(&tap).contains("hint:"), "{tap:?}");
        let assert = run(
            &s,
            act(r#"{ on_text = "Total", action = "assert_visible", timeout = 300 }"#),
        )
        .await;
        let toon = act_toon(&assert);
        assert!(
            toon.contains(r#"hint: main:1–2 match mixin "pay" (vars: then, what) · export_flow(mixins = [{ at = "main:1", mixin = "pay" }]) replaces them"#),
            "{toon}"
        );
        assert!(
            toon.contains(r#"hint: main:1–2 start mixin "pay3" (3 steps)"#),
            "{toon}"
        );
        let again = run(
            &s,
            act(r#"{ action = "assert_visible", on_text = "Total", timeout = 300 }"#),
        )
        .await;
        assert!(
            !act_toon(&again).contains("mixin \"pay\" (vars"),
            "a hint SHALL show once: {again:?}"
        );
    }

    #[tokio::test]
    async fn export_puts_load_mixin_in_place_of_the_matching_steps() {
        let (s, dir) = session_with_mixin();
        for step in [
            r#"{ action = "assert_visible", on_text = "42", timeout = 300 }"#,
            r#"{ action = "tap", on_text = "Pay 42" }"#,
            r#"{ action = "assert_visible", on_text = "Total", timeout = 300 }"#,
        ] {
            act_toon(&run(&s, act(step)).await);
        }
        let out = dir.path().join("flow.test.toml");
        let export = |at: &str| Op::Export {
            path: out.clone(),
            overwrite: true,
            mixins: vec![(at.to_string(), "pay".to_string())],
            fixtures: Vec::new(),
        };
        match run(&s, export("main:1")).await.result {
            OpResult::Failed(e) => assert!(
                e.contains(r#"main:1 does not match mixin "pay"; current matches: main:2 "pay""#),
                "{e}"
            ),
            other => panic!("{other:?}"),
        }
        assert!(!out.exists(), "a refused export SHALL write nothing");
        match run(&s, export("main:2")).await.result {
            OpResult::Exported { hints, .. } => assert!(hints.is_empty(), "{hints:?}"),
            other => panic!("{other:?}"),
        }
        let written = std::fs::read_to_string(&out).expect("written");
        assert!(
            written.contains(r#"{ action = "load_mixin", mixin = "pay", vars = { then = "Total", what = "Pay 42" } }"#),
            "{written}"
        );
        assert!(!written.contains(r#"on_text = "Pay 42" }"#), "{written}");
        let steps = match run(&s, Op::DraftSteps(crate::draft::StepsQuery::default()))
            .await
            .result
        {
            OpResult::Draft(text) => text,
            other => panic!("{other:?}"),
        };
        assert!(
            steps.contains(r#"main:2 ✓ { action = "load_mixin""#),
            "{steps}"
        );
    }

    #[tokio::test]
    async fn an_edit_that_makes_a_match_gets_a_hint_and_overlaps_are_refused() {
        let (s, dir) = session_with_mixin();
        for step in [
            r#"{ action = "tap", on_text = "Pay 42" }"#,
            // No timeout: the mixin's step has one, so this does not match.
            r#"{ action = "assert_visible", on_text = "42" }"#,
        ] {
            act_toon(&run(&s, act(step)).await);
        }
        let edited = run(
            &s,
            Op::Edit(DraftEdit::StepEdit {
                at: "main:2".into(),
                step: Some(
                    r#"{ action = "assert_visible", on_text = "Pay 42", timeout = 300 }"#.into(),
                ),
                comment: None,
                inline: false,
            }),
        )
        .await;
        match &edited.result {
            OpResult::Edited(text) => {
                assert!(
                    text.contains(r#"hint: main:1–2 match mixin "pay""#),
                    "{text}"
                );
            }
            other => panic!("{other:?}"),
        }
        let refused = run(
            &s,
            Op::Export {
                path: dir.path().join("flow.test.toml"),
                overwrite: true,
                mixins: vec![
                    ("main:1".into(), "pay".into()),
                    ("main:1".into(), "pay".into()),
                ],
                fixtures: Vec::new(),
            },
        )
        .await;
        match &refused.result {
            OpResult::Failed(e) => assert!(e.contains("main:1: the mixins overlap"), "{e}"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn an_export_hints_at_steps_another_flow_repeats() {
        let (s, dir) = session_with_mixin();
        std::fs::create_dir_all(dir.path().join("e2e")).expect("dir");
        std::fs::write(
            dir.path().join("e2e/checkout.test.toml"),
            "[flow]\nname = \"c\"\n\n[[block]]\nname = \"auth\"\nsteps = [\n  { action = \"assert_visible\", on_text = \"Pay 42\" },\n  { action = \"assert_visible\", on_text = \"Total\" },\n  { on_text = \"42\", action = \"assert_visible\" },\n  { action = \"tap\", on_text = \"Other\" },\n]\n",
        )
        .expect("other flow");
        for step in [
            r#"{ action = "assert_visible", on_text = "Total" }"#,
            r#"{ action = "assert_visible", on_text = "Pay 42" }"#,
            r#"{ action = "assert_visible", on_text = "Total" }"#,
            r#"{ action = "assert_visible", on_text = "42" }"#,
        ] {
            act_toon(&run(&s, act(step)).await);
        }
        let out = dir.path().join("e2e/mine.test.toml");
        let export = Op::Export {
            path: out,
            overwrite: true,
            mixins: Vec::new(),
            fixtures: Vec::new(),
        };
        match run(&s, export).await.result {
            OpResult::Exported { hints, .. } => assert_eq!(
                hints,
                ["hint: main:2–4 also in e2e/checkout.test.toml auth:1–3 · consider a mixin"],
                "the file it writes SHALL NOT count"
            ),
            other => panic!("{other:?}"),
        }
    }

    /// A session on the mock screen whose project holds the fixture `qa`:
    /// `password` (secret), `user` and a value too short for a hint.
    fn session_with_fixture() -> (Session, tempfile::TempDir) {
        let (s, dir) = session_with_mixin();
        std::fs::create_dir_all(dir.path().join("__fixtures__")).expect("fixtures");
        std::fs::write(
            dir.path().join("__fixtures__/qa.toml"),
            "secret = [\"password\"]\n\n[vars]\nuser = \"Pay 42\"\npassword = \"Total\"\npin = \"42\"\n",
        )
        .expect("fixture");
        (s, dir)
    }

    #[tokio::test]
    async fn a_literal_that_equals_a_fixture_value_gets_a_hint_without_the_value() {
        let (s, _dir) = session_with_fixture();
        let typed = run(
            &s,
            act(r#"{ action = "type", on_text = "Total", input = "Total" }"#),
        )
        .await;
        let toon = act_toon(&typed);
        assert!(
            toon.contains(r#"hint: main:1 input equals fixture qa.password (a secret) · export_flow(fixtures = [{ at = "main:1", key = "qa.password" }]) replaces it"#),
            "{toon}"
        );
        assert_eq!(
            toon.matches("qa.password").count(),
            2,
            "one hint for the step and key, though two fields hold the value: {toon}"
        );
        let short = run(&s, act(r#"{ action = "assert_visible", on_text = "42" }"#)).await;
        assert!(
            !act_toon(&short).contains("qa.pin"),
            "a value shorter than 4 characters SHALL NOT get a hint"
        );
    }

    #[tokio::test]
    async fn export_puts_the_fixture_reference_in_place_of_the_value() {
        let (s, dir) = session_with_fixture();
        for step in [
            r#"{ action = "assert_visible", on_text = "Pay 42" }"#,
            r#"{ action = "type", on_text = "Pay 42", input = "Total" }"#,
        ] {
            act_toon(&run(&s, act(step)).await);
        }
        let out = dir.path().join("flow.test.toml");
        let export = |fixtures: Vec<(String, String)>| Op::Export {
            path: out.clone(),
            overwrite: true,
            mixins: Vec::new(),
            fixtures,
        };
        match run(&s, export(vec![("main:1".into(), "qa.password".into())])).await.result {
            OpResult::Failed(e) => assert!(
                e.contains("main:1 does not hold the value of fixture qa.password; current matches: main:1 qa.user, main:2 qa.user, main:2 qa.password"),
                "{e}"
            ),
            other => panic!("{other:?}"),
        }
        let done = run(
            &s,
            export(vec![
                ("main:1".into(), "qa.user".into()),
                ("main:2".into(), "qa.password".into()),
                ("main:2".into(), "qa.user".into()),
            ]),
        )
        .await;
        assert!(matches!(done.result, OpResult::Exported { .. }), "{done:?}");
        let written = std::fs::read_to_string(&out).expect("written");
        assert_eq!(
            written
                .matches(r#"action = "load_fixture", fixture = "qa", as = "qa""#)
                .count(),
            1,
            "one load_fixture SHALL serve the later steps: {written}"
        );
        assert!(
            written.contains(r#"{ action = "assert_visible", on_text = "${qa.user}" }"#),
            "{written}"
        );
        assert!(
            written.contains(
                r#"{ action = "type", on_text = "${qa.user}", input = "${qa.password}" }"#
            ),
            "{written}"
        );
        assert!(!written.contains("\"Total\""), "{written}");
        let both = Op::Export {
            path: out.clone(),
            overwrite: true,
            mixins: vec![("main:1".into(), "pay".into())],
            fixtures: vec![("main:1".into(), "qa.user".into())],
        };
        match run(&s, both).await.result {
            OpResult::Failed(e) => assert!(e.contains("takes mixins or fixtures, not both"), "{e}"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn an_export_without_mixins_lists_the_matches_as_hints() {
        let (s, dir) = session_with_mixin();
        for step in [
            r#"{ action = "tap", on_text = "Pay 42" }"#,
            r#"{ action = "assert_visible", on_text = "Total", timeout = 300 }"#,
        ] {
            act_toon(&run(&s, act(step)).await);
        }
        let out = dir.path().join("flow.test.toml");
        match run(
            &s,
            Op::Export {
                path: out,
                overwrite: true,
                mixins: Vec::new(),
                fixtures: Vec::new(),
            },
        )
        .await
        .result
        {
            OpResult::Exported { hints, .. } => assert_eq!(
                hints,
                [
                    r#"hint: main:1–2 match mixin "pay" (vars: then, what) · export_flow(mixins = [{ at = "main:1", mixin = "pay" }]) replaces them"#
                ]
            ),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn teardown_steps_that_match_a_mixin_are_replaced_too() {
        let (s, dir) = session_with_mixin();
        for step in [
            r#"{ action = "tap", on_text = "Pay 42" }"#,
            r#"{ action = "assert_visible", on_text = "Total", timeout = 300 }"#,
        ] {
            let done = run(
                &s,
                Op::Edit(DraftEdit::TeardownAdd {
                    step: step.into(),
                    comment: None,
                }),
            )
            .await;
            assert!(matches!(done.result, OpResult::Edited(_)), "{done:?}");
        }
        let out = dir.path().join("flow.test.toml");
        let done = run(
            &s,
            Op::Export {
                path: out.clone(),
                overwrite: true,
                mixins: vec![("teardown:1".into(), "pay".into())],
                fixtures: Vec::new(),
            },
        )
        .await;
        assert!(matches!(done.result, OpResult::Exported { .. }), "{done:?}");
        let written = std::fs::read_to_string(&out).expect("written");
        let teardown = written.split("[[teardown]]").nth(1).expect("teardown");
        assert!(
            teardown.contains(r#"action = "load_mixin", mixin = "pay""#),
            "{written}"
        );
        assert!(!teardown.contains(r#"action = "tap""#), "{written}");
    }

    #[tokio::test]
    async fn an_act_on_load_mixin_stops_at_the_inner_step_that_fails() {
        let (s, _dir) = session_with_mixin();
        let done = run(
            &s,
            act(r#"{ action = "load_mixin", mixin = "pay", vars = { what = "Pay 42", then = "Refund" } }"#),
        )
        .await;
        match &done.result {
            OpResult::Act { passed, toon, .. } => {
                assert!(!passed, "{toon}");
                assert!(
                    toon.starts_with("!load_mixin:pay failed at step 2 of 2"),
                    "{toon}"
                );
                assert!(
                    toon.contains("  !assert_visible:on_text=\"Refund\""),
                    "{toon}"
                );
                assert!(toon.contains("  fix: "), "{toon}");
            }
            other => panic!("{other:?}"),
        }
        assert!(
            !draft_of(&s).await.contains("load_mixin"),
            "a mixin that failed SHALL NOT be recorded"
        );
    }

    #[tokio::test]
    async fn an_act_on_a_missing_mixin_names_the_mixin() {
        let (s, _dir) = session_with_mixin();
        let done = run(&s, act(r#"{ action = "load_mixin", mixin = "gone" }"#)).await;
        match &done.result {
            OpResult::Failed(e) => {
                assert!(e.contains("gone"), "{e}");
                assert!(!e.contains("Unknown action"), "{e}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_value_one_act_reads_is_there_for_the_next() {
        let s = session_on(
            Arc::new(MockPlatformDriver::new(screen())),
            None,
            DEFAULT_IDLE_TIMEOUT,
        );
        let read = run(
            &s,
            act(r#"{ action = "read", on_below = "Total", save_to = "total" }"#),
        )
        .await;
        assert!(
            matches!(read.result, OpResult::Act { passed: true, .. }),
            "{read:?}"
        );
        let tap = run(
            &s,
            act(r#"{ action = "assert_visible", on_text = "Pay ${total}", timeout = 500 }"#),
        )
        .await;
        match &tap.result {
            OpResult::Act { passed, toon, .. } => {
                assert!(passed, "{toon}");
                assert!(toon.contains("Pay 42"), "{toon}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(tap.op_id, 2, "op ids count up");
        let log = s.log().await;
        assert_eq!(log.len(), 2);
        s.close("closed", false).await;
        assert!(matches!(s.status(), Status::Ended(_)));
    }

    #[tokio::test]
    async fn tree_probe_and_screenshot_run_as_operations() {
        let s = session_on(
            Arc::new(MockPlatformDriver::new(screen())),
            None,
            DEFAULT_IDLE_TIMEOUT,
        );
        match run(
            &s,
            Op::Tree {
                full: false,
                json: false,
            },
        )
        .await
        .result
        {
            OpResult::Tree(t) => assert!(t.contains("\"Pay 42\""), "{t}"),
            other => panic!("{other:?}"),
        }
        match run(
            &s,
            Op::Probe {
                selector: r#"{ on_text = "Pay*" }"#.into(),
                timeout_ms: 0,
            },
        )
        .await
        .result
        {
            OpResult::Probe { toon, .. } => assert!(toon.contains("1 visible match"), "{toon}"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            run(&s, Op::Screenshot).await.result,
            OpResult::Screenshot { .. }
        ));
    }

    /// A driver whose hierarchy calls never return, for a busy session.
    fn stuck() -> Arc<MockPlatformDriver> {
        let d = MockPlatformDriver::new(screen());
        d.set_hierarchy_delay(Duration::from_secs(3600));
        Arc::new(d)
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_call_while_busy_is_refused_and_cancel_stops_it() {
        let s = session_on(stuck(), None, DEFAULT_IDLE_TIMEOUT);
        let Begin::Started(first) = s.begin(Op::Tree {
            full: false,
            json: false,
        }) else {
            panic!("SHALL start");
        };
        match s.begin(Op::Screenshot) {
            Begin::Busy(r) => {
                assert_eq!(r.op_id, first);
                assert_eq!(r.op, "tree");
            }
            other => panic!("SHALL be busy: {other:?}"),
        }
        assert!(matches!(
            s.wait(Duration::from_secs(5)).await,
            Waited::Pending(_)
        ));
        assert!(s.cancel().await);
        match s.wait(Duration::from_secs(1)).await {
            Waited::Done(o) => assert!(matches!(o.result, OpResult::Cancelled)),
            other => panic!("{other:?}"),
        }
        assert!(
            matches!(s.begin(Op::Screenshot), Begin::Started(_)),
            "the session SHALL take work again"
        );
    }

    #[tokio::test]
    async fn the_last_outcome_is_readable_after_a_failure() {
        let s = session_on(
            Arc::new(MockPlatformDriver::new(screen())),
            None,
            DEFAULT_IDLE_TIMEOUT,
        );
        let failed = run(&s, act(r#"{ action = "fail", message = "boom" }"#)).await;
        match s.wait(Duration::ZERO).await {
            Waited::Done(o) => {
                assert_eq!(o.op_id, failed.op_id);
                assert!(matches!(o.result, OpResult::Act { passed: false, .. }));
            }
            other => panic!("{other:?}"),
        }
        match s.status() {
            Status::Idle { last: Some(o), .. } => assert_eq!(o.op_id, failed.op_id),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_idle_clock_counts_only_time_with_no_operation() {
        let s = session_on(stuck(), None, Duration::from_secs(60));
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(s.idle_for(), Duration::from_secs(30));
        let _ = s.begin(Op::Tree {
            full: false,
            json: false,
        });
        tokio::time::advance(Duration::from_secs(600)).await;
        assert_eq!(
            s.idle_for(),
            Duration::ZERO,
            "a running operation SHALL NOT count"
        );
        assert!(!s.expired());
        s.cancel().await;
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(
            !s.expired(),
            "the clock SHALL restart when the operation ends"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(s.expired());
    }

    #[tokio::test(start_paused = true)]
    async fn closing_a_busy_session_releases_the_device_after_the_operation_stops() {
        let rm = Arc::new(ResourceManager::new(
            golem_devices::concurrency::ConcurrencyConfig::default(),
        ));
        let lease = rm.try_lease(&device(), 0).expect("lease");
        let s = session_on(stuck(), Some(lease), DEFAULT_IDLE_TIMEOUT);
        let _ = s.begin(Op::Tree {
            full: false,
            json: false,
        });
        assert!(
            rm.try_allocate(&device(), 0).is_err(),
            "the session SHALL hold the device"
        );
        s.close("client disconnected", false).await;
        assert_eq!(rm.active_count(), 0, "closing SHALL release the device");
        match s.begin(Op::Screenshot) {
            Begin::Ended(reason) => assert_eq!(reason, "client disconnected"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(s.wait(Duration::ZERO).await, Waited::Ended(_)));
    }

    fn flow_dir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("teardown.marker");
        let flow = format!(
            r#"[flow]
name = "Session flow"
[flow.vars]
target = "Submit"
[flow.options]
a11y = "off"
perf = false

[[flow.apps]]
name = "app"
bundle = "{bundle}"
[[flow.apps.devices]]
os = ["android:latest"]
type = "phone"

[[block]]
name = "one"
steps = [ {{ action = "assert_visible", on_text = "${{target}}" }} ]
[[block.branch]]
if_var = "target"
equals = "Submit"
goto = "two"

[[block]]
name = "two"
steps = [
  {{ action = "assert_visible", on_text = "Submit" }},
  {{ action = "fail", message = "the second step of two" }},
]

[[teardown]]
steps = [ {{ action = "bash", run = "touch {marker}" }} ]
"#,
            bundle = golem_driver::stub::STUB_BUNDLE_ID,
            marker = marker.display(),
        );
        std::fs::write(dir.path().join("s.test.toml"), flow).expect("flow");
        (dir, marker)
    }

    fn open_flow(dir: &std::path::Path, stop_at: Option<&str>, break_on_failure: bool) -> Session {
        Session::start(
            OpenRequest {
                query: TargetQuery::default(),
                project_root: dir.to_path_buf(),
                child_env: None,
                idle_timeout: DEFAULT_IDLE_TIMEOUT,
                policy: None,
                flow: Some(FlowOpen {
                    path: dir.join("s.test.toml"),
                    stop_at: stop_at
                        .map(|s| golem_runner::context::StopAt::parse(s).expect("stop")),
                    break_on_failure,
                    no_teardown: false,
                    stub: true,
                }),
                boot: false,
                seed: None,
                vars: Vec::new(),
                stub: false,
                install: InstallMode::Auto,
                runs: None,
                viewer: None,
                headed: false,
                profile: None,
            },
            Arc::new(ResourceManager::new(
                golem_devices::concurrency::ConcurrencyConfig::default(),
            )),
            golem_runner::installer::InstallCache::new(),
            Arc::new(Slots::new(DEFAULT_MAX_SESSION_DEVICES)),
        )
    }

    #[test]
    fn an_open_installs_a_missing_app_and_leaves_an_installed_one() {
        use golem_runner::fingerprint::Fingerprint;
        let git = |rev: &str| Fingerprint::Git {
            rev: rev.into(),
            porcelain: String::new(),
        };
        let (now, old) = (git("b"), git("a"));
        let step = |mode, on_device, built_from: Option<&Fingerprint>| {
            install_step(mode, on_device, built_from, &now, false)
        };
        use InstallMode::{Always, Auto, Never};
        assert_eq!(step(Auto, Some(false), None), InstallStep::Install);
        assert_eq!(step(Auto, Some(true), None), InstallStep::Leave);
        assert_eq!(step(Auto, Some(true), Some(&now)), InstallStep::Leave);
        assert_eq!(
            step(Auto, Some(true), Some(&old)),
            InstallStep::LeaveStale,
            "a build from other source SHALL be left, and named"
        );
        assert_eq!(
            step(Auto, None, None),
            InstallStep::Leave,
            "where golem can't tell (a physical iPhone), auto SHALL leave the app"
        );
        assert_eq!(
            step(Auto, Some(true), Some(&Fingerprint::None)),
            InstallStep::Leave,
            "an unknown recorded source SHALL NOT be called stale"
        );
        assert_eq!(
            install_step(Auto, Some(true), Some(&now), &now, true),
            InstallStep::LeaveStale,
            "another app entry's build of the same source SHALL be left, and named"
        );
        assert_eq!(
            install_step(Auto, Some(true), Some(&old), &Fingerprint::None, false),
            InstallStep::Leave,
            "with no current fingerprint nothing SHALL be called stale"
        );
        for on_device in [None, Some(false), Some(true)] {
            assert_eq!(step(Always, on_device, Some(&now)), InstallStep::Install);
            assert_eq!(step(Never, on_device, None), InstallStep::Leave);
        }
    }

    fn install_req(install: InstallMode) -> OpenRequest {
        OpenRequest {
            query: TargetQuery::default(),
            project_root: empty_project(),
            child_env: None,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            policy: None,
            flow: None,
            boot: false,
            seed: None,
            vars: Vec::new(),
            stub: false,
            install,
            runs: None,
            viewer: None,
            headed: false,
            profile: None,
        }
    }

    fn registry_app(script: Option<&str>) -> golem_parser::ProjectAppConfig {
        golem_parser::ProjectAppConfig {
            dev_server: None,
            dev_server_env: None,
            updates: None,
            updates_port: None,
            name: "app".into(),
            bundle: Some("com.example.app".into()),
            devices: Vec::new(),
            install_script: script.map(|s| golem_parser::InstallScriptValue::Single(s.into())),
            install_timeout_ms: None,
            install_env: None,
            profile: None,
        }
    }

    fn install_device(
        platform: golem_devices::Platform,
        physical: bool,
    ) -> golem_devices::DeviceInfo {
        golem_devices::DeviceInfo {
            name: "dev".into(),
            udid: "emulator-5554".into(),
            platform,
            device_type: golem_devices::DeviceType::Phone,
            os_major: 15,
            os_version: "15".into(),
            state: golem_devices::DeviceState::Booted,
            physical,
            playstore: false,
            screen_width: None,
            screen_height: None,
            screen_scale: None,
            last_booted: None,
            runtime_id: None,
            device_type_id: None,
        }
    }

    async fn open_install(
        install: InstallMode,
        app: golem_parser::ProjectAppConfig,
        device: &golem_devices::DeviceInfo,
    ) -> Result<Option<String>> {
        let status = Arc::new(Mutex::new(Status::Ended(String::new())));
        install_on_open(
            &install_req(install),
            std::slice::from_ref(&app),
            std::slice::from_ref(&app),
            device,
            "com.example.app",
            &golem_runner::installer::InstallCache::new(),
            &status,
            &Record::default(),
        )
        .await
    }

    /// adb answers that `com.example.app` is not installed.
    fn app_missing() -> golem_common::command::TestRunnerGuard {
        use golem_common::command::{set_test_runner, Canned, FakeCommandRunner};
        let fake = Arc::new(FakeCommandRunner::new());
        fake.expect(
            &[
                "adb",
                "-s",
                "emulator-5554",
                "shell",
                "pm",
                "path",
                "com.example.app",
            ],
            Canned::exit(1, "", ""),
        );
        set_test_runner(fake)
    }

    #[tokio::test]
    async fn a_missing_app_with_no_install_script_fails_before_the_companion_starts() {
        let _g = app_missing();
        let android = install_device(golem_devices::Platform::Android, false);
        let err = open_install(InstallMode::Auto, registry_app(None), &android)
            .await
            .expect_err("a missing app nothing installs SHALL fail");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(golem_events::FailureCode::AppInstallScriptNotFound)
        );
        let text = format!("{err:#}");
        assert!(
            text.contains("com.example.app is not installed on dev")
                && text.contains("golem install-script"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn an_install_on_open_is_logged_with_the_run_install_events_and_code() {
        use golem_common::command::{set_test_runner, Canned, FakeCommandRunner};
        let project = tempfile::tempdir().expect("tempdir");
        let script = project.path().join("i.sh");
        std::fs::write(&script, "#!/bin/sh\n").expect("script");
        let fake = Arc::new(FakeCommandRunner::new());
        fake.expect(
            &[
                "adb",
                "-s",
                "emulator-5554",
                "shell",
                "pm",
                "path",
                "com.example.app",
            ],
            Canned::exit(1, "", ""),
        );
        // The device is ready to install, as golem run checks first.
        fake.expect(
            &[
                "adb",
                "-s",
                "emulator-5554",
                "shell",
                "getprop",
                "sys.boot_completed",
            ],
            Canned::ok("1\n", ""),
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
            Canned::ok("package:android\n", ""),
        );
        let script_path = script.display().to_string();
        fake.expect_stream(
            &[&script_path, "android", "emulator-5554", "com.example.app"],
            &["building", "the build broke"],
            Some(1),
        );
        let _g = set_test_runner(fake);

        let record = Record::begin(project.path(), None);
        let android = install_device(golem_devices::Platform::Android, false);
        let err = install_on_open(
            &OpenRequest {
                project_root: project.path().to_path_buf(),
                ..install_req(InstallMode::Auto)
            },
            std::slice::from_ref(&registry_app(Some("i.sh"))),
            std::slice::from_ref(&registry_app(Some("i.sh"))),
            &android,
            "com.example.app",
            &golem_runner::installer::InstallCache::new(),
            &Arc::new(Mutex::new(Status::Ended(String::new()))),
            &record,
        )
        .await
        .expect_err("a failed install SHALL fail the open");

        let (_, log) = session_log(project.path());
        assert_eq!(
            kinds(&log),
            [
                "InstallStarted",
                "InstallOutput",
                "InstallOutput",
                "InstallFinished"
            ],
            "{log:?}"
        );
        let text = std::fs::read_to_string(
            record
                .dir
                .as_ref()
                .expect("dir")
                .join(golem_report::event_log::FILE_NAME),
        )
        .expect("log");
        let finished: serde_json::Value =
            serde_json::from_str(text.lines().last().expect("line")).expect("json");
        let finished = &finished["kind"]["InstallFinished"];
        assert_eq!(finished["success"], false, "{finished}");
        assert_eq!(
            finished["code"],
            serde_json::to_value(golem_events::extract_code(&err)).expect("code"),
            "the log SHALL carry the code the open failed with"
        );
    }

    #[tokio::test]
    async fn install_never_on_a_missing_app_points_at_auto() {
        let _g = app_missing();
        let android = install_device(golem_devices::Platform::Android, false);
        let err = open_install(InstallMode::Never, registry_app(Some("i.sh")), &android)
            .await
            .expect_err("never on a missing app SHALL fail");
        assert!(format!("{err:#}").contains("install \"auto\""), "{err:#}");
    }

    #[tokio::test]
    async fn auto_leaves_an_app_on_a_physical_iphone_it_cannot_check() {
        // No fake runner expectations: a query or a build would fail the test.
        let _g = golem_common::command::set_test_runner(Arc::new(
            golem_common::command::FakeCommandRunner::new(),
        ));
        let iphone = install_device(golem_devices::Platform::Ios, true);
        assert_eq!(
            open_install(InstallMode::Auto, registry_app(Some("i.sh")), &iphone)
                .await
                .expect("SHALL leave it"),
            None
        );
    }

    fn profiled_app(
        name: &str,
        bundle: &str,
        profile: Option<&str>,
    ) -> golem_parser::ProjectAppConfig {
        golem_parser::ProjectAppConfig {
            dev_server: None,
            dev_server_env: None,
            updates: None,
            updates_port: None,
            name: name.into(),
            bundle: Some(bundle.into()),
            devices: Vec::new(),
            install_script: None,
            install_timeout_ms: None,
            install_env: None,
            profile: profile.map(Into::into),
        }
    }

    #[test]
    fn an_install_of_the_default_entry_names_the_profiles_it_passed_over() {
        let apps = [
            profiled_app("app-b", "com.example.b", None),
            profiled_app("app-b", "com.example.b", Some("eas")),
            profiled_app("plain", "com.example.p", None),
        ];
        assert_eq!(
            installed_note("app-b", None, &apps),
            "installed app-b (no profile; eas exists)"
        );
        assert_eq!(
            installed_note("app-b", Some("eas"), &apps),
            "installed app-b"
        );
        assert_eq!(installed_note("plain", None, &apps), "installed plain");
    }

    #[test]
    fn a_session_targets_the_named_app_the_app_of_its_bundle_or_the_only_app() {
        let apps = [
            profiled_app("a", "com.example.a", Some("eas")),
            profiled_app("a", "com.example.a", None),
            profiled_app("b", "com.example.b", None),
        ];
        let query = |app: Option<&str>, bundle: Option<&str>| TargetQuery {
            app: app.map(Into::into),
            bundle: bundle.map(Into::into),
            ..TargetQuery::default()
        };
        assert_eq!(
            target_app(&query(Some("b"), None), &apps).as_deref(),
            Some("b")
        );
        assert_eq!(
            target_app(&query(None, Some("com.example.a")), &apps).as_deref(),
            Some("a")
        );
        assert_eq!(target_app(&query(None, Some("com.example.x")), &apps), None);
        assert_eq!(target_app(&query(None, None), &apps), None);
        assert_eq!(
            target_app(&query(None, None), &apps[..2]).as_deref(),
            Some("a"),
            "one app with two entries is the only app"
        );
    }

    #[test]
    fn the_install_mode_parses_its_three_names() {
        assert_eq!(
            "auto".parse::<InstallMode>().expect("auto"),
            InstallMode::Auto
        );
        assert_eq!(
            "always".parse::<InstallMode>().expect("always"),
            InstallMode::Always
        );
        assert_eq!(
            "never".parse::<InstallMode>().expect("never"),
            InstallMode::Never
        );
        let err = "sometimes".parse::<InstallMode>().expect_err("unknown");
        assert!(
            err.to_string()
                .contains("\"auto\", \"always\" or \"never\""),
            "{err}"
        );
    }

    /// A stub session that takes its slot from `slots`.
    fn open_stub(slots: &Arc<Slots>) -> Session {
        open_stub_with(slots, Vec::new())
    }

    fn stub_request() -> OpenRequest {
        OpenRequest {
            query: TargetQuery::default(),
            project_root: empty_project(),
            child_env: None,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            policy: None,
            flow: None,
            boot: false,
            seed: Some(42),
            vars: Vec::new(),
            stub: true,
            install: InstallMode::Auto,
            runs: None,
            viewer: None,
            headed: false,
            profile: None,
        }
    }

    fn open_stub_with(slots: &Arc<Slots>, vars: Vec<(String, String)>) -> Session {
        Session::start(
            OpenRequest {
                vars,
                ..stub_request()
            },
            Arc::new(ResourceManager::new(
                golem_devices::concurrency::ConcurrencyConfig::default(),
            )),
            golem_runner::installer::InstallCache::new(),
            slots.clone(),
        )
    }

    async fn is_open(s: &Session) -> bool {
        matches!(
            s.wait(Duration::from_secs(5)).await,
            Waited::Done(Outcome {
                result: OpResult::Opened { .. },
                ..
            })
        )
    }

    #[tokio::test]
    async fn session_open_vars_resolve_in_act_without_a_flow() {
        let slots = Arc::new(Slots::new(DEFAULT_MAX_SESSION_DEVICES));
        let s = open_stub_with(&slots, vec![("target".into(), "Submit".into())]);
        assert!(is_open(&s).await);
        let step = run(
            &s,
            act(r#"{ action = "assert_visible", on_text = "${target}" }"#),
        )
        .await;
        assert!(
            matches!(step.result, OpResult::Act { passed: true, .. }),
            "{step:?}"
        );
    }

    #[tokio::test]
    async fn flow_set_vars_resolve_in_act_and_the_draft_keeps_the_reference() {
        let slots = Arc::new(Slots::new(DEFAULT_MAX_SESSION_DEVICES));
        let s = open_stub(&slots);
        assert!(is_open(&s).await);
        let mut vars = serde_json::Map::new();
        vars.insert("target".into(), serde_json::json!("Submit"));
        let set = run(
            &s,
            Op::Edit(DraftEdit::FlowSet(crate::draft::FlowSet {
                vars: Some(vars),
                ..Default::default()
            })),
        )
        .await;
        assert!(matches!(set.result, OpResult::Edited(_)), "{set:?}");
        let step = run(
            &s,
            act(r#"{ action = "assert_visible", on_text = "${target}" }"#),
        )
        .await;
        assert!(
            matches!(step.result, OpResult::Act { passed: true, .. }),
            "{step:?}"
        );
        match run(&s, Op::DraftShow).await.result {
            OpResult::Draft(text) => {
                assert!(text.contains(r#"on_text = "${target}""#), "{text}");
                assert!(text.contains(r#"target = "Submit""#), "{text}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_session_opened_with_a_seed_reports_it_and_draws_from_it() {
        let slots = Arc::new(Slots::new(DEFAULT_MAX_SESSION_DEVICES));
        let s = open_stub(&slots);
        match s.wait(Duration::from_secs(5)).await {
            Waited::Done(Outcome {
                result: OpResult::Opened { seed, .. },
                ..
            }) => assert_eq!(seed, 42),
            other => panic!("not opened: {other:?}"),
        }
        let draw = |rng: &mut golem_vars::seed::FakeRng| {
            let uuid = golem_vars::GeneratorDef {
                name: "uuid".into(),
                params: Default::default(),
                positional: Vec::new(),
            };
            golem_vars::generators::generate_simple(&uuid, rng)
                .map(|v| format!("{v:?}"))
                .expect("a uuid")
        };
        let mut slot = s.work.lock().await;
        let work = slot.as_mut().expect("work");
        let mut run = golem_vars::seed::FakeRng::from_optional_seed(Some(42));
        assert_eq!(draw(&mut work.rng), draw(&mut run));
    }

    #[tokio::test]
    async fn an_open_past_the_device_cap_waits_and_names_the_holders() {
        let slots = Arc::new(Slots::new(3));
        let held = [open_stub(&slots), open_stub(&slots), open_stub(&slots)];
        for s in &held {
            assert!(is_open(s).await);
        }
        let fourth = open_stub(&slots);
        let Waited::Pending(running) = fourth.wait(Duration::from_millis(200)).await else {
            panic!("the fourth open SHALL wait");
        };
        assert!(
            running.phase.starts_with(
                "waiting for a device: 3 of 3 held by sessions (Stub Device (stub-session), "
            ),
            "{}",
            running.phase
        );

        held[1].close("closed", false).await;
        assert!(
            is_open(&fourth).await,
            "the waiting open SHALL go on once a session closes"
        );
    }

    #[tokio::test]
    async fn cancel_ends_a_wait_for_a_device_without_taking_a_slot() {
        let slots = Arc::new(Slots::new(1));
        let first = open_stub(&slots);
        assert!(is_open(&first).await);
        let second = open_stub(&slots);
        assert!(matches!(
            second.wait(Duration::from_millis(100)).await,
            Waited::Pending(_)
        ));
        assert!(second.cancel().await, "the waiting open SHALL be cancelled");

        first.close("closed", false).await;
        let third = open_stub(&slots);
        assert!(
            is_open(&third).await,
            "the cancelled open SHALL have left the slot free"
        );
    }

    /// The one session folder under `project`'s results, and its log as
    /// (seq, event kind) per line.
    #[test]
    fn a_session_is_indexed_under_its_folder_name_while_it_is_open() {
        let project = tempfile::tempdir().expect("tmp");
        let runs = crate::viewer::Runs::open(
            project.path().join("golem.viewer.json"),
            golem_report::run_index::DEFAULT_TTL,
        );
        let record = Record::begin(project.path(), Some(&runs));
        let dir = record.dir.clone().expect("folder");
        let token = dir
            .file_name()
            .and_then(|n| n.to_str())
            .expect("name")
            .to_string();
        assert!(golem_report::run_index::holds_token(&dir, &token));
        assert!(runs.is_live(&token));
        assert_eq!(
            runs.resolve(&token, SystemTime::now()),
            Some(std::fs::canonicalize(&dir).expect("canonical"))
        );
        drop(record);
        assert!(!runs.is_live(&token));
    }

    fn session_log(project: &Path) -> (PathBuf, Vec<(u64, String)>) {
        let root = project.join(".golem/results");
        let runs = golem_report::history::list_runs(&root).expect("runs");
        assert_eq!(runs.len(), 1, "one session folder: {runs:?}");
        let dir = runs[0].path.clone();
        let text = std::fs::read_to_string(dir.join(golem_report::event_log::FILE_NAME))
            .unwrap_or_default();
        let lines = text
            .lines()
            .map(|line| {
                let event: serde_json::Value = serde_json::from_str(line).expect("json line");
                let kind = event["kind"]
                    .as_object()
                    .and_then(|k| k.keys().next().cloned())
                    .or_else(|| event["kind"].as_str().map(str::to_string))
                    .unwrap_or_default();
                (event["seq"].as_u64().expect("seq"), kind)
            })
            .collect();
        (dir, lines)
    }

    fn kinds(log: &[(u64, String)]) -> Vec<&str> {
        log.iter().map(|(_, k)| k.as_str()).collect()
    }

    /// The step events, leaving out the substeps between them.
    fn steps(log: &[(u64, String)]) -> Vec<&str> {
        kinds(log)
            .into_iter()
            .filter(|k| k.starts_with("Step"))
            .collect()
    }

    fn numbered_by_line(log: &[(u64, String)]) -> bool {
        log.iter()
            .enumerate()
            .all(|(i, (seq, _))| *seq == i as u64 + 1)
    }

    #[tokio::test]
    async fn a_sessions_steps_are_logged_in_its_own_folder_as_they_run() {
        let project = tempfile::tempdir().expect("tempdir");
        let s = Session::start(
            OpenRequest {
                project_root: project.path().to_path_buf(),
                ..stub_request()
            },
            Arc::new(ResourceManager::new(
                golem_devices::concurrency::ConcurrencyConfig::default(),
            )),
            golem_runner::installer::InstallCache::new(),
            Arc::new(Slots::new(DEFAULT_MAX_SESSION_DEVICES)),
        );
        assert!(is_open(&s).await);
        let (dir, log) = session_log(project.path());
        assert!(log.is_empty(), "{log:?}");
        assert_eq!(
            golem_report::history::outcome(&dir),
            golem_report::history::Outcome::Session { open: true }
        );

        let step = run(
            &s,
            act(r#"{ action = "assert_visible", on_text = "Submit" }"#),
        )
        .await;
        assert!(
            matches!(step.result, OpResult::Act { passed: true, .. }),
            "{step:?}"
        );
        let (_, log) = session_log(project.path());
        assert_eq!(
            steps(&log),
            ["StepStarted", "StepFinished"],
            "on disk once act returns"
        );

        let failed = run(&s, act(r#"{ action = "fail", message = "on purpose" }"#)).await;
        assert!(
            matches!(failed.result, OpResult::Act { passed: false, .. }),
            "{failed:?}"
        );
        let (_, log) = session_log(project.path());
        assert_eq!(steps(&log)[2..], ["StepStarted", "StepFinished"]);
        assert!(numbered_by_line(&log), "{log:?}");
        let text = std::fs::read_to_string(dir.join("events.jsonl")).expect("log");
        let finished: serde_json::Value =
            serde_json::from_str(text.lines().last().expect("line")).expect("json");
        let shot = finished["kind"]["StepFinished"]["screenshot_path"]
            .as_str()
            .expect("a failed step's screenshot");
        assert!(
            Path::new(shot).starts_with(&dir),
            "a failed step's screenshot SHALL be in the session's folder: {shot}"
        );

        s.close("test", false).await;
        assert_eq!(
            golem_report::history::outcome(&dir),
            golem_report::history::Outcome::Session { open: false }
        );
        assert_eq!(
            session_log(project.path()).1.len(),
            log.len(),
            "the log SHALL outlast the session"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_open_and_a_draft_run_are_logged_with_the_acts_in_order() {
        let (dir, _marker) = flow_dir();
        let s = open_flow(dir.path(), Some("two:2"), false);
        opened(&s).await;
        let (_, after_open) = session_log(dir.path());
        assert!(
            kinds(&after_open).contains(&"FlowStarted")
                && kinds(&after_open).contains(&"StepFinished"),
            "{after_open:?}"
        );

        let step = run(
            &s,
            act(r#"{ action = "assert_visible", on_text = "Submit" }"#),
        )
        .await;
        assert!(
            matches!(step.result, OpResult::Act { passed: true, .. }),
            "{step:?}"
        );
        run(
            &s,
            Op::DraftRun {
                restart: true,
                stop_at: None,
            },
        )
        .await;
        let (_, log) = session_log(dir.path());
        assert!(numbered_by_line(&log), "{log:?}");
        let acted = steps(&after_open).len();
        assert_eq!(
            steps(&log)[acted..acted + 2],
            ["StepStarted", "StepFinished"]
        );
        assert!(
            steps(&log).len() > acted + 2,
            "the draft run's steps SHALL follow: {log:?}"
        );
    }

    async fn opened(s: &Session) -> String {
        match s.wait(Duration::from_secs(30)).await {
            Waited::Done(Outcome {
                result: OpResult::Opened { flow: Some(f), .. },
                ..
            }) => f,
            other => panic!("SHALL open: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_open_stops_at_the_step_and_keeps_the_flow_vars() {
        let (dir, marker) = flow_dir();
        let s = open_flow(dir.path(), Some("two:2"), false);
        let summary = opened(&s).await;
        assert!(summary.contains("session open before two:2"), "{summary}");
        match run(&s, Op::DraftSteps(crate::draft::StepsQuery::default()))
            .await
            .result
        {
            OpResult::Draft(steps) => {
                for line in [
                    "one:1 ✓",
                    "two:1 ✓",
                    "▸ cursor\n  two:2 · { action = \"fail\"",
                ] {
                    assert!(
                        steps.contains(line),
                        "the steps the flow ran SHALL be passed: {steps}"
                    );
                }
            }
            other => panic!("{other:?}"),
        }
        let next = run(
            &s,
            act(r#"{ action = "assert_visible", on_text = "${target}" }"#),
        )
        .await;
        assert!(
            matches!(next.result, OpResult::Act { passed: true, .. }),
            "{next:?}"
        );
        assert!(!marker.exists(), "no teardown while the session is open");
        let notes = s.close("closed", true).await;
        assert_eq!(notes.as_deref(), Some("teardown ran"));
        assert!(marker.exists(), "an explicit close SHALL run the teardown");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn break_on_failure_opens_at_the_failed_step_and_a_disconnect_skips_teardown() {
        let (dir, marker) = flow_dir();
        let s = open_flow(dir.path(), None, true);
        let summary = opened(&s).await;
        assert!(
            summary.contains("session open at the failed step: two:2 fail"),
            "{summary}"
        );
        s.close("client disconnected", false).await;
        assert!(!marker.exists(), "a disconnect SHALL skip the teardown");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn without_break_on_failure_a_failed_flow_opens_nothing_and_tears_down() {
        let (dir, marker) = flow_dir();
        let s = open_flow(dir.path(), None, false);
        match s.wait(Duration::from_secs(30)).await {
            Waited::Done(Outcome {
                result: OpResult::Failed(e),
                ..
            }) => assert!(e.contains("no session opened"), "{e}"),
            other => panic!("SHALL fail: {other:?}"),
        }
        assert!(
            marker.exists(),
            "the flow SHALL end as golem run would, teardown included"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stop_at_the_flow_does_not_have_is_refused_before_device_work() {
        let (dir, _) = flow_dir();
        for (stop, want) in [
            ("three", "no block named \"three\""),
            ("two:5", "has 2 step(s)"),
        ] {
            let s = open_flow(dir.path(), Some(stop), false);
            match s.wait(Duration::from_secs(30)).await {
                Waited::Done(Outcome {
                    result: OpResult::Failed(e),
                    ..
                }) => assert!(e.contains(want), "{stop}: {e}"),
                other => panic!("{stop} SHALL fail: {other:?}"),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_open_checks_the_flow_as_export_flow_does() {
        let (dir, _) = flow_dir();
        let path = dir.path().join("s.test.toml");
        let text = std::fs::read_to_string(&path).expect("flow");
        std::fs::write(
            &path,
            text.replace("name = \"one\"\n", "name = \"one\"\nnext = \"nowhere\"\n"),
        )
        .expect("flow");
        let s = open_flow(dir.path(), None, true);
        match s.wait(Duration::from_secs(30)).await {
            Waited::Done(Outcome {
                result: OpResult::Failed(e),
                ..
            }) => assert!(
                e.contains("nowhere") && e.contains("does not validate"),
                "{e}"
            ),
            other => panic!("SHALL fail before device work: {other:?}"),
        }

        std::fs::write(
            &path,
            text.replace(
                "on_text = \"${target}\" }",
                "on_text = \"${target}\", on_txt = \"x\" }",
            ),
        )
        .expect("flow");
        let s = open_flow(dir.path(), Some("two:2"), false);
        let summary = opened(&s).await;
        assert!(
            summary.contains("warning: ") && summary.contains("on_txt"),
            "the warnings golem run gives SHALL be in the result: {summary}"
        );
        s.close("closed", false).await;
    }

    #[tokio::test]
    async fn a_passing_step_goes_into_the_draft_and_a_failing_one_does_not() {
        let s = session_on(
            Arc::new(MockPlatformDriver::new(screen())),
            None,
            DEFAULT_IDLE_TIMEOUT,
        );
        let tap = run(
            &s,
            Op::Act {
                step: r#"action="tap",on_text="Pay*""#.into(),
                tree: false,
                comment: Some("Pay now".into()),
            },
        )
        .await;
        assert!(
            matches!(tap.result, OpResult::Act { passed: true, .. }),
            "{tap:?}"
        );
        let _ = run(&s, act(r#"{ action = "fail", message = "no" }"#)).await;
        match run(&s, Op::DraftShow).await.result {
            OpResult::Draft(text) => {
                assert!(
                    text.contains("  # Pay now\n  { action = \"tap\", on_text = \"Pay*\" },\n"),
                    "{text}"
                );
                assert!(
                    !text.contains("fail"),
                    "a failed step SHALL NOT be recorded: {text}"
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_step_that_takes_half_its_timeout_or_more_gets_a_warning() {
        assert_eq!(slow_warning(2_400, 5_000), None);
        assert_eq!(
            slow_warning(2_500, 5_000).as_deref(),
            Some("warning: took 2.5s of its 5s timeout · consider timeout = 6000")
        );
        assert_eq!(
            slow_warning(4_100, 5_000).as_deref(),
            Some("warning: took 4.1s of its 5s timeout · consider timeout = 9000")
        );
        assert_eq!(
            slow_warning(9_000, 10_000).as_deref(),
            Some("warning: took 9s of its 10s timeout · consider timeout = 18000")
        );
    }

    #[test]
    fn time_spent_on_the_companion_is_named_and_not_counted_as_slow() {
        assert_eq!(recovery_note(0, false), None);
        assert_eq!(
            recovery_note(13_113, false).as_deref(),
            Some("note: 13.1s of it went on restarting golem's companion; the timeout does not count that")
        );
        assert!(recovery_note(0, true).is_some_and(|n| n.contains("stalled")));
        let substeps = [
            golem_report::SubstepDetail::CompanionRestarted {
                attempt: 1,
                max: 3,
                reconnect_ms: 13_113,
            },
            golem_report::SubstepDetail::CompanionBusy { waited_ms: 40 },
        ];
        let (recovery, stalled) = golem_report::recovery(&substeps);
        assert!(stalled);
        assert_eq!(
            slow_warning(28_847 - recovery, 10_000),
            Some("warning: took 15.7s of its 10s timeout · consider timeout = 32000".to_string())
        );
        assert_eq!(slow_warning(16_000 - recovery, 10_000), None);
    }

    #[test]
    fn a_failed_step_shows_the_fix_for_its_code() {
        let failed = golem_report::StepOutcome::Failed {
            message: "no match".into(),
            code: golem_events::FailureCode::FlowElementNotFound,
        };
        assert_eq!(
            fix_line(&failed),
            Some(format!(
                "fix: {}",
                golem_events::FailureCode::FlowElementNotFound.fix()
            ))
        );
        let uncoded = golem_report::StepOutcome::Failed {
            message: "?".into(),
            code: golem_events::FailureCode::Uncoded,
        };
        assert_eq!(fix_line(&uncoded), None);
    }

    #[test]
    fn the_label_hint_names_the_text_selector() {
        assert_eq!(
            label_hint("Sign in"),
            "hint: on_text = \"Sign in\" selects the same element; prefer it unless the test checks the accessibility label"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn act_warns_when_a_step_passes_near_its_explicit_timeout() {
        let s = session_on(
            Arc::new(golem_driver::stub::StubDriver::new(1, Default::default())),
            None,
            Duration::from_secs(60),
        );
        let done = run(
            &s,
            act(r#"{ action = "bash", run = "sleep 0.6", timeout = 1000 }"#),
        )
        .await;
        match done.result {
            OpResult::Act {
                passed: true, toon, ..
            } => assert!(
                toon.contains("warning: took ") && toon.contains("of its 1s timeout"),
                "{toon}"
            ),
            other => panic!("{other:?}"),
        }
        let quick = run(&s, act(r#"{ action = "hide_keyboard" }"#)).await;
        match quick.result {
            OpResult::Act { toon, .. } => assert!(!toon.contains("warning"), "{toon}"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn draft_run_resumes_from_the_cursor_and_restarts_from_the_start() {
        let (dir, _) = flow_dir();
        // As run = false: nothing ran, and the cursor is before one:1.
        let s = open_flow(dir.path(), Some("one"), false);
        let _ = opened(&s).await;
        let text = |o: Outcome| match o.result {
            OpResult::Edited(t) => t,
            other => panic!("{other:?}"),
        };
        let resumed = text(
            run(
                &s,
                Op::DraftRun {
                    restart: false,
                    stop_at: Some("two:2".into()),
                },
            )
            .await,
        );
        assert!(
            resumed.starts_with("draft_run · 2 steps passed · stopped before two:2\n"),
            "{resumed}"
        );
        assert!(resumed.contains("two:1 ✓"), "{resumed}");
        assert!(resumed.contains("▸ cursor\n  two:2 ·"), "{resumed}");

        let restarted = text(
            run(
                &s,
                Op::DraftRun {
                    restart: true,
                    stop_at: None,
                },
            )
            .await,
        );
        assert!(
            restarted.starts_with(
                "draft_run · 2 steps passed · failed at two:2 fail: EF400 the second step of two"
            ),
            "{restarted}"
        );
        assert!(restarted.contains("▸ cursor\n  two:2 ·"), "{restarted}");
        assert!(
            restarted.contains("\nbranch: one → two (arm 0 if_var target equals \"Submit\", "),
            "{restarted}"
        );
        s.close("closed", false).await;
    }

    // A failure outside a step, as in a branch check, leaves the cursor
    // after the last step that passed, not at the end of the draft.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn draft_run_failing_in_a_branch_leaves_the_cursor_where_it_stopped() {
        let (dir, _) = flow_dir();
        let path = dir.path().join("s.test.toml");
        let text = std::fs::read_to_string(&path).expect("flow");
        std::fs::write(
            &path,
            text.replace(r#"equals = "Submit""#, r#"equals = "Nope""#),
        )
        .expect("write");
        let s = open_flow(dir.path(), Some("one"), false);
        let _ = opened(&s).await;
        let out = match run(
            &s,
            Op::DraftRun {
                restart: true,
                stop_at: None,
            },
        )
        .await
        .result
        {
            OpResult::Edited(t) => t,
            other => panic!("{other:?}"),
        };
        assert!(
            out.contains("EF406") || out.contains("no branch arm matched"),
            "{out}"
        );
        let cursor = out.find("▸ cursor").expect("a cursor");
        let one = out.find("one:1 ✓").expect("one:1 passed");
        let two = out.find("two:1").expect("two:1 listed");
        assert!(one < cursor && cursor < two, "{out}");
        s.close("closed", false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn draft_run_clears_the_marker_of_a_step_that_passes() {
        let (dir, _) = flow_dir();
        let s = open_flow(dir.path(), Some("two:2"), false);
        let _ = opened(&s).await;
        let added = run(
            &s,
            act(r#"{ action = "assert_visible", on_text = "Submit" }"#),
        )
        .await;
        assert!(matches!(added.result, OpResult::Act { passed: true, .. }));
        match run(&s, Op::DraftShow).await.result {
            OpResult::Draft(t) => {
                assert!(t.contains("# unverified"), "{t}");
                assert!(
                    t.starts_with("# draft · ")
                        && t.lines().next().is_some_and(|l| l.contains("? unverified")),
                    "draft_show SHALL open with the draft's status: {t}"
                );
            }
            other => panic!("{other:?}"),
        }
        let edited = run(&s, Op::Edit(DraftEdit::StepDelete { at: "two:3".into() })).await;
        assert!(matches!(edited.result, OpResult::Edited(_)), "{edited:?}");
        let _ = run(
            &s,
            Op::DraftRun {
                restart: true,
                stop_at: None,
            },
        )
        .await;
        match run(&s, Op::DraftShow).await.result {
            OpResult::Draft(t) => assert!(!t.contains("# unverified"), "{t}"),
            other => panic!("{other:?}"),
        }
        match run(&s, Op::DraftSteps(crate::draft::StepsQuery::default()))
            .await
            .result
        {
            OpResult::Draft(t) => assert!(
                t.contains("draft · 3 steps: 3 ✓ passed"),
                "a full run SHALL pass every step: {t}"
            ),
            other => panic!("{other:?}"),
        }
        s.close("closed", false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_export_adds_to_the_flow_file_at_the_stop_point() {
        let (dir, _) = flow_dir();
        let path = dir.path().join("s.test.toml");
        let before = std::fs::read_to_string(&path).expect("read");
        let s = open_flow(dir.path(), Some("two:2"), false);
        let _ = opened(&s).await;
        let added = run(
            &s,
            Op::Act {
                step: r#"{ action = "assert_visible", on_text = "${target}" }"#.into(),
                tree: false,
                comment: Some("Still here".into()),
            },
        )
        .await;
        assert!(
            matches!(added.result, OpResult::Act { passed: true, .. }),
            "{added:?}"
        );
        match run(
            &s,
            Op::Export {
                path: path.clone(),
                overwrite: false,
                mixins: Vec::new(),
                fixtures: Vec::new(),
            },
        )
        .await
        .result
        {
            OpResult::Exported { steps, .. } => assert_eq!(steps, 4),
            other => panic!("{other:?}"),
        }
        let after = std::fs::read_to_string(&path).expect("read");
        let want = before.replace(
            "  {{ action = \"fail\"".replace("{{", "{").as_str(),
            "  # Still here\n  { action = \"assert_visible\", on_text = \"${target}\" },\n  # unverified\n  { action = \"fail\"",
        );
        assert_eq!(
            after, want,
            "the export SHALL add the step before the stop and change nothing else"
        );
        s.close("closed", false).await;
    }
}
