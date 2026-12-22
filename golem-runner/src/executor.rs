use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use golem_driver::PlatformDriver;
use golem_parser::{Block, FlowFile, FlowOptions};
use golem_report::PerfSnapshot;
use golem_vars::{ScopeLevel, VarValue, VariableStore};

use crate::barrier::FailureBarrier;
use crate::branch::evaluate_branch;
use crate::context::ExecutionContext;
use crate::perf::RawPerfData;
use crate::policy::{execute_step_with_policy, StepOutcome};

/// App-lifecycle (stop/launch) timeout is `default_timeout_ms × this`. A cold
/// iOS 26 launch's worst-case probe sequence runs ~15s; `×5` over the default
/// per-step timeout gives headroom for request-routing latency, the off-main
/// watchdog dispatch, and first-launch slowdowns without uncapping forever.
const LIFECYCLE_TIMEOUT_MULTIPLIER: u64 = 5;

/// The same budget under `--dev`. A launch against a JS dev server blocks on
/// the bundler serving a bundle, and that cost scales with the app's module
/// graph, not with the device — the ×5 budget is sized for a native launch and
/// a cold Metro on a large app can outrun it. Raised rather than uncapped so a
/// dev server that never answers still fails inside a run instead of hanging.
const DEV_LIFECYCLE_TIMEOUT_MULTIPLIER: u64 = 18;

/// The app-lifecycle stop/launch budget for a flow whose step timeout is
/// `default_timeout_ms`. Under `--dev` it also leaves a dev client's connect
/// wait room to fail with its own error before the budget runs out.
pub(crate) fn lifecycle_timeout_ms(default_timeout_ms: u64, dev: bool) -> u64 {
    let budget = default_timeout_ms.saturating_mul(lifecycle_timeout_multiplier(dev));
    if dev {
        budget.max(crate::dev_client::MIN_LAUNCH_BUDGET_MS)
    } else {
        budget
    }
}

/// How much of the per-step timeout an app-lifecycle stop/launch may take.
pub(crate) fn lifecycle_timeout_multiplier(dev: bool) -> u64 {
    if dev {
        DEV_LIFECYCLE_TIMEOUT_MULTIPLIER
    } else {
        LIFECYCLE_TIMEOUT_MULTIPLIER
    }
}

/// Fallback step-count ceiling for a flow when `[flow.options].max_steps` is unset.
const DEFAULT_MAX_STEPS: u64 = 10_000;

/// Fallback wall-clock ceiling, in seconds, for a flow when
/// `[flow.options].max_runtime` is unset.
const DEFAULT_MAX_RUNTIME_SECS: u64 = 3600;

/// Build a target label for a step (excludes action name).
/// E.g. `on_text="Submit"` or `app="app"`.
pub fn step_target(step: &golem_parser::Step) -> String {
    let mut parts = Vec::new();
    if let Some(ref t) = step.on_text {
        parts.push(format!("on_text=\"{t}\""));
    }
    if let Some(ref a) = step.on_accessibility_label {
        parts.push(format!("on_accessibility_label=\"{a}\""));
    }
    if let Some(ref g) = step.on {
        if let Some(ref t) = g.text {
            parts.push(format!("text=\"{t}\""));
        }
        if let Some(ref a) = g.accessibility_label {
            parts.push(format!("accessibility_label=\"{a}\""));
        }
    }
    if let Some(ref b) = step.on_below {
        parts.push(format!("on_below=\"{b}\""));
    }
    if let Some(ref r) = step.on_right_of {
        parts.push(format!("on_right_of=\"{r}\""));
    }
    if let Some(ref a) = step.app {
        parts.push(format!("app=\"{a}\""));
    }
    if let Some(ref i) = step.input {
        // Truncate by CHARS, not bytes — `&i[..20]` panics when byte 20 lands
        // inside a multibyte char (e.g. typing Japanese / emoji).
        // Mask before the cut, or the cut can leave part of a secret.
        let shown: String = golem_common::secrets::mask(i).chars().take(20).collect();
        parts.push(format!("input=\"{shown}\""));
    }
    if step.auto_scroll == Some(true) {
        parts.push("auto_scroll".to_string());
    }
    if let Some(t) = step.timeout {
        parts.push(format!("timeout={t}"));
    }
    parts.join(" ")
}

/// The result of executing a complete flow.
#[derive(Debug)]
pub struct FlowResult {
    /// Whether the flow completed without step failures.
    pub success: bool,
    /// Warnings collected from steps with `if_fail = "warn"`.
    pub warnings: Vec<String>,
    /// The index of the step that failed (within its block), if any.
    pub failed_step: Option<usize>,
    /// The name of the block containing the failed step, if any.
    pub failed_block: Option<String>,
    /// The action that failed (e.g. "tap", "launch", "assert_visible").
    pub failed_action: Option<String>,
    /// The error message from the failed step.
    pub failed_reason: Option<String>,
    /// The failure code of the failed step.
    pub failed_code: Option<golem_events::FailureCode>,
    /// True if this flow was aborted because another device failed (barrier).
    pub barrier_aborted: bool,
    /// Performance snapshots captured at block boundaries.
    pub perf_snapshots: Vec<golem_report::PerfSnapshot>,
    /// Screen recordings produced during this flow execution.
    pub recordings: Vec<golem_report::RecordingEntry>,
    /// Accessibility audits captured at block boundaries.
    pub a11y_audits: Vec<golem_report::A11yAudit>,
}

/// Bounded attempts to clear a startup ANR dialog before giving up and
/// letting the flow proceed (the step's own timeout then applies as before).
const ANR_CLEAR_ATTEMPTS: u32 = 3;
/// Wait between ANR-clear attempts — lets SystemUI recover / the dialog settle.
const ANR_CLEAR_BACKOFF: Duration = Duration::from_millis(1500);

/// Center tap-point of a clickable element whose text is exactly "wait"
/// (case-insensitive) — the ANR dialog's dismiss-keep-app button. Never
/// matches "Close app" (which would kill the target). `None` if not found
/// (non-English locale, or a differently-structured dialog) — the caller
/// then just waits the dialog out.
fn find_wait_button(el: &golem_element::Element) -> Option<(i32, i32)> {
    if el.clickable
        && el
            .text
            .as_deref()
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("wait"))
    {
        let b = el.bounds;
        return Some((b.x + b.width / 2, b.y + b.height / 2));
    }
    el.children.iter().find_map(find_wait_button)
}

/// Best-effort clear of a transient Android SystemUI ANR dialog occluding the
/// app at flow start (cold-boot-under-load, #53). Android real devices only —
/// iOS has no such dialog, and the stub device is skipped. Taps "Wait" if
/// found (keeps the app), else waits the dialog out; polls until it clears or
/// the attempt budget is spent, then returns so the flow proceeds regardless.
async fn clear_startup_anr(driver: &dyn PlatformDriver, ctx: &ExecutionContext<'_>) {
    // Android only; skip the synthetic stub device (its os_version is "stub").
    let is_android_device = ctx
        .device
        .is_some_and(|d| d.platform == golem_devices::Platform::Android && d.os_version != "stub");
    if !is_android_device {
        return;
    }
    for _ in 0..ANR_CLEAR_ATTEMPTS {
        let Ok((root, _meta)) = driver.get_hierarchy().await else {
            return; // transport error — not our problem to solve here
        };
        if !golem_driver::common::detect_anr(&root) {
            return; // no ANR (the common case) — nothing to do
        }
        if let Some((x, y)) = find_wait_button(&root) {
            let _ = driver.tap(x, y).await;
        }
        if let Some(e) = ctx.emitter {
            e.substep(golem_events::SubstepEvent::DriverWarning {
                message: "cleared a SystemUI 'isn't responding' dialog at flow start".to_string(),
            });
        }
        tokio::time::sleep(ANR_CLEAR_BACKOFF).await;
    }
}

/// Remember an alert already up once the flow has reset its app: a system
/// alert an earlier flow left outlives that reset. A step that later fails on
/// it says so. Best-effort: a failed read records nothing.
async fn note_alert_at_start(driver: &dyn PlatformDriver, ctx: &ExecutionContext<'_>) {
    let texts = match driver.get_hierarchy().await {
        Ok((root, _)) => {
            golem_driver::common::find_alert(&root).map(|a| golem_driver::common::alert_texts(&a))
        }
        Err(_) => None,
    };
    *ctx.alert_at_start.lock().unwrap_or_else(|e| e.into_inner()) = texts;
}

/// Restart the companion, measure how long the restart-and-reconnect took, and
/// (on success) emit the verbose-only `CompanionRestarted` breadcrumb. `attempt`
/// is the human-facing "N of max" for the breadcrumb. Propagates the restart's
/// own error so the caller can decide whether the flow is now unrecoverable.
pub(crate) async fn restart_and_emit(
    recovery: &dyn crate::recovery::CompanionRecovery,
    ctx: &ExecutionContext<'_>,
    attempt: u32,
) -> Result<()> {
    let started = Instant::now();
    let outcome = recovery.restart_and_reconnect().await;
    let reconnect_ms = started.elapsed().as_millis() as u64;
    if outcome.is_ok() {
        ctx.substep(golem_events::SubstepEvent::CompanionRestarted {
            attempt,
            max: crate::recovery::MAX_COMPANION_RESTARTS,
            reconnect_ms,
        });
    }
    outcome
}

/// A step timeout `e`, saying that the step ran again after its companion
/// stopped answering: its time then covers several runs, each with its own
/// timeout. Another failure is about the step, not its time: as it is.
fn after_reruns(e: anyhow::Error, reruns: u32) -> anyhow::Error {
    if reruns == 0
        || golem_events::extract_code(&e) != Some(golem_events::FailureCode::FlowStepTimeout)
    {
        return e;
    }
    let message = format!(
        "{}; the step ran {} times because golem's companion stopped answering, and each run has its own timeout",
        golem_events::clean_msg(&e),
        reruns + 1
    );
    golem_events::coded(
        golem_events::FailureCode::FlowStepTimeout,
        anyhow::anyhow!(message),
    )
}

/// Whether a companion whose request timed out takes requests again within
/// [`BUSY_WAIT`](crate::recovery::BUSY_WAIT), so a restart is not needed.
async fn waited_until_free(driver: &dyn PlatformDriver, ctx: &ExecutionContext<'_>) -> bool {
    let started = Instant::now();
    let free = driver.wait_until_free(crate::recovery::BUSY_WAIT).await == Some(true);
    if free {
        ctx.substep(golem_events::SubstepEvent::CompanionBusy {
            waited_ms: started.elapsed().as_millis() as u64,
        });
    }
    free
}

/// Commit-aware recovery for a single step. Given the step's initial outcome:
/// pass through anything that isn't a companion-death failure; otherwise use
/// the witnessed [`MutationState`](crate::recovery::MutationState) to decide.
///
/// - **Committed** → restart (so the next step meets a live companion), then
///   deem the step done (`Ok(Success)`) — re-running would double the action.
/// - **Ambiguous** → restart, then keep the D507 failure (can't know if it
///   landed; `if_fail` may still govern it). Does NOT consume the budget.
/// - **None / NotCommitted** → restart + retry the whole step on a fresh
///   timeout, counting the restart against `zero_progress`; once the budget is
///   spent, abandon with D506 (`DeviceCompanionUnrecoverable`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_step_recovery(
    initial: Result<StepOutcome>,
    recovery: &dyn crate::recovery::CompanionRecovery,
    witness: &crate::recovery::WitnessDriver<'_>,
    step_driver: &dyn PlatformDriver,
    step: &golem_parser::Step,
    vars: &mut VariableStore,
    base_timeout_ms: u64,
    ctx: &ExecutionContext<'_>,
    apps: &[golem_parser::AppConfig],
    zero_progress: &mut u32,
) -> Result<StepOutcome> {
    use crate::recovery::{decide, is_companion_death, RecoveryDecision, MAX_COMPANION_RESTARTS};
    let mut result = initial;
    let mut reruns = 0u32;
    let mut stalls = 0u32;
    loop {
        let code = match &result {
            // Success / warn / ignore: the step advanced — nothing to recover.
            Ok(_) => return result,
            Err(e) => golem_events::extract_code(e),
        };
        if !is_companion_death(code) {
            // A genuine test/app failure — leave it for normal handling.
            return result.map_err(|e| after_reruns(e, reruns));
        }
        let state = witness.take_state();
        let decision = decide(state, *zero_progress, MAX_COMPANION_RESTARTS);
        // An app that exits takes the companion's session with it, so the
        // death would read as the companion's fault. A launch is where that
        // shows first; any other step checks once the restarts are spent,
        // since a flow may stop its app on purpose and then go on.
        if step.action == "launch" || decision == RecoveryDecision::GiveUp {
            if let Some(e) = app_exited(step_driver, step, apps, &ctx.platform()).await {
                return Err(e);
            }
        }
        let stayed_busy = result
            .as_ref()
            .is_err_and(|e| format!("{e:#}").contains(crate::resolution::STAYED_BUSY));
        let busy = code == Some(golem_events::FailureCode::DeviceCompanionWedged)
            && decision != RecoveryDecision::GiveUp
            && !stayed_busy
            && waited_until_free(step_driver, ctx).await;
        match decision {
            RecoveryDecision::DeemDone => {
                // The mutation committed; restart so the next step has a live
                // companion, then treat this step as done. Best-effort: even if
                // the restart fails, the action already landed.
                if !busy {
                    let _ = restart_and_emit(recovery, ctx, zero_progress.saturating_add(1)).await;
                }
                return Ok(StepOutcome::Success);
            }
            RecoveryDecision::FailAmbiguous => {
                // Restart so `if_fail`/teardown run against a live companion,
                // but keep the D507 verdict — the landing is unknowable.
                if !busy {
                    let _ = restart_and_emit(recovery, ctx, zero_progress.saturating_add(1)).await;
                }
                return result;
            }
            RecoveryDecision::GiveUp => {
                return Err(golem_events::coded(
                    golem_events::FailureCode::DeviceCompanionUnrecoverable,
                    anyhow::anyhow!(
                        "companion kept dying with no flow progress across {} restarts",
                        *zero_progress
                    ),
                ));
            }
            RecoveryDecision::Retry if busy => {
                // One more run for a stall. A second one is either the
                // companion's own limit, which no step timeout changes, or a
                // step timeout too short for how slowly the companion answers
                // now: a timeout, not a dead companion.
                stalls += 1;
                if stalls > 1 {
                    if result
                        .as_ref()
                        .is_err_and(crate::resolution::is_fixed_limit_stall)
                    {
                        return Err(golem_events::coded(
                            golem_events::FailureCode::DeviceCompanionWedged,
                            anyhow::anyhow!(
                                "a call to golem's companion stalled in two runs of this step: each ran past a fixed limit, which the step's timeout does not change. The app's screen may be slow to read"
                            ),
                        ));
                    }
                    let timeout_ms = crate::policy::effective_timeout(step, base_timeout_ms);
                    return Err(golem_events::coded(
                        golem_events::FailureCode::FlowStepTimeout,
                        anyhow::anyhow!(
                            "Step timed out after {timeout_ms}ms: golem's companion answered more slowly than that twice. Raise the step's timeout"
                        ),
                    ));
                }
            }
            RecoveryDecision::Retry => {
                *zero_progress += 1;
                if let Err(e) = restart_and_emit(recovery, ctx, *zero_progress).await {
                    // Can't retry against a companion we couldn't bring back.
                    return Err(golem_events::coded(
                        golem_events::FailureCode::DeviceCompanionUnrecoverable,
                        e.context("companion restart failed during recovery"),
                    ));
                }
            }
        }
        witness.reset();
        reruns += 1;
        result =
            execute_step_with_policy(step, step_driver, vars, base_timeout_ms, ctx, apps).await;
    }
}

/// Launch the flow's first app at its start. A launch that fails because
/// the app exited (a crash at launch) is A504, not the companion's fault.
async fn launch_first_app(
    driver: &dyn PlatformDriver,
    bundle: &str,
    timeout: std::time::Duration,
    lifecycle: &str,
    ctx: &ExecutionContext<'_>,
) -> Result<()> {
    let watch = crate::updates_check::begin(ctx.updates.as_deref(), driver, bundle).await;
    let launch = crate::dev_client::launch_app(driver, bundle, ctx.dev);
    let err = match tokio::time::timeout(timeout, launch).await {
        // Outside the launch timeout: the app may wait for the update for
        // longer than a launch takes.
        Ok(Ok(_)) => return crate::updates_check::verify(watch).await,
        Ok(Err(e)) => e.context(format!(
            "app_lifecycle {lifecycle}: failed to launch {bundle}"
        )),
        Err(_) => anyhow::anyhow!(
            "app_lifecycle {lifecycle}: launch of {bundle} timed out after {}ms \
             (companion unresponsive?)",
            timeout.as_millis()
        ),
    };
    if app_crashed(driver, bundle).await {
        return Err(app_exited_error(bundle));
    }
    Err(err)
}

/// Whether `bundle` exited while golem's companion lives on: an app crash.
/// A companion that does not answer died itself, and the app is not running
/// only because the launch never reached it.
async fn app_crashed(driver: &dyn PlatformDriver, bundle: &str) -> bool {
    driver.companion_alive().await != Some(false)
        && matches!(driver.app_running(bundle).await, Ok(Some(false)))
}

/// The app a companion death can blame: the step's `app`, by name or
/// bundle, else the flow's first app.
pub(crate) fn step_bundle<'a>(
    step: &'a golem_parser::Step,
    apps: &'a [golem_parser::AppConfig],
    platform: &str,
) -> Option<&'a str> {
    let id = |a: &'a golem_parser::AppConfig| a.bundle_for(platform).ok().flatten();
    match step.app.as_deref() {
        Some(r) => apps.iter().find(|a| a.name == r).map_or(Some(r), id),
        None => apps.first().and_then(id),
    }
}

/// The app's bundle id on `platform`, or why it has none.
fn required_bundle<'a>(app: &'a golem_parser::AppConfig, platform: &str) -> Result<&'a str> {
    app.bundle_for(platform)?.ok_or_else(|| {
        anyhow::anyhow!(
            "app '{}' has no bundle id — add one to [[flow.apps]] or to [[apps]] in golem.toml",
            app.name
        )
    })
}

/// An A504 error when the step's app no longer runs.
async fn app_exited(
    driver: &dyn PlatformDriver,
    step: &golem_parser::Step,
    apps: &[golem_parser::AppConfig],
    platform: &str,
) -> Option<anyhow::Error> {
    let bundle = step_bundle(step, apps, platform)?;
    app_crashed(driver, bundle)
        .await
        .then(|| app_exited_error(bundle))
}

fn app_exited_error(bundle: &str) -> anyhow::Error {
    golem_events::coded(
        golem_events::FailureCode::AppExited,
        anyhow::anyhow!(
            "the app {bundle} exited (it crashed or quit), and the companion lost it. \
             The crash is in the app's log: app_logs, or golem session logs"
        ),
    )
}

/// Resolve `${…}` variable references and inline `${fake:…}` generators in
/// `step`'s fields (selectors, input, params) before it runs. `primary_app`
/// names the app `${_app}` resolves to when the step sets no `app=`.
/// Errors — undefined var, object-in-string, malformed generator — carry a
/// ParseVariable code.
pub(crate) fn interpolate_for_run(
    step: &golem_parser::Step,
    vars: &VariableStore,
    ctx: &ExecutionContext<'_>,
    primary_app: Option<&str>,
    each_vars: Option<&VariableStore>,
) -> Result<golem_parser::Step> {
    let rng = &ctx.rng;
    let generator = |def: &str| {
        golem_vars::evaluate::generate_fake(def, &mut rng.lock().expect("flow rng mutex poisoned"))
    };
    // Single-device builtins (`${_device}` / `${_os}` / …). The step's own
    // `app=` wins over the flow's primary app so `_app` names the app the
    // step acts on.
    let builtins = crate::interp::step_builtins(ctx.device, step.app.as_deref().or(primary_app));
    let mut ictx = golem_vars::interpolation::InterpolationContext::new(vars);
    ictx.generator = Some(&generator);
    ictx.builtins = Some(&builtins);
    ictx.each_vars = each_vars;
    crate::interp::interpolate_step(step, &ictx)
}

/// Execute a parsed FlowFile by traversing blocks in order.
///
/// Block traversal:
/// 1. Start at the first block (or the block named by `start_block`).
/// 2. Execute all steps in the current block via [`execute_step_with_policy`].
/// 3. After all steps complete:
///    a. If the block has `branch` arms, go where [`evaluate_branch`] says: the
///    first arm that matches, else the else arm or `next`, else fail (F406).
///    b. If the block has `next`, jump to that named block.
///    c. Otherwise, fall through to the next block in document order.
/// 4. When no more blocks remain, the flow ends successfully.
/// 5. If a goto/next targets a non-existent block, return an error.
pub async fn execute_flow<'a>(
    flow: &'a FlowFile,
    driver: &dyn PlatformDriver,
    vars: &mut VariableStore,
    start_block: Option<&str>,
    default_timeout_ms: u64,
    ctx: &mut ExecutionContext<'a>,
    barrier: Option<&FailureBarrier>,
) -> Result<FlowResult> {
    let blocks = &flow.block;

    // Seed [flow.vars], evaluating `fake:` generators with the flow RNG so
    // generated data works wherever vars are declared (not just fixtures).
    // Runs for the top-level flow and — via the recursive call in the
    // run_flow branch — for sub-flows. CLI `--var` overrides sit in a
    // higher-priority Cli scope, so they still win.
    seed_vars_with_generators(&flow.flow.vars, vars, ScopeLevel::Flow, &ctx.rng)?;

    // `_hardware` also lives in the store, not just the step builtins map:
    // its documented use is a branch condition (`[[block.branch]] if_var =
    // "_hardware"`, see docs/actions-reference.md) and branches read the
    // store. Generator scope mirrors `_loop` — reserved, below user vars.
    if let Some(d) = ctx.device {
        vars.set_in_scope(
            ScopeLevel::Generator,
            "_hardware",
            VarValue::String(crate::interp::hardware_label(d.physical).to_string()),
        );
    }

    // Refine the inherited record-default for this flow level. The
    // current flow's `[flow.options].record` wins over what the caller
    // (parent flow, or top-level resolver) handed in. Project-level
    // `[options].record` is folded in at the top-level entry so we
    // don't re-consult it here. CLI overrides (`--record` /
    // `--no-record`) are applied per-block on top of this.
    if let Some(v) = flow.flow.options.as_ref().and_then(|o| o.record) {
        ctx.inherited_record_default = v;
    }

    // App lifecycle management. Defaults to Reset for all flows.
    // When --start is used, skip app lifecycle — caller assumes app is
    // already running and in the correct state for the target block.
    let lifecycle = if start_block.is_some() {
        golem_parser::AppLifecycle::Manual
    } else {
        flow.flow
            .options
            .as_ref()
            .and_then(|o| o.app_lifecycle)
            .unwrap_or(golem_parser::AppLifecycle::Reset)
    };

    let apps = &flow.flow.apps;
    // Lifecycle stop/launch budget. The companion's handleLaunch runs
    // three sequential 5s `waitForExistence` probes (foregrounded,
    // window, staticText) — worst case 15s on a cold iOS 26 launch.
    // Matching that exactly with `× 3` left no safety margin: the
    // runner's deadline fired the same instant the companion was
    // still finishing its third probe. `× 5` gives headroom for
    // request-routing latency, the off-main watchdog dispatch, and
    // small first-launch slowdowns without uncapping forever.
    let lifecycle_timeout = std::time::Duration::from_millis(lifecycle_timeout_ms(
        default_timeout_ms,
        ctx.dev.is_some(),
    ));
    let resets = matches!(lifecycle, golem_parser::AppLifecycle::Reset) && !apps.is_empty();
    let platform = ctx.platform();
    match lifecycle {
        golem_parser::AppLifecycle::Reset => {
            for app in apps {
                if let Ok(Some(bundle)) = app.bundle_for(&platform) {
                    let _ = tokio::time::timeout(lifecycle_timeout, driver.stop_app(bundle)).await;
                }
            }
            // Apply launch-time permissions while the apps are stopped, so the
            // fresh launch below starts with them in place (required for iOS
            // TCC, which won't apply to a running process).
            for app in apps {
                apply_launch_permissions(driver, app, ctx).await?;
            }
            if let Some(app) = apps.first() {
                let bundle = required_bundle(app, &platform)?;
                launch_first_app(driver, bundle, lifecycle_timeout, "reset", ctx).await?;
            }
        }
        golem_parser::AppLifecycle::Launch => {
            for app in apps {
                apply_launch_permissions(driver, app, ctx).await?;
            }
            if let Some(app) = apps.first() {
                let bundle = required_bundle(app, &platform)?;
                launch_first_app(driver, bundle, lifecycle_timeout, "launch", ctx).await?;
            }
        }
        golem_parser::AppLifecycle::Manual => {}
    }

    // Clear a transient Android SystemUI ANR dialog ("… isn't responding")
    // that can occlude the app on a cold-booted-under-load emulator, before
    // the first step races it (#53). Best-effort; no-op on iOS / when absent.
    clear_startup_anr(driver, ctx).await;
    if resets {
        note_alert_at_start(driver, ctx).await;
    }

    // Find starting block index
    let mut current_idx = match start_block {
        Some(name) => find_block_index(blocks, name)?,
        None => 0,
    };

    let max_steps = flow
        .flow
        .options
        .as_ref()
        .and_then(|o| o.max_steps)
        .unwrap_or(DEFAULT_MAX_STEPS);
    let max_runtime = flow
        .flow
        .options
        .as_ref()
        .and_then(|o| o.max_runtime.as_deref())
        .and_then(parse_duration)
        .unwrap_or(Duration::from_secs(DEFAULT_MAX_RUNTIME_SECS));
    let start_time = Instant::now();
    let mut step_count: u64 = 0;

    // Commit-aware companion recovery (see `crate::recovery`). When a recovery
    // hook is present, wrap the driver in a witness that records each step's
    // last-mutation commit state, and count consecutive restarts that made no
    // flow progress — exceeding the budget abandons the flow with D506.
    let witness = ctx
        .recovery
        .map(|_| crate::recovery::WitnessDriver::new(driver));
    let step_driver: &dyn PlatformDriver = match witness.as_ref() {
        Some(w) => w,
        None => driver,
    };
    let mut consecutive_zero_progress: u32 = 0;

    let mut warnings = Vec::new();
    let mut perf_snapshots: Vec<PerfSnapshot> = Vec::new();
    let mut recordings: Vec<golem_report::RecordingEntry> = Vec::new();
    let mut a11y_audits: Vec<golem_report::A11yAudit> = Vec::new();
    let mut block_iterations: HashMap<usize, u32> = HashMap::new();
    // Per-`for_each`-block `[[data]]` row cursor, kept separate from
    // `block_iterations` (which counts *every* entry, including outer
    // `goto`/`next` loops). Decoupling means re-entering an exhausted
    // `for_each` block via an outer loop restarts its row iteration from 0
    // rather than indexing past the table (which would leave `${_each.*}`
    // unbound). Set when the block re-enters itself for the next row.
    let mut for_each_row: HashMap<usize, usize> = HashMap::new();
    let mut for_each_reentered: Option<usize> = None;

    // `--trace` boundary state, lazily populated when a recording block
    // starts. One tracker active at a time since blocks don't nest.
    // Reset to None when the block recording stops (sidecar flushed).
    let mut block_trace: Option<BlockTrace> = None;

    // When `--trace` and ffmpeg are both present, the per-step boundary
    // screenshots are deferred: each step fetches only the tree, and the PNGs
    // are pulled from the block recording post-block (one ffmpeg extraction per
    // boundary, no per-step device screenshot). Without ffmpeg, each boundary is
    // captured live as before.
    let defer_frames = ctx.capture_config.trace && crate::capture::ffmpeg_available();

    // Pre-first-step capture (boundary 0). Only fire at the topmost
    // entry into a flow — subflows pick up an already-incremented
    // global_step_index from the parent, so checking == 0 distinguishes
    // them. No tracker yet (no block recording has started); the trace
    // sits in the trace/ dir but won't appear in any sidecar. That's
    // fine — pre-flow context is rarely consulted via sidecar.
    if ctx.capture_config.trace && ctx.global_step_index == 0 {
        match crate::capture::capture_trace_boundary(
            driver,
            ctx.capture_config,
            0,
            "start",
            crate::capture::TraceMeta {
                after_step: None,
                action: None,
                wall_clock: &iso8601_now(),
            },
            false, // boundary 0 is before any recording starts — capture live
        )
        .await
        {
            Ok(cap) => ctx.emit(trace_captured(
                None,
                &cap.png_path,
                &cap.json_path,
                Some(cap.screen),
            )),
            Err(e) => warnings.push(format!("trace boundary 0 capture failed: {e}")),
        }
    } else if ctx.global_step_index == 0 {
        // The screen the first step acts on.
        if let Some(live) = &ctx.capture_config.live {
            if live.due(std::time::Instant::now()) {
                live_frame(driver, ctx, live, 0, &mut warnings).await;
            }
        }
    }
    let perf_enabled = flow
        .flow
        .options
        .as_ref()
        .and_then(|o| o.perf)
        .unwrap_or(true);

    loop {
        if current_idx >= blocks.len() {
            break; // End of flow
        }

        let block = &blocks[current_idx];

        // Skip blocks whose `where` filter doesn't match the current device.
        if let Some(ref device_filter) = block.r#where {
            if let Some(device) = ctx.device {
                let filter = crate::for_each::WhereFilter::from_device_filter(device_filter);
                if !filter.matches(device) {
                    current_idx += 1;
                    continue;
                }
            }
        }

        // A `for_each` block iterates the flow's `[[data]]` rows (see the
        // per-row binding + re-entry below). Validate the target up front, and
        // skip the block entirely on an empty table so zero rows run the block
        // zero times rather than once with `${_each.*}` unbound.
        if let Some(target) = block.for_each.as_deref() {
            if target != "data" {
                return Err(anyhow::anyhow!(
                    "block for_each = \"{target}\" is not supported; only \"data\" \
                     (the flow's [[data]] table) can be iterated"
                ));
            }
            if flow.data.is_empty() {
                current_idx += 1;
                continue;
            }
        }

        // Sub-flow execution: if the block has run_flow, execute the child flow
        // instead of the block's own steps.
        if let Some(ref run_flow_path) = block.run_flow {
            let config = crate::subflow::extract_subflow_config(block);
            let child_path = ctx.flow_dir.join(run_flow_path);
            let child_content = std::fs::read_to_string(&child_path)
                .with_context(|| format!("failed to read sub-flow: {}", child_path.display()))?;
            let child_flow = golem_parser::parse_flow(&child_content)?;

            // Inherit the parent store, then seed the block-level overrides
            // passed to the sub-flow — evaluating `fake:` generators with the
            // (parent) flow RNG. The child flow's own `[flow.vars]` are seeded
            // by the recursive `execute_flow` below, so they're not applied
            // here.
            let block_vars = config.as_ref().map_or(&block.vars, |c| &c.vars);
            let mut child_vars = crate::subflow::prepare_child_vars(vars, &HashMap::new());
            seed_vars_with_generators(
                block_vars,
                &mut child_vars,
                golem_vars::ScopeLevel::Flow,
                &ctx.rng,
            )?;

            // Build a child execution context scoped to the child flow's lifetime.
            let child_flow_dir = child_path.parent().unwrap_or(ctx.flow_dir);
            // Derive child RNG from parent for deterministic sub-flow
            // generation. `child()` carries the parent's date anchor — the run
            // has one "now" shared by every (sub-)flow.
            let child_rng = ctx.rng.lock().expect("parent rng mutex poisoned").child();
            let mut child_ctx = ExecutionContext {
                global_step_index: ctx.global_step_index,
                device: ctx.device,
                perf_collector: ctx.perf_collector,
                emitter: ctx.emitter,
                a11y_min_confidence: ctx.a11y_min_confidence,
                rng: std::sync::Mutex::new(child_rng),
                // Same flowrun, same browser: a sub-flow inherits whatever the
                // parent logged into, exactly as if its steps were inline.
                browser: ctx.browser.clone(),
                // Carry parent's effective default in as the child's
                // starting point — `execute_flow` will refine it from
                // the child's own `[flow.options].record` if set.
                inherited_record_default: ctx.inherited_record_default,
                dev: ctx.dev,
                updates: ctx.updates.clone(),
                // Sub-flows share the parent's recovery hook so a companion
                // death inside a run_flow child recovers the same way.
                recovery: ctx.recovery,
                ..ExecutionContext::new(
                    child_flow_dir,
                    ctx.project_root,
                    ctx.capture_config,
                    &child_flow.flow.name,
                )
            };

            let child_result = Box::pin(execute_flow(
                &child_flow,
                driver,
                &mut child_vars,
                None,
                default_timeout_ms,
                &mut child_ctx,
                barrier,
            ))
            .await?;

            let save_to = config.as_ref().map_or(&block.save_to, |c| &c.save_to);
            crate::subflow::propagate_results(&child_vars, vars, save_to)?;

            // Roll subflow recordings up into the parent. The parent's
            // FlowReport surfaces every recording produced under this
            // device, regardless of which flow level produced it.
            recordings.extend(child_result.recordings.iter().cloned());

            if !child_result.success {
                return Ok(FlowResult {
                    success: false,
                    warnings,
                    failed_step: child_result.failed_step,
                    failed_block: block.name.clone(),
                    failed_action: child_result.failed_action,
                    failed_reason: child_result.failed_reason,
                    failed_code: child_result.failed_code,
                    barrier_aborted: child_result.barrier_aborted,
                    perf_snapshots: vec![],
                    recordings: recordings.clone(),
                    a11y_audits: vec![],
                });
            }

            // Determine next block (same logic as normal blocks)
            if !block.branch.is_empty() {
                let label = block
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("block_{current_idx}"));
                current_idx = take_branch(
                    blocks,
                    block,
                    (label, 0),
                    driver,
                    vars,
                    default_timeout_ms,
                    ctx,
                )
                .await?;
            } else if let Some(ref next) = block.next {
                current_idx = find_block_index(blocks, next)?;
            } else {
                current_idx += 1;
            }
            continue;
        }

        // Execute steps in current block
        ctx.block_name = block.name.as_deref();
        let iteration = block_iterations.entry(current_idx).or_insert(0);
        let block_label = block
            .name
            .clone()
            .unwrap_or_else(|| format!("block_{current_idx}"));
        if let Some(max) = block.max_iterations.filter(|m| u64::from(*iteration) >= *m) {
            return Err(golem_events::coded(
                golem_events::FailureCode::FlowMaxIterations,
                anyhow::anyhow!(
                    "block `{block_label}` already ran {max} times, its max_iterations, and the flow entered it again"
                ),
            ));
        }
        let block_iter_for_recording = *iteration;
        // Data-driven binding: a `for_each = "data"` block re-enters once per
        // `[[data]]` row (see "Determine next block"). A fresh entry (not a
        // self-re-entry for the next row) restarts the cursor at row 0, so an
        // outer loop back into the block re-runs the whole table. Bind the
        // current row's fields into a throwaway store exposed to steps under
        // the `_each.` prefix. Validated + empty-guarded at block entry.
        let each_store: Option<VariableStore> = block.for_each.as_deref().and_then(|_| {
            let cursor = for_each_row.entry(current_idx).or_insert(0);
            if for_each_reentered != Some(current_idx) {
                *cursor = 0;
            }
            let row_idx = *cursor;
            flow.data.get(row_idx).map(|row| {
                let mut store = VariableStore::new();
                for (key, value) in row {
                    store.set_in_scope(ScopeLevel::Flow, key, VarValue::String(value.clone()));
                }
                store
            })
        });
        for_each_reentered = None;
        // Expose the 0-based per-block iteration as the reserved `_loop`
        // variable: 0 on first entry, 1 on the second, etc. This is what
        // bounds a branch loop — `[[block.branch]] if_var = "_loop", gte = N`
        // breaks out once the block has re-entered enough times. Re-set on
        // every block entry (each block reflects its own count, no stale
        // value leaks across blocks). Generator scope mirrors `_perf` below.
        vars.set_in_scope(
            ScopeLevel::Generator,
            "_loop",
            VarValue::String(iteration.to_string()),
        );
        ctx.emit(golem_events::EventKind::BlockStarted {
            block_name: block_label.clone(),
            block_index: current_idx,
            iteration: *iteration,
        });
        *iteration += 1;

        // Effective per-block recording. CLI flags are overrides on
        // the final effective value, not just defaults:
        //   --no-record beats everything below (force off).
        //   --record beats explicit `[[block]] record = false` (force on).
        //   else `[[block]] record` wins if set.
        //   else fall through to `ctx.inherited_record_default`
        //   (resolved at flow entry from this flow's options, the
        //   parent flow's default, and project [options].record).
        let record_block = match ctx.capture_config.cli_force_record {
            Some(force) => force,
            None => block.record.unwrap_or(ctx.inherited_record_default),
        };
        if record_block {
            if let Err(e) = crate::capture::start_recording(
                driver,
                ctx.capture_config,
                &block_label,
                block_iter_for_recording,
            )
            .await
            {
                warnings.push(format!(
                    "start_recording failed for block '{}' iter {}: {}",
                    block_label, block_iter_for_recording, e
                ));
            } else if ctx.capture_config.trace {
                // Open a trace tracker for this block iteration. The
                // first boundary (offset 0) is "just after recording
                // started, before step 1 of this block." When the
                // parent flow has run previous steps, this also lets
                // viewers locate post-step-N inside the right video.
                block_trace = Some(BlockTrace {
                    block_label: block_label.clone(),
                    iteration: block_iter_for_recording,
                    recording_started_at_ms: now_unix_ms(),
                    recording_started_at: std::time::Instant::now(),
                    boundaries: Vec::new(),
                });
            }
        }
        // Fresh slate for this block's settled-tree cache so the block-end audit
        // reuses only this block's trees, never a previous block's.
        ctx.clear_settled_tree();
        // Deferred `--trace` boundary frames for this block: (png target, capture
        // instant). Extracted from the recording at each recording-stop site.
        let mut deferred_frames: Vec<DeferredFrame> = Vec::new();
        let skip_before = match ctx.start_at.take() {
            Some(start) if block.name.as_deref() == Some(start.block.as_str()) => start.step - 1,
            other => {
                ctx.start_at = other;
                0
            }
        };
        for (step_idx, step) in block.steps.iter().enumerate() {
            if step_idx < skip_before {
                continue;
            }
            if ctx
                .stop_at
                .as_ref()
                .is_some_and(|stop| stop.matches(block.name.as_deref(), step_idx))
            {
                ctx.stopped_at = ctx.stop_at.take();
                return Ok(FlowResult {
                    success: true,
                    warnings,
                    failed_step: None,
                    failed_block: None,
                    failed_action: None,
                    failed_reason: None,
                    failed_code: None,
                    barrier_aborted: false,
                    perf_snapshots: vec![],
                    recordings: recordings.clone(),
                    a11y_audits,
                });
            }
            ctx.step_index = step_idx;
            ctx.block_iteration = iteration.saturating_sub(1);

            step_count += 1;
            ctx.global_step_index = step_count;
            if step_count > max_steps {
                return Err(golem_events::coded(
                    golem_events::FailureCode::FlowMaxSteps,
                    anyhow::anyhow!("max_steps ({max_steps}) exceeded at step {step_count}"),
                ));
            }
            if start_time.elapsed() > max_runtime {
                return Err(golem_events::coded(
                    golem_events::FailureCode::FlowMaxRuntime,
                    anyhow::anyhow!("max_runtime exceeded after {:?}", start_time.elapsed()),
                ));
            }
            // Check failure barrier before executing the step
            if let Some(b) = barrier {
                if b.should_stop(step_count) {
                    let recording_path = if record_block {
                        match crate::capture::stop_recording(
                            driver,
                            ctx.capture_config,
                            &block_label,
                            block_iter_for_recording,
                        )
                        .await
                        {
                            Ok(p) => {
                                let path_str = p.display().to_string();
                                recordings.push(golem_report::RecordingEntry {
                                    block: block_label.clone(),
                                    iteration: block_iter_for_recording,
                                    path: path_str.clone(),
                                });
                                Some(path_str)
                            }
                            Err(_) => None,
                        }
                    } else {
                        None
                    };
                    extract_deferred_trace_frames(
                        recording_path.as_deref(),
                        &mut deferred_frames,
                        a11y_device_dims(ctx.device),
                        record_block.then(|| driver.last_recording_end()).flatten(),
                        None,
                        &|kind| ctx.emit(kind),
                    )
                    .await;
                    flush_trace_sidecar(&mut block_trace, ctx.capture_config, &mut warnings);
                    ctx.emit(golem_events::EventKind::BlockFinished {
                        block_name: block_label.clone(),
                        block_index: current_idx,
                        iteration: block_iter_for_recording,
                        recording_path,
                    });
                    return Ok(FlowResult {
                        success: false,
                        warnings,
                        failed_step: Some(step_idx),
                        failed_block: block.name.clone(),
                        failed_action: Some(step.action.clone()),
                        failed_reason: Some("aborted: another device failed".to_string()),
                        failed_code: None,
                        barrier_aborted: true,
                        perf_snapshots: vec![],
                        recordings: recordings.clone(),
                        a11y_audits: vec![],
                    });
                }
            }

            // Resolve `${…}` variable references and inline `${fake:…}`
            // generators in this step's fields (selectors, input, params)
            // before it runs. Errors — undefined var, object-in-string,
            // malformed generator — fail the flow with a ParseVariable code.
            let step_owned = interpolate_for_run(
                step,
                vars,
                ctx,
                flow.flow.apps.first().map(|a| a.name.as_str()),
                each_store.as_ref(),
            )?;
            let step = &step_owned;

            let block_name_str = block.name.clone().unwrap_or_default();
            ctx.emit(golem_events::EventKind::StepStarted {
                global_step_index: step_count,
                block_name: block_name_str.clone(),
                step_index_in_block: step_idx,
                action: step.action.clone(),
                selector_label: step_target(step),
            });
            let step_start = Instant::now();
            crate::reset_step_tree_stats();
            // Fresh commit-state slate for this step (only when witnessing), and
            // tell the witness which mutation is this step's decisive commit so a
            // committed focus-tap / auto-scroll swipe can't falsely deem-done.
            if let Some(w) = witness.as_ref() {
                w.reset();
                w.set_terminal(crate::recovery::terminal_mutation(&step.action));
            }
            let step_action_result = execute_step_with_policy(
                step,
                step_driver,
                vars,
                default_timeout_ms,
                ctx,
                &flow.flow.apps,
            )
            .await;

            // Commit-aware companion recovery: on a companion-death step
            // failure, restart+reconnect and deem-done / fail-D507 / retry /
            // give-up-D506 per the witnessed commit state. No-op (returns the
            // result untouched) without a recovery hook or on a non-death
            // outcome. A successful step (any Ok) resets the zero-progress run.
            let step_action_result =
                if let (Some(recovery), Some(w)) = (ctx.recovery, witness.as_ref()) {
                    run_step_recovery(
                        step_action_result,
                        recovery,
                        w,
                        step_driver,
                        step,
                        vars,
                        default_timeout_ms,
                        ctx,
                        &flow.flow.apps,
                        &mut consecutive_zero_progress,
                    )
                    .await
                } else {
                    step_action_result
                };
            // `if_fail` governs the FINAL verdict of a companion death (recovery
            // ran on the raw `Err`). Applied in BOTH branches so a warn/ignore
            // step still softens an unrecovered death — except the device-fatal
            // D506 give-up, which is never suppressed.
            let step_action_result =
                crate::policy::apply_if_fail_for_death(step_action_result, step);
            if step_action_result.is_ok() {
                consecutive_zero_progress = 0;
            }

            // `--trace` post-step capture, OOB of the step timeout
            // budget. Boundary index N == "after step N". Errors are
            // collected as warnings; the flow continues so trace
            // failures never abort a real run.
            if ctx.capture_config.trace {
                let suffix = format!(
                    "after_{}_{}_{}",
                    crate::capture::sanitize_filename(&block_label),
                    block_iter_for_recording,
                    step_idx + 1,
                );
                // A boundary after a browser step belongs to the browser. The
                // mobile surface is unchanged — capturing it would file the
                // same phone screenshot after every browse step — and the
                // hierarchy fetch is a live device round-trip for a step that
                // never touched the device. The deferred path is skipped too:
                // it pulls a frame from the block recording, and the tab is
                // not in that video.
                if step.action.starts_with(golem_browser::BROWSE_PREFIX) {
                    let session = step.params.get("session").and_then(|v| v.as_str());
                    if let Some(capture) = ctx.browser.lock().await.capture(session).await {
                        let png = crate::capture::build_trace_path(
                            ctx.capture_config,
                            step_count,
                            &suffix,
                            "png",
                        );
                        let page = crate::capture::build_trace_path(
                            ctx.capture_config,
                            step_count,
                            &suffix,
                            "page.json",
                        );
                        if let Err(e) = crate::capture::write_browser_capture(
                            &png,
                            &page,
                            &capture,
                            &step.action,
                        ) {
                            warnings
                                .push(format!("trace boundary {step_count} capture failed: {e}"));
                        } else {
                            ctx.emit(trace_captured(Some(step_count), &png, &page, None));
                            if let Some(ref mut bt) = block_trace {
                                bt.boundaries.push(crate::capture::TraceBoundary {
                                    boundary: step_count,
                                    after_step: Some(step_count),
                                    offset_ms: bt.recording_started_at.elapsed().as_millis() as u64,
                                });
                            }
                        }
                    }
                } else {
                    match crate::capture::capture_trace_boundary(
                        driver,
                        ctx.capture_config,
                        step_count,
                        &suffix,
                        crate::capture::TraceMeta {
                            after_step: Some(step_count),
                            action: Some(&step.action),
                            wall_clock: &iso8601_now(),
                        },
                        defer_frames && block_trace.is_some(),
                    )
                    .await
                    {
                        Ok(cap) => {
                            // When deferred, remember this boundary's PNG target +
                            // capture time so the frame is pulled from the recording
                            // post-block (end-anchored on the recording's stop).
                            // Only a block whose recording started has a video to
                            // cut the frame from; any other was captured live.
                            if defer_frames && block_trace.is_some() {
                                deferred_frames.push(DeferredFrame {
                                    after_step: step_count,
                                    png: cap.png_path,
                                    tree: cap.json_path,
                                    screen: cap.screen,
                                    captured: std::time::Instant::now(),
                                });
                            } else {
                                ctx.emit(trace_captured(
                                    Some(step_count),
                                    &cap.png_path,
                                    &cap.json_path,
                                    Some(cap.screen),
                                ));
                            }
                            if let Some(ref mut bt) = block_trace {
                                bt.boundaries.push(crate::capture::TraceBoundary {
                                    boundary: step_count,
                                    after_step: Some(step_count),
                                    offset_ms: bt.recording_started_at.elapsed().as_millis() as u64,
                                });
                            }
                        }
                        Err(e) => warnings
                            .push(format!("trace boundary {step_count} capture failed: {e}")),
                    }
                }
            }

            // A browser step leaves the device's screen as it was.
            if !ctx.capture_config.trace && !step.action.starts_with(golem_browser::BROWSE_PREFIX) {
                if let Some(live) = &ctx.capture_config.live {
                    if live.due(std::time::Instant::now()) {
                        live_frame(driver, ctx, live, step_count, &mut warnings).await;
                    }
                }
            }

            match step_action_result {
                Ok(StepOutcome::Success) => {
                    ctx.emit(golem_events::EventKind::StepFinished {
                        global_step_index: step_count,
                        outcome: golem_events::StepOutcome::Success,
                        duration_ms: step_start.elapsed().as_millis() as u64,
                        retry_count: 0,
                        screenshot_path: None,
                        tree_path: None,
                        tree_stats: crate::take_step_tree_stats(),
                    });
                }
                Ok(StepOutcome::Warning { message, code }) => {
                    let evidence = ctx.take_failure_evidence_at(step_count);
                    ctx.emit(golem_events::EventKind::StepFinished {
                        global_step_index: step_count,
                        outcome: golem_events::StepOutcome::Warning {
                            message: message.clone(),
                            code,
                        },
                        duration_ms: step_start.elapsed().as_millis() as u64,
                        retry_count: 0,
                        screenshot_path: evidence.screenshot,
                        tree_path: evidence.tree,
                        tree_stats: crate::take_step_tree_stats(),
                    });
                    warnings.push(message);
                }
                Ok(StepOutcome::Ignored { message, code }) => {
                    ctx.emit(golem_events::EventKind::StepFinished {
                        global_step_index: step_count,
                        outcome: golem_events::StepOutcome::Ignored { message, code },
                        duration_ms: step_start.elapsed().as_millis() as u64,
                        retry_count: 0,
                        screenshot_path: None,
                        tree_path: None,
                        tree_stats: crate::take_step_tree_stats(),
                    });
                }
                Err(e) => {
                    let code = golem_events::extract_code(&e)
                        .unwrap_or(golem_events::FailureCode::Uncoded);
                    let message = golem_events::clean_msg(&e);
                    let evidence = ctx.take_failure_evidence_at(step_count);
                    ctx.emit(golem_events::EventKind::StepFinished {
                        global_step_index: step_count,
                        outcome: golem_events::StepOutcome::Failed {
                            message: message.clone(),
                            code,
                        },
                        duration_ms: step_start.elapsed().as_millis() as u64,
                        retry_count: 0,
                        screenshot_path: evidence.screenshot,
                        tree_path: evidence.tree,
                        tree_stats: crate::take_step_tree_stats(),
                    });
                    // Report failure to barrier so other devices stop at this point
                    if let Some(b) = barrier {
                        b.report_failure(step_count);
                    }
                    let recording_path = if record_block {
                        match crate::capture::stop_recording(
                            driver,
                            ctx.capture_config,
                            &block_label,
                            block_iter_for_recording,
                        )
                        .await
                        {
                            Ok(p) => {
                                let path_str = p.display().to_string();
                                recordings.push(golem_report::RecordingEntry {
                                    block: block_label.clone(),
                                    iteration: block_iter_for_recording,
                                    path: path_str.clone(),
                                });
                                Some(path_str)
                            }
                            Err(_) => None,
                        }
                    } else {
                        None
                    };
                    extract_deferred_trace_frames(
                        recording_path.as_deref(),
                        &mut deferred_frames,
                        a11y_device_dims(ctx.device),
                        record_block.then(|| driver.last_recording_end()).flatten(),
                        None,
                        &|kind| ctx.emit(kind),
                    )
                    .await;
                    flush_trace_sidecar(&mut block_trace, ctx.capture_config, &mut warnings);

                    // Failure-pair a11y audit: the failure capture (policy) just
                    // stashed a coherent (tree, shot) pair for this step — reuse
                    // it to surface a11y findings on the failing screen. No extra
                    // capture; runs only when a11y is enabled and a pair exists
                    // (i.e. failure screenshots are on for this step).
                    if ctx.a11y_level.is_enabled() {
                        if let Some((tree, shot)) = ctx.take_trace_pair_at(ctx.global_step_index) {
                            let density = ctx.device.and_then(a11y_density).unwrap_or(1.0);
                            let config =
                                crate::accessibility::A11yConfig::new(ctx.a11y_level, density);
                            let audit = compute_a11y_audit(A11yAuditParams {
                                ctx,
                                flow,
                                block,
                                block_index: current_idx,
                                block_iteration: block_iter_for_recording,
                                config: &config,
                                tree: &tree,
                                shot: Some(&shot),
                                confidence_derate: 1.0, // failure shot is a real live screenshot
                            });
                            record_a11y_audit(ctx, &mut warnings, &mut a11y_audits, audit);
                        }
                    }

                    // Emit BlockFinished even on failure so the
                    // recording-path event reaches stream/accumulator
                    // before the FlowFinished sweep.
                    ctx.emit(golem_events::EventKind::BlockFinished {
                        block_name: block_label.clone(),
                        block_index: current_idx,
                        iteration: block_iter_for_recording,
                        recording_path,
                    });
                    return Ok(FlowResult {
                        success: false,
                        warnings,
                        failed_step: Some(step_idx),
                        failed_block: block.name.clone(),
                        failed_action: Some(step.action.clone()),
                        failed_reason: Some(message),
                        failed_code: Some(code),
                        barrier_aborted: false,
                        perf_snapshots: vec![],
                        recordings: recordings.clone(),
                        a11y_audits,
                    });
                }
            }
        }

        let recording_path = if record_block {
            match crate::capture::stop_recording(
                driver,
                ctx.capture_config,
                &block_label,
                block_iter_for_recording,
            )
            .await
            {
                Ok(p) => {
                    let path_str = p.display().to_string();
                    recordings.push(golem_report::RecordingEntry {
                        block: block_label.clone(),
                        iteration: block_iter_for_recording,
                        path: path_str.clone(),
                    });
                    Some(path_str)
                }
                Err(e) => {
                    warnings.push(format!(
                        "stop_recording failed for block '{}' iter {}: {}",
                        block_label, block_iter_for_recording, e
                    ));
                    None
                }
            }
        } else {
            None
        };
        // The driver stamped the true video end (SIGINT instant) inside
        // stop_recording, before its flush+pull latency — anchor frame
        // extraction on that, not on a post-stop `Instant::now()`.
        if let Some(live) = &ctx.capture_config.live {
            if live.owed(std::time::Instant::now()) {
                live_frame(driver, ctx, live, step_count, &mut warnings).await;
            }
        }
        let recording_stopped_at = record_block.then(|| driver.last_recording_end()).flatten();
        extract_deferred_trace_frames(
            recording_path.as_deref(),
            &mut deferred_frames,
            a11y_device_dims(ctx.device),
            recording_stopped_at,
            Some(driver),
            &|kind| ctx.emit(kind),
        )
        .await;
        flush_trace_sidecar(&mut block_trace, ctx.capture_config, &mut warnings);
        // Keep the recording path for the a11y audit below (the event moves it).
        let rec_path_for_a11y = recording_path.clone();
        ctx.emit(golem_events::EventKind::BlockFinished {
            block_name: block_label.clone(),
            block_index: current_idx,
            iteration: block_iter_for_recording,
            recording_path,
        });

        // Capture perf snapshot after block completes
        if perf_enabled {
            if let Some(collector) = ctx.perf_collector {
                let raw = collector.capture().await;
                let launch_ms = ctx.take_launch_ms();
                let device_name = ctx.device.map_or("unknown", |d| d.name.as_str());
                let active_app = collector.active_bundle_id();

                let label =
                    build_snapshot_label(block, current_idx, active_app.as_deref(), device_name, 0);
                let timestamp = chrono_now();

                let snapshot = build_snapshot(&raw, label, launch_ms, timestamp);
                write_perf_var(vars, &snapshot);
                let threshold_result = evaluate_thresholds(&snapshot, flow.flow.options.as_ref());
                perf_snapshots.push(snapshot);

                match threshold_result {
                    ThresholdResult::Ok => {}
                    ThresholdResult::Warn(msg) => warnings.push(msg),
                    ThresholdResult::Error(msg) => {
                        let reason = msg.clone();
                        warnings.push(msg);
                        return Ok(FlowResult {
                            success: false,
                            warnings,
                            failed_step: None,
                            failed_block: block.name.clone(),
                            failed_action: None,
                            failed_reason: Some(reason),
                            failed_code: None,
                            barrier_aborted: false,
                            perf_snapshots,
                            recordings,
                            a11y_audits,
                        });
                    }
                }
            }
        }

        // Accessibility audit after block completes. Reuses the tree the
        // post-step settle cached for THIS block's last step (no extra
        // hierarchy fetch); falls back to a fresh fetch when the last step
        // didn't settle (e.g. a read/http step). Judges only the visible
        // tree (`audit_hierarchy` gates on the viewport predicate).
        if ctx.a11y_level.is_enabled() {
            let density = ctx.device.and_then(a11y_density).unwrap_or(1.0);
            let config = crate::accessibility::A11yConfig::new(ctx.a11y_level, density);
            // Pick the (tree, shot, derate) for the audit. When recording is on
            // (and ffmpeg is present) the shot comes from the recording —
            // anchored on this block's latest settled tree, with the frame
            // pulled at that tree's capture time (end-anchored: `stop −
            // captured`, since the recording's start has warmup latency) and
            // aspect-cropped to strip any encoder letterbox. The frame's
            // resolution (vs native) then decides per-level: a frame is
            // indistinguishable from a live shot at full res but coarse when the
            // encoder downscaled it. Without a recording/ffmpeg, strict captures
            // a fresh clean shot+tree and other levels stay tree-only.
            let device_dims = a11y_device_dims(ctx.device);
            let native_w = ctx.device.and_then(|d| d.screen_width);
            let recording_frame =
                record_block && rec_path_for_a11y.is_some() && crate::capture::ffmpeg_available();
            let (tree, shot, derate): (Option<golem_element::Element>, Option<Vec<u8>>, f32) =
                if recording_frame {
                    let mp4 = rec_path_for_a11y.clone().unwrap_or_default();
                    let mp4 = std::path::Path::new(&mp4);
                    // Coherent (tree, frame) pair, else fresh block-end tree +
                    // the recording's final frame.
                    let (tree_opt, frame_opt) =
                        match (ctx.take_latest_settled_tree(), recording_stopped_at) {
                            (Some((tree, captured_at)), Some(stopped)) => {
                                let before =
                                    stopped.saturating_duration_since(captured_at).as_secs_f64();
                                let frame = crate::capture::extract_recording_frame(
                                    mp4,
                                    before,
                                    device_dims,
                                )
                                .await;
                                (Some(tree), frame)
                            }
                            _ => {
                                let tree = driver.get_hierarchy().await.ok().map(|(t, _meta)| t);
                                let frame = if tree.is_some() {
                                    crate::capture::extract_recording_frame(mp4, 0.3, device_dims)
                                        .await
                                } else {
                                    None
                                };
                                (tree, frame)
                            }
                        };
                    match tree_opt {
                        None => (None, None, 1.0),
                        Some(tree) => match frame_opt {
                            // The recording has no frame for it (a short block's
                            // encoder can stop before its first): the run asked
                            // for pictures, so take the screen live.
                            None => {
                                let shot = crate::resolution::screenshot_bounded(driver)
                                    .await
                                    .ok()
                                    .map(|s| s.data);
                                (Some(tree), shot, 1.0)
                            }
                            Some(frame) => {
                                // Resolution ratio of the (cropped) frame vs the
                                // device's native width; unknown reference →
                                // assume full (FN-biased).
                                let r = match (native_w, crate::capture::png_dimensions(&frame)) {
                                    (Some(nw), Some((fw, _))) if nw > 0 => {
                                        f64::from(fw) / f64::from(nw)
                                    }
                                    _ => 1.0,
                                };
                                let strict = ctx.a11y_level.forces_screenshot();
                                if strict && r < A11Y_STRICT_MIN_RES {
                                    // strict wants native res for the annotated
                                    // artifact + glyph-pixel pass — re-shoot live.
                                    let shot = crate::resolution::screenshot_bounded(driver)
                                        .await
                                        .ok()
                                        .map(|s| s.data);
                                    let live_tree =
                                        driver.get_hierarchy().await.ok().map(|(t, _meta)| t);
                                    (live_tree.or(Some(tree)), shot, 1.0)
                                } else if !strict && r < A11Y_FRAME_MIN_RES {
                                    // relaxed/critical: too coarse to trust the
                                    // pixel checks — tree-only (never force a
                                    // capture solely for a11y).
                                    (Some(tree), None, 1.0)
                                } else {
                                    (Some(tree), Some(frame), video_confidence_factor(r))
                                }
                            }
                        },
                    }
                } else if ctx.a11y_level.forces_screenshot() {
                    let shot = crate::resolution::screenshot_bounded(driver)
                        .await
                        .ok()
                        .map(|s| s.data);
                    let tree = driver.get_hierarchy().await.ok().map(|(t, _meta)| t);
                    (tree, shot, 1.0)
                } else {
                    let tree = match ctx.take_latest_settled_tree() {
                        Some((t, _at)) => Some(t),
                        None => driver.get_hierarchy().await.ok().map(|(t, _meta)| t),
                    };
                    (tree, None, 1.0)
                };
            if let Some(tree) = tree {
                let audit = compute_a11y_audit(A11yAuditParams {
                    ctx,
                    flow,
                    block,
                    block_index: current_idx,
                    block_iteration: block_iter_for_recording,
                    config: &config,
                    tree: &tree,
                    shot: shot.as_deref(),
                    confidence_derate: derate,
                });
                record_a11y_audit(ctx, &mut warnings, &mut a11y_audits, audit);

                // Threshold gate: fail the flow when cumulative errors/warnings
                // exceed the configured maxima.
                if let Some(reason) =
                    a11y_threshold_breach(&a11y_audits, flow.flow.options.as_ref())
                {
                    warnings.push(reason.clone());
                    return Ok(FlowResult {
                        success: false,
                        warnings,
                        failed_step: None,
                        failed_block: block.name.clone(),
                        failed_action: None,
                        failed_reason: Some(reason),
                        failed_code: None,
                        barrier_aborted: false,
                        perf_snapshots,
                        recordings,
                        a11y_audits,
                    });
                }
            }
        }

        // A `for_each = "data"` block re-enters itself for the next `[[data]]`
        // row until the table is exhausted; only the final row hands off via
        // branch/next. Re-entry leaves current_idx unchanged so the block
        // re-enters (advancing block_iterations → its own iteration label +
        // recording, block:0, block:1, …) and marks itself so the entry above
        // advances the row cursor instead of restarting it.
        if block.for_each.is_some() {
            let cursor = for_each_row.entry(current_idx).or_insert(0);
            if *cursor + 1 < flow.data.len() {
                *cursor += 1;
                for_each_reentered = Some(current_idx);
                continue;
            }
        }

        // Determine next block
        if !block.branch.is_empty() {
            current_idx = take_branch(
                blocks,
                block,
                (block_label, block_iter_for_recording),
                driver,
                vars,
                default_timeout_ms,
                ctx,
            )
            .await?;
        } else if let Some(ref next) = block.next {
            current_idx = find_block_index(blocks, next)?;
        } else {
            current_idx += 1; // Fall through
        }
    }

    Ok(FlowResult {
        success: true,
        warnings,
        failed_step: None,
        failed_block: None,
        failed_action: None,
        failed_reason: None,
        failed_code: None,
        barrier_aborted: false,
        perf_snapshots,
        recordings,
        a11y_audits,
    })
}

/// The index of the block `block`'s branch sends the flow to, after
/// reporting the decision.
async fn take_branch(
    blocks: &[Block],
    block: &Block,
    (block_name, iteration): (String, u32),
    driver: &dyn PlatformDriver,
    vars: &VariableStore,
    default_timeout_ms: u64,
    ctx: &ExecutionContext<'_>,
) -> Result<usize> {
    // F406 (no arm matched) already names the block and what it saw.
    let d = evaluate_branch(block, driver, vars, default_timeout_ms)
        .await
        .map_err(|e| {
            if golem_events::extract_code(&e)
                == Some(golem_events::FailureCode::FlowNoBranchMatched)
            {
                e
            } else {
                e.context(format!("block {block_name:?}, checking its branch"))
            }
        })?;
    let idx = find_block_index(blocks, &d.goto)?;
    ctx.emit(golem_events::EventKind::BranchTaken {
        block_name,
        iteration,
        taken: d.taken,
        goto: d.goto,
        waited_ms: d.waited_ms,
    });
    Ok(idx)
}

/// Apply an app's launch-time `permissions` map before it's launched.
///
/// Keyed by the cross-platform permission shorthand (`camera`, `photos`, …);
/// `"allow"` grants, `"deny"` refuses, `"ask"` clears the decision. Applied while the app is stopped (see
/// the lifecycle setup) so the grants are in place at process start; this is
/// the only reliable way to satisfy iOS TCC, which ignores grants made to an
/// already-running process. The per-launch `permissions =` on the `launch`
/// action shares the same map application (see `apply_permissions_map`).
async fn apply_launch_permissions(
    driver: &dyn PlatformDriver,
    app: &golem_parser::AppConfig,
    ctx: &ExecutionContext<'_>,
) -> Result<()> {
    if app.permissions.is_empty() {
        return Ok(());
    }
    let bundle = app.bundle_for(&ctx.platform())?.ok_or_else(|| {
        anyhow::anyhow!(
            "app '{}' declares permissions but has no bundle id",
            app.name
        )
    })?;
    let warnings = crate::actions::apply_permissions_map(driver, bundle, &app.permissions, ctx)
        .await
        .with_context(|| format!("app '{}'", app.name))?;
    for warning in warnings {
        golem_common::diag::warn(format!("app '{}' launch permissions: {warning}", app.name));
    }
    Ok(())
}

/// Parse a human-readable duration string into a [`Duration`].
///
/// Supported suffixes: `ms` (milliseconds), `s` (seconds), `m` (minutes), `h` (hours).
/// Returns `None` if the format is not recognised.
pub fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    if let Some(n) = s.strip_suffix("ms") {
        return n.trim().parse::<u64>().ok().map(Duration::from_millis);
    }
    if let Some(n) = s.strip_suffix('s') {
        return n.trim().parse::<u64>().ok().map(Duration::from_secs);
    }
    if let Some(n) = s.strip_suffix('m') {
        return n
            .trim()
            .parse::<u64>()
            .ok()
            .map(|v| Duration::from_secs(v * 60));
    }
    if let Some(n) = s.strip_suffix('h') {
        return n
            .trim()
            .parse::<u64>()
            .ok()
            .map(|v| Duration::from_secs(v * 3600));
    }
    None
}

// ── A11y helpers ─────────────────────────────────────────────────────

/// Px-per-dp factor for normalising `Element.bounds` to dp. Android bounds
/// are device px (factor = `screen_scale`); iOS bounds are already points
/// (factor 1.0).
fn a11y_density(device: &golem_devices::DeviceInfo) -> Option<f64> {
    match device.platform {
        golem_devices::Platform::Android => device.screen_scale,
        _ => Some(1.0),
    }
}

/// Native pixel dimensions of the device — used to aspect-crop recording
/// frames (strip letterbox) and to gauge a frame's resolution against native.
fn a11y_device_dims(device: Option<&golem_devices::DeviceInfo>) -> Option<(u32, u32)> {
    let d = device?;
    Some((d.screen_width?, d.screen_height?))
}

/// strict uses a recording frame only at/above this resolution ratio (cropped
/// frame width ÷ native width); below it the frame is too coarse for the
/// annotated artifact + glyph-pixel pass, so strict re-shoots live.
const A11Y_STRICT_MIN_RES: f64 = 0.9;
/// relaxed/critical use a recording frame down to this ratio; below it they
/// fall back to tree-only (never force a capture solely for a11y).
const A11Y_FRAME_MIN_RES: f64 = 0.5;

/// Heuristic-confidence multiplier for a recording-sourced frame at resolution
/// ratio `r` (1.0 = full res). Convex in the resolution loss — a drop near low
/// res is penalised more than the same drop near full res — times a flat codec
/// term (h264 loss is mild: android ≈ iOS at equal res). Clamped to `[0, 1]`.
/// At r=1.0 → ~0.97; r=0.9 → ~0.95; r=0.5 → ~0.49.
fn video_confidence_factor(r: f64) -> f32 {
    const CODEC: f64 = 0.97;
    let res_f = (1.0 - 2.0 * (1.0 - r).powi(2)).clamp(0.0, 1.0);
    (CODEC * res_f) as f32
}

/// Run the a11y checks for one snapshot and build its `A11yAudit` (findings +,
/// when a screenshot is present, the annotated PNG). Shared by the block-end
/// audit and the failure-pair audit. `shot` is `Some` only when a screenshot is
/// available (strict capture, a reused `--trace`/failure pair) — that's the gate
/// for the contrast + pixel-text checks and the annotated image. The caller
/// emits the audit, accumulates it, and (block-end only) applies the threshold.
/// De-rate heuristic (confidence < 1.0) findings by `factor` (1.0 = no change,
/// for a clean live screenshot). Deterministic (1.0) findings are
/// size/structure-based — left untouched at any factor.
fn derate_confidence(issues: &mut [golem_events::A11yIssue], factor: f32) {
    if factor >= 1.0 {
        return;
    }
    for issue in issues {
        if issue.confidence < 1.0 {
            issue.confidence *= factor;
        }
    }
}

/// Emit an audit on the event stream, add its one-line summary to `warnings`
/// (when it has findings), and accumulate it. Shared by the block-end and
/// failure-pair audit paths so their surfacing stays identical.
fn record_a11y_audit(
    ctx: &ExecutionContext,
    warnings: &mut Vec<String>,
    a11y_audits: &mut Vec<golem_report::A11yAudit>,
    audit: golem_report::A11yAudit,
) {
    if !audit.issues.is_empty() {
        warnings.push(format!(
            "a11y[{}]: {} error(s), {} warning(s)",
            audit.label,
            audit.error_count(),
            audit.warning_count()
        ));
    }
    ctx.emit(golem_events::EventKind::A11yAudit {
        audit: audit.clone(),
    });
    a11y_audits.push(audit);
}

/// Bundled inputs for [`compute_a11y_audit`]: the run context/flow/block
/// location, the a11y config, and the tree/screenshot pair to audit.
struct A11yAuditParams<'a> {
    ctx: &'a ExecutionContext<'a>,
    flow: &'a FlowFile,
    block: &'a Block,
    block_index: usize,
    block_iteration: u32,
    config: &'a crate::accessibility::A11yConfig,
    tree: &'a golem_element::Element,
    shot: Option<&'a [u8]>,
    confidence_derate: f32,
}

fn compute_a11y_audit(params: A11yAuditParams) -> golem_report::A11yAudit {
    let A11yAuditParams {
        ctx,
        flow,
        block,
        block_index,
        block_iteration,
        config,
        tree,
        shot,
        confidence_derate,
    } = params;
    let viewport = golem_element::Viewport::from_root(tree);
    let mut issues = crate::accessibility::audit_hierarchy(tree, &viewport, config);

    let mut screenshot_path: Option<String> = None;
    if let Some(shot) = shot {
        // Decode the screenshot once — shared by the contrast check and the
        // annotator below (avoids decoding the same PNG twice per audit).
        let decoded = image::load_from_memory(shot).ok();
        if let Some(img) = &decoded {
            issues.extend(crate::accessibility::check_contrast_img(
                img, tree, &viewport, config,
            ));
        }
        // A frame pulled from the (lossy, possibly downscaled) recording is
        // less trustworthy than a clean live screenshot — de-rate the
        // heuristic findings (1.0 = clean live shot, no change). Applied
        // before the confidence floor so it can filter.
        derate_confidence(&mut issues, confidence_derate);
        // Drop low-confidence findings before annotating so the drawn rectangles
        // match the reported issues. Precedence: CLI `--a11y-min-confidence` >
        // `[flow.options]` > the level default.
        let min_conf = ctx
            .a11y_min_confidence
            .or_else(|| {
                flow.flow
                    .options
                    .as_ref()
                    .and_then(|o| o.a11y_min_confidence)
            })
            .unwrap_or(config.min_confidence);
        issues.retain(|i| i.confidence >= min_conf);
        if !issues.is_empty() {
            let meta = crate::accessibility::A11yMeta {
                app: flow
                    .flow
                    .apps
                    .first()
                    .and_then(|a| a.bundle_for(&ctx.platform()).ok().flatten())
                    .map(str::to_string)
                    .unwrap_or_default(),
                device: ctx
                    .device
                    .map_or_else(|| "unknown".to_string(), |d| d.name.clone()),
                platform: ctx
                    .device
                    .map_or_else(|| "unknown".to_string(), |d| d.platform.to_string()),
                flow: flow.flow.name.clone(),
                block: block.name.clone().unwrap_or_default(),
                iteration: block_iteration,
                seed: ctx.rng.lock().map(|r| r.seed()).unwrap_or(0),
                level: ctx.a11y_level.as_str().to_string(),
            };
            if let Some(png) = decoded.as_ref().and_then(|img| {
                crate::accessibility::annotate_image(img, &issues, &viewport, &meta).ok()
            }) {
                let path = crate::capture::build_a11y_screenshot_path(
                    ctx.capture_config,
                    block,
                    block_index,
                    ctx.global_step_index,
                    block_iteration,
                );
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if std::fs::write(&path, &png).is_ok() {
                    screenshot_path = Some(path.to_string_lossy().into_owned());
                }
            }
        }
    }

    let device_name = ctx.device.map_or("unknown", |d| d.name.as_str());
    let label = build_snapshot_label(block, block_index, None, device_name, block_iteration);
    golem_report::A11yAudit {
        label,
        issues,
        screenshot_path,
    }
}

/// A failure reason when cumulative a11y errors/warnings across all audits
/// so far exceed the flow's configured maxima; `None` when within limits or
/// no maxima are set.
fn a11y_threshold_breach(
    audits: &[golem_report::A11yAudit],
    options: Option<&golem_parser::FlowOptions>,
) -> Option<String> {
    let opts = options?;
    let errors: usize = audits
        .iter()
        .map(golem_report::A11yAudit::error_count)
        .sum();
    let warnings: usize = audits
        .iter()
        .map(golem_report::A11yAudit::warning_count)
        .sum();
    if let Some(max) = opts.a11y_max_errors {
        if errors > max {
            return Some(format!("a11y errors {errors} exceed max {max}"));
        }
    }
    if let Some(max) = opts.a11y_max_warnings {
        if warnings > max {
            return Some(format!("a11y warnings {warnings} exceed max {max}"));
        }
    }
    None
}

// ── Perf helpers ─────────────────────────────────────────────────────

fn build_snapshot_label(
    block: &Block,
    block_idx: usize,
    active_app: Option<&str>,
    device_name: &str,
    iteration: u32,
) -> String {
    let block_part = match &block.name {
        Some(name) => name.clone(),
        None => {
            let hint = block
                .steps
                .first()
                .map(|s| {
                    let target = s
                        .on_text
                        .as_deref()
                        .or(s.on.as_ref().and_then(|g| g.text.as_deref()))
                        .unwrap_or("_");
                    format!("{}:{}", s.action, target)
                })
                .unwrap_or_else(|| "empty".to_string());
            format!("block_{block_idx}({hint})")
        }
    };
    match active_app {
        Some(app) => format!("{block_part}:{app}:{device_name}:{iteration}"),
        None => format!("{block_part}:{device_name}:{iteration}"),
    }
}

fn build_snapshot(
    raw: &RawPerfData,
    label: String,
    launch_ms: Option<u64>,
    timestamp: String,
) -> PerfSnapshot {
    PerfSnapshot {
        label,
        memory_mb: raw.memory_mb,
        cpu_percent: raw.cpu_percent,
        threads: raw.threads,
        file_descriptors: raw.file_descriptors,
        disk_mb: raw.disk_mb,
        net_rx_kb: raw.net_rx_kb,
        net_tx_kb: raw.net_tx_kb,
        launch_ms,
        timestamp,
    }
}

fn write_perf_var(vars: &mut VariableStore, snapshot: &PerfSnapshot) {
    let mut map = HashMap::new();

    fn opt_f64(val: Option<f64>) -> VarValue {
        VarValue::String(val.map_or(String::new(), |v| format!("{v:.1}")))
    }
    fn opt_u32(val: Option<u32>) -> VarValue {
        VarValue::String(val.map_or(String::new(), |v| v.to_string()))
    }
    fn opt_u64(val: Option<u64>) -> VarValue {
        VarValue::String(val.map_or(String::new(), |v| v.to_string()))
    }

    map.insert("memory_mb".into(), opt_f64(snapshot.memory_mb));
    map.insert("cpu_percent".into(), opt_f64(snapshot.cpu_percent));
    map.insert("threads".into(), opt_u32(snapshot.threads));
    map.insert(
        "file_descriptors".into(),
        opt_u32(snapshot.file_descriptors),
    );
    map.insert("disk_mb".into(), opt_f64(snapshot.disk_mb));
    map.insert("net_rx_kb".into(), opt_f64(snapshot.net_rx_kb));
    map.insert("net_tx_kb".into(), opt_f64(snapshot.net_tx_kb));
    map.insert("launch_ms".into(), opt_u64(snapshot.launch_ms));
    map.insert("label".into(), VarValue::String(snapshot.label.clone()));
    map.insert(
        "timestamp".into(),
        VarValue::String(snapshot.timestamp.clone()),
    );

    vars.set_in_scope(ScopeLevel::Generator, "_perf", VarValue::Object(map));
}

enum ThresholdResult {
    Ok,
    Warn(String),
    Error(String),
}

struct BlockTrace {
    block_label: String,
    iteration: u32,
    recording_started_at_ms: u64,
    recording_started_at: std::time::Instant,
    boundaries: Vec<crate::capture::TraceBoundary>,
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn iso8601_now() -> String {
    let dt: chrono::DateTime<chrono::Utc> = std::time::SystemTime::now().into();
    dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Write the deferred `--trace` boundary PNGs by pulling each from the block
/// recording (which just stopped, so "now" ≈ its end — frames are end-anchored
/// on that). Drains `deferred`. No-op (just clears) without a recording path.
/// Failures are best-effort — a missing forensic frame must not fail a flow.
///
/// With `live`, a block that ended normally, the last frame falls back to a
/// screenshot when the recording has none for it (an encoder can stop before
/// its first frame in a short block): nothing has acted since that step, so
/// the screen is still the one it left. Earlier frames have no such stand-in.
async fn extract_deferred_trace_frames(
    recording_path: Option<&str>,
    deferred: &mut Vec<DeferredFrame>,
    device_dims: Option<(u32, u32)>,
    recording_end: Option<std::time::Instant>,
    live: Option<&dyn PlatformDriver>,
    emit: &(dyn Fn(golem_events::EventKind) + Sync),
) {
    let Some(mp4) = recording_path else {
        deferred.clear();
        return;
    };
    // `recording_end` is captured just before `stop_recording` (≈ the on-device
    // SIGINT, the true video end) — NOT after it returns, which would include
    // our own ~800ms moov flush + adb pull and rewind every frame into the
    // prior motion. Fall back to now only if it wasn't supplied.
    let stop = recording_end.unwrap_or_else(std::time::Instant::now);
    let last = deferred.len().saturating_sub(1);
    for (i, frame) in deferred.drain(..).enumerate() {
        let before = stop.saturating_duration_since(frame.captured).as_secs_f64();
        let mut written = crate::capture::write_recording_frame_png(
            std::path::Path::new(mp4),
            &frame.png,
            before,
            device_dims,
        )
        .await;
        if let (Err(_), Some(driver), true) = (&written, live, i == last) {
            written = match crate::resolution::screenshot_bounded(driver).await {
                Ok(shot) => std::fs::write(&frame.png, shot.data).map_err(Into::into),
                Err(e) => Err(e),
            };
        }
        if written.is_ok() {
            emit(trace_captured(
                Some(frame.after_step),
                &frame.png,
                &frame.tree,
                Some(frame.screen),
            ));
        }
    }
}

/// Take a live frame after step `after_step`; a failure is a warning.
async fn live_frame(
    driver: &dyn PlatformDriver,
    ctx: &ExecutionContext<'_>,
    live: &crate::capture::LiveFrames,
    after_step: u64,
    warnings: &mut Vec<String>,
) {
    match crate::capture::capture_live_frame(driver, ctx.capture_config, live, after_step).await {
        Ok(kind) => ctx.emit(kind),
        Err(e) => warnings.push(format!("live frame after step {after_step} failed: {e:#}")),
    }
}

/// A `--trace` boundary whose screenshot is cut from the block's recording
/// once the block ends.
struct DeferredFrame {
    after_step: u64,
    png: std::path::PathBuf,
    tree: std::path::PathBuf,
    screen: golem_events::Rect,
    captured: std::time::Instant,
}

fn trace_captured(
    after_step: Option<u64>,
    png: &std::path::Path,
    tree: &std::path::Path,
    screen: Option<golem_events::Rect>,
) -> golem_events::EventKind {
    golem_events::EventKind::TraceCaptured {
        after_step,
        screenshot_path: png.to_string_lossy().into_owned(),
        tree_path: tree.to_string_lossy().into_owned(),
        screen,
    }
}

/// Take the active `BlockTrace`, write its sidecar JSON next to the
/// block recording, and reset the slot to `None`. No-op when no trace
/// is active. Failures collected as warnings — sidecar write must not
/// fail a flow.
fn flush_trace_sidecar(
    slot: &mut Option<BlockTrace>,
    capture_config: &crate::capture::CaptureConfig,
    warnings: &mut Vec<String>,
) {
    let Some(bt) = slot.take() else { return };
    let sidecar = crate::capture::TraceSidecar {
        flow: capture_config.flow_name.clone(),
        device: capture_config.device_name.clone(),
        block: bt.block_label.clone(),
        iteration: bt.iteration,
        golem_version: env!("CARGO_PKG_VERSION").to_string(),
        recording_started_at_ms: bt.recording_started_at_ms,
        boundaries: bt.boundaries,
    };
    if let Err(e) =
        crate::capture::write_trace_sidecar(capture_config, &bt.block_label, bt.iteration, &sidecar)
    {
        warnings.push(format!(
            "trace sidecar write failed for block '{}' iter {}: {}",
            bt.block_label, bt.iteration, e
        ));
    }
}

fn evaluate_thresholds(snapshot: &PerfSnapshot, options: Option<&FlowOptions>) -> ThresholdResult {
    let Some(opts) = options else {
        return ThresholdResult::Ok;
    };

    // Check error thresholds first (more severe)
    if let (Some(val), Some(limit)) = (snapshot.memory_mb, opts.perf_memory_error_mb) {
        if val > limit {
            return ThresholdResult::Error(format!(
                "perf: memory {val:.1} MB exceeds error threshold {limit:.1} MB"
            ));
        }
    }
    if let (Some(val), Some(limit)) = (snapshot.cpu_percent, opts.perf_cpu_error_percent) {
        if val > limit {
            return ThresholdResult::Error(format!(
                "perf: CPU {val:.1}% exceeds error threshold {limit:.1}%"
            ));
        }
    }
    if let (Some(val), Some(limit)) = (snapshot.threads, opts.perf_threads_error) {
        if val > limit {
            return ThresholdResult::Error(format!(
                "perf: {val} threads exceeds error threshold {limit}"
            ));
        }
    }
    if let (Some(val), Some(limit)) = (snapshot.file_descriptors, opts.perf_fd_error) {
        if val > limit {
            return ThresholdResult::Error(format!(
                "perf: {val} FDs exceeds error threshold {limit}"
            ));
        }
    }

    // Check warning thresholds
    if let (Some(val), Some(limit)) = (snapshot.memory_mb, opts.perf_memory_warn_mb) {
        if val > limit {
            return ThresholdResult::Warn(format!(
                "perf: memory {val:.1} MB exceeds warning threshold {limit:.1} MB"
            ));
        }
    }
    if let (Some(val), Some(limit)) = (snapshot.cpu_percent, opts.perf_cpu_warn_percent) {
        if val > limit {
            return ThresholdResult::Warn(format!(
                "perf: CPU {val:.1}% exceeds warning threshold {limit:.1}%"
            ));
        }
    }
    if let (Some(val), Some(limit)) = (snapshot.threads, opts.perf_threads_warn) {
        if val > limit {
            return ThresholdResult::Warn(format!(
                "perf: {val} threads exceeds warning threshold {limit}"
            ));
        }
    }
    if let (Some(val), Some(limit)) = (snapshot.file_descriptors, opts.perf_fd_warn) {
        if val > limit {
            return ThresholdResult::Warn(format!(
                "perf: {val} FDs exceeds warning threshold {limit}"
            ));
        }
    }

    ThresholdResult::Ok
}

fn chrono_now() -> String {
    // ISO 8601 with timezone
    let now = std::time::SystemTime::now();
    let since_epoch = now
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = since_epoch.as_secs();
    // Simple UTC timestamp without external dependency
    format!("{secs}")
}

/// Execute a flow, then run its `[[teardown]]` blocks (unless `run_teardown`
/// is false or there are none).
///
/// Teardown runs on the same device **regardless of the flow's pass/fail** —
/// cleaning up state a failed run would otherwise leak — and its
/// warnings/errors are folded into the returned result's `warnings` without
/// ever changing `success` (teardown is isolated from the verdict, per
/// [`crate::teardown::TeardownResult`]). This is the seam the CLI run path
/// uses; `--no-teardown` maps to `run_teardown = false`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_flow_with_teardown<'a>(
    flow: &'a FlowFile,
    driver: &dyn PlatformDriver,
    vars: &mut VariableStore,
    start_block: Option<&str>,
    default_timeout_ms: u64,
    ctx: &mut ExecutionContext<'a>,
    barrier: Option<&FailureBarrier>,
    run_teardown: bool,
) -> Result<FlowResult> {
    let mut result = execute_flow(
        flow,
        driver,
        vars,
        start_block,
        default_timeout_ms,
        ctx,
        barrier,
    )
    .await;

    finish_flow(
        flow,
        driver,
        vars,
        default_timeout_ms,
        ctx,
        run_teardown,
        &mut result,
    )
    .await;
    result
}

/// The end of a flow after `execute_flow`: run its `[[teardown]]` blocks
/// unless `run_teardown` is false, then close its browser whatever happened.
/// Teardown notes fold into `result`'s warnings. A session opened from a
/// flow calls this when it closes, long after `execute_flow` returned.
pub async fn finish_flow<'a>(
    flow: &'a FlowFile,
    driver: &dyn PlatformDriver,
    vars: &mut VariableStore,
    default_timeout_ms: u64,
    ctx: &ExecutionContext<'a>,
    run_teardown: bool,
    result: &mut Result<FlowResult>,
) {
    if run_teardown && !flow.teardown.is_empty() {
        // execute_flow's &mut borrow has ended; teardown takes a shared ctx.
        let teardown = crate::teardown::execute_teardown(
            &flow.teardown,
            driver,
            vars,
            default_timeout_ms,
            ctx,
            &flow.flow.apps,
        )
        .await;
        // Fold into the flow result's warnings — never the verdict. Only the
        // Ok arm carries a FlowResult; on a hard execution error teardown still
        // ran (cleanup) but there's no result to attach its notes to.
        if let Ok(ref mut r) = result {
            for w in teardown.warnings {
                r.warnings.push(format!("Teardown: {w}"));
            }
            for e in teardown.errors {
                r.warnings.push(format!("Teardown error: {e}"));
            }
        }
    }

    // Manual finally: the browser closes whether the flow passed, failed, or
    // bailed early. `execute_flow` returns through `?` in a dozen places, so a
    // close written as the last statement of *that* function would be skipped
    // on precisely the paths that matter. `Drop` can't do it either — closing
    // is async.
    //
    // `--no-teardown` is deliberately not consulted: that flag governs the
    // author's `[[teardown]]` steps, while an orphaned Chrome is resource
    // hygiene. Teardown steps run first, so a `browse_*` cleanup step still
    // gets a live browser.
    let close = {
        let mut browser = ctx.browser.lock().await;
        let was_active = browser.is_active();
        let outcome = browser.close().await;
        (was_active, outcome)
    };
    if let (true, Err(e)) = close {
        if let Ok(ref mut r) = result {
            r.warnings.push(format!("Browser teardown error: {e:#}"));
        }
    }
}

/// Seed a `[*.vars]` map into `target` at `scope`, evaluating `fake:`
/// generators with the flow RNG (`${var}` cross-references resolve against
/// already-evaluated vars). Plain values pass through as strings.
///
/// `flow.vars` / `block.vars` are `HashMap`s (unordered), so the pairs are
/// **sorted by key** before evaluation — without a stable order, two
/// `fake:` vars could draw each other's RNG values and `--seed` replay
/// would not reproduce. (Cross-references therefore only resolve when the
/// referenced var sorts earlier; same best-effort contract as fixtures.)
fn seed_vars_with_generators(
    raw: &HashMap<String, String>,
    target: &mut VariableStore,
    scope: ScopeLevel,
    rng: &std::sync::Mutex<golem_vars::seed::FakeRng>,
) -> Result<()> {
    if raw.is_empty() {
        return Ok(());
    }
    let mut pairs: Vec<(String, String)> =
        raw.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let evaluated = {
        let mut guard = rng.lock().expect("flow rng mutex poisoned");
        golem_vars::evaluate::evaluate_generators(&pairs, &mut guard)?
    };
    for (key, value) in evaluated {
        target.set_in_scope(scope, key, value);
    }
    Ok(())
}

/// Find the index of a block by name. Returns an error if not found.
fn find_block_index(blocks: &[Block], name: &str) -> Result<usize> {
    for (i, block) in blocks.iter().enumerate() {
        if block.name.as_deref() == Some(name) {
            return Ok(i);
        }
    }
    Err(golem_events::coded(
        golem_events::FailureCode::ParseMissingReference,
        anyhow::anyhow!("Block not found: {name}"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::test_ctx;
    use golem_driver::MockPlatformDriver;
    use golem_element::{Bounds, Element};

    // ── trace frames from a recording with none ─────────────────────

    fn deferred(dir: &std::path::Path, after_step: u64) -> DeferredFrame {
        DeferredFrame {
            after_step,
            png: dir.join(format!("{after_step}.png")),
            tree: dir.join(format!("{after_step}.json")),
            screen: golem_events::Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            captured: std::time::Instant::now(),
        }
    }

    async fn traced_steps(
        dir: &std::path::Path,
        live: Option<&dyn PlatformDriver>,
    ) -> Vec<Option<u64>> {
        // A recording a short block stopped before its first frame: no frame
        // comes out of it, as none comes out of a file that isn't there.
        let mp4 = dir.join("empty.mp4");
        let mut frames = vec![deferred(dir, 1), deferred(dir, 2)];
        let emitted = std::sync::Mutex::new(Vec::new());
        extract_deferred_trace_frames(
            Some(&mp4.to_string_lossy()),
            &mut frames,
            None,
            None,
            live,
            &|kind| {
                if let golem_events::EventKind::TraceCaptured { after_step, .. } = kind {
                    emitted.lock().expect("lock").push(after_step);
                }
            },
        )
        .await;
        emitted.into_inner().expect("lock")
    }

    #[tokio::test]
    async fn a_short_blocks_last_trace_frame_falls_back_to_the_screen() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let driver = MockPlatformDriver::new(empty_hierarchy());
        assert_eq!(traced_steps(tmp.path(), Some(&driver)).await, [Some(2)]);
        assert!(tmp.path().join("2.png").exists());
        assert!(
            !tmp.path().join("1.png").exists(),
            "an earlier step's screen is gone, so it SHALL get no stand-in"
        );
    }

    #[tokio::test]
    async fn a_failed_blocks_trace_frames_get_no_live_stand_in() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(traced_steps(tmp.path(), None).await.is_empty());
    }

    // ── app-lifecycle budget ────────────────────────────────────────

    #[test]
    fn a_dev_run_gets_a_longer_launch_budget_than_a_native_one() {
        assert!(
            lifecycle_timeout_multiplier(true) > lifecycle_timeout_multiplier(false),
            "a launch that waits on a bundler SHALL get more budget than one that does not"
        );
    }

    #[test]
    fn a_non_dev_run_keeps_the_native_launch_budget() {
        // Pinned so the dev path can be widened without quietly stretching
        // every other run's launch timeout with it.
        assert_eq!(lifecycle_timeout_multiplier(false), 5);
    }

    #[test]
    fn the_dev_launch_budget_stays_bounded() {
        // A dev server that accepts the connection and then never serves a
        // bundle must still fail the flow rather than hang it: at the default
        // 10s step timeout this caps a launch at three minutes.
        assert_eq!(
            10_000 * lifecycle_timeout_multiplier(true),
            180_000,
            "the dev launch budget SHALL stay a bounded multiple of the step timeout"
        );
    }

    #[test]
    fn a_dev_launch_budget_outlasts_the_dev_client_connect_wait() {
        // Otherwise the launch times out around the wait, and the error that
        // names the dev client's link never shows.
        for step_ms in [1_000, 5_000, 10_000] {
            assert!(
                lifecycle_timeout_ms(step_ms, true) >= crate::dev_client::MIN_LAUNCH_BUDGET_MS,
                "step timeout {step_ms}ms"
            );
        }
        assert_eq!(lifecycle_timeout_ms(1_000, false), 5_000);
    }

    // ── startup ANR clear ───────────────────────────────────────────
    fn anr_button(text: &str, x: i32, clickable: bool) -> Element {
        Element {
            element_type: "Button".into(),
            text: Some(text.into()),
            accessibility_label: None,
            accessibility_id: None,
            placeholder: None,
            enabled: true,
            checked: false,
            clickable,
            focused: false,
            bounds: Bounds::new(x, 500, 100, 40),
            visible_bounds: None,
            hit_points: vec![],
            drawing_order: None,
            children: vec![],
        }
    }

    fn anr_dialog(buttons: Vec<Element>) -> Element {
        Element {
            element_type: "FrameLayout".into(),
            text: Some("System UI isn't responding".into()),
            accessibility_label: None,
            accessibility_id: None,
            placeholder: None,
            enabled: true,
            checked: false,
            clickable: false,
            focused: false,
            bounds: Bounds::new(0, 400, 400, 200),
            visible_bounds: None,
            hit_points: vec![],
            drawing_order: None,
            children: buttons,
        }
    }

    #[test]
    fn find_wait_button_picks_wait_not_close() {
        let d = anr_dialog(vec![
            anr_button("Close app", 50, true),
            anr_button("Wait", 250, true),
        ]);
        assert_eq!(
            find_wait_button(&d),
            Some((300, 520)),
            "SHALL tap the Wait button's center (250+50, 500+20), never Close app"
        );
    }

    #[test]
    fn find_wait_button_none_when_only_close() {
        let d = anr_dialog(vec![anr_button("Close app", 50, true)]);
        assert_eq!(
            find_wait_button(&d),
            None,
            "SHALL NOT fall back to any other button — better to wait the dialog out"
        );
    }

    #[test]
    fn find_wait_button_requires_clickable() {
        let d = anr_dialog(vec![anr_button("Wait", 250, false)]);
        assert_eq!(
            find_wait_button(&d),
            None,
            "a non-clickable 'Wait' label SHALL NOT be tapped"
        );
    }

    // De-rate by factor: heuristic (<1.0) findings scale; deterministic (1.0)
    // findings are untouched; factor 1.0 is a no-op (clean live shot).
    #[test]
    fn derate_confidence_only_heuristic() {
        let mk = |conf: f32| golem_events::A11yIssue {
            check_id: "x".into(),
            severity: golem_events::Severity::Warning,
            message: String::new(),
            element_type: String::new(),
            element_label: None,
            element_bounds: None,
            measure_bounds: None,
            related_bounds: vec![],
            occlusion: vec![],
            confidence: conf,
            detail: None,
        };
        let mut issues = vec![mk(1.0), mk(0.8), mk(0.5)];
        derate_confidence(&mut issues, 0.9);
        assert_eq!(
            issues[0].confidence, 1.0,
            "deterministic 1.0 SHALL be untouched"
        );
        assert!((issues[1].confidence - 0.72).abs() < 1e-6, "0.8 → 0.72");
        assert!((issues[2].confidence - 0.45).abs() < 1e-6, "0.5 → 0.45");
        // factor 1.0 (clean live shot) leaves everything alone.
        let mut clean = vec![mk(0.8)];
        derate_confidence(&mut clean, 1.0);
        assert_eq!(clean[0].confidence, 0.8);
    }

    // Resolution derate is convex: full res barely dips, low res falls hard,
    // and a fixed Δr penalises more at low res than near full res.
    #[test]
    fn video_confidence_factor_convex() {
        let f = video_confidence_factor;
        assert!((f(1.0) - 0.97).abs() < 1e-3, "full res ≈ codec only");
        assert!((f(0.9) - 0.95).abs() < 0.01, "0.9 ≈ 0.95");
        assert!((f(0.5) - 0.485).abs() < 0.01, "0.5 ≈ 0.485");
        // Monotonic increasing in r.
        assert!(f(0.5) < f(0.7) && f(0.7) < f(0.9) && f(0.9) < f(1.0));
        // Convex: dropping 0.6→0.5 costs more than 1.0→0.9 (same Δr).
        let low = f(0.6) - f(0.5);
        let high = f(1.0) - f(0.9);
        assert!(
            low > high,
            "low-res Δ ({low}) SHALL exceed near-full Δ ({high})"
        );
        // Clamped at the bottom.
        assert!(f(0.0) >= 0.0);
    }
    use golem_parser::{BranchCondition, FlowMeta, FlowOptions, Step};
    use std::collections::HashMap;
    use std::path::Path;

    // ── a11y executor helpers ────────────────────────────────────────

    fn audit_with(errors: usize, warnings: usize) -> golem_report::A11yAudit {
        let mut issues = Vec::new();
        for _ in 0..errors {
            issues.push(golem_report::A11yIssue {
                check_id: "missing_label".into(),
                severity: golem_events::Severity::Error,
                message: "m".into(),
                element_type: "Button".into(),
                element_label: None,
                element_bounds: None,
                measure_bounds: None,
                confidence: 1.0,
                related_bounds: Vec::new(),
                occlusion: Vec::new(),
                detail: None,
            });
        }
        for _ in 0..warnings {
            issues.push(golem_report::A11yIssue {
                check_id: "nested_clickable".into(),
                severity: golem_events::Severity::Warning,
                message: "m".into(),
                element_type: "Button".into(),
                element_label: None,
                element_bounds: None,
                measure_bounds: None,
                confidence: 1.0,
                related_bounds: Vec::new(),
                occlusion: Vec::new(),
                detail: None,
            });
        }
        golem_report::A11yAudit {
            label: "b:d:0".into(),
            issues,
            screenshot_path: None,
        }
    }

    #[test]
    fn a11y_threshold_none_when_no_maxima() {
        let audits = vec![audit_with(3, 3)];
        assert!(a11y_threshold_breach(&audits, None).is_none());
        let opts = FlowOptions::default();
        assert!(
            a11y_threshold_breach(&audits, Some(&opts)).is_none(),
            "no maxima set → never breaches"
        );
    }

    #[test]
    fn a11y_threshold_errors_breach_is_cumulative() {
        let audits = vec![audit_with(1, 0), audit_with(1, 0)];
        let opts = FlowOptions {
            a11y_max_errors: Some(1),
            ..FlowOptions::default()
        };
        // 2 cumulative errors > max 1 → breach.
        assert!(a11y_threshold_breach(&audits, Some(&opts)).is_some());
    }

    #[test]
    fn a11y_threshold_within_limit_ok() {
        let audits = vec![audit_with(0, 5)];
        let opts = FlowOptions {
            a11y_max_warnings: Some(10),
            ..FlowOptions::default()
        };
        assert!(a11y_threshold_breach(&audits, Some(&opts)).is_none());
    }

    fn device_info(
        platform: golem_devices::Platform,
        scale: Option<f64>,
    ) -> golem_devices::DeviceInfo {
        golem_devices::DeviceInfo {
            name: "dev".into(),
            udid: "x".into(),
            platform,
            device_type: golem_devices::DeviceType::Phone,
            os_major: 17,
            os_version: "17".into(),
            state: golem_devices::DeviceState::Booted,
            physical: false,
            playstore: false,
            screen_width: Some(1080),
            screen_height: Some(1920),
            screen_scale: scale,
            last_booted: None,
            runtime_id: None,
            device_type_id: None,
        }
    }

    #[test]
    fn a11y_density_android_uses_screen_scale_ios_is_one() {
        let android = device_info(golem_devices::Platform::Android, Some(3.0));
        assert_eq!(a11y_density(&android), Some(3.0));
        // iOS bounds are already points → factor 1.0 regardless of backing scale.
        let ios = device_info(golem_devices::Platform::Ios, Some(3.0));
        assert_eq!(a11y_density(&ios), Some(1.0));
    }

    // ---------------------------------------------------------------
    // Helpers
    // ---------------------------------------------------------------

    fn empty_hierarchy() -> Element {
        Element {
            element_type: "View".to_string(),
            text: None,
            accessibility_label: None,
            accessibility_id: None,
            placeholder: None,
            enabled: true,
            checked: false,
            clickable: true,
            focused: false,
            bounds: Bounds::new(0, 0, 375, 812),
            visible_bounds: None,
            hit_points: vec![],
            drawing_order: None,
            children: Vec::new(),
        }
    }

    fn hierarchy_with_text(texts: &[&str]) -> Element {
        let children = texts
            .iter()
            .enumerate()
            .map(|(i, t)| Element {
                element_type: "Label".to_string(),
                text: Some(t.to_string()),
                accessibility_label: None,
                accessibility_id: None,
                placeholder: None,
                enabled: true,
                checked: false,
                clickable: true,
                focused: false,
                bounds: Bounds::new(10, (i as i32) * 50, 200, 40),
                visible_bounds: None,
                hit_points: vec![],
                drawing_order: None,
                children: Vec::new(),
            })
            .collect();
        Element {
            element_type: "View".to_string(),
            text: None,
            accessibility_label: None,
            accessibility_id: None,
            placeholder: None,
            enabled: true,
            checked: false,
            clickable: true,
            focused: false,
            bounds: Bounds::new(0, 0, 375, 812),
            visible_bounds: None,
            hit_points: vec![],
            drawing_order: None,
            children,
        }
    }

    fn make_flow_meta() -> FlowMeta {
        FlowMeta {
            name: "test flow".to_string(),
            start: None,
            seed: None,
            tags: Vec::new(),
            explicit_only: false,
            vars: HashMap::new(),
            apps: Vec::new(),
            options: None,
        }
    }

    fn make_flow(blocks: Vec<Block>) -> FlowFile {
        FlowFile {
            flow: make_flow_meta(),
            block: blocks,
            data: Vec::new(),
            teardown: Vec::new(),
        }
    }

    fn make_block(name: Option<&str>, steps: Vec<Step>) -> Block {
        Block {
            name: name.map(|s| s.to_string()),
            app: None,
            steps,
            next: None,
            branch: Vec::new(),
            for_each: None,
            r#where: None,
            run_flow: None,
            max_iterations: None,
            vars: HashMap::new(),
            save_to: HashMap::new(),
            record: None,
        }
    }

    fn make_block_with_next(name: Option<&str>, steps: Vec<Step>, next: &str) -> Block {
        let mut block = make_block(name, steps);
        block.next = Some(next.to_string());
        block
    }

    fn make_block_with_branch(
        name: Option<&str>,
        steps: Vec<Step>,
        branch: Vec<BranchCondition>,
    ) -> Block {
        let mut block = make_block(name, steps);
        block.branch = branch;
        block
    }

    /// Build a step that will succeed: "screenshot" requires no element resolution
    /// and works with the MockPlatformDriver.
    fn make_success_step() -> Step {
        Step {
            action: "screenshot".to_string(),
            ..Default::default()
        }
    }

    /// Build a step that will fail: "tap" with text that won't be found.
    /// Uses a tight per-step timeout so tests exercising the failure
    /// path don't wait the full 10s default poll.
    fn make_failing_step() -> Step {
        Step {
            action: "tap".to_string(),
            on_text: Some("NONEXISTENT_ELEMENT_xyz_12345".to_string()),
            timeout: Some(50),
            ..Default::default()
        }
    }

    fn make_warn_step() -> Step {
        let mut step = make_failing_step();
        step.if_fail = Some("warn".to_string());
        step
    }

    fn make_ignore_step() -> Step {
        let mut step = make_failing_step();
        step.if_fail = Some("ignore".to_string());
        step
    }

    fn cond_default(goto: &str) -> BranchCondition {
        BranchCondition {
            if_visible: None,
            if_not_visible: None,
            if_alert: None,
            if_var: None,
            equals: None,
            matches: None,
            gte: None,
            timeout: None,
            goto: goto.to_string(),
        }
    }

    fn cond_if_visible(text: &str, goto: &str) -> BranchCondition {
        BranchCondition {
            if_visible: Some(text.to_string()),
            if_not_visible: None,
            if_alert: None,
            if_var: None,
            equals: None,
            matches: None,
            gte: None,
            // One check: these tests are about where the flow goes, not
            // about how long an arm waits.
            timeout: Some(0),
            goto: goto.to_string(),
        }
    }

    fn cond_if_var_gte(var: &str, threshold: i64, goto: &str) -> BranchCondition {
        BranchCondition {
            if_visible: None,
            if_not_visible: None,
            if_alert: None,
            if_var: Some(var.to_string()),
            equals: None,
            matches: None,
            gte: Some(threshold),
            timeout: None,
            goto: goto.to_string(),
        }
    }

    fn cond_if_var_equals(var: &str, value: &str, goto: &str) -> BranchCondition {
        BranchCondition {
            if_visible: None,
            if_not_visible: None,
            if_alert: None,
            if_var: Some(var.to_string()),
            equals: Some(value.to_string()),
            matches: None,
            gte: None,
            timeout: None,
            goto: goto.to_string(),
        }
    }

    const DEFAULT_TIMEOUT: u64 = 10_000;

    // ---------------------------------------------------------------
    // 1. Single block with steps executes all steps
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn single_block_executes_all_steps() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        let flow = make_flow(vec![make_block(
            Some("only"),
            vec![
                make_success_step(),
                make_success_step(),
                make_success_step(),
            ],
        )]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow should not error");

        assert!(result.success);
        assert!(result.warnings.is_empty());
        assert!(result.failed_step.is_none());
        assert!(result.failed_block.is_none());

        // Verify all 3 screenshot calls were made
        let calls = driver.get_calls();
        let screenshot_calls: Vec<_> = calls.iter().filter(|c| c.0 == "screenshot").collect();
        assert_eq!(screenshot_calls.len(), 3);
    }

    // ---------------------------------------------------------------
    // 2. Two blocks execute in document order (fall-through)
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn two_blocks_fall_through_in_order() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        let flow = make_flow(vec![
            make_block(Some("first"), vec![make_success_step()]),
            make_block(Some("second"), vec![make_success_step()]),
        ]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow should not error");

        assert!(result.success);
        let calls = driver.get_calls();
        let screenshot_calls: Vec<_> = calls.iter().filter(|c| c.0 == "screenshot").collect();
        assert_eq!(screenshot_calls.len(), 2, "both blocks SHALL execute");
    }

    // ---------------------------------------------------------------
    // 3. Block with `next` jumps to named block
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn block_with_next_jumps_to_named_block() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));

        // Block order: first -> skipped -> target
        // "first" has next="target", so "skipped" should not execute
        let flow = make_flow(vec![
            make_block_with_next(Some("first"), vec![make_success_step()], "target"),
            make_block(Some("skipped"), vec![make_success_step()]),
            make_block(Some("target"), vec![make_success_step()]),
        ]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow should not error");

        assert!(result.success);
        // first + target = 2 screenshots; "skipped" should not run
        let calls = driver.get_calls();
        let screenshot_calls: Vec<_> = calls.iter().filter(|c| c.0 == "screenshot").collect();
        assert_eq!(
            screenshot_calls.len(),
            2,
            "skipped block should not execute"
        );
    }

    // ---------------------------------------------------------------
    // 4. Block with `branch` evaluates and jumps
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn block_with_branch_evaluates_and_jumps() {
        // Set up a hierarchy that has "Welcome" visible
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["Welcome"]));
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));

        let flow = make_flow(vec![
            make_block_with_branch(
                Some("check"),
                vec![make_success_step()],
                vec![cond_if_visible("Welcome", "dashboard")],
            ),
            make_block(Some("login"), vec![make_success_step()]),
            make_block(Some("dashboard"), vec![make_success_step()]),
        ]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow should not error");

        assert!(result.success);
        // check + dashboard = 2 screenshots; "login" should be skipped
        let calls = driver.get_calls();
        let screenshot_calls: Vec<_> = calls.iter().filter(|c| c.0 == "screenshot").collect();
        assert_eq!(screenshot_calls.len(), 2, "login block SHALL be skipped");
    }

    #[tokio::test]
    async fn a_branch_check_that_fails_names_its_block_and_keeps_the_code() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["Welcome"]));
        driver.set_error_coded(
            "get_hierarchy",
            FailureCode::DeviceCompanionWedged,
            "hierarchy timed out",
        );
        let flow = make_flow(vec![
            make_block_with_branch(
                Some("check"),
                vec![make_success_step()],
                vec![cond_if_visible("Welcome", "dashboard")],
            ),
            make_block(Some("dashboard"), vec![make_success_step()]),
        ]);
        let err = execute_flow(
            &flow,
            &driver,
            &mut VariableStore::new(),
            None,
            DEFAULT_TIMEOUT,
            &mut test_ctx(Path::new(".")),
            None,
        )
        .await
        .expect_err("a branch check that can't read the screen SHALL fail the flow");
        assert!(
            format!("{err:#}").starts_with("block \"check\", checking its branch: "),
            "the error SHALL name the block and that it was its branch: {err:#}"
        );
        assert_eq!(
            golem_events::extract_code(&err),
            Some(FailureCode::DeviceCompanionWedged)
        );
    }

    // ---------------------------------------------------------------
    // 5. Start at specific block (--start)
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn start_at_specific_block() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        let flow = make_flow(vec![
            make_block(Some("first"), vec![make_success_step()]),
            make_block(Some("second"), vec![make_success_step()]),
            make_block(Some("third"), vec![make_success_step()]),
        ]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            Some("second"),
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow should not error");

        assert!(result.success);
        // Starting at "second" means second + third = 2 screenshots
        let calls = driver.get_calls();
        let screenshot_calls: Vec<_> = calls.iter().filter(|c| c.0 == "screenshot").collect();
        assert_eq!(
            screenshot_calls.len(),
            2,
            "should start at second block and fall through to third"
        );
    }

    // ---------------------------------------------------------------
    // 6. Invalid start block returns error
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn invalid_start_block_returns_error() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        let flow = make_flow(vec![make_block(Some("only"), vec![make_success_step()])]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            Some("nonexistent"),
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await;

        assert!(result.is_err());
        let err_msg = result.expect_err("should be error").to_string();
        assert!(
            err_msg.contains("nonexistent"),
            "error should mention missing block name: {err_msg}"
        );
    }

    // ---------------------------------------------------------------
    // 7. Invalid next target returns error
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn invalid_next_target_returns_error() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        let flow = make_flow(vec![make_block_with_next(
            Some("first"),
            vec![make_success_step()],
            "does_not_exist",
        )]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await;

        assert!(result.is_err());
        let err_msg = result.expect_err("should be error").to_string();
        assert!(
            err_msg.contains("does_not_exist"),
            "error should mention missing target: {err_msg}"
        );
    }

    // ---------------------------------------------------------------
    // 8. Step failure stops flow, returns failed block/step info
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn step_failure_stops_flow() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        let flow = make_flow(vec![
            make_block(
                Some("failing_block"),
                vec![
                    make_success_step(),
                    make_failing_step(),
                    make_success_step(),
                ],
            ),
            make_block(Some("second"), vec![make_success_step()]),
        ]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow should return Ok(FlowResult), not Err");

        assert!(!result.success);
        assert_eq!(result.failed_step, Some(1), "second step (index 1) failed");
        assert_eq!(
            result.failed_block,
            Some("failing_block".to_string()),
            "should report the block name"
        );
    }

    // ---------------------------------------------------------------
    // 9. Step with if_fail="warn" collects warning and continues
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn step_with_on_fail_warn_collects_warning() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        let flow = make_flow(vec![make_block(
            Some("block"),
            vec![make_success_step(), make_warn_step(), make_success_step()],
        )]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow should not error");

        assert!(result.success, "flow SHALL succeed despite warning");
        assert_eq!(result.warnings.len(), 1, "SHALL have collected one warning");
        assert!(
            !result.warnings[0].is_empty(),
            "warning message should not be empty"
        );
    }

    // ---------------------------------------------------------------
    // 10. Step with if_fail="ignore" continues silently
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn step_with_on_fail_ignore_continues_silently() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        let flow = make_flow(vec![make_block(
            Some("block"),
            vec![make_success_step(), make_ignore_step(), make_success_step()],
        )]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow should not error");

        assert!(result.success, "flow SHALL succeed");
        assert!(
            result.warnings.is_empty(),
            "ignored steps should not produce warnings"
        );
    }

    // ---------------------------------------------------------------
    // 11. Empty flow (no blocks) succeeds
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn empty_flow_succeeds() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        let flow = make_flow(vec![]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow should not error");

        assert!(result.success);
        assert!(result.warnings.is_empty());
        assert!(result.failed_step.is_none());
        assert!(result.failed_block.is_none());
    }

    // ---------------------------------------------------------------
    // 12. Branch with no match falls through to next block
    // ---------------------------------------------------------------
    async fn run_branch_flow(
        branch: Vec<BranchCondition>,
        next: Option<&str>,
    ) -> (Result<FlowResult>, usize) {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["Welcome"]));
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        let mut check = make_block_with_branch(Some("check"), vec![make_success_step()], branch);
        check.next = next.map(str::to_string);
        let flow = make_flow(vec![
            check,
            make_block(Some("following"), vec![make_success_step()]),
            make_block(Some("login_block"), vec![make_success_step()]),
            make_block(Some("other"), vec![make_success_step()]),
        ]);
        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await;
        let shots = driver
            .get_calls()
            .iter()
            .filter(|c| c.0 == "screenshot")
            .count();
        (result, shots)
    }

    #[tokio::test]
    async fn no_branch_match_without_an_else_fails_f406_and_says_what_it_saw() {
        let (result, shots) =
            run_branch_flow(vec![cond_if_visible("Login", "login_block")], None).await;
        let err = result.expect_err("no arm matched and no else");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(golem_events::FailureCode::FlowNoBranchMatched)
        );
        let msg = err.to_string();
        for part in [
            "block \"check\"",
            "if_visible \"Login\" → login_block: not on screen",
            "screen: \"Welcome\"",
        ] {
            assert!(msg.contains(part), "{part}: {msg}");
        }
        assert_eq!(
            shots, 1,
            "the flow SHALL NOT go on to the next block in the file"
        );
    }

    #[tokio::test]
    async fn no_branch_match_takes_the_else_arm_or_next() {
        for (branch, next) in [
            (
                vec![
                    cond_if_visible("Login", "login_block"),
                    cond_default("other"),
                ],
                None,
            ),
            (vec![cond_if_visible("Login", "login_block")], Some("other")),
        ] {
            let (result, shots) = run_branch_flow(branch, next).await;
            assert!(result.expect("SHALL take the else").success);
            assert_eq!(shots, 2, "check, then other: {next:?}");
        }
    }

    // ---------------------------------------------------------------
    // 12b. Bounded branch loop terminates on the `_loop` counter
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn branch_loop_terminates_on_loop_counter() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));

        // loop_body re-enters itself until `_loop` (0-based per-block
        // iteration) reaches 2 — i.e. it runs at _loop = 0, 1, 2 (three
        // times) then jumps to `done`. Without the `_loop` injection the
        // gte never matches and the loop runs until max_steps.
        let flow = make_flow(vec![
            make_block_with_branch(
                Some("loop_body"),
                vec![make_success_step()],
                vec![
                    cond_if_var_gte("_loop", 2, "done"),
                    cond_default("loop_body"),
                ],
            ),
            make_block(Some("done"), vec![make_success_step()]),
        ]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow should not error");

        assert!(
            result.success,
            "bounded branch loop SHALL terminate cleanly"
        );
        let calls = driver.get_calls();
        let screenshots = calls.iter().filter(|c| c.0 == "screenshot").count();
        assert_eq!(
            screenshots, 4,
            "loop body SHALL run 3x (_loop 0,1,2) then `done` once"
        );
    }

    // ---------------------------------------------------------------
    // 12c. `_loop` is 0-based on first entry (injected before branch)
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn loop_counter_is_zero_on_first_entry() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));

        // First entry sees `_loop == "0"`, so it jumps to `done`
        // immediately — `body` runs once, `done` once, `never` not at all.
        let flow = make_flow(vec![
            make_block_with_branch(
                Some("body"),
                vec![make_success_step()],
                vec![cond_if_var_equals("_loop", "0", "done")],
            ),
            make_block(Some("never"), vec![make_success_step()]),
            make_block(Some("done"), vec![make_success_step()]),
        ]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow should not error");

        assert!(result.success);
        let calls = driver.get_calls();
        let screenshots = calls.iter().filter(|c| c.0 == "screenshot").count();
        assert_eq!(
            screenshots, 2,
            "`_loop`==0 on first entry SHALL jump straight to done (body + done = 2)"
        );
        // And the var is observable in the store after the run.
        assert_eq!(
            vars.get("_loop").and_then(|v| v.as_str()),
            Some("0"),
            "`_loop` SHALL be exposed in the variable store"
        );
    }

    // ---------------------------------------------------------------
    // 12d. `_hardware` is branchable — the documented device-class split
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn hardware_builtin_is_branchable() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let device = golem_devices::DeviceInfo {
            name: "Pixel 9".to_string(),
            udid: "UDID-1".to_string(),
            platform: golem_devices::Platform::Android,
            device_type: golem_devices::DeviceType::Phone,
            os_major: 34,
            os_version: "34.0".to_string(),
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
        let mut ctx = test_ctx(Path::new("."));
        ctx.device = Some(&device);

        // An emulator takes the `virtual` arm; the `real` arm is unreachable.
        let flow = make_flow(vec![
            make_block_with_branch(
                Some("split"),
                vec![make_success_step()],
                vec![
                    cond_if_var_equals("_hardware", "real", "on_real"),
                    cond_if_var_equals("_hardware", "virtual", "on_virtual"),
                ],
            ),
            make_block(Some("on_real"), vec![make_success_step()]),
            make_block(Some("on_virtual"), vec![make_success_step()]),
        ]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow should not error");

        assert!(result.success);
        assert_eq!(
            vars.get("_hardware").and_then(|v| v.as_str()),
            Some("virtual"),
            "`_hardware` SHALL be exposed in the variable store, where branches read"
        );
        let screenshots = driver
            .get_calls()
            .iter()
            .filter(|c| c.0 == "screenshot")
            .count();
        assert_eq!(
            screenshots, 2,
            "a virtual device SHALL take the virtual arm only (split + on_virtual)"
        );
    }

    // ---------------------------------------------------------------
    // 13. Multiple blocks with next chain (no loops)
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn next_chain_no_loop() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));

        // Document order: a(0), b(1), c(2), d(3)
        // Chain: a -> c -> d (b is skipped)
        let flow = make_flow(vec![
            make_block_with_next(Some("a"), vec![make_success_step()], "c"),
            make_block(Some("b"), vec![make_success_step()]),
            make_block_with_next(Some("c"), vec![make_success_step()], "d"),
            make_block(Some("d"), vec![make_success_step()]),
        ]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow should not error");

        assert!(result.success);
        // a -> c -> d -> end (d falls through past index 3)
        let calls = driver.get_calls();
        let screenshot_calls: Vec<_> = calls.iter().filter(|c| c.0 == "screenshot").collect();
        assert_eq!(
            screenshot_calls.len(),
            3,
            "should execute a, c, d (skipping b)"
        );
    }

    // ---------------------------------------------------------------
    // 14. Flow result includes all collected warnings
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn flow_result_includes_all_warnings() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        let flow = make_flow(vec![
            make_block(
                Some("block1"),
                vec![make_warn_step(), make_success_step(), make_warn_step()],
            ),
            make_block(Some("block2"), vec![make_warn_step()]),
        ]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow should not error");

        assert!(result.success);
        assert_eq!(
            result.warnings.len(),
            3,
            "should have 3 warnings (2 from block1, 1 from block2)"
        );
    }

    // ---------------------------------------------------------------
    // 15. find_block_index returns correct index
    // ---------------------------------------------------------------
    #[test]
    fn find_block_index_returns_correct_index() {
        let blocks = vec![
            make_block(Some("alpha"), vec![]),
            make_block(Some("beta"), vec![]),
            make_block(Some("gamma"), vec![]),
        ];

        assert_eq!(
            find_block_index(&blocks, "alpha").expect("should find alpha"),
            0
        );
        assert_eq!(
            find_block_index(&blocks, "beta").expect("should find beta"),
            1
        );
        assert_eq!(
            find_block_index(&blocks, "gamma").expect("should find gamma"),
            2
        );
    }

    // ---------------------------------------------------------------
    // 16. find_block_index errors on missing block
    // ---------------------------------------------------------------
    #[test]
    fn find_block_index_errors_on_missing() {
        let blocks = vec![make_block(Some("alpha"), vec![])];

        let result = find_block_index(&blocks, "missing");
        assert!(result.is_err());
        let err_msg = result.expect_err("should be error").to_string();
        assert!(err_msg.contains("missing"));
    }

    // ---------------------------------------------------------------
    // 16b. seed_vars_with_generators — fake: eval + seed determinism
    // ---------------------------------------------------------------
    fn seeded_rng(seed: u64) -> std::sync::Mutex<golem_vars::seed::FakeRng> {
        std::sync::Mutex::new(golem_vars::seed::FakeRng::from_seed(seed))
    }

    #[test]
    fn seed_vars_evaluates_fake_and_passes_plain_through() {
        let mut raw = HashMap::new();
        raw.insert("email".to_string(), "${fake:email}".to_string());
        raw.insert("literal".to_string(), "hello".to_string());

        let mut store = VariableStore::new();
        seed_vars_with_generators(&raw, &mut store, ScopeLevel::Flow, &seeded_rng(42))
            .expect("seeding SHALL succeed");

        let email = store
            .get("email")
            .and_then(|v| v.as_str())
            .expect("email set");
        assert!(
            email.contains('@'),
            "fake:email SHALL generate an address, got {email:?}"
        );
        assert_ne!(
            email, "${fake:email}",
            "fake: SHALL NOT be stored as the literal"
        );
        assert_eq!(
            store.get("literal").and_then(|v| v.as_str()),
            Some("hello"),
            "plain values SHALL pass through unchanged"
        );
    }

    #[test]
    fn seed_vars_is_seed_deterministic_regardless_of_map_order() {
        // Two fake vars inserted in OPPOSITE orders. Sorting by key makes
        // evaluation order — and thus the RNG draw each var gets — identical,
        // so the same seed reproduces the same values (replay determinism).
        let mut raw1 = HashMap::new();
        raw1.insert("a_addr".to_string(), "${fake:email}".to_string());
        raw1.insert("z_addr".to_string(), "${fake:email}".to_string());
        let mut raw2 = HashMap::new();
        raw2.insert("z_addr".to_string(), "${fake:email}".to_string());
        raw2.insert("a_addr".to_string(), "${fake:email}".to_string());

        let mut s1 = VariableStore::new();
        seed_vars_with_generators(&raw1, &mut s1, ScopeLevel::Flow, &seeded_rng(7)).expect("s1");
        let mut s2 = VariableStore::new();
        seed_vars_with_generators(&raw2, &mut s2, ScopeLevel::Flow, &seeded_rng(7)).expect("s2");

        assert_eq!(
            s1.get("a_addr").and_then(|v| v.as_str()),
            s2.get("a_addr").and_then(|v| v.as_str()),
            "same seed SHALL reproduce a_addr regardless of map insertion order"
        );
        assert_eq!(
            s1.get("z_addr").and_then(|v| v.as_str()),
            s2.get("z_addr").and_then(|v| v.as_str()),
            "same seed SHALL reproduce z_addr regardless of map insertion order"
        );
        assert_ne!(
            s1.get("a_addr").and_then(|v| v.as_str()),
            s1.get("z_addr").and_then(|v| v.as_str()),
            "two distinct fake vars SHALL get distinct draws"
        );
    }

    #[test]
    fn seed_vars_empty_map_is_noop() {
        let mut store = VariableStore::new();
        seed_vars_with_generators(
            &HashMap::new(),
            &mut store,
            ScopeLevel::Flow,
            &seeded_rng(1),
        )
        .expect("empty SHALL succeed");
        assert!(store.get("anything").is_none());
    }

    #[test]
    fn seed_vars_bad_generator_errors() {
        let mut raw = HashMap::new();
        raw.insert("x".to_string(), "${fake:}".to_string()); // empty generator name
        let mut store = VariableStore::new();
        let result = seed_vars_with_generators(&raw, &mut store, ScopeLevel::Flow, &seeded_rng(1));
        assert!(
            result.is_err(),
            "a malformed fake: def SHALL surface an error"
        );
    }

    // ---------------------------------------------------------------
    // 17. Block with branch default (unconditional goto)
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn branch_with_default_goto() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));

        let flow = make_flow(vec![
            make_block_with_branch(
                Some("start"),
                vec![make_success_step()],
                vec![cond_default("end")],
            ),
            make_block(Some("skipped"), vec![make_success_step()]),
            make_block(Some("end"), vec![make_success_step()]),
        ]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow should not error");

        assert!(result.success);
        let calls = driver.get_calls();
        let screenshot_calls: Vec<_> = calls.iter().filter(|c| c.0 == "screenshot").collect();
        // start + end = 2 (skipped is bypassed), then end falls through past index 2
        assert_eq!(
            screenshot_calls.len(),
            2,
            "default branch SHALL jump to end"
        );
    }

    // ---------------------------------------------------------------
    // 18. Failure in second block reports correct block name
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn failure_reports_correct_block_name() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        let flow = make_flow(vec![
            make_block(Some("block_a"), vec![make_success_step()]),
            make_block(
                Some("block_b"),
                vec![
                    make_success_step(),
                    make_success_step(),
                    make_failing_step(),
                ],
            ),
        ]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow should return FlowResult");

        assert!(!result.success);
        assert_eq!(result.failed_block, Some("block_b".to_string()));
        assert_eq!(result.failed_step, Some(2), "third step (index 2) failed");
    }

    // ---------------------------------------------------------------
    // 19. Block without name reports None for failed_block
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn unnamed_block_reports_none_for_failed_block() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        let flow = make_flow(vec![make_block(None, vec![make_failing_step()])]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow should return FlowResult");

        assert!(!result.success);
        assert_eq!(
            result.failed_block, None,
            "unnamed block has no name to report"
        );
        assert_eq!(result.failed_step, Some(0));
    }

    // ---------------------------------------------------------------
    // 20. Invalid branch target returns error
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn invalid_branch_target_returns_error() {
        // Set up a branch that matches and targets a nonexistent block
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));

        let flow = make_flow(vec![make_block_with_branch(
            Some("check"),
            vec![make_success_step()],
            vec![cond_default("nonexistent_target")],
        )]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await;

        assert!(result.is_err());
        let err_msg = result.expect_err("should be error").to_string();
        assert!(
            err_msg.contains("nonexistent_target"),
            "error should mention missing target: {err_msg}"
        );
    }

    // ---------------------------------------------------------------
    // Agent B: parse_duration tests
    // ---------------------------------------------------------------

    // ---------------------------------------------------------------
    // 21. parse_duration recognises all supported formats
    // ---------------------------------------------------------------
    #[test]
    fn parse_duration_formats() {
        assert_eq!(parse_duration("30s"), Some(Duration::from_secs(30)));
        assert_eq!(parse_duration("5m"), Some(Duration::from_secs(300)));
        assert_eq!(parse_duration("2h"), Some(Duration::from_secs(7200)));
        assert_eq!(parse_duration("100ms"), Some(Duration::from_millis(100)));
        assert_eq!(parse_duration("invalid"), None);
    }

    // ---------------------------------------------------------------
    // 22. parse_duration trims whitespace
    // ---------------------------------------------------------------
    #[test]
    fn parse_duration_trims_whitespace() {
        assert_eq!(parse_duration("  30s  "), Some(Duration::from_secs(30)));
        assert_eq!(parse_duration(" 5 m"), Some(Duration::from_secs(300)));
    }

    // ---------------------------------------------------------------
    // 23. parse_duration rejects empty string
    // ---------------------------------------------------------------
    #[test]
    fn parse_duration_rejects_empty() {
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("   "), None);
    }

    // ---------------------------------------------------------------
    // 24. parse_duration rejects negative / non-numeric values
    // ---------------------------------------------------------------
    #[test]
    fn parse_duration_rejects_non_numeric() {
        assert_eq!(parse_duration("abcs"), None);
        assert_eq!(parse_duration("-5s"), None);
        assert_eq!(parse_duration("3.5s"), None);
    }

    // ---------------------------------------------------------------
    // Agent B: max_steps enforcement
    // ---------------------------------------------------------------

    fn make_flow_meta_with_options(options: FlowOptions) -> FlowMeta {
        FlowMeta {
            name: "test flow".to_string(),
            start: None,
            seed: None,
            tags: Vec::new(),
            explicit_only: false,
            vars: HashMap::new(),
            apps: Vec::new(),
            options: Some(options),
        }
    }

    fn make_flow_with_options(blocks: Vec<Block>, options: FlowOptions) -> FlowFile {
        FlowFile {
            flow: make_flow_meta_with_options(options),
            block: blocks,
            data: Vec::new(),
            teardown: Vec::new(),
        }
    }

    // ---------------------------------------------------------------
    // 25. max_steps exceeded produces error with descriptive message
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn max_steps_exceeded() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));

        let options = FlowOptions {
            max_steps: Some(3),
            ..FlowOptions::default()
        };
        let flow = make_flow_with_options(
            vec![make_block(
                Some("big_block"),
                vec![
                    make_success_step(),
                    make_success_step(),
                    make_success_step(),
                    make_success_step(),
                    make_success_step(),
                ],
            )],
            options,
        );

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await;
        assert!(
            result.is_err(),
            "SHALL fail when step count exceeds max_steps"
        );
        let err_msg = result.expect_err("should be error").to_string();
        assert!(
            err_msg.contains("max_steps"),
            "error SHALL mention max_steps: {err_msg}"
        );
    }

    #[tokio::test]
    async fn a_block_entered_past_its_max_iterations_fails_f509() {
        let run = |max: u64| async move {
            let driver = MockPlatformDriver::new(empty_hierarchy());
            let mut vars = VariableStore::new();
            let mut ctx = test_ctx(Path::new("."));
            // `next` to itself loops until max_steps (20) stops it, unless
            // max_iterations stops it first.
            let mut block = make_block(Some("again"), vec![make_success_step()]);
            block.next = Some("again".to_string());
            block.max_iterations = Some(max);
            let flow = make_flow_with_options(
                vec![block],
                FlowOptions {
                    max_steps: Some(20),
                    ..FlowOptions::default()
                },
            );
            let result = execute_flow(
                &flow,
                &driver,
                &mut vars,
                None,
                DEFAULT_TIMEOUT,
                &mut ctx,
                None,
            )
            .await;
            result
        };
        let result = run(3).await;
        let err = result.expect_err("the 4th entry SHALL fail");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(golem_events::FailureCode::FlowMaxIterations),
            "{err:#}"
        );
        assert!(
            err.to_string()
                .contains("block `again` already ran 3 times, its max_iterations"),
            "{err:#}"
        );
        let result = run(50).await;
        let err = result.expect_err("max_steps SHALL stop it first");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(golem_events::FailureCode::FlowMaxSteps),
            "a limit the loop never reaches SHALL NOT fire: {err:#}"
        );
    }

    // ---------------------------------------------------------------
    // 26. max_steps exactly at limit succeeds
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn max_steps_at_limit_succeeds() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));

        let options = FlowOptions {
            max_steps: Some(3),
            ..FlowOptions::default()
        };
        let flow = make_flow_with_options(
            vec![make_block(
                Some("exact"),
                vec![
                    make_success_step(),
                    make_success_step(),
                    make_success_step(),
                ],
            )],
            options,
        );

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL succeed when step count equals max_steps");
        assert!(
            result.success,
            "flow SHALL succeed at exact max_steps limit"
        );
    }

    // ---------------------------------------------------------------
    // 27. Default max_steps (10_000) allows normal flows
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn default_max_steps_allows_normal_flows() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));

        let flow = make_flow(vec![make_block(
            Some("small"),
            vec![make_success_step(), make_success_step()],
        )]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL succeed with default limits");
        assert!(result.success);
    }

    // ---------------------------------------------------------------
    // Agent N: sub-flow execution
    // ---------------------------------------------------------------

    // ---------------------------------------------------------------
    // 28. Sub-flow block executes child flow from file
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn subflow_block_executes_child_flow() {
        let tmp_dir = tempfile::tempdir().expect("SHALL create temp dir");

        let child_toml = r#"
[flow]
name = "child flow"

[[block]]
name = "child_block"

[[block.steps]]
action = "screenshot"
"#;
        std::fs::write(tmp_dir.path().join("child.test.toml"), child_toml)
            .expect("SHALL write child flow");

        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(tmp_dir.path());

        let mut parent_block = make_block(Some("run_child"), vec![]);
        parent_block.run_flow = Some("child.test.toml".to_string());

        let flow = make_flow(vec![parent_block]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL succeed with sub-flow");
        assert!(
            result.success,
            "flow SHALL succeed when child flow succeeds"
        );

        let calls = driver.get_calls();
        let screenshot_calls: Vec<_> = calls.iter().filter(|c| c.0 == "screenshot").collect();
        assert_eq!(
            screenshot_calls.len(),
            1,
            "child flow's screenshot step SHALL have been executed"
        );
    }

    // ---------------------------------------------------------------
    // 29. Parent continues after successful sub-flow
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn parent_continues_after_successful_subflow() {
        let tmp_dir = tempfile::tempdir().expect("SHALL create temp dir");

        let child_toml = r#"
[flow]
name = "child flow"

[[block]]
name = "child_block"

[[block.steps]]
action = "screenshot"
"#;
        std::fs::write(tmp_dir.path().join("child.test.toml"), child_toml)
            .expect("SHALL write child flow");

        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(tmp_dir.path());

        let mut subflow_block = make_block(Some("run_child"), vec![]);
        subflow_block.run_flow = Some("child.test.toml".to_string());

        let flow = make_flow(vec![
            subflow_block,
            make_block(Some("after"), vec![make_success_step()]),
        ]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL succeed");
        assert!(
            result.success,
            "flow SHALL succeed when both parent and child complete"
        );

        let calls = driver.get_calls();
        let screenshot_calls: Vec<_> = calls.iter().filter(|c| c.0 == "screenshot").collect();
        assert_eq!(
            screenshot_calls.len(),
            2,
            "parent SHALL continue executing after successful sub-flow"
        );
    }

    // ---------------------------------------------------------------
    // 30. Sub-flow failure stops parent flow
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn subflow_failure_stops_parent_flow() {
        let tmp_dir = tempfile::tempdir().expect("SHALL create temp dir");

        let child_toml = r#"
[flow]
name = "failing child"

[[block]]
name = "child_fail"

[[block.steps]]
action = "tap"
on_text = "NONEXISTENT_ELEMENT_xyz_12345"
# Tight test-only timeout — without it, the tap polls for the full 10s
# default before declaring the element missing.
timeout = 50
"#;
        std::fs::write(tmp_dir.path().join("fail_child.test.toml"), child_toml)
            .expect("SHALL write child flow");

        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(tmp_dir.path());

        let mut subflow_block = make_block(Some("run_fail_child"), vec![]);
        subflow_block.run_flow = Some("fail_child.test.toml".to_string());

        let flow = make_flow(vec![
            subflow_block,
            make_block(Some("never_reached"), vec![make_success_step()]),
        ]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL return FlowResult, not Err");
        assert!(!result.success, "flow SHALL fail when sub-flow fails");
        assert_eq!(
            result.failed_block,
            Some("run_fail_child".to_string()),
            "failed_block SHALL be the parent block that ran the sub-flow"
        );
    }

    // ---------------------------------------------------------------
    // 31. Sub-flow with missing file returns error
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn subflow_missing_file_returns_error() {
        let tmp_dir = tempfile::tempdir().expect("SHALL create temp dir");
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(tmp_dir.path());

        let mut subflow_block = make_block(Some("missing"), vec![]);
        subflow_block.run_flow = Some("does_not_exist.test.toml".to_string());

        let flow = make_flow(vec![subflow_block]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await;
        assert!(
            result.is_err(),
            "SHALL return Err when sub-flow file does not exist"
        );
        let err_msg = result.expect_err("should be error").to_string();
        assert!(
            err_msg.contains("sub-flow"),
            "error SHALL mention sub-flow: {err_msg}"
        );
    }

    // ---------------------------------------------------------------
    // 32. Sub-flow propagates variables back via save_to
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn subflow_propagates_variables_via_save_to() {
        use golem_vars::{Scope, ScopeLevel, VarValue};

        let tmp_dir = tempfile::tempdir().expect("SHALL create temp dir");

        let child_toml = r#"
[flow]
name = "child with var"

[flow.vars]
token = "jwt-abc-123"

[[block]]
name = "child_block"

[[block.steps]]
action = "screenshot"
"#;
        std::fs::write(tmp_dir.path().join("child_var.test.toml"), child_toml)
            .expect("SHALL write child flow");

        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut scope = Scope::new(ScopeLevel::Flow);
        scope.set("existing", VarValue::string("keep me"));
        vars.push_scope(scope);

        let mut ctx = test_ctx(tmp_dir.path());

        let mut subflow_block = make_block(Some("run_child"), vec![]);
        subflow_block.run_flow = Some("child_var.test.toml".to_string());
        subflow_block
            .save_to
            .insert("token".to_string(), "session_token".to_string());

        let flow = make_flow(vec![subflow_block]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL succeed");
        assert!(result.success);

        assert_eq!(
            vars.get("session_token"),
            Some(&VarValue::string("jwt-abc-123")),
            "save_to SHALL propagate child variable back to parent"
        );
        assert_eq!(
            vars.get("existing"),
            Some(&VarValue::string("keep me")),
            "parent variables SHALL be preserved after sub-flow"
        );
    }

    // ---------------------------------------------------------------
    // for_each = "data": block-level data-driven iteration (#93)
    // ---------------------------------------------------------------

    fn make_for_each_block(name: Option<&str>, steps: Vec<Step>, target: &str) -> Block {
        let mut block = make_block(name, steps);
        block.for_each = Some(target.to_string());
        block
    }

    fn assert_visible_on_text(text: &str) -> Step {
        Step {
            action: "assert_visible".to_string(),
            on_text: Some(text.to_string()),
            timeout: Some(200),
            ..Default::default()
        }
    }

    // A `for_each = "data"` block runs its steps once per row: two rows ×
    // one screenshot = two screenshots.
    #[tokio::test]
    async fn for_each_data_iterates_block_once_per_row() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));

        let mut flow = make_flow(vec![make_for_each_block(
            Some("rows"),
            vec![make_success_step()],
            "data",
        )]);
        flow.data = vec![
            HashMap::from([("user".to_string(), "alice".to_string())]),
            HashMap::from([("user".to_string(), "bob".to_string())]),
        ];

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL succeed");
        assert!(result.success);

        let calls = driver.get_calls();
        let screenshots = calls.iter().filter(|c| c.0 == "screenshot").count();
        assert_eq!(screenshots, 2, "2 rows SHALL run the block exactly twice");
    }

    // Each row's fields resolve under the `${_each.*}` prefix in that row's
    // steps. Both rows tap a text present in the hierarchy: success proves the
    // prefix resolved to each row's value (an unbound `${_each}` would make
    // interpolate_step error, returning Err from execute_flow, not Ok).
    #[tokio::test]
    async fn for_each_data_binds_each_prefix_per_row() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["alice", "bob"]));
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));

        let mut flow = make_flow(vec![make_for_each_block(
            Some("rows"),
            vec![assert_visible_on_text("${_each.user}")],
            "data",
        )]);
        flow.data = vec![
            HashMap::from([("user".to_string(), "alice".to_string())]),
            HashMap::from([("user".to_string(), "bob".to_string())]),
        ];

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL succeed (each row's ${_each.user} resolves + matches)");
        assert!(result.success);
    }

    // A wrong row value fails only its own iteration: row 0 (alice, present)
    // passes, row 1 (missing) fails — proving the prefix rebinds per row rather
    // than reusing row 0's value.
    #[tokio::test]
    async fn for_each_data_rebinds_each_row_distinctly() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["alice"]));
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));

        let mut flow = make_flow(vec![make_for_each_block(
            Some("rows"),
            vec![assert_visible_on_text("${_each.user}")],
            "data",
        )]);
        flow.data = vec![
            HashMap::from([("user".to_string(), "alice".to_string())]),
            HashMap::from([("user".to_string(), "ZZ-absent-ZZ".to_string())]),
        ];

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL return a FlowResult");
        assert!(
            !result.success,
            "row 1's ${{_each.user}} (absent in hierarchy) SHALL fail its iteration"
        );
    }

    // An empty `[[data]]` table runs a `for_each` block zero times; the flow
    // still proceeds to the following block.
    #[tokio::test]
    async fn for_each_data_empty_table_skips_block() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));

        let flow = make_flow(vec![
            make_for_each_block(Some("rows"), vec![make_success_step()], "data"),
            make_block(Some("after"), vec![make_success_step()]),
        ]);
        // flow.data left empty.

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL succeed");
        assert!(result.success);

        let calls = driver.get_calls();
        let screenshots = calls.iter().filter(|c| c.0 == "screenshot").count();
        assert_eq!(
            screenshots, 1,
            "empty data SHALL skip the for_each block; only `after` runs"
        );
    }

    // Only "data" is a valid for_each target today; any other value is a loud
    // configuration error rather than a silent no-op.
    #[tokio::test]
    async fn for_each_unknown_target_errors() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));

        let mut flow = make_flow(vec![make_for_each_block(
            Some("rows"),
            vec![make_success_step()],
            "bogus",
        )]);
        flow.data = vec![HashMap::from([("user".to_string(), "alice".to_string())])];

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await;
        assert!(
            result.is_err(),
            "an unsupported for_each target SHALL error the flow"
        );
    }

    // Re-entering an exhausted `for_each` block via an outer loop restarts its
    // row iteration from row 0 (rather than indexing past the table and leaving
    // `${_each.*}` unbound). `rows` iterates 2 rows, hands to `gate`, which
    // loops back to `rows` once (via `_loop`) then exits: `rows` must bind
    // alice/bob on both passes, so every `${_each.user}` assert resolves.
    #[tokio::test]
    async fn for_each_data_restarts_on_outer_reentry() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["alice", "bob"]));
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));

        let rows = {
            let mut b = make_for_each_block(
                Some("rows"),
                vec![assert_visible_on_text("${_each.user}")],
                "data",
            );
            b.next = Some("gate".to_string());
            b
        };
        let gate = make_block_with_branch(
            Some("gate"),
            vec![make_success_step()],
            vec![cond_if_var_gte("_loop", 1, "done"), cond_default("rows")],
        );
        let done = make_block(Some("done"), vec![make_success_step()]);

        let mut flow = make_flow(vec![rows, gate, done]);
        flow.data = vec![
            HashMap::from([("user".to_string(), "alice".to_string())]),
            HashMap::from([("user".to_string(), "bob".to_string())]),
        ];

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL succeed: the second pass restarts at row 0");
        assert!(
            result.success,
            "re-entered for_each SHALL rebind rows (not leave ${{_each}} unbound)"
        );
    }

    // ---------------------------------------------------------------
    // execute_flow_with_teardown: teardown wiring (#114)
    // ---------------------------------------------------------------

    fn make_teardown_flow(main: Vec<Block>, teardown_steps: Vec<Step>) -> FlowFile {
        let mut flow = make_flow(main);
        flow.teardown = vec![golem_parser::TeardownBlock {
            steps: teardown_steps,
        }];
        flow
    }

    async fn run_with_teardown(flow: &FlowFile, run_teardown: bool) -> (Result<FlowResult>, usize) {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        let result = execute_flow_with_teardown(
            flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
            run_teardown,
        )
        .await;
        let screenshots = driver
            .get_calls()
            .iter()
            .filter(|c| c.0 == "screenshot")
            .count();
        (result, screenshots)
    }

    // Teardown runs after a passing flow: flow screenshot + teardown screenshot = 2.
    #[tokio::test]
    async fn teardown_runs_after_passing_flow() {
        let flow = make_teardown_flow(
            vec![make_block(Some("main"), vec![make_success_step()])],
            vec![make_success_step()],
        );
        let (result, screenshots) = run_with_teardown(&flow, true).await;
        assert!(result.expect("SHALL succeed").success);
        assert_eq!(screenshots, 2, "teardown SHALL run after a passing flow");
    }

    // Teardown runs even when the flow FAILS (the whole point — clean up state a
    // failed run leaks). The failing main step (a tap, no screenshot) leaves the
    // teardown screenshot as the only one.
    #[tokio::test]
    async fn teardown_runs_after_failing_flow() {
        let flow = make_teardown_flow(
            vec![make_block(Some("main"), vec![make_failing_step()])],
            vec![make_success_step()],
        );
        let (result, screenshots) = run_with_teardown(&flow, true).await;
        assert!(!result.expect("SHALL return a result").success);
        assert_eq!(
            screenshots, 1,
            "teardown SHALL run despite the flow failing"
        );
    }

    // `--no-teardown` (run_teardown = false) skips teardown entirely.
    #[tokio::test]
    async fn teardown_skipped_when_disabled() {
        let flow = make_teardown_flow(
            vec![make_block(Some("main"), vec![make_success_step()])],
            vec![make_success_step()],
        );
        let (result, screenshots) = run_with_teardown(&flow, false).await;
        assert!(result.expect("SHALL succeed").success);
        assert_eq!(screenshots, 1, "run_teardown=false SHALL skip teardown");
    }

    // A flow with no teardown blocks is a no-op even with run_teardown = true.
    #[tokio::test]
    async fn teardown_empty_is_noop() {
        let flow = make_flow(vec![make_block(Some("main"), vec![make_success_step()])]);
        let (result, screenshots) = run_with_teardown(&flow, true).await;
        assert!(result.expect("SHALL succeed").success);
        assert_eq!(screenshots, 1, "no teardown blocks SHALL add no steps");
    }

    // Teardown step outcomes fold into the result's warnings without changing
    // the verdict: a warning-level teardown failure leaves success = true.
    #[tokio::test]
    async fn teardown_warnings_folded_without_changing_verdict() {
        let flow = make_teardown_flow(
            vec![make_block(Some("main"), vec![make_success_step()])],
            vec![make_warn_step()],
        );
        let (result, _) = run_with_teardown(&flow, true).await;
        let result = result.expect("SHALL succeed");
        assert!(result.success, "a teardown warning SHALL NOT fail the flow");
        assert!(
            result.warnings.iter().any(|w| w.starts_with("Teardown:")),
            "teardown warnings SHALL be folded into the result: {:?}",
            result.warnings
        );
    }

    // ---------------------------------------------------------------
    // Launch-time permissions (apply_launch_permissions)
    // ---------------------------------------------------------------

    #[tokio::test]
    async fn a_flow_launches_its_app_by_the_bundle_id_for_the_devices_platform() {
        for (platform, want) in [
            (golem_devices::Platform::Ios, "com.example.app"),
            (golem_devices::Platform::Android, "com.example.app.android"),
        ] {
            let driver = MockPlatformDriver::new(empty_hierarchy());
            let mut flow = make_flow(vec![make_block(Some("a"), vec![make_success_step()])]);
            let mut app = app_with_permissions(None, &[]);
            app.bundle = Some(golem_parser::BundleId::PerPlatform {
                ios: Some("com.example.app".into()),
                android: Some("com.example.app.android".into()),
            });
            flow.flow.apps = vec![app];
            let device = device_info(platform, None);
            let tmp = std::env::temp_dir();
            let capture = crate::capture::CaptureConfig::default();
            let mut ctx = ExecutionContext {
                device: Some(&device),
                ..ExecutionContext::new(&tmp, &tmp, &capture, "test")
            };
            let result = execute_flow(
                &flow,
                &driver,
                &mut VariableStore::new(),
                None,
                10_000,
                &mut ctx,
                None,
            )
            .await
            .expect("flow");
            assert!(result.success, "{platform}");
            let launched: Vec<String> = driver
                .get_calls()
                .into_iter()
                .filter(|c| c.0 == "launch_app" || c.0 == "stop_app")
                .flat_map(|c| c.1)
                .collect();
            assert!(!launched.is_empty(), "{platform}: no launch");
            assert!(
                launched.iter().all(|b| b == want),
                "{platform} SHALL stop and launch {want}: {launched:?}"
            );
        }
    }

    fn app_with_permissions(
        bundle: Option<&str>,
        perms: &[(&str, &str)],
    ) -> golem_parser::AppConfig {
        golem_parser::AppConfig {
            name: "app".to_string(),
            bundle: bundle.map(Into::into),
            devices: Vec::new(),
            install_script: None,
            install_timeout_ms: None,
            install_env: None,
            profile: None,
            permissions: perms
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    #[tokio::test]
    async fn an_alert_up_after_the_app_reset_is_remembered_as_left_by_an_earlier_flow() {
        let mut root = hierarchy_with_text(&["Home"]);
        let mut alert = hierarchy_with_text(&["Open in \"Test\"?"]);
        alert.element_type = "Alert".to_string();
        alert.bounds = Bounds::new(50, 300, 275, 200);
        let mut open = alert.children[0].clone();
        open.element_type = "Button".to_string();
        open.text = Some("Open".to_string());
        alert.children.push(open);
        root.children.push(alert);
        let driver = MockPlatformDriver::new(root);
        let mut flow = make_flow(vec![make_block(Some("b"), vec![])]);
        flow.flow.apps = vec![app_with_permissions(Some("com.example"), &[])];
        let mut ctx = test_ctx(Path::new("."));
        execute_flow(
            &flow,
            &driver,
            &mut VariableStore::new(),
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow");
        assert_eq!(
            ctx.alert_at_start(),
            Some(vec!["Open in \"Test\"?".to_string()])
        );
    }

    #[tokio::test]
    async fn no_alert_after_the_app_reset_records_none() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["Home"]));
        let mut flow = make_flow(vec![make_block(Some("b"), vec![])]);
        flow.flow.apps = vec![app_with_permissions(Some("com.example"), &[])];
        let mut ctx = test_ctx(Path::new("."));
        execute_flow(
            &flow,
            &driver,
            &mut VariableStore::new(),
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow");
        assert_eq!(ctx.alert_at_start(), None);
    }

    // Each entry drives one driver.set_permission(bundle, permission, mode).
    #[tokio::test]
    async fn launch_permissions_apply_each_entry() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let app = app_with_permissions(
            Some("com.example"),
            &[("photos", "allow"), ("camera", "deny")],
        );
        apply_launch_permissions(&driver, &app, &test_ctx(Path::new(".")))
            .await
            .expect("SHALL apply permissions");
        let calls = driver.get_calls();
        assert!(
            calls
                .iter()
                .any(|c| c.0 == "set_permission" && c.1 == vec!["com.example", "photos", "allow"]),
            "photos=allow SHALL set_permission allow: {calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|c| c.0 == "set_permission" && c.1 == vec!["com.example", "camera", "deny"]),
            "camera=deny SHALL set_permission deny: {calls:?}"
        );
    }

    // No permissions → no driver calls.
    #[tokio::test]
    async fn launch_permissions_empty_is_noop() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let app = app_with_permissions(Some("com.example"), &[]);
        apply_launch_permissions(&driver, &app, &test_ctx(Path::new(".")))
            .await
            .expect("noop");
        assert!(driver.get_calls().iter().all(|c| c.0 != "set_permission"));
    }

    // Permissions without a bundle id error loudly. (Invalid *modes* are
    // rejected earlier, at flow-parse time — see golem_parser::permissions.)
    #[tokio::test]
    async fn launch_permissions_without_bundle_errors() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let no_bundle = app_with_permissions(None, &[("photos", "allow")]);
        assert!(
            apply_launch_permissions(&driver, &no_bundle, &test_ctx(Path::new(".")))
                .await
                .is_err()
        );
    }

    // A permission whose setting kills the companion (iOS notifications via
    // applesimutils) SHALL get it restarted once, before the app launches.
    #[tokio::test]
    async fn launch_permissions_restart_a_companion_they_kill() {
        let driver = MockPlatformDriver::new(empty_hierarchy());
        driver.set_permission_restarts_companion("notifications");
        let fake = FakeRecovery::new();
        let mut ctx = test_ctx(Path::new("."));
        ctx.recovery = Some(&fake);

        let camera_only = app_with_permissions(Some("com.example"), &[("camera", "ask")]);
        apply_launch_permissions(&driver, &camera_only, &ctx)
            .await
            .expect("SHALL apply");
        assert_eq!(
            fake.restart_count(),
            0,
            "camera SHALL not restart the companion"
        );

        let both = app_with_permissions(
            Some("com.example"),
            &[("notifications", "deny"), ("camera", "ask")],
        );
        apply_launch_permissions(&driver, &both, &ctx)
            .await
            .expect("SHALL apply");
        assert_eq!(fake.restart_count(), 1, "one restart after all entries");
    }

    // ---------------------------------------------------------------
    // Where clause: block skipped when device doesn't match
    // A flow reaches the browser through ordinary dispatch, and the browser is
    // gone once the flow is over. This is the whole point of the runner
    // integration: before it, `browse_*` steps existed but nothing could run
    // them from a `.test.toml`.
    //
    // Drives a real Chrome (nextest `live_` group); skipped where none exists.
    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn live_flow_runs_browse_steps_and_closes_the_browser() {
        if golem_browser::locate().is_err() {
            return;
        }
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let browse = |action: &str, param: (&str, &str), save_to: Option<&str>| Step {
            action: action.to_string(),
            params: HashMap::from([(
                param.0.to_string(),
                toml::Value::String(param.1.to_string()),
            )]),
            save_to: save_to.map(str::to_string),
            ..Default::default()
        };
        let navigate = browse(
            "browse_navigate",
            ("url", "data:text/html,<h1>Greetings</h1>"),
            None,
        );
        let read = browse("browse_read", ("selector", "h1"), Some("title"));

        let flow = make_flow(vec![make_block(Some("web"), vec![navigate, read])]);
        let mut vars = VariableStore::new();
        let tmp = std::env::temp_dir();
        let capture = crate::capture::CaptureConfig::default();
        let mut ctx = crate::context::test_ctx(&tmp);
        ctx.capture_config = &capture;

        let result = execute_flow_with_teardown(
            &flow, &driver, &mut vars, None, 5_000, &mut ctx, None, true,
        )
        .await
        .expect("the flow SHALL run");

        assert!(result.success, "the browser steps SHALL pass: {result:?}");
        assert_eq!(
            vars.get("title"),
            Some(&golem_vars::VarValue::string("Greetings")),
            "browse_read SHALL save through the normal variable store"
        );
        assert!(
            !ctx.browser.lock().await.is_active(),
            "the browser SHALL be closed once the flow ends"
        );
    }

    // ---------------------------------------------------------------
    #[tokio::test]
    async fn where_clause_skips_non_matching_block() {
        let driver = MockPlatformDriver::new(empty_hierarchy());

        let mut android_only = make_block(Some("android_only"), vec![make_success_step()]);
        android_only.r#where = Some(golem_parser::DeviceFilter {
            device_type: None,
            os: Some("android".to_string()),
            physical: None,
        });

        let flow = make_flow(vec![android_only]);
        let mut vars = VariableStore::new();
        let tmp = std::env::temp_dir();

        // Use an iOS device — the android-only block should be skipped.
        let ios_device = golem_devices::DeviceInfo {
            name: "iPhone 15".to_string(),
            udid: "test-udid".to_string(),
            platform: golem_devices::Platform::Ios,
            device_type: golem_devices::DeviceType::Phone,
            os_major: 17,
            os_version: "17.2".to_string(),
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

        let capture = crate::capture::CaptureConfig::default();
        let mut ctx = ExecutionContext {
            device: Some(&ios_device),
            ..ExecutionContext::new(&tmp, &tmp, &capture, "test")
        };

        let result = execute_flow(&flow, &driver, &mut vars, None, 10_000, &mut ctx, None)
            .await
            .expect("async operation SHALL succeed");

        assert!(result.success, "flow SHALL succeed when block is skipped");
        assert!(
            driver.get_calls().is_empty(),
            "no driver calls SHALL be made when the only block is skipped"
        );
    }

    // ---------------------------------------------------------------
    // Where clause: block executes when device matches
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn where_clause_executes_matching_block() {
        let driver = MockPlatformDriver::new(empty_hierarchy());

        let mut android_only = make_block(Some("android_only"), vec![make_success_step()]);
        android_only.r#where = Some(golem_parser::DeviceFilter {
            device_type: None,
            os: Some("android".to_string()),
            physical: None,
        });

        let flow = make_flow(vec![android_only]);
        let mut vars = VariableStore::new();
        let tmp = std::env::temp_dir();

        let android_device = golem_devices::DeviceInfo {
            name: "Pixel 8".to_string(),
            udid: "emulator-5554".to_string(),
            platform: golem_devices::Platform::Android,
            device_type: golem_devices::DeviceType::Phone,
            os_major: 14,
            os_version: "14".to_string(),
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

        let capture = crate::capture::CaptureConfig::default();
        let mut ctx = ExecutionContext {
            device: Some(&android_device),
            ..ExecutionContext::new(&tmp, &tmp, &capture, "test")
        };

        let result = execute_flow(&flow, &driver, &mut vars, None, 10_000, &mut ctx, None)
            .await
            .expect("async operation SHALL succeed");

        assert!(result.success, "flow SHALL succeed when block matches");
        assert!(
            !driver.get_calls().is_empty(),
            "driver SHALL be called when the block's where matches the device"
        );
    }

    // ---------------------------------------------------------------
    // Where clause: mixed blocks — only matching ones execute
    // ---------------------------------------------------------------
    #[tokio::test]
    async fn where_clause_mixed_blocks_only_matching_execute() {
        let driver = MockPlatformDriver::new(empty_hierarchy());

        let mut ios_block = make_block(Some("ios_only"), vec![make_success_step()]);
        ios_block.r#where = Some(golem_parser::DeviceFilter {
            device_type: None,
            os: Some("ios".to_string()),
            physical: None,
        });

        let mut android_block = make_block(Some("android_only"), vec![make_success_step()]);
        android_block.r#where = Some(golem_parser::DeviceFilter {
            device_type: None,
            os: Some("android".to_string()),
            physical: None,
        });

        let shared_block = make_block(Some("shared"), vec![make_success_step()]);

        let flow = make_flow(vec![ios_block, android_block, shared_block]);
        let mut vars = VariableStore::new();
        let tmp = std::env::temp_dir();

        let ios_device = golem_devices::DeviceInfo {
            name: "iPhone 15".to_string(),
            udid: "test-udid".to_string(),
            platform: golem_devices::Platform::Ios,
            device_type: golem_devices::DeviceType::Phone,
            os_major: 17,
            os_version: "17.2".to_string(),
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

        let capture = crate::capture::CaptureConfig::default();
        let mut ctx = ExecutionContext {
            device: Some(&ios_device),
            ..ExecutionContext::new(&tmp, &tmp, &capture, "test")
        };

        let result = execute_flow(&flow, &driver, &mut vars, None, 10_000, &mut ctx, None)
            .await
            .expect("async operation SHALL succeed");

        assert!(result.success);
        // iOS block + shared block = 2 screenshot calls; android block skipped
        let calls = driver.get_calls();
        assert_eq!(
            calls.len(),
            2,
            "only the ios and shared blocks SHALL execute (got {calls:?})"
        );
    }

    // ── perf: snapshot labeling ──────────────────────────────────────

    fn empty_block(name: Option<&str>) -> Block {
        Block {
            name: name.map(String::from),
            app: None,
            steps: vec![],
            next: None,
            branch: vec![],
            for_each: None,
            r#where: None,
            run_flow: None,
            max_iterations: None,
            vars: HashMap::new(),
            save_to: HashMap::new(),
            record: None,
        }
    }

    fn empty_step(action: &str) -> golem_parser::Step {
        golem_parser::Step {
            action: action.into(),
            ..Default::default()
        }
    }

    #[test]
    fn snapshot_label_named_block_no_app() {
        let block = empty_block(Some("login"));
        let label = build_snapshot_label(&block, 0, None, "iPhone_16", 0);
        assert_eq!(label, "login:iPhone_16:0");
    }

    #[test]
    fn snapshot_label_named_block_with_app() {
        let block = empty_block(Some("login"));
        let label = build_snapshot_label(&block, 0, Some("com.example.app"), "iPhone_16", 0);
        assert_eq!(label, "login:com.example.app:iPhone_16:0");
    }

    #[test]
    fn snapshot_label_unnamed_block() {
        let mut block = empty_block(None);
        let mut step = empty_step("tap");
        step.on_text = Some("Submit".into());
        block.steps.push(step);
        let label = build_snapshot_label(&block, 2, None, "Pixel_8", 1);
        assert_eq!(label, "block_2(tap:Submit):Pixel_8:1");
    }

    #[test]
    fn snapshot_label_unnamed_no_steps() {
        let block = empty_block(None);
        let label = build_snapshot_label(&block, 0, None, "device", 0);
        assert_eq!(label, "block_0(empty):device:0");
    }

    // ── perf: threshold evaluation ───────────────────────────────────

    #[test]
    fn threshold_warn_on_memory() {
        let snapshot = PerfSnapshot {
            label: "test:dev:0".into(),
            memory_mb: Some(250.0),
            cpu_percent: None,
            threads: None,
            file_descriptors: None,
            disk_mb: None,
            net_rx_kb: None,
            net_tx_kb: None,
            launch_ms: None,
            timestamp: "0".into(),
        };
        let opts = FlowOptions {
            perf_memory_warn_mb: Some(200.0),
            ..Default::default()
        };
        match evaluate_thresholds(&snapshot, Some(&opts)) {
            ThresholdResult::Warn(msg) => assert!(msg.contains("250.0"), "SHALL mention value"),
            other => panic!(
                "expected Warn, got {}",
                match other {
                    ThresholdResult::Ok => "Ok",
                    ThresholdResult::Error(_) => "Error",
                    _ => "?",
                }
            ),
        }
    }

    #[test]
    fn threshold_error_on_memory() {
        let snapshot = PerfSnapshot {
            label: "test:dev:0".into(),
            memory_mb: Some(600.0),
            cpu_percent: None,
            threads: None,
            file_descriptors: None,
            disk_mb: None,
            net_rx_kb: None,
            net_tx_kb: None,
            launch_ms: None,
            timestamp: "0".into(),
        };
        let opts = FlowOptions {
            perf_memory_warn_mb: Some(200.0),
            perf_memory_error_mb: Some(500.0),
            ..Default::default()
        };
        match evaluate_thresholds(&snapshot, Some(&opts)) {
            ThresholdResult::Error(msg) => assert!(msg.contains("error threshold")),
            _ => panic!("expected Error"),
        }
    }

    #[test]
    fn threshold_ok_when_below() {
        let snapshot = PerfSnapshot {
            label: "test:dev:0".into(),
            memory_mb: Some(100.0),
            cpu_percent: Some(50.0),
            threads: Some(30),
            file_descriptors: Some(50),
            disk_mb: None,
            net_rx_kb: None,
            net_tx_kb: None,
            launch_ms: None,
            timestamp: "0".into(),
        };
        let opts = FlowOptions {
            perf_memory_warn_mb: Some(200.0),
            perf_cpu_warn_percent: Some(80.0),
            perf_threads_warn: Some(100),
            perf_fd_warn: Some(200),
            ..Default::default()
        };
        assert!(matches!(
            evaluate_thresholds(&snapshot, Some(&opts)),
            ThresholdResult::Ok
        ));
    }

    #[test]
    fn threshold_ok_with_no_options() {
        let snapshot = PerfSnapshot {
            label: "test:dev:0".into(),
            memory_mb: Some(9999.0),
            cpu_percent: None,
            threads: None,
            file_descriptors: None,
            disk_mb: None,
            net_rx_kb: None,
            net_tx_kb: None,
            launch_ms: None,
            timestamp: "0".into(),
        };
        assert!(matches!(
            evaluate_thresholds(&snapshot, None),
            ThresholdResult::Ok
        ));
    }

    // ── perf: _perf variable writing ─────────────────────────────────

    #[test]
    fn write_perf_var_creates_object_with_dot_paths() {
        let snapshot = PerfSnapshot {
            label: "login:dev:0".into(),
            memory_mb: Some(142.5),
            cpu_percent: Some(23.1),
            threads: Some(42),
            file_descriptors: Some(87),
            disk_mb: Some(24.1),
            net_rx_kb: Some(156.0),
            net_tx_kb: Some(32.0),
            launch_ms: Some(1240),
            timestamp: "12345".into(),
        };
        let mut vars = VariableStore::new();
        write_perf_var(&mut vars, &snapshot);

        let val = vars.get("_perf").expect("_perf SHALL exist");
        assert_eq!(
            val.get_path("memory_mb").and_then(|v| v.as_str()),
            Some("142.5")
        );
        assert_eq!(
            val.get_path("cpu_percent").and_then(|v| v.as_str()),
            Some("23.1")
        );
        assert_eq!(val.get_path("threads").and_then(|v| v.as_str()), Some("42"));
        assert_eq!(
            val.get_path("launch_ms").and_then(|v| v.as_str()),
            Some("1240")
        );
        assert_eq!(
            val.get_path("label").and_then(|v| v.as_str()),
            Some("login:dev:0")
        );
    }

    // ── step_target: label construction ──────────────────────────────

    // 1. A bare step (no selectors/input/options) yields an empty label.
    #[test]
    fn step_target_empty_for_bare_step() {
        let step = empty_step("screenshot");
        assert_eq!(
            step_target(&step),
            "",
            "bare step SHALL produce empty label"
        );
    }

    // 2. Each direct selector field is rendered with its own key=value.
    #[test]
    fn step_target_renders_direct_selectors_in_order() {
        let mut step = empty_step("tap");
        step.on_text = Some("Submit".into());
        step.on_accessibility_label = Some("submit-btn".into());
        step.on_below = Some("Header".into());
        step.on_right_of = Some("Icon".into());
        step.app = Some("myapp".into());
        assert_eq!(
            step_target(&step),
            "on_text=\"Submit\" on_accessibility_label=\"submit-btn\" on_below=\"Header\" on_right_of=\"Icon\" app=\"myapp\"",
            "fields SHALL render in definition order with quoted values"
        );
    }

    // 3. The `on` SelectorGroup contributes text and accessibility_label parts.
    #[test]
    fn step_target_renders_on_group_fields() {
        let mut step = empty_step("tap");
        step.on = Some(golem_parser::SelectorGroup {
            text: Some("Next".into()),
            accessibility_label: Some("next-aria".into()),
            ..Default::default()
        });
        assert_eq!(
            step_target(&step),
            "text=\"Next\" accessibility_label=\"next-aria\"",
            "on group SHALL contribute text and accessibility_label parts"
        );
    }

    // 4. Input is truncated to 20 chars, counting characters not bytes
    //    (a multibyte char at the boundary SHALL not panic or split).
    #[test]
    fn step_target_truncates_input_by_chars() {
        let mut step = empty_step("type");
        // 25 multibyte characters; only the first 20 SHALL be shown.
        step.input = Some("あ".repeat(25));
        let label = step_target(&step);
        assert_eq!(
            label,
            format!("input=\"{}\"", "あ".repeat(20)),
            "input SHALL be truncated to 20 chars without splitting a multibyte char"
        );
    }

    // 5. auto_scroll=Some(false) SHALL NOT emit a token; only Some(true) does.
    #[test]
    fn step_target_auto_scroll_only_when_true() {
        let mut step = empty_step("tap");
        step.on_text = Some("X".into());
        step.auto_scroll = Some(false);
        assert_eq!(
            step_target(&step),
            "on_text=\"X\"",
            "auto_scroll=false SHALL NOT add a token"
        );
        step.auto_scroll = Some(true);
        assert_eq!(
            step_target(&step),
            "on_text=\"X\" auto_scroll",
            "auto_scroll=true SHALL add the bare token"
        );
    }

    // 6. timeout renders as timeout=<n>.
    #[test]
    fn step_target_renders_timeout() {
        let mut step = empty_step("tap");
        step.on_text = Some("X".into());
        step.timeout = Some(1500);
        assert_eq!(step_target(&step), "on_text=\"X\" timeout=1500");
    }

    // ── build_snapshot: field copying ────────────────────────────────

    // 7. build_snapshot copies every raw metric and attaches the
    //    supplied label / launch_ms / timestamp verbatim.
    #[test]
    fn build_snapshot_copies_raw_and_metadata() {
        let raw = RawPerfData {
            memory_mb: Some(101.5),
            cpu_percent: Some(12.0),
            threads: Some(11),
            file_descriptors: Some(22),
            disk_mb: Some(33.0),
            net_rx_kb: Some(44.0),
            net_tx_kb: Some(55.0),
        };
        let snap = build_snapshot(&raw, "lbl:dev:0".into(), Some(900), "ts-1".into());
        assert_eq!(snap.label, "lbl:dev:0");
        assert_eq!(snap.memory_mb, Some(101.5));
        assert_eq!(snap.cpu_percent, Some(12.0));
        assert_eq!(snap.threads, Some(11));
        assert_eq!(snap.file_descriptors, Some(22));
        assert_eq!(snap.disk_mb, Some(33.0));
        assert_eq!(snap.net_rx_kb, Some(44.0));
        assert_eq!(snap.net_tx_kb, Some(55.0));
        assert_eq!(snap.launch_ms, Some(900), "launch_ms SHALL pass through");
        assert_eq!(snap.timestamp, "ts-1", "timestamp SHALL pass through");
    }

    // ── evaluate_thresholds: per-metric branches ─────────────────────

    fn snapshot_with(
        memory: Option<f64>,
        cpu: Option<f64>,
        threads: Option<u32>,
        fds: Option<u32>,
    ) -> PerfSnapshot {
        PerfSnapshot {
            label: "t:dev:0".into(),
            memory_mb: memory,
            cpu_percent: cpu,
            threads,
            file_descriptors: fds,
            disk_mb: None,
            net_rx_kb: None,
            net_tx_kb: None,
            launch_ms: None,
            timestamp: "0".into(),
        }
    }

    // 8. CPU over the error threshold yields an Error.
    #[test]
    fn threshold_error_on_cpu() {
        let snap = snapshot_with(None, Some(95.0), None, None);
        let opts = FlowOptions {
            perf_cpu_error_percent: Some(90.0),
            ..Default::default()
        };
        match evaluate_thresholds(&snap, Some(&opts)) {
            ThresholdResult::Error(msg) => assert!(msg.contains("CPU"), "SHALL mention CPU: {msg}"),
            _ => panic!("expected Error for CPU over error threshold"),
        }
    }

    // 9. Threads over the error threshold yields an Error.
    #[test]
    fn threshold_error_on_threads() {
        let snap = snapshot_with(None, None, Some(500), None);
        let opts = FlowOptions {
            perf_threads_error: Some(256),
            ..Default::default()
        };
        match evaluate_thresholds(&snap, Some(&opts)) {
            ThresholdResult::Error(msg) => {
                assert!(msg.contains("threads"), "SHALL mention threads: {msg}")
            }
            _ => panic!("expected Error for threads over error threshold"),
        }
    }

    // 10. File descriptors over the error threshold yields an Error.
    #[test]
    fn threshold_error_on_fds() {
        let snap = snapshot_with(None, None, None, Some(1024));
        let opts = FlowOptions {
            perf_fd_error: Some(512),
            ..Default::default()
        };
        match evaluate_thresholds(&snap, Some(&opts)) {
            ThresholdResult::Error(msg) => assert!(msg.contains("FDs"), "SHALL mention FDs: {msg}"),
            _ => panic!("expected Error for FDs over error threshold"),
        }
    }

    // 11. CPU over the warn threshold (and under/absent error) yields a Warn.
    #[test]
    fn threshold_warn_on_cpu() {
        let snap = snapshot_with(None, Some(85.0), None, None);
        let opts = FlowOptions {
            perf_cpu_warn_percent: Some(80.0),
            ..Default::default()
        };
        match evaluate_thresholds(&snap, Some(&opts)) {
            ThresholdResult::Warn(msg) => {
                assert!(msg.contains("warning"), "SHALL mention warning: {msg}")
            }
            _ => panic!("expected Warn for CPU over warn threshold"),
        }
    }

    // 12. Threads over the warn threshold yields a Warn.
    #[test]
    fn threshold_warn_on_threads() {
        let snap = snapshot_with(None, None, Some(150), None);
        let opts = FlowOptions {
            perf_threads_warn: Some(100),
            ..Default::default()
        };
        match evaluate_thresholds(&snap, Some(&opts)) {
            ThresholdResult::Warn(msg) => {
                assert!(msg.contains("threads"), "SHALL mention threads: {msg}")
            }
            _ => panic!("expected Warn for threads over warn threshold"),
        }
    }

    // 13. File descriptors over the warn threshold yields a Warn.
    #[test]
    fn threshold_warn_on_fds() {
        let snap = snapshot_with(None, None, None, Some(300));
        let opts = FlowOptions {
            perf_fd_warn: Some(200),
            ..Default::default()
        };
        match evaluate_thresholds(&snap, Some(&opts)) {
            ThresholdResult::Warn(msg) => assert!(msg.contains("FDs"), "SHALL mention FDs: {msg}"),
            _ => panic!("expected Warn for FDs over warn threshold"),
        }
    }

    // 14. Error thresholds are checked before warn thresholds: when a
    //     metric trips both, the result SHALL be the Error variant.
    #[test]
    fn threshold_error_takes_precedence_over_warn() {
        let snap = snapshot_with(None, Some(95.0), None, None);
        let opts = FlowOptions {
            perf_cpu_warn_percent: Some(80.0),
            perf_cpu_error_percent: Some(90.0),
            ..Default::default()
        };
        match evaluate_thresholds(&snap, Some(&opts)) {
            ThresholdResult::Error(msg) => {
                assert!(msg.contains("error threshold"), "SHALL be error: {msg}")
            }
            _ => panic!("error SHALL win over warn when both trip"),
        }
    }

    // 15. A metric exactly equal to its threshold does NOT trip (strict >).
    #[test]
    fn threshold_equal_is_not_over() {
        let snap = snapshot_with(Some(200.0), None, None, None);
        let opts = FlowOptions {
            perf_memory_warn_mb: Some(200.0),
            ..Default::default()
        };
        assert!(
            matches!(evaluate_thresholds(&snap, Some(&opts)), ThresholdResult::Ok),
            "value equal to threshold SHALL NOT trip (comparison is strict >)"
        );
    }

    // 16. A metric value present but the matching limit unset is ignored.
    #[test]
    fn threshold_ok_when_limit_unset() {
        let snap = snapshot_with(Some(9999.0), Some(99.0), Some(9999), Some(9999));
        let opts = FlowOptions::default();
        assert!(
            matches!(evaluate_thresholds(&snap, Some(&opts)), ThresholdResult::Ok),
            "no configured limits SHALL never trip a threshold"
        );
    }

    // ── write_perf_var: None metrics render as empty strings ─────────

    // 17. A snapshot whose numeric metrics are all None writes empty
    //     strings for those keys (never absent, never "0").
    #[test]
    fn write_perf_var_none_metrics_become_empty_strings() {
        let snapshot = PerfSnapshot {
            label: "lbl".into(),
            memory_mb: None,
            cpu_percent: None,
            threads: None,
            file_descriptors: None,
            disk_mb: None,
            net_rx_kb: None,
            net_tx_kb: None,
            launch_ms: None,
            timestamp: "ts".into(),
        };
        let mut vars = VariableStore::new();
        write_perf_var(&mut vars, &snapshot);
        let val = vars.get("_perf").expect("_perf SHALL exist");
        for key in [
            "memory_mb",
            "cpu_percent",
            "threads",
            "file_descriptors",
            "disk_mb",
            "net_rx_kb",
            "net_tx_kb",
            "launch_ms",
        ] {
            assert_eq!(
                val.get_path(key).and_then(|v| v.as_str()),
                Some(""),
                "None metric '{key}' SHALL render as an empty string"
            );
        }
        assert_eq!(
            val.get_path("label").and_then(|v| v.as_str()),
            Some("lbl"),
            "label SHALL still be written"
        );
    }

    // ── parse_duration: numeric boundaries ───────────────────────────

    // 18. Zero values for the second/millisecond units parse to a zero
    //     Duration rather than being rejected as falsy/empty. (Minute and
    //     hour multiplication are already covered by parse_duration_formats
    //     via 5m/2h, so they are not re-asserted here.)
    #[test]
    fn parse_duration_zero_and_multiplied_units() {
        assert_eq!(parse_duration("0s"), Some(Duration::from_secs(0)));
        assert_eq!(parse_duration("0ms"), Some(Duration::from_millis(0)));
    }

    // ── Perf-collection path (item #24) ──────────────────────────────
    //
    // The block-boundary perf capture in `execute_flow` (the
    // `if perf_enabled { if let Some(collector) = ctx.perf_collector`
    // arm) is unreachable from `test_ctx`, which wires `perf_collector:
    // None`. `TestHarness` injects a `PerfCollectorSet::from_raw`
    // (caller-supplied `RawPerfData`, no device I/O) plus a capturing
    // emitter, letting these tests drive the real capture pipeline
    // deterministically.

    // 19. With a collector wired in and perf enabled (default), a block
    //     boundary SHALL capture one snapshot per executed block from the
    //     injected raw data — no real device touched.
    #[tokio::test]
    async fn perf_snapshot_captured_from_injected_raw() {
        let tmp = tempfile::tempdir().expect("SHALL create temp dir");
        let raw = RawPerfData {
            memory_mb: Some(123.5),
            cpu_percent: Some(8.0),
            threads: Some(11),
            ..RawPerfData::default()
        };
        let harness =
            crate::context::TestHarness::new(tmp.path(), &[("com.example.app".to_string(), raw)]);
        let mut ctx = harness.ctx();
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        // 19a. Two blocks SHALL each contribute a boundary snapshot.
        let flow = make_flow(vec![
            make_block(Some("first"), vec![make_success_step()]),
            make_block(Some("second"), vec![make_success_step()]),
        ]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL not error");

        assert!(result.success, "flow SHALL succeed");
        assert_eq!(
            result.perf_snapshots.len(),
            2,
            "one snapshot SHALL be captured per executed block"
        );
        // 19b. The injected raw data SHALL flow through into the snapshot.
        let snap = &result.perf_snapshots[0];
        assert_eq!(
            snap.memory_mb,
            Some(123.5),
            "injected memory SHALL appear in the captured snapshot"
        );
        assert_eq!(snap.cpu_percent, Some(8.0));
        assert_eq!(snap.threads, Some(11));
        // 19c. The snapshot label SHALL carry the collector's active bundle.
        assert!(
            snap.label.contains("com.example.app"),
            "snapshot label SHALL name the active bundle: {}",
            snap.label
        );
        // 19d. The capture SHALL publish the metrics into the `_perf` var.
        let perf_var = vars.get("_perf").expect("_perf var SHALL be written");
        assert_eq!(
            perf_var.get_path("memory_mb").and_then(|v| v.as_str()),
            Some("123.5"),
            "_perf.memory_mb SHALL reflect the injected reading"
        );
    }

    #[tokio::test]
    async fn a_failed_steps_event_names_the_files_its_capture_wrote() {
        let tmp = tempfile::tempdir().expect("SHALL create temp dir");
        let mut harness =
            crate::context::TestHarness::new(tmp.path(), &[]).capture_failures_to(tmp.path());
        let mut ctx = harness.ctx();
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let flow = make_flow(vec![make_block(
            Some("main"),
            vec![make_success_step(), make_failing_step()],
        )]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL not error");
        assert!(!result.success);
        drop(ctx);

        let mut finished = Vec::new();
        while let Some(event) = harness.try_recv() {
            if let golem_events::EventKind::StepFinished {
                outcome,
                screenshot_path,
                tree_path,
                ..
            } = event.kind
            {
                finished.push((outcome, screenshot_path, tree_path));
            }
        }
        let [(golem_events::StepOutcome::Success, None, None), (golem_events::StepOutcome::Failed { .. }, Some(shot), Some(tree))] =
            finished.as_slice()
        else {
            panic!("a passing then a failed step with both paths: {finished:?}");
        };
        assert!(shot.ends_with("_error.png"), "{shot}");
        assert!(tree.ends_with("_error_tree.json"), "{tree}");
        assert!(std::path::Path::new(shot).is_file(), "{shot} SHALL exist");
        assert!(std::path::Path::new(tree).is_file(), "{tree} SHALL exist");
    }

    // 20. An injected reading above a configured error threshold SHALL
    //     fail the flow with a perf reason — exercising the
    //     `ThresholdResult::Error` arm of the capture path.
    #[tokio::test]
    async fn perf_error_threshold_fails_flow() {
        let tmp = tempfile::tempdir().expect("SHALL create temp dir");
        let raw = RawPerfData {
            memory_mb: Some(500.0),
            ..RawPerfData::default()
        };
        let harness =
            crate::context::TestHarness::new(tmp.path(), &[("com.example.app".to_string(), raw)]);
        let mut ctx = harness.ctx();
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let options = FlowOptions {
            perf_memory_error_mb: Some(256.0),
            ..FlowOptions::default()
        };
        let flow = make_flow_with_options(
            vec![make_block(Some("heavy"), vec![make_success_step()])],
            options,
        );

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL return Ok(FlowResult), not Err");

        assert!(
            !result.success,
            "breaching the error threshold SHALL fail the flow"
        );
        let reason = result
            .failed_reason
            .expect("a perf error SHALL set a failure reason");
        assert!(
            reason.contains("memory") && reason.contains("error threshold"),
            "failure reason SHALL describe the perf error: {reason}"
        );
    }

    // 21. With perf explicitly disabled, the collector SHALL NOT be
    //     consulted: no snapshots are produced even though one is wired in.
    #[tokio::test]
    async fn perf_disabled_skips_collection() {
        let tmp = tempfile::tempdir().expect("SHALL create temp dir");
        let raw = RawPerfData {
            memory_mb: Some(999.0),
            ..RawPerfData::default()
        };
        let harness =
            crate::context::TestHarness::new(tmp.path(), &[("com.example.app".to_string(), raw)]);
        let mut ctx = harness.ctx();
        let driver = MockPlatformDriver::new(empty_hierarchy());
        let mut vars = VariableStore::new();
        let options = FlowOptions {
            perf: Some(false),
            ..FlowOptions::default()
        };
        let flow = make_flow_with_options(
            vec![make_block(Some("only"), vec![make_success_step()])],
            options,
        );

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL not error");

        assert!(result.success, "flow SHALL succeed");
        assert!(
            result.perf_snapshots.is_empty(),
            "perf=false SHALL skip capture entirely"
        );
        assert!(
            vars.get("_perf").is_none(),
            "disabled perf SHALL not write the _perf var"
        );
    }

    // ── step-level companion recovery state machine ─────────────────
    //
    // Drives execute_flow with a witnessing driver + a fake recovery hook,
    // injecting coded companion-death errors on specific driver calls to
    // exercise each state-machine branch (deem-done / fail-D507 / retry /
    // give-up-D506) and the zero-progress budget.

    use crate::recovery::{CompanionRecovery, MAX_COMPANION_RESTARTS};
    use async_trait::async_trait;
    use golem_events::FailureCode;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A `CompanionRecovery` that just counts restarts (and always "succeeds").
    /// The mocks fail on call *indices*, so the retry after a restart naturally
    /// hits a non-failing call — no need to mutate the driver here.
    struct FakeRecovery {
        restarts: AtomicU32,
    }

    impl FakeRecovery {
        fn new() -> Self {
            Self {
                restarts: AtomicU32::new(0),
            }
        }
        fn restart_count(&self) -> u32 {
            self.restarts.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl CompanionRecovery for FakeRecovery {
        async fn restart_and_reconnect(&self) -> anyhow::Result<()> {
            self.restarts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn tap_step(text: &str) -> Step {
        Step {
            action: "tap".to_string(),
            on_text: Some(text.to_string()),
            ..Default::default()
        }
    }

    fn type_step(target: &str, input: &str) -> Step {
        Step {
            action: "type".to_string(),
            on_text: Some(target.to_string()),
            input: Some(input.to_string()),
            ..Default::default()
        }
    }

    fn count_calls(driver: &MockPlatformDriver, method: &str) -> usize {
        driver.get_calls().iter().filter(|c| c.0 == method).count()
    }

    // NotCommitted death (clean connect-refused on the mutation): restart, then
    // retry the whole step on a fresh budget — the retry succeeds.
    #[tokio::test]
    async fn recovery_not_committed_death_retries_then_succeeds() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["OK"]));
        driver.set_error_on_calls(
            "tap",
            FailureCode::DeviceCompanionUnreachable,
            "connection refused",
            &[1],
        );
        let fake = FakeRecovery::new();
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        ctx.recovery = Some(&fake);
        let flow = make_flow(vec![make_block(Some("b"), vec![tap_step("OK")])]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL not hard-error");

        assert!(
            result.success,
            "a not-committed death SHALL recover and the retry SHALL pass: {:?}",
            result.failed_reason
        );
        assert_eq!(
            fake.restart_count(),
            1,
            "exactly one restart SHALL happen for a single recoverable death"
        );
        assert_eq!(
            count_calls(&driver, "tap"),
            2,
            "the step SHALL be retried once (2 taps: the dead one + the recovered one)"
        );
    }

    // A `type` step whose intermediate FOCUS-CHECK read dies after the focus-tap
    // committed but BEFORE `type_text` ran: the focus-tap is navigation, not the
    // step's commit, so the death SHALL NOT deem-done (that would mark the field
    // "typed" while it is empty — a false pass). It retries, and `type_text`
    // eventually runs. (Enshrines the corrected Bug-2 behavior; the pre-fix code
    // wrongly deemed this done via the last-mutation-wins witness.)
    #[tokio::test]
    async fn recovery_type_intermediate_read_death_retries_and_types() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["Email"]));
        // type: get_hierarchy #1 = resolve (Ok) → tap focus (committed, but a
        // non-terminal navigation mutation) → get_hierarchy #2 = post-tap focus
        // check → dies. `type_text` has NOT run yet.
        driver.set_error_on_calls(
            "get_hierarchy",
            FailureCode::DeviceCompanionUnreachable,
            "connection refused",
            &[2],
        );
        let fake = FakeRecovery::new();
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        ctx.recovery = Some(&fake);
        let flow = make_flow(vec![make_block(
            Some("b"),
            vec![type_step("Email", "hello")],
        )]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL not hard-error");

        assert!(
            result.success,
            "the death on the focus-check SHALL recover via retry, not fail: {:?}",
            result.failed_reason
        );
        assert_eq!(
            fake.restart_count(),
            1,
            "exactly one restart precedes the (successful) retry"
        );
        assert_eq!(
            count_calls(&driver, "type_text"),
            1,
            "type_text SHALL eventually run on the retry — a focus-tap-only death \
             must NEVER be silently deemed a successful type"
        );
    }

    // The legitimate DeemDone: a plain `tap` whose terminal mutation committed,
    // then the companion died during the out-of-band POST-SETTLE read. Re-tapping
    // would double the action, so the committed step is deemed done (not retried,
    // not failed) — and the companion is restarted for the next step.
    #[tokio::test]
    async fn recovery_committed_tap_death_in_post_settle_deems_done() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["OK"]));
        // tap step: get_hierarchy #1 (pre-tap keyboard check) → #2 (resolve) →
        // tap (Committed, terminal) → post-settle get_hierarchy #3 → dies.
        driver.set_error_on_calls(
            "get_hierarchy",
            FailureCode::DeviceCompanionUnreachable,
            "connection refused",
            &[3],
        );
        let fake = FakeRecovery::new();
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        ctx.recovery = Some(&fake);
        let flow = make_flow(vec![make_block(Some("b"), vec![tap_step("OK")])]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL not hard-error");

        assert!(
            result.success,
            "a committed tap + post-settle death SHALL be deemed done: {:?}",
            result.failed_reason
        );
        assert_eq!(
            fake.restart_count(),
            1,
            "the companion SHALL be restarted so the next step meets a live one"
        );
        assert_eq!(
            count_calls(&driver, "tap"),
            1,
            "deem-done SHALL NOT re-execute the committed tap (re-tapping doubles it)"
        );
    }

    // iOS: the companion taps "Allow" on a permission prompt, then stalls and
    // dies on the next tree read. The answer landed, so the step is done; a
    // retry would wait for an alert that is gone and time out.
    #[tokio::test]
    async fn recovery_an_alert_answered_before_a_death_is_done() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["Home"]));
        driver.set_system_alert(golem_driver::SystemAlertAnswer::Tapped("Allow".into()));
        let first_read = first_read_after_answer().await;
        driver.set_error_on_calls(
            "get_hierarchy",
            FailureCode::DeviceCompanionWedged,
            "wedged",
            &[first_read, first_read + 1, first_read + 2],
        );
        let fake = FakeRecovery::new();
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        ctx.recovery = Some(&fake);
        let step = Step {
            action: "accept_alert".to_string(),
            ..Default::default()
        };
        let flow = make_flow(vec![make_block(Some("b"), vec![step])]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL not hard-error");

        assert!(result.success, "{:?}", result.failed_reason);
        assert_eq!(fake.restart_count(), 1);
        assert_eq!(count_calls(&driver, "accept_system_alert"), 1);
    }

    /// The number of the first `get_hierarchy` call after `accept_alert`
    /// gets its answer, in a clean run of the same flow.
    async fn first_read_after_answer() -> u32 {
        let probe = MockPlatformDriver::new(hierarchy_with_text(&["Home"]));
        probe.set_system_alert(golem_driver::SystemAlertAnswer::Tapped("Allow".into()));
        let step = Step {
            action: "accept_alert".to_string(),
            ..Default::default()
        };
        let flow = make_flow(vec![make_block(Some("b"), vec![step])]);
        let mut ctx = test_ctx(Path::new("."));
        let _ = execute_flow(
            &flow,
            &probe,
            &mut VariableStore::new(),
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await;
        probe
            .get_calls()
            .iter()
            .take_while(|c| c.0 != "accept_system_alert")
            .filter(|c| c.0 == "get_hierarchy")
            .count() as u32
            + 1
    }

    // double_tap (Bug 2 mirror): the second tap dies with a clean connect-refused
    // (NotCommitted) — the double-tap did not complete, so the step retries.
    // type_text-style false-pass cannot occur because both taps go through the
    // terminal `tap` method and DeemDone only fires once BOTH have committed.
    #[tokio::test]
    async fn recovery_double_tap_second_tap_death_retries() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["OK"]));
        // tap sequence: #1 ok (first tap) → #2 dies (second tap, NotCommitted) →
        // retry: #3, #4 ok.
        driver.set_error_on_calls(
            "tap",
            FailureCode::DeviceCompanionUnreachable,
            "connection refused",
            &[2],
        );
        let fake = FakeRecovery::new();
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        ctx.recovery = Some(&fake);
        let mut dt = tap_step("OK");
        dt.action = "double_tap".to_string();
        let flow = make_flow(vec![make_block(Some("b"), vec![dt])]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL not hard-error");

        assert!(
            result.success,
            "a not-committed second-tap death SHALL retry the double_tap: {:?}",
            result.failed_reason
        );
        assert_eq!(
            fake.restart_count(),
            1,
            "exactly one restart precedes the retry"
        );
        assert_eq!(
            count_calls(&driver, "tap"),
            4,
            "double_tap retries wholesale (2 taps that died + 2 on the recovered retry)"
        );
    }

    // Bug 1: a step with `if_fail = "warn"` and a companion death SHALL still go
    // through recovery (restart + retry) — NOT be silently demoted to a Warning
    // before recovery can see the raw death. (add_media's accept_alert uses
    // if_fail=ignore, so this bypass was directly in the shipping path.)
    #[tokio::test]
    async fn recovery_if_fail_warn_does_not_bypass_recovery() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["OK"]));
        driver.set_error_on_calls(
            "tap",
            FailureCode::DeviceCompanionUnreachable,
            "connection refused",
            &[1],
        );
        let fake = FakeRecovery::new();
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        ctx.recovery = Some(&fake);
        let mut step = tap_step("OK");
        step.if_fail = Some("warn".to_string());
        let flow = make_flow(vec![make_block(Some("b"), vec![step])]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL not hard-error");

        assert!(
            result.success,
            "if_fail=warn SHALL NOT short-circuit recovery: the retry passes: {:?}",
            result.failed_reason
        );
        assert_eq!(
            fake.restart_count(),
            1,
            "recovery SHALL fire (restart) instead of demoting the death to a Warning"
        );
        assert_eq!(
            count_calls(&driver, "tap"),
            2,
            "the step SHALL be retried (2 taps), not demoted to a Warning after 1"
        );
    }

    /// Run `step` on a companion that dies on each try. A tap runs in a
    /// flow with an app; a launch in one without, since a flow's start
    /// launches its apps.
    async fn run_dying(step: Step, running: Option<bool>) -> (FlowResult, u32) {
        run_dying_with(step, running, None).await
    }

    async fn run_dying_with(
        step: Step,
        running: Option<bool>,
        companion_alive: Option<bool>,
    ) -> (FlowResult, u32) {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["OK"]));
        driver.set_companion_alive(companion_alive);
        let launch = step.action == "launch";
        driver.set_error_coded(
            if launch { "launch_app" } else { "tap" },
            FailureCode::DeviceCompanionUnreachable,
            "connection refused",
        );
        driver.set_app_running(running);
        let fake = FakeRecovery::new();
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        ctx.recovery = Some(&fake);
        let mut flow = make_flow(vec![make_block(Some("b"), vec![step])]);
        if !launch {
            flow.flow.apps =
                vec![toml::from_str("name = \"app\"\nbundle = \"fail.golem.test\"").expect("app")];
        }
        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL not hard-error");
        (result, fake.restart_count())
    }

    fn launch_step() -> Step {
        Step {
            action: "launch".to_string(),
            app: Some("fail.golem.test".to_string()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_launch_whose_app_exited_fails_with_a504_and_no_restart() {
        let (result, restarts) = run_dying(launch_step(), Some(false)).await;
        assert_eq!(result.failed_code, Some(FailureCode::AppExited));
        let reason = result.failed_reason.unwrap_or_default();
        assert!(
            reason.contains("fail.golem.test") && reason.contains("app_logs"),
            "{reason}"
        );
        assert_eq!(
            restarts, 0,
            "a crashed app SHALL not cost companion restarts"
        );
    }

    // The app is not running because the dead companion never launched it:
    // a companion death, recovered like any other, not EA504 (#468).
    #[tokio::test]
    async fn a_launch_with_a_dead_companion_recovers_and_does_not_blame_the_app() {
        let (result, restarts) = run_dying_with(launch_step(), Some(false), Some(false)).await;
        assert_ne!(result.failed_code, Some(FailureCode::AppExited));
        assert_eq!(
            result.failed_code,
            Some(FailureCode::DeviceCompanionUnrecoverable)
        );
        assert_eq!(
            restarts, MAX_COMPANION_RESTARTS,
            "SHALL restart the companion"
        );
    }

    // A live companion and an app that is gone: the app crashed.
    #[tokio::test]
    async fn a_launch_with_a_live_companion_and_no_app_is_a504() {
        let (result, restarts) = run_dying_with(launch_step(), Some(false), Some(true)).await;
        assert_eq!(result.failed_code, Some(FailureCode::AppExited));
        assert_eq!(restarts, 0);
    }

    #[tokio::test]
    async fn a_launch_whose_app_runs_recovers_the_companion_as_before() {
        for running in [Some(true), None] {
            let (result, restarts) = run_dying(launch_step(), running).await;
            assert_eq!(
                result.failed_code,
                Some(FailureCode::DeviceCompanionUnrecoverable),
                "{running:?}"
            );
            assert_eq!(restarts, MAX_COMPANION_RESTARTS, "{running:?}");
        }
    }

    #[tokio::test]
    async fn another_step_blames_an_exited_app_once_the_restarts_are_spent() {
        let (result, restarts) = run_dying(tap_step("OK"), Some(false)).await;
        assert_eq!(result.failed_code, Some(FailureCode::AppExited));
        assert_eq!(restarts, MAX_COMPANION_RESTARTS);
    }

    // Bug 1: `if_fail = "ignore"` MUST NOT suppress the device-fatal D506
    // give-up. A companion that keeps dying across the restart budget fails the
    // flow with D506 regardless of if_fail.
    #[tokio::test]
    async fn recovery_if_fail_ignore_does_not_suppress_d506() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["OK"]));
        driver.set_error_coded(
            "tap",
            FailureCode::DeviceCompanionUnreachable,
            "connection refused",
        );
        let fake = FakeRecovery::new();
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        ctx.recovery = Some(&fake);
        let mut step = tap_step("OK");
        step.if_fail = Some("ignore".to_string());
        let flow = make_flow(vec![make_block(Some("b"), vec![step])]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL not hard-error");

        assert!(
            !result.success,
            "D506 (device-fatal) SHALL NOT be suppressed by if_fail=ignore"
        );
        assert_eq!(
            result.failed_code,
            Some(FailureCode::DeviceCompanionUnrecoverable),
            "an unrecoverable companion SHALL surface D506 even under if_fail=ignore"
        );
        assert_eq!(
            fake.restart_count(),
            MAX_COMPANION_RESTARTS,
            "the full restart budget SHALL be spent before D506"
        );
    }

    // Ambiguous death (mid-exchange drop, D507, on the mutation): fail the step
    // with D507 — never retry, never deem-done — but restart so teardown/if_fail
    // meet a live companion.
    #[tokio::test]
    async fn recovery_ambiguous_death_fails_with_d507() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["OK"]));
        driver.set_error_on_calls(
            "tap",
            FailureCode::DeviceCompanionDropped,
            "connection closed before message completed",
            &[1],
        );
        let fake = FakeRecovery::new();
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        ctx.recovery = Some(&fake);
        let flow = make_flow(vec![make_block(Some("b"), vec![tap_step("OK")])]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL not hard-error");

        assert!(!result.success, "an ambiguous death SHALL fail the step");
        assert_eq!(
            result.failed_code,
            Some(FailureCode::DeviceCompanionDropped),
            "an ambiguous death SHALL surface as D507, never EF408 or D506"
        );
        assert_eq!(
            fake.restart_count(),
            1,
            "the companion SHALL still be restarted (alive for teardown / next flow)"
        );
        assert_eq!(
            count_calls(&driver, "tap"),
            1,
            "an ambiguous step SHALL NOT be retried (the landing is unknowable)"
        );
    }

    // A companion that keeps dying with no progress: after exactly
    // MAX_COMPANION_RESTARTS restarts, give up with D506 — never EF408.
    #[tokio::test]
    async fn recovery_persistent_death_gives_up_with_d506() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["OK"]));
        driver.set_error_coded(
            "tap",
            FailureCode::DeviceCompanionUnreachable,
            "connection refused",
        );
        let fake = FakeRecovery::new();
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        ctx.recovery = Some(&fake);
        let flow = make_flow(vec![make_block(Some("b"), vec![tap_step("OK")])]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL not hard-error");

        assert!(
            !result.success,
            "an unrecoverable companion SHALL fail the flow"
        );
        assert_eq!(
            result.failed_code,
            Some(FailureCode::DeviceCompanionUnrecoverable),
            "persistent death SHALL give up with D506, never EF408"
        );
        assert_eq!(
            fake.restart_count(),
            MAX_COMPANION_RESTARTS,
            "exactly {MAX_COMPANION_RESTARTS} zero-progress restarts SHALL precede D506"
        );
    }

    // A step that succeeds between restarts resets the zero-progress budget:
    // two steps that each die twice-then-recover total four restarts without
    // ever tripping the (3-restart) D506 give-up.
    #[tokio::test]
    async fn recovery_success_between_restarts_resets_the_budget() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["OK"]));
        // tap call sequence across two steps: 1,2 fail (step 1) → 3 ok;
        // 4,5 fail (step 2) → 6 ok. Without a reset, step 2's first death would
        // be the 3rd cumulative restart → D506.
        driver.set_error_on_calls(
            "tap",
            FailureCode::DeviceCompanionUnreachable,
            "connection refused",
            &[1, 2, 4, 5],
        );
        let fake = FakeRecovery::new();
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new("."));
        ctx.recovery = Some(&fake);
        let flow = make_flow(vec![make_block(
            Some("b"),
            vec![tap_step("OK"), tap_step("OK")],
        )]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL not hard-error");

        assert!(
            result.success,
            "a success between restarts SHALL reset the budget so the flow completes: {:?}",
            result.failed_reason
        );
        assert_eq!(
            fake.restart_count(),
            4,
            "each step restarts twice (4 total); the reset keeps each under the 3-restart cap"
        );
    }

    // A recovery restart emits the verbose-only CompanionRestarted breadcrumb
    // carrying the attempt/max and the measured reconnect duration.
    #[tokio::test]
    async fn recovery_restart_emits_companion_restarted_substep() {
        use crate::context::TestHarness;
        use golem_events::{EventKind, SubstepEvent};

        let driver = MockPlatformDriver::new(hierarchy_with_text(&["OK"]));
        driver.set_error_on_calls(
            "tap",
            FailureCode::DeviceCompanionUnreachable,
            "connection refused",
            &[1],
        );
        let fake = FakeRecovery::new();
        let mut harness = TestHarness::new(Path::new("."), &[]);
        let mut vars = VariableStore::new();
        let flow = make_flow(vec![make_block(Some("b"), vec![tap_step("OK")])]);
        {
            let mut ctx = harness.ctx();
            ctx.recovery = Some(&fake);
            let result = execute_flow(
                &flow,
                &driver,
                &mut vars,
                None,
                DEFAULT_TIMEOUT,
                &mut ctx,
                None,
            )
            .await
            .expect("execute_flow SHALL not hard-error");
            assert!(result.success, "the retried step SHALL pass");
        }

        let mut restarts = Vec::new();
        while let Some(ev) = harness.try_recv() {
            if let EventKind::Substep(SubstepEvent::CompanionRestarted { attempt, max, .. }) =
                ev.kind
            {
                restarts.push((attempt, max));
            }
        }
        assert_eq!(
            restarts,
            vec![(1u32, MAX_COMPANION_RESTARTS)],
            "a single restart SHALL emit exactly one CompanionRestarted breadcrumb as 1/{MAX_COMPANION_RESTARTS}"
        );
    }

    /// Run one `tap OK` step whose first tree read times out (D503), with the
    /// companion freeing up or not. Returns the restarts, the busy waits, and
    /// whether the flow passed.
    async fn tap_after_a_wedge(frees_up: Option<bool>) -> (u32, Vec<u64>, bool) {
        use crate::context::TestHarness;
        use golem_events::{EventKind, SubstepEvent};
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["OK"]));
        driver.set_error_on_calls(
            "get_hierarchy",
            FailureCode::DeviceCompanionWedged,
            "timed out",
            &[1],
        );
        driver.set_frees_up(frees_up);
        let fake = FakeRecovery::new();
        let mut harness = TestHarness::new(Path::new("."), &[]);
        let flow = make_flow(vec![make_block(Some("b"), vec![tap_step("OK")])]);
        let passed = {
            let mut ctx = harness.ctx();
            ctx.recovery = Some(&fake);
            execute_flow(
                &flow,
                &driver,
                &mut VariableStore::new(),
                None,
                DEFAULT_TIMEOUT,
                &mut ctx,
                None,
            )
            .await
            .expect("execute_flow")
            .success
        };
        let mut waits = Vec::new();
        while let Some(ev) = harness.try_recv() {
            if let EventKind::Substep(SubstepEvent::CompanionBusy { waited_ms }) = ev.kind {
                waits.push(waited_ms);
            }
        }
        (fake.restart_count(), waits, passed)
    }

    #[test]
    fn a_failure_after_a_rerun_says_the_step_ran_again() {
        let timeout = golem_events::coded(
            FailureCode::FlowStepTimeout,
            anyhow::anyhow!("Step timed out after 10000ms"),
        );
        let e = after_reruns(timeout, 1);
        assert_eq!(
            e.to_string(),
            "Step timed out after 10000ms; the step ran 2 times because golem's companion stopped answering, and each run has its own timeout"
        );
        assert_eq!(
            golem_events::extract_code(&e),
            Some(FailureCode::FlowStepTimeout)
        );
        let plain = after_reruns(anyhow::anyhow!("x"), 0);
        assert_eq!(plain.to_string(), "x");
        let mismatch = golem_events::coded(
            FailureCode::FlowAssertionMismatch,
            anyhow::anyhow!("expected 3, got 2"),
        );
        assert_eq!(
            after_reruns(mismatch, 1).to_string(),
            "expected 3, got 2",
            "a failure other than a timeout SHALL NOT mention timeouts"
        );
    }

    #[tokio::test]
    async fn a_wedged_companion_that_frees_up_is_not_restarted() {
        let (restarts, waits, passed) = tap_after_a_wedge(Some(true)).await;
        assert!(passed);
        assert_eq!(restarts, 0);
        assert_eq!(waits.len(), 1, "the wait SHALL show in the step's substeps");
    }

    #[tokio::test]
    async fn a_wedged_companion_that_stays_stuck_is_restarted() {
        let (restarts, waits, passed) = tap_after_a_wedge(Some(false)).await;
        assert!(passed);
        assert_eq!(restarts, 1);
        assert!(waits.is_empty());
    }

    // A step timeout too short for a slow companion: one rerun, then a
    // timeout, not "companion kept dying" (ED506).
    #[tokio::test]
    async fn a_companion_that_keeps_stalling_is_a_step_timeout() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["OK"]));
        driver.set_error_coded("get_hierarchy", FailureCode::DeviceCompanionWedged, "slow");
        driver.set_frees_up(Some(true));
        let fake = FakeRecovery::new();
        let mut ctx = test_ctx(Path::new("."));
        ctx.recovery = Some(&fake);
        let flow = make_flow(vec![make_block(Some("b"), vec![tap_step("OK")])]);
        let result = execute_flow(
            &flow,
            &driver,
            &mut VariableStore::new(),
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow");
        assert!(!result.success);
        assert_eq!(result.failed_code, Some(FailureCode::FlowStepTimeout));
        assert!(
            result
                .failed_reason
                .as_deref()
                .is_some_and(|r| r.contains("answered more slowly than that twice")),
            "{:?}",
            result.failed_reason
        );
        assert_eq!(fake.restart_count(), 0);
    }

    // A screen the companion's own limit cuts off every time: the message
    // SHALL NOT send the reader to the step's timeout, which does not change
    // that limit.
    #[tokio::test]
    async fn a_read_the_companion_always_gives_up_on_does_not_blame_the_timeout() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["OK"]));
        driver.set_error_coded(
            "get_hierarchy",
            FailureCode::DeviceCompanionWedged,
            &format!("{}: hierarchy", golem_driver::common::COMPANION_WATCHDOG),
        );
        driver.set_frees_up(Some(true));
        let fake = FakeRecovery::new();
        let mut ctx = test_ctx(Path::new("."));
        ctx.recovery = Some(&fake);
        let flow = make_flow(vec![make_block(Some("b"), vec![tap_step("OK")])]);
        let result = execute_flow(
            &flow,
            &driver,
            &mut VariableStore::new(),
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow");
        assert!(!result.success);
        assert_eq!(result.failed_code, Some(FailureCode::DeviceCompanionWedged));
        let reason = result.failed_reason.unwrap_or_default();
        assert!(
            reason.contains("the step's timeout does not change"),
            "{reason}"
        );
        assert!(!reason.contains("Raise the step's timeout"), "{reason}");
        assert_eq!(fake.restart_count(), 0);
    }

    // A read that already waited for a companion that stayed busy SHALL
    // restart it without waiting a second time.
    #[tokio::test]
    async fn a_read_that_waited_in_vain_restarts_without_a_second_wait() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["OK"]));
        driver.set_error_on_calls(
            "get_hierarchy",
            FailureCode::DeviceCompanionWedged,
            &format!("{}: hierarchy", golem_driver::common::COMPANION_WATCHDOG),
            &[1],
        );
        driver.set_frees_up(Some(false));
        let fake = FakeRecovery::new();
        let mut ctx = test_ctx(Path::new("."));
        ctx.recovery = Some(&fake);
        let flow = make_flow(vec![make_block(Some("b"), vec![tap_step("OK")])]);
        let result = execute_flow(
            &flow,
            &driver,
            &mut VariableStore::new(),
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow");
        assert!(result.success, "{:?}", result.failed_reason);
        assert_eq!(fake.restart_count(), 1);
        assert_eq!(count_calls(&driver, "wait_until_free"), 1);
    }

    #[tokio::test]
    async fn a_dead_companion_is_restarted_without_waiting() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["OK"]));
        driver.set_error_on_calls(
            "get_hierarchy",
            FailureCode::DeviceCompanionUnreachable,
            "connection refused",
            &[1],
        );
        driver.set_frees_up(Some(true));
        let fake = FakeRecovery::new();
        let mut ctx = test_ctx(Path::new("."));
        ctx.recovery = Some(&fake);
        let flow = make_flow(vec![make_block(Some("b"), vec![tap_step("OK")])]);
        let result = execute_flow(
            &flow,
            &driver,
            &mut VariableStore::new(),
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow");
        assert!(result.success);
        assert_eq!(fake.restart_count(), 1);
        assert_eq!(count_calls(&driver, "wait_until_free"), 0);
    }

    // Without a recovery hook, a companion death fails the step as before — the
    // witness/state-machine is inert (regression guard for the None path).
    #[tokio::test]
    async fn recovery_absent_hook_leaves_death_as_step_failure() {
        let driver = MockPlatformDriver::new(hierarchy_with_text(&["OK"]));
        driver.set_error_coded(
            "tap",
            FailureCode::DeviceCompanionUnreachable,
            "connection refused",
        );
        let mut vars = VariableStore::new();
        let mut ctx = test_ctx(Path::new(".")); // recovery: None
        let flow = make_flow(vec![make_block(Some("b"), vec![tap_step("OK")])]);

        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            None,
            DEFAULT_TIMEOUT,
            &mut ctx,
            None,
        )
        .await
        .expect("execute_flow SHALL not hard-error");

        assert!(!result.success);
        assert_eq!(
            result.failed_code,
            Some(FailureCode::DeviceCompanionUnreachable),
            "without a recovery hook the death SHALL surface untouched (D505), no retry"
        );
        assert_eq!(
            count_calls(&driver, "tap"),
            1,
            "no recovery hook SHALL mean no retry"
        );
    }

    #[tokio::test]
    async fn start_at_skips_the_steps_before_it_in_its_block() {
        let fail = |msg: &str| {
            let mut f = crate::actions::test_helpers::make_step("fail");
            f.params
                .insert("message".into(), toml::Value::String(msg.into()));
            f
        };
        let flow = make_flow(vec![
            make_block(Some("one"), vec![fail("ran a block before the start")]),
            make_block(
                Some("two"),
                vec![
                    fail("ran a step before the start"),
                    crate::actions::test_helpers::make_step("hide_keyboard"),
                ],
            ),
        ]);
        let driver = MockPlatformDriver::new(golem_element::Element {
            element_type: "View".into(),
            text: None,
            accessibility_label: None,
            accessibility_id: None,
            placeholder: None,
            enabled: true,
            checked: false,
            clickable: false,
            focused: false,
            bounds: golem_element::Bounds::new(0, 0, 100, 100),
            visible_bounds: None,
            hit_points: vec![],
            drawing_order: None,
            children: vec![],
        });
        let mut vars = VariableStore::new();
        let tmp = std::env::temp_dir();
        let capture = crate::capture::CaptureConfig {
            screenshot_on_failure: false,
            ..Default::default()
        };
        let mut ctx = ExecutionContext {
            start_at: Some(crate::context::StopAt::parse("two:2").expect("parse")),
            ..ExecutionContext::new(&tmp, &tmp, &capture, "test")
        };
        let result = execute_flow(
            &flow,
            &driver,
            &mut vars,
            Some("two"),
            10_000,
            &mut ctx,
            None,
        )
        .await
        .expect("flow");
        assert!(result.success, "{:?}", result.failed_reason);
        assert!(ctx.start_at.is_none(), "the start SHALL apply once");
    }

    /// The driver's screenshot calls and the live frames of a flow of two
    /// blocks, two steps then one, with a tab showing it or not.
    async fn live_run(live: Option<bool>) -> (usize, Vec<u64>) {
        let step = || crate::actions::test_helpers::make_step("hide_keyboard");
        let flow = make_flow(vec![
            make_block(Some("one"), vec![step(), step()]),
            make_block(Some("two"), vec![step()]),
        ]);
        let driver = MockPlatformDriver::new(golem_element::Element {
            element_type: "View".into(),
            text: None,
            accessibility_label: None,
            accessibility_id: None,
            placeholder: None,
            enabled: true,
            checked: false,
            clickable: false,
            focused: false,
            bounds: golem_element::Bounds::new(0, 0, 100, 200),
            visible_bounds: None,
            hit_points: vec![],
            drawing_order: None,
            children: vec![],
        });
        let tmp = tempfile::tempdir().expect("tempdir");
        let capture = crate::capture::CaptureConfig {
            screenshot_on_failure: false,
            output_dir: tmp.path().to_path_buf(),
            flow_name: "f".into(),
            device_name: "d".into(),
            live: live.map(|watched| {
                crate::capture::LiveFrames::new(std::sync::Arc::new(move || watched))
            }),
            ..Default::default()
        };
        let (sender, subs) = golem_events::channel::event_channel();
        let mut rx = subs.subscribe();
        let emitter =
            golem_events::emitter::DeviceEmitter::new(sender, golem_events::DeviceId("d".into()));
        let mut vars = VariableStore::new();
        let mut ctx = ExecutionContext {
            emitter: Some(&emitter),
            ..ExecutionContext::new(tmp.path(), tmp.path(), &capture, "test")
        };
        let result = execute_flow(&flow, &driver, &mut vars, None, 10_000, &mut ctx, None)
            .await
            .expect("flow");
        assert!(result.success, "{:?}", result.failed_reason);
        let mut frames = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let golem_events::EventKind::LiveFrame {
                after_step,
                screenshot_path,
                screen,
            } = event.kind
            {
                assert!(std::path::Path::new(&screenshot_path).exists());
                assert_eq!(screen.map(|s| s.height), Some(200));
                frames.push(after_step);
            }
        }
        let shots = driver
            .get_calls()
            .iter()
            .filter(|c| c.0 == "screenshot")
            .count();
        (shots, frames)
    }

    #[tokio::test]
    async fn an_unwatched_run_takes_no_more_screenshots_than_one_without_the_viewer() {
        let (off, _) = live_run(None).await;
        let (unwatched, frames) = live_run(Some(false)).await;
        assert_eq!(unwatched, off);
        assert_eq!(off, 0, "a passing flow SHALL take no screenshot of its own");
        assert!(frames.is_empty());
    }

    #[tokio::test]
    async fn a_watched_run_takes_a_frame_a_second_and_one_at_each_blocks_end() {
        let (shots, frames) = live_run(Some(true)).await;
        // The start's frame, then steps 1 and 2 within its second: the
        // block's end takes the frame they were owed. Step 3 comes within the
        // second of that, and its block's end takes it.
        assert_eq!(frames, [0, 2, 3]);
        assert_eq!(shots, 3, "each frame SHALL be one screenshot");
    }

    #[tokio::test]
    async fn stop_at_stops_before_the_named_step_the_first_time() {
        let mut fail = crate::actions::test_helpers::make_step("fail");
        fail.params.insert(
            "message".into(),
            toml::Value::String("ran past the stop".into()),
        );
        let flow = make_flow(vec![
            make_block(
                Some("one"),
                vec![crate::actions::test_helpers::make_step("hide_keyboard")],
            ),
            make_block(
                Some("two"),
                vec![
                    crate::actions::test_helpers::make_step("hide_keyboard"),
                    fail,
                ],
            ),
        ]);
        let driver = MockPlatformDriver::new(golem_element::Element {
            element_type: "View".into(),
            text: None,
            accessibility_label: None,
            accessibility_id: None,
            placeholder: None,
            enabled: true,
            checked: false,
            clickable: false,
            focused: false,
            bounds: golem_element::Bounds::new(0, 0, 100, 100),
            visible_bounds: None,
            hit_points: vec![],
            drawing_order: None,
            children: vec![],
        });
        let mut vars = VariableStore::new();
        let tmp = std::env::temp_dir();
        let capture = crate::capture::CaptureConfig {
            screenshot_on_failure: false,
            ..Default::default()
        };
        let mut ctx = ExecutionContext {
            stop_at: Some(crate::context::StopAt::parse("two:2").expect("parse")),
            ..ExecutionContext::new(&tmp, &tmp, &capture, "test")
        };
        let result = execute_flow(&flow, &driver, &mut vars, None, 10_000, &mut ctx, None)
            .await
            .expect("flow");
        assert!(
            result.success,
            "the flow SHALL stop before the failing step"
        );
        assert_eq!(
            ctx.stopped_at.as_ref().map(ToString::to_string).as_deref(),
            Some("two:2")
        );
        assert!(ctx.stop_at.is_none(), "the stop SHALL fire once");
        assert_eq!(ctx.global_step_index, 2, "two steps SHALL have run");
    }

    #[test]
    fn stop_at_parses_a_block_and_an_optional_step() {
        use crate::context::StopAt;
        assert_eq!(
            StopAt::parse("login").expect("block"),
            StopAt {
                block: "login".into(),
                step: 1
            }
        );
        assert_eq!(
            StopAt::parse("login:3").expect("step"),
            StopAt {
                block: "login".into(),
                step: 3
            }
        );
        assert!(StopAt::parse("login:0").is_err());
        assert!(StopAt::parse(":2").is_err());
        assert!(StopAt::parse("login:x").is_err());
    }
}
