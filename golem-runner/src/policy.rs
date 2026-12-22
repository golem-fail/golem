#[cfg(test)]
use std::future::Future;
use std::time::Duration;

use anyhow::Result;
use golem_driver::PlatformDriver;
use golem_events::{clean_msg, coded, extract_code, FailureCode};
use golem_parser::Step;
use golem_vars::VariableStore;

use crate::actions::execute_action;
use crate::capture::capture_failure_screenshot;
use crate::context::ExecutionContext;

/// Result of executing a step with policy
#[derive(Debug, PartialEq, Eq)]
pub enum StepOutcome {
    /// Step completed successfully (possibly after retries)
    Success,
    /// if_fail = "warn": step failed but execution continues
    Warning { message: String, code: FailureCode },
    /// if_fail = "ignore": step failed, execution continues and the flow's
    /// verdict is unaffected. Carries the swallowed failure anyway — `ignore`
    /// means it does not COUNT, not that the reader must guess what happened.
    Ignored { message: String, code: FailureCode },
}

/// Default retry delay in milliseconds
const DEFAULT_RETRY_DELAY_MS: u64 = 1_000;

/// Default base timeout in milliseconds (5 seconds).
pub const DEFAULT_BASE_TIMEOUT_MS: u64 = 5_000;

/// Ceiling for an auto-computed step timeout (3 hours). Only applies to the
/// `base_timeout_ms * action_multiplier` path — an explicit `step.timeout`
/// is honored verbatim, however large.
const MAX_AUTO_TIMEOUT_MS: u64 = 10_800_000;

/// Compute the effective timeout for a step.
///
/// Priority:
/// 1. `step.timeout` (explicit per-step override) — always wins.
/// 2. `base_timeout_ms * action_multiplier`, raised to cover any intrinsic
///    gesture duration (+ 2s settle buffer).
///
/// The `base_timeout_ms` comes from `[flow.options] step_timeout` or the
/// default 5000ms.
pub fn effective_timeout(step: &Step, base_timeout_ms: u64) -> u64 {
    if let Some(t) = step.timeout {
        return t;
    }

    let multiplied = base_timeout_ms.saturating_mul(action_multiplier(step));

    // If the step has an intrinsic duration (gesture, long_press, rotate),
    // ensure timeout covers it plus 2s for settle.
    let intrinsic = intrinsic_duration_ms(step);
    let computed = if intrinsic > 0 {
        multiplied.max(intrinsic.saturating_add(2_000))
    } else {
        multiplied
    };

    // Cap the auto-computed timeout at a sane ceiling so a pathological
    // multiplier/intrinsic can't park a step on the deadline for days.
    computed.min(MAX_AUTO_TIMEOUT_MS)
}

/// Under `--dev`, a `launch` without an explicit timeout gets the flow-start
/// launch budget: it may wait on the bundler serving a bundle, as the launch
/// at flow start does.
fn dev_launch_timeout(step: &Step, timeout_ms: u64, base_timeout_ms: u64, dev: bool) -> u64 {
    if !dev || step.action != "launch" || step.timeout.is_some() {
        return timeout_ms;
    }
    let lifecycle =
        crate::executor::lifecycle_timeout_ms(base_timeout_ms, true).min(MAX_AUTO_TIMEOUT_MS);
    timeout_ms.max(lifecycle)
}

/// Whether a `launch` step's `permissions` table sets `permission`.
fn sets_permission(step: &Step, permission: &str) -> bool {
    step.params
        .get("permissions")
        .and_then(|v| v.as_table())
        .is_some_and(|t| t.contains_key(permission))
}

/// Per-action timeout multiplier applied to the base timeout.
fn action_multiplier(step: &Step) -> u64 {
    // `within = { ... }` on a scrolling step (either action="scroll"
    // or any step with auto_scroll=true) means the engine runs in
    // two phases: a page-level scroll to bring the container into
    // view, then an inner-scrollable scroll to find the target.
    // Each phase needs its own slice of the budget — auto-locate
    // alone can eat 10-15s on slower devices, leaving the inner
    // phase starved. Add 4x (=20s on the 5s base) when both apply.
    let within_bump = if step.within.is_some() { 4 } else { 0 };

    // auto_scroll forces 8x minimum regardless of action.
    // Per-iteration cost on slow devices under multi-flow load is
    // dominated by hierarchy fetch + settle (~5-7s each), so the
    // previous 30s (6x) budget allowed only 3-5 iterations — not
    // enough to reach a target ~2-3 viewports down. 8x = 40s gives
    // 1-2 more iterations on slow paths without overpaying on fast ones.
    if step.auto_scroll == Some(true) {
        return 8 + within_bump;
    }

    match step.action.as_str() {
        // 1x — instant actions and capture-only steps that don't go
        // through the element resolver / settle path.
        "screenshot" | "add_media" | "fail" | "load_fixture" | "push_notification" | "log"
        | "clear_data" | "press" | "set_dark_mode" | "set_location" | "hide_keyboard" => 1,

        // 2x — interactions that include element resolution + post-action
        // settle (the first tap after a fresh app launch on iOS 26 spends
        // multiple seconds on WebKit Inspector enrichment + tree
        // stabilisation; a 1x = 5s budget consistently underflows).
        "tap" | "double_tap" | "backspace" | "clear_text" | "long_press" | "swipe" | "pinch"
        | "gesture" | "rotate" | "type" | "assert_visible" | "assert_not_visible"
        | "assert_alert" | "assert_no_alert" | "accept_alert" | "dismiss_alert" | "read" => 2,

        // 5x — app lifecycle. Stop is fast (~1-2s) but its post-settle
        // animation can drag, leaving the next launch racing against a
        // not-fully-quiesced emulator. Cold launch itself can take
        // 10-15s on slower API 36 Android emulators. The previous 3x
        // = 15s budget left no headroom when a slow stop was followed
        // by a slow launch in the same flow (observed in
        // app_lifecycle.test on Pixel 7a: app loaded ~25s after stop,
        // but step timed out at 15s).
        // Setting notifications restarts the iOS companion (12-15 s) inside
        // the launch step. Android needs no restart, but only waits longer.
        "launch" if sets_permission(step, "notifications") => 11,
        "launch" | "stop" => 5,

        // 4x — external scripts (unknown duration)
        "bash" | "run" => 4,

        // 8x — scroll (the within_bump above bumps to 12x when a
        // container is set), network I/O.
        "scroll" => 8 + within_bump,
        "get_http" | "post_http" | "put_http" | "patch_http" | "delete_http" | "open_link"
        | "create_inbox" => 6,

        // 48x — email polling (240s at 5s base)
        "await_email" => 48,

        // Unknown actions get 2x as safe default
        _ => 2,
    }
}

/// Intrinsic duration of a gesture step (ms).
///
/// Returns 0 for non-gesture actions. Used to ensure the timeout
/// covers the gesture itself plus settle time.
/// Room for `type`'s second try at focusing its field: the missed tap and
/// focus check, the keyboard retract (up to 2 s), and the second tap. A
/// ceiling on waiting, so a first tap that takes focus costs nothing.
const TYPE_FOCUS_RETRY_MS: u64 = 6_000;

/// Field length `clear_text` budgets for, absent a count on the step.
const CLEAR_TEXT_BUDGET_CHARS: u64 = 64;

fn intrinsic_duration_ms(step: &Step) -> u64 {
    match step.action.as_str() {
        "long_press" => step
            .params
            .get("duration")
            .and_then(|v| v.as_integer())
            .map(|d| d.max(0) as u64)
            .unwrap_or(1_000),
        "swipe" => {
            // 3+ point swipe uses duration param; 2-point is instant
            let point_count = step.points.len()
                + step.start.as_ref().map_or(0, |_| 1)
                + step.end.as_ref().map_or(0, |_| 1);
            if point_count >= 3 {
                step.duration.unwrap_or(300)
            } else {
                0
            }
        }
        "gesture" => {
            // Both iOS and Android companions treat the finger `duration`
            // as the TOTAL time for the whole path, not per-segment — so
            // the intrinsic is just the duration (like swipe).
            step.duration.unwrap_or(300)
        }
        "rotate" => {
            if let Some(degrees) = step.rotation {
                let velocity = step.velocity.unwrap_or(180.0);
                let path_ms = (degrees.abs() / velocity) * 1000.0;
                // Two-finger rotate dispatches ~1 interpolation point per
                // 10°. Each point is two sync injectInputEvent calls;
                // under load these run ~50ms each, so budget 100ms per
                // step for injection overhead.
                let steps = (degrees.abs() / 10.0).ceil().max(3.0);
                let inject_ms = steps * 100.0;
                (path_ms + inject_ms) as u64
            } else {
                0
            }
        }
        "type" => {
            // ~500ms per character. iOS WebView routes keys via JS bridge,
            // Android emulators on API 36 + IME autocorrect add per-key
            // delay. For a 20-char email the 2x base = 10s alone
            // underflows (observed mid-paste timeouts leaving partial
            // text); per-char dominance kicks in around 17 chars.
            let char_count = step.input.as_deref().map_or(0, str::len);
            let retry = if step.has_element_selector() {
                TYPE_FOCUS_RETRY_MS
            } else {
                0
            };
            (char_count as u64) * 500 + retry
        }
        "backspace" => {
            let count = step
                .params
                .get("count")
                .and_then(|v| v.as_integer())
                .map(|n| n.max(0) as u64)
                .unwrap_or(1);
            count * 500
        }
        "clear_text" => {
            // Same 500ms/char as `backspace`, but the count comes from the
            // field at run time, so it can't be read off the step. 64 chars
            // covers the inputs a flow realistically clears (names, emails,
            // search terms) and costs nothing when the field is shorter —
            // this is a ceiling on waiting, not a delay. Add a pass of
            // hierarchy fetches on top: the handler measures before every
            // round of deletes.
            CLEAR_TEXT_BUDGET_CHARS * 500 + 3 * 1_000
        }
        _ => 0,
    }
}

/// Does the post-action settle wait apply to this action?
///
/// Mutating actions (tap, type, swipe, etc.) need the UI to stop
/// reacting before the next step starts asserting / finding /
/// interacting. Read-only actions (assert_*, read, screenshot)
/// don't. The settle wall-clock runs *outside* the next step's
/// timeout — that way a user-set `timeout = 5000` on an assert
/// reflects "find this within 5s" rather than "find this within
/// 5s minus whatever the previous tap's UI is still doing."
fn needs_post_settle(step: &Step) -> bool {
    // `auto_scroll` may have scrolled the UI to bring the target on screen —
    // that's an interaction, so settle and cache the tree at the final scroll
    // position (otherwise a later read / the block-end a11y audit reuses a tree
    // from before the scroll). Cheap no-op when nothing scrolled (the target was
    // already visible) — `wait_for_settle` returns fast on a stable UI.
    if step.auto_scroll == Some(true) {
        return true;
    }
    matches!(
        step.action.as_str(),
        "tap"
            | "double_tap"
            | "type"
            | "backspace"
            | "clear_text"
            | "long_press"
            | "swipe"
            | "scroll"
            | "hide_keyboard"
            | "pinch"
            | "rotate"
            | "gesture"
            | "press"
            | "launch"
            | "stop"
            | "accept_alert"
            | "dismiss_alert"
            | "set_dark_mode"
            | "set_location"
            | "open_link"
    )
}

/// After the step's timeout: when its decisive mutation is still waiting on
/// the companion, keep waiting for that answer (up to `cap_ms`), so golem
/// doesn't itself make the mutation's outcome unknown. `None` when nothing
/// was in flight, or the action still hadn't finished once it answered.
async fn finish_in_flight<F: std::future::Future + Unpin>(
    witness: &crate::recovery::WitnessDriver<'_>,
    action: &mut F,
    cap_ms: u64,
) -> Option<F::Output> {
    let cap = tokio::time::sleep(Duration::from_millis(cap_ms));
    tokio::pin!(cap);
    while witness.in_flight() {
        tokio::select! {
            out = &mut *action => return Some(out),
            _ = &mut cap => return None,
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
    }
    None
}

/// Execute a step with if_fail, timeout, and retry policies applied.
///
/// This wraps [`execute_action`] with:
/// - **timeout**: cancels the step if it exceeds the configured duration
/// - **retry**: retries the step up to N times on failure
/// - **if_fail**: controls what happens when all attempts fail
pub async fn execute_step_with_policy(
    step: &Step,
    driver: &dyn PlatformDriver,
    vars: &mut VariableStore,
    base_timeout_ms: u64,
    ctx: &ExecutionContext<'_>,
    apps: &[golem_parser::AppConfig],
) -> Result<StepOutcome> {
    let outcome = run_with_policy(step, driver, vars, base_timeout_ms, ctx, apps).await;
    // Tag a secret before the step's report goes out, so the report is
    // masked too.
    let missing = crate::secrets::register_step(step, vars);
    match outcome {
        Ok(StepOutcome::Success) if !missing.is_empty() => Ok(StepOutcome::Warning {
            message: format!(
                "secret names {}, which the value saved in {:?} does not have; the value under the real path is not masked",
                missing.join(", "),
                step.save_to.as_deref().unwrap_or_default()
            ),
            code: FailureCode::ParseSecretPath,
        }),
        other => other,
    }
}

/// The companion request budget for the look a timed-out step takes to say
/// why it missed.
const LAST_LOOK_REQUEST_TIMEOUT: Duration = Duration::from_secs(4);

async fn run_with_policy(
    step: &Step,
    driver: &dyn PlatformDriver,
    vars: &mut VariableStore,
    base_timeout_ms: u64,
    ctx: &ExecutionContext<'_>,
    apps: &[golem_parser::AppConfig],
) -> Result<StepOutcome> {
    let timeout_ms = dev_launch_timeout(
        step,
        effective_timeout(step, base_timeout_ms),
        base_timeout_ms,
        ctx.dev.is_some(),
    );
    let max_retries = step.retry.unwrap_or(0);
    let retry_delay_ms = step.retry_delay.unwrap_or(DEFAULT_RETRY_DELAY_MS);
    let if_fail = step.if_fail.as_deref().unwrap_or("error");
    let step_started = std::time::SystemTime::now();

    // Sub the outer step deadline back into the companion HTTP client so
    // a wedged companion fails fast at the connection layer (clean
    // network error) instead of cascading the full step budget into
    // every later request. 500ms headroom lets reqwest fire before
    // the outer `tokio::time::timeout` cancels.
    let request_timeout_ms = timeout_ms.saturating_sub(500).max(1_000);
    driver.set_request_timeout(Duration::from_millis(request_timeout_ms));

    let mut last_error: Option<anyhow::Error> = None;

    // Tracks the step's own decisive mutation, so the timeout never cuts off
    // a tap the companion is still answering, and a retry never repeats one
    // that may have landed.
    let witness = crate::recovery::WitnessDriver::new(driver);
    witness.set_terminal(crate::recovery::terminal_mutation(&step.action));

    for attempt in 0..=max_retries {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(retry_delay_ms)).await;
        }
        let attempt_started = tokio::time::Instant::now();
        ctx.resolved
            .store(false, std::sync::atomic::Ordering::Relaxed);
        witness.reset();

        let action = execute_action(step, &witness, vars, ctx, apps);
        tokio::pin!(action);
        let outcome =
            match tokio::time::timeout(Duration::from_millis(timeout_ms), &mut action).await {
                Ok(r) => Ok(r),
                Err(elapsed) => finish_in_flight(&witness, &mut action, request_timeout_ms)
                    .await
                    .ok_or(elapsed),
            };
        let landed = matches!(
            witness.state(),
            crate::recovery::MutationState::Committed | crate::recovery::MutationState::Ambiguous
        );
        let cooldown_from = std::time::Instant::now();

        match outcome {
            Ok(Ok(())) => {
                // Post-action settle runs out-of-band: its wall-clock
                // doesn't consume this step's budget nor the next
                // step's. Action handlers used to call wait_for_settle
                // inline, which counted toward whichever step the
                // animation was finishing — a stressed UI then made
                // user-budgeted timeouts on later steps unreachable.
                if needs_post_settle(step) {
                    let started = std::time::Instant::now();
                    // One-shot: a preceding /type or /backspace whose
                    // mutation the companion couldn't confirm (slow IME)
                    // sets this so we settle on an extended budget, giving
                    // the field time to update before the next assert. Swap
                    // it back so only this settle is stretched.
                    let extended = ctx
                        .extend_next_settle
                        .swap(false, std::sync::atomic::Ordering::Relaxed);
                    // Cache the settled tree for the block-end a11y audit to
                    // reuse — a move, not a clone (it's otherwise dropped).
                    // Tagged with this step's global index so the audit only
                    // reuses it when this was the block's last step.
                    let settled = if extended {
                        crate::resolution::wait_for_settle_extended(driver).await
                    } else {
                        crate::resolution::wait_for_settle(driver).await
                    };
                    match settled {
                        Ok((root, _meta, _stats)) => {
                            ctx.cache_settled_tree(root, ctx.global_step_index);
                        }
                        // The action already committed (we're on the Ok path);
                        // if the companion then died during post-settle, surface
                        // the death so the step loop's recovery can deem-done the
                        // committed step and restart — instead of silently
                        // passing against a dead companion. Only when recovery is
                        // wired (production): without it, a swallowed settle keeps
                        // the prior Success behavior. Non-death settle errors stay
                        // swallowed (the step succeeded regardless).
                        Err(e) => {
                            if ctx.recovery.is_some() && crate::recovery::is_companion_death_err(&e)
                            {
                                return Err(e);
                            }
                        }
                    }
                    let elapsed = started.elapsed();
                    // The settle's internal timeout is 1500ms (3000ms when
                    // extended) — an elapsed close to that means it gave up
                    // waiting for the UI to stop animating.
                    let settle_budget_ms: u64 = if extended { 3000 } else { 1500 };
                    let stable = elapsed < std::time::Duration::from_millis(settle_budget_ms - 200);
                    ctx.substep(golem_events::SubstepEvent::PostSettle {
                        action: step.action.clone(),
                        duration_ms: elapsed.as_millis() as u64,
                        stable,
                    });
                }
                if let Some(cooldown) = crate::actions::post_action_cooldown(&step.action) {
                    let waited = cooldown_from.elapsed();
                    if waited < cooldown {
                        tokio::time::sleep(cooldown - waited).await;
                    }
                }
                return Ok(StepOutcome::Success);
            }
            Ok(Err(e)) => {
                if let Some(sub) = failure_substep(step, &e, timeout_ms, attempt_started.elapsed())
                {
                    ctx.substep(sub);
                }
                if landed && attempt < max_retries {
                    last_error = Some(e.context(format!(
                        "not retried: its {} may have landed, and a retry would repeat it",
                        step.action
                    )));
                    break;
                }
                last_error = Some(e);
                continue;
            }
            Err(_elapsed) if witness.in_flight() => {
                last_error = Some(coded(
                    FailureCode::FlowStepTimeout,
                    anyhow::anyhow!(
                        "Step timed out after {timeout_ms}ms, and the companion did not answer its {} within {request_timeout_ms}ms more; not retried, as it may have landed",
                        step.action
                    ),
                ));
                break;
            }
            Err(_elapsed) if landed => {
                last_error = Some(coded(
                    FailureCode::FlowStepTimeout,
                    anyhow::anyhow!(
                        "Step timed out after {timeout_ms}ms, after its {} landed; not retried, as a retry would repeat it",
                        step.action
                    ),
                ));
                break;
            }
            Err(_elapsed) => {
                let found = ctx.resolved.load(std::sync::atomic::Ordering::Relaxed);
                let miss = if found {
                    None
                } else {
                    // The step's request timeout is sized to fail a wedged
                    // companion fast within the step; this look comes after
                    // the step's budget, and a slow but healthy tree read
                    // (an iOS one, queued behind the request the timeout cut
                    // off) can outlast it.
                    driver.set_request_timeout(
                        LAST_LOOK_REQUEST_TIMEOUT.max(Duration::from_millis(request_timeout_ms)),
                    );
                    let miss = crate::resolution::timeout_miss(
                        step,
                        driver,
                        timeout_ms,
                        ctx.alert_at_start().as_deref(),
                    )
                    .await;
                    driver.set_request_timeout(Duration::from_millis(request_timeout_ms));
                    miss
                };
                if let Some(sub) = miss
                    .as_ref()
                    .and_then(|e| failure_substep(step, e, timeout_ms, attempt_started.elapsed()))
                {
                    ctx.substep(sub);
                }
                last_error = Some(miss.unwrap_or_else(|| {
                    coded(
                        FailureCode::FlowStepTimeout,
                        if found {
                            anyhow::anyhow!(
                                "Step timed out after {timeout_ms}ms, after it found its element"
                            )
                        } else {
                            anyhow::anyhow!("Step timed out after {}ms", timeout_ms)
                        },
                    )
                }));
                continue;
            }
        }
    }

    // All attempts exhausted — capture screenshot + tree before
    // applying if_fail policy. Only capture for "error" and "warn"
    // policies, not "ignore". Both fail-tolerantly: one missing
    // doesn't suppress the other.
    if if_fail != "ignore" {
        // A browser step failed in the browser, so the phone is the wrong
        // subject: a screenshot of an unchanged app screen is evidence of
        // nothing, and the mobile a11y dump would describe a tree the step
        // never touched. Photograph the tab instead, and skip the pair cache —
        // that pair feeds the a11y audit, which browser steps are exempt from.
        if step.action.starts_with(golem_browser::BROWSE_PREFIX) {
            if let Some(evidence) = capture_browser_failure(step, ctx, if_fail).await {
                ctx.record_failure_evidence(evidence, ctx.global_step_index);
            }
            return finish_failed_step(last_error, if_fail);
        }
        let shot = capture_failure_screenshot(
            driver,
            ctx.capture_config,
            ctx.block_name.unwrap_or("unnamed"),
            ctx.global_step_index,
            ctx.block_iteration,
            ctx.step_index,
            if_fail,
        )
        .await
        .ok();
        let tree = crate::capture::capture_failure_tree(
            driver,
            ctx.capture_config,
            ctx.block_name.unwrap_or("unnamed"),
            ctx.global_step_index,
            ctx.block_iteration,
            ctx.step_index,
            if_fail,
        )
        .await
        .ok();
        // The failing screen may be a dev-server error overlay rather than the
        // app. Read the tree the capture already took — re-querying the device
        // to ask would cost a round trip on every failure.
        if let Some((_, root)) = tree.as_ref() {
            last_error = Some(recode_dev_bundle_error(
                last_error
                    .take()
                    .unwrap_or_else(|| anyhow::anyhow!("step failed with no error details")),
                root,
            ));
        }
        last_error = Some(
            crate::anr::with_anr_hint(
                last_error
                    .take()
                    .unwrap_or_else(|| anyhow::anyhow!("step failed with no error details")),
                driver,
                tree.as_ref().map(|(_, root)| root),
                step_started,
                crate::executor::step_bundle(step, apps, &ctx.platform()),
            )
            .await,
        );
        ctx.record_failure_evidence(
            crate::context::FailureEvidence {
                screenshot: shot.as_ref().map(|(p, _)| p.to_string_lossy().into_owned()),
                tree: tree.as_ref().map(|(p, _)| p.to_string_lossy().into_owned()),
            },
            ctx.global_step_index,
        );
        // Stash the coherent (tree, shot) pair the failure capture just took so
        // the executor's failure handler can run the a11y audit on the failing
        // screen without re-capturing. Keyed to this step, like the trace pair.
        if let (Some((_, shot_png)), Some((_, root))) = (shot, tree) {
            ctx.cache_trace_pair(root, shot_png, ctx.global_step_index);
        }
    }

    finish_failed_step(last_error, if_fail)
}

/// Re-tag a step failure as A501 when the screen it failed against is a
/// React Native dev-server error overlay.
///
/// The original error is replaced rather than wrapped: "Step timed out after
/// 10000ms" describes the symptom of an app that never rendered, and keeping
/// it alongside the cause only invites the reader to debug the selector. The
/// step's own description is already in the report line above it.
///
/// A companion death is left alone — commit-aware recovery reads those codes
/// to decide whether to restart and retry, and a redbox can't be the reason
/// the companion died.
/// The substep a failed attempt leaves under its step, so a failure shows
/// what the step looked for: the lookup that missed, or what an assertion
/// found instead. `None` for any other failure.
fn failure_substep(
    step: &Step,
    err: &anyhow::Error,
    timeout_ms: u64,
    lasted: Duration,
) -> Option<golem_events::SubstepEvent> {
    let selector = crate::resolution::build_selector(step);
    match extract_code(err)? {
        FailureCode::FlowElementNotFound
        | FailureCode::FlowElementOffscreen
        | FailureCode::FlowElementCovered => Some(golem_events::SubstepEvent::ElementNotFound {
            selector: crate::resolution::selector_label(&selector),
            timeout_ms,
            duration_ms: lasted.as_millis() as u64,
        }),
        FailureCode::FlowAssertionMismatch | FailureCode::FlowUnexpectedlyPresent => {
            let expected = if selector.text.is_none() && selector.accessibility_label.is_none() {
                step.action.clone()
            } else {
                format!(
                    "{} {}",
                    step.action,
                    crate::resolution::selector_desc(&selector)
                )
            };
            // What it saw is in the failure message, which a coded error
            // keeps only as text.
            Some(golem_events::SubstepEvent::AssertionMismatch {
                expected,
                actual: None,
            })
        }
        _ => None,
    }
}

fn recode_dev_bundle_error(error: anyhow::Error, root: &golem_element::Element) -> anyhow::Error {
    if crate::recovery::is_companion_death(extract_code(&error)) {
        return error;
    }
    match crate::dev_overlay::dev_bundle_error(root) {
        Some(message) => coded(
            FailureCode::AppDevBundleError,
            anyhow::anyhow!("app is showing a dev-server error, not its UI: {message}"),
        ),
        None => error,
    }
}

/// Photograph the failing tab, best-effort.
///
/// Every failure here is swallowed: this is evidence-gathering after something
/// already went wrong, and a capture that fails must not replace the failure
/// the flow is about to report.
async fn capture_browser_failure(
    step: &Step,
    ctx: &ExecutionContext<'_>,
    if_fail: &str,
) -> Option<crate::context::FailureEvidence> {
    let config = ctx.capture_config;
    if !config.screenshot_on_failure || !config.write_to_disk {
        return None;
    }
    let session = step.params.get("session").and_then(|v| v.as_str());
    let capture = ctx.browser.lock().await.capture(session).await?;
    let block_name = ctx.block_name.unwrap_or("unnamed");
    let png = crate::capture::build_screenshot_path(
        config,
        block_name,
        ctx.global_step_index,
        ctx.block_iteration,
        ctx.step_index,
        if_fail,
    );
    let page = crate::capture::build_page_path(
        config,
        block_name,
        ctx.global_step_index,
        ctx.block_iteration,
        ctx.step_index,
        if_fail,
    );
    crate::capture::write_browser_capture(&png, &page, &capture, &step.action).ok()?;
    Some(crate::context::FailureEvidence {
        screenshot: Some(png.to_string_lossy().into_owned()),
        tree: Some(page.to_string_lossy().into_owned()),
    })
}

/// Apply `if_fail` to a step that ran out of attempts.
fn finish_failed_step(last_error: Option<anyhow::Error>, if_fail: &str) -> Result<StepOutcome> {
    let error = last_error.unwrap_or_else(|| anyhow::anyhow!("step failed with no error details"));
    // Companion-death codes (D505/D507/D503) bypass `if_fail` here so the step
    // loop's commit-aware recovery sees the RAW `Err`. Translating them to a
    // Warning/Ignored at this layer would let a dead companion be demoted to a
    // soft outcome and the flow run on against it — recovery would never fire.
    // `if_fail` is re-applied to recovery's FINAL verdict by the caller (via
    // [`apply_if_fail_for_death`]), which also exempts the device-fatal D506.
    if crate::recovery::is_companion_death(extract_code(&error)) {
        return Err(error);
    }
    match if_fail {
        "warn" => Ok(StepOutcome::Warning {
            code: extract_code(&error).unwrap_or(FailureCode::Uncoded),
            message: clean_msg(&error),
        }),
        "ignore" => Ok(StepOutcome::Ignored {
            code: extract_code(&error).unwrap_or(FailureCode::Uncoded),
            message: clean_msg(&error),
        }),
        _ => Err(error), // "error" (default) — propagate
    }
}

/// Apply `if_fail` to a companion-death `Err` that survived commit-aware
/// recovery. The step loop runs recovery on the RAW `Err` (since
/// [`execute_step_with_policy`] no longer translates death codes), then calls
/// this on the final verdict — in BOTH the recovery-on and recovery-off paths,
/// so a warn/ignore step still softens an unrecovered death.
///
/// Exemption: D506 `DeviceCompanionUnrecoverable` (the give-up) is device-fatal
/// and MUST NEVER be suppressed by `if_fail`. A recovered success is `Ok` and
/// passes through untouched; a D507 `FailAmbiguous` MAY be governed by `if_fail`
/// (writer's choice).
pub(crate) fn apply_if_fail_for_death(
    result: Result<StepOutcome>,
    step: &Step,
) -> Result<StepOutcome> {
    let code = match &result {
        Ok(_) => return result,
        Err(e) => extract_code(e),
    };
    // Device-fatal give-up: never softened.
    if code == Some(FailureCode::DeviceCompanionUnrecoverable) {
        return result;
    }
    // Only un-translated companion-death codes reach here as `Err`; a non-death
    // failure was already resolved by `execute_step_with_policy`'s if_fail pass.
    if !crate::recovery::is_companion_death(code) {
        return result;
    }
    match step.if_fail.as_deref().unwrap_or("error") {
        "warn" => {
            let error = result.expect_err("checked Err above");
            Ok(StepOutcome::Warning {
                code: code.unwrap_or(FailureCode::Uncoded),
                message: clean_msg(&error),
            })
        }
        "ignore" => {
            let error = result.expect_err("checked Err above");
            Ok(StepOutcome::Ignored {
                code: code.unwrap_or(FailureCode::Uncoded),
                message: clean_msg(&error),
            })
        }
        _ => result,
    }
}

/// Apply if_fail, timeout, and retry policies around an arbitrary async executor.
///
/// This is the testable core: the `executor` closure receives the step and
/// returns a future that resolves to `Result<()>`.
#[cfg(test)]
async fn apply_policy<F, Fut>(step: &Step, base_timeout_ms: u64, executor: F) -> Result<StepOutcome>
where
    F: Fn(&Step) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let timeout_ms = effective_timeout(step, base_timeout_ms);
    let max_retries = step.retry.unwrap_or(0);
    let retry_delay_ms = step.retry_delay.unwrap_or(DEFAULT_RETRY_DELAY_MS);
    let if_fail = step.if_fail.as_deref().unwrap_or("error");

    let mut last_error: Option<anyhow::Error> = None;

    for attempt in 0..=max_retries {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(retry_delay_ms)).await;
        }

        match tokio::time::timeout(Duration::from_millis(timeout_ms), executor(step)).await {
            Ok(Ok(())) => return Ok(StepOutcome::Success),
            Ok(Err(e)) => {
                last_error = Some(e);
                continue;
            }
            Err(_elapsed) => {
                last_error = Some(coded(
                    FailureCode::FlowStepTimeout,
                    anyhow::anyhow!("Step timed out after {}ms", timeout_ms),
                ));
                continue;
            }
        }
    }

    let error = last_error.unwrap_or_else(|| anyhow::anyhow!("step failed with no error details"));
    match if_fail {
        "warn" => Ok(StepOutcome::Warning {
            code: extract_code(&error).unwrap_or(FailureCode::Uncoded),
            message: clean_msg(&error),
        }),
        "ignore" => Ok(StepOutcome::Ignored {
            code: extract_code(&error).unwrap_or(FailureCode::Uncoded),
            message: clean_msg(&error),
        }),
        _ => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    const DEFAULT_TIMEOUT_MS: u64 = 10_000;

    /// Helper: build a minimal Step with all optional fields set to None/defaults.
    fn make_step() -> Step {
        Step {
            action: "tap".to_string(),
            on_text: Some("OK".to_string()),
            ..Default::default()
        }
    }

    // --- dev-server error overlay re-coding ---------------------------

    fn text_node(kind: &str, text: &str) -> golem_element::Element {
        golem_element::Element {
            element_type: kind.into(),
            text: Some(text.into()),
            accessibility_label: None,
            accessibility_id: None,
            placeholder: None,
            enabled: true,
            checked: false,
            clickable: false,
            focused: false,
            bounds: golem_element::Bounds {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
            visible_bounds: None,
            hit_points: Vec::new(),
            drawing_order: None,
            children: Vec::new(),
        }
    }

    fn tree(children: Vec<golem_element::Element>) -> golem_element::Element {
        let mut root = text_node("Root", "");
        root.text = None;
        root.children = children;
        root
    }

    fn container(children: Vec<golem_element::Element>) -> golem_element::Element {
        let mut n = text_node("LinearLayout", "");
        n.text = None;
        n.children = children;
        n
    }

    /// The overlay in the nesting a device actually produces — message and
    /// buttons in separate rows. A flat stand-in would not exercise the part
    /// of the detector that has to find the container holding both.
    fn redbox_tree() -> golem_element::Element {
        tree(vec![container(vec![
            container(vec![text_node(
                "TextView",
                "SyntaxError: /p/App.tsx: Unexpected token (9:15)",
            )]),
            container(vec![
                text_node("Button", "DISMISS\n(ESC)"),
                text_node("Button", "RELOAD\n(R,\u{a0}R)"),
            ]),
        ])])
    }

    #[test]
    fn a_timeout_against_a_redbox_is_recoded_as_a_dev_bundle_error() {
        // The exact misdiagnosis this exists to remove: with a broken bundle
        // every selector times out, and F408 blames the flow.
        let timeout = coded(
            FailureCode::FlowStepTimeout,
            anyhow::anyhow!("Step timed out after 10000ms"),
        );
        let out = recode_dev_bundle_error(timeout, &redbox_tree());
        assert_eq!(
            extract_code(&out),
            Some(FailureCode::AppDevBundleError),
            "a step that failed against a redbox SHALL report A501: {out:#}"
        );
        let msg = format!("{out:#}");
        assert!(
            msg.contains("SyntaxError: /p/App.tsx: Unexpected token (9:15)"),
            "the overlay's own message SHALL be carried through: {msg}"
        );
        assert!(
            !msg.contains("timed out"),
            "the symptom SHALL NOT be reported alongside the cause: {msg}"
        );
    }

    #[test]
    fn a_failure_against_the_real_app_keeps_its_own_code() {
        let original = coded(
            FailureCode::FlowElementNotFound,
            anyhow::anyhow!("no element matching on_text=\"Submit\""),
        );
        let app = tree(vec![
            text_node("TextView", "Counter"),
            text_node("Button", "+"),
        ]);
        let out = recode_dev_bundle_error(original, &app);
        assert_eq!(
            extract_code(&out),
            Some(FailureCode::FlowElementNotFound),
            "an ordinary failure SHALL be left exactly as it was"
        );
        assert!(format!("{out:#}").contains("Submit"));
    }

    #[test]
    fn a_companion_death_is_never_recoded() {
        // Recovery reads these codes to decide whether to restart and retry;
        // masking one as A501 would strand a dead companion.
        let death = coded(
            FailureCode::DeviceCompanionDropped,
            anyhow::anyhow!("companion died mid-step"),
        );
        let out = recode_dev_bundle_error(death, &redbox_tree());
        assert_eq!(
            extract_code(&out),
            Some(FailureCode::DeviceCompanionDropped),
            "a companion death SHALL survive a redbox on screen"
        );
    }

    // -----------------------------------------------------------------
    #[tokio::test]
    async fn a_secret_path_the_saved_value_lacks_turns_the_step_into_a_warning() {
        let driver = golem_driver::MockPlatformDriver::new(tree(vec![]));
        let mut vars = VariableStore::new();
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_ctx(tmp.path());
        let step: Step = toml::from_str(
            "action = \"bash\"\nrun = \"echo tok-5555\"\nsave_to = \"out\"\nsecret = [\"token\"]\n",
        )
        .expect("step");
        let outcome = execute_step_with_policy(&step, &driver, &mut vars, 5000, &ctx, &[])
            .await
            .expect("ok");
        match outcome {
            StepOutcome::Warning { message, code } => {
                assert_eq!(code, FailureCode::ParseSecretPath);
                assert!(message.contains("token"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        let whole: Step = toml::from_str(
            "action = \"bash\"\nrun = \"echo tok-5555\"\nsave_to = \"out\"\nsecret = true\n",
        )
        .expect("step");
        let outcome = execute_step_with_policy(&whole, &driver, &mut vars, 5000, &ctx, &[])
            .await
            .expect("ok");
        assert_eq!(outcome, StepOutcome::Success);
        assert_eq!(golem_common::secrets::mask("got tok-5555"), "got ${out}");
    }

    // A step that found its element and then ran out of time SHALL be a
    // timeout that says so, not "No element found".
    fn save_button_driver() -> golem_driver::MockPlatformDriver {
        let mut button = crate::actions::test_helpers::make_element_with_text(
            "Button",
            "Save",
            golem_element::Bounds::new(10, 100, 100, 44),
        );
        button.clickable = true;
        let mut root = crate::actions::test_helpers::make_element(
            "View",
            golem_element::Bounds::new(0, 0, 375, 812),
        );
        root.children.push(button);
        golem_driver::MockPlatformDriver::new(root)
    }

    fn taps(driver: &golem_driver::MockPlatformDriver) -> usize {
        driver.get_calls().iter().filter(|c| c.0 == "tap").count()
    }

    fn substeps(harness: &mut crate::context::TestHarness) -> Vec<golem_events::SubstepEvent> {
        std::iter::from_fn(|| harness.try_recv())
            .filter_map(|e| match e.kind {
                golem_events::EventKind::Substep(s) => Some(s),
                _ => None,
            })
            .collect()
    }

    async fn run_failing(
        toml_step: &str,
        harness: &mut crate::context::TestHarness,
    ) -> (anyhow::Error, Vec<golem_events::SubstepEvent>) {
        let driver = save_button_driver();
        let mut vars = VariableStore::new();
        let step: Step = toml::from_str(toml_step).expect("step");
        let err = {
            let ctx = harness.ctx();
            execute_step_with_policy(&step, &driver, &mut vars, 5000, &ctx, &[])
                .await
                .expect_err("SHALL fail")
        };
        (err, substeps(harness))
    }

    #[tokio::test(start_paused = true)]
    async fn a_lookup_that_misses_records_what_it_looked_for_and_how_long() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut harness = crate::context::TestHarness::new(tmp.path(), &[]);
        let (err, subs) = run_failing(
            "action = \"tap\"\non_text = \"Ghost\"\ntimeout = 1500\n",
            &mut harness,
        )
        .await;
        assert_eq!(extract_code(&err), Some(FailureCode::FlowElementNotFound));
        let missed: Vec<_> = subs
            .into_iter()
            .filter_map(|s| match s {
                golem_events::SubstepEvent::ElementNotFound {
                    selector,
                    timeout_ms,
                    duration_ms,
                } => Some((selector, timeout_ms, duration_ms)),
                _ => None,
            })
            .collect();
        assert_eq!(missed.len(), 1, "{missed:?}");
        let (selector, timeout_ms, duration_ms) = &missed[0];
        assert_eq!(selector, "Ghost");
        assert_eq!(*timeout_ms, 1500);
        assert!(*duration_ms >= 1500, "looked for {duration_ms}ms");
    }

    #[tokio::test(start_paused = true)]
    async fn a_miss_is_named_even_when_the_tree_reads_slower_than_the_steps_requests() {
        // A 1.5s step gives each request 1s; this tree takes 2s, as an iOS
        // one can. The step times out, and its last look still reads it.
        let driver = save_button_driver();
        driver.set_hierarchy_delay(Duration::from_secs(2));
        let mut vars = VariableStore::new();
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_ctx(tmp.path());
        let step: Step =
            toml::from_str("action = \"assert_visible\"\non_text = \"Ghost\"\ntimeout = 1500\n")
                .expect("step");
        let err = execute_step_with_policy(&step, &driver, &mut vars, 5000, &ctx, &[])
            .await
            .expect_err("SHALL miss");
        assert_eq!(
            extract_code(&err),
            Some(FailureCode::FlowElementNotFound),
            "{err:#}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_element_still_shown_records_what_assert_not_visible_found() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut harness = crate::context::TestHarness::new(tmp.path(), &[]);
        let (err, subs) = run_failing(
            "action = \"assert_not_visible\"\non_text = \"Save\"\ntimeout = 1500\n",
            &mut harness,
        )
        .await;
        assert_eq!(
            extract_code(&err),
            Some(FailureCode::FlowUnexpectedlyPresent)
        );
        let mismatch = subs.iter().find_map(|s| match s {
            golem_events::SubstepEvent::AssertionMismatch { expected, actual } => {
                Some((expected.clone(), actual.clone()))
            }
            _ => None,
        });
        let (expected, _) = mismatch.expect("SHALL record an assertion_mismatch");
        assert_eq!(expected, "assert_not_visible on_text \"Save\"");
    }

    #[tokio::test(start_paused = true)]
    async fn a_step_that_times_out_after_finding_its_element_says_so() {
        // `type`'s focus-tap is not its decisive mutation, so a hung one is
        // cut off at the timeout like any other wait.
        let driver = save_button_driver();
        driver.set_tap_delay(Duration::from_secs(60));
        let mut vars = VariableStore::new();
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_ctx(tmp.path());
        let step: Step = toml::from_str(
            "action = \"type\"\non_text = \"Save\"\ninput = \"x\"\ntimeout = 2000\n",
        )
        .expect("step");
        let err = execute_step_with_policy(&step, &driver, &mut vars, 5000, &ctx, &[])
            .await
            .expect_err("SHALL time out");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(FailureCode::FlowStepTimeout)
        );
        assert!(
            err.to_string().contains("after it found its element"),
            "{err}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_tap_cooldown_is_not_counted_in_the_step_timeout() {
        let driver = save_button_driver();
        driver.set_tap_delay(Duration::from_millis(1900));
        let mut vars = VariableStore::new();
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_ctx(tmp.path());
        let step: Step =
            toml::from_str("action = \"tap\"\non_text = \"Save\"\ntimeout = 2000\n").expect("step");
        let started = tokio::time::Instant::now();
        let outcome = execute_step_with_policy(&step, &driver, &mut vars, 5000, &ctx, &[])
            .await
            .expect("a tap answered inside the timeout SHALL pass");
        assert!(matches!(outcome, StepOutcome::Success), "{outcome:?}");
        assert!(
            started.elapsed()
                >= Duration::from_millis(1900) + crate::actions::interaction::TAP_COOLDOWN,
            "the cooldown SHALL still run before the next step"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_tap_in_flight_at_the_timeout_is_waited_for_not_cut_off() {
        let driver = save_button_driver();
        driver.set_tap_delay(Duration::from_millis(2500));
        let mut vars = VariableStore::new();
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_ctx(tmp.path());
        let step: Step =
            toml::from_str("action = \"tap\"\non_text = \"Save\"\ntimeout = 2000\n").expect("step");
        let outcome = execute_step_with_policy(&step, &driver, &mut vars, 5000, &ctx, &[])
            .await
            .expect("a tap the companion confirms after the timeout SHALL pass");
        assert!(matches!(outcome, StepOutcome::Success), "{outcome:?}");
        assert_eq!(taps(&driver), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_tap_that_never_answers_fails_without_a_retry() {
        let driver = save_button_driver();
        driver.set_tap_delay(Duration::from_secs(60));
        let mut vars = VariableStore::new();
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_ctx(tmp.path());
        let step: Step =
            toml::from_str("action = \"tap\"\non_text = \"Save\"\ntimeout = 2000\nretry = 2\n")
                .expect("step");
        let err = execute_step_with_policy(&step, &driver, &mut vars, 5000, &ctx, &[])
            .await
            .expect_err("SHALL fail");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(FailureCode::FlowStepTimeout)
        );
        assert!(err.to_string().contains("may have landed"), "{err}");
        assert_eq!(
            taps(&driver),
            1,
            "a tap that may have landed SHALL not be repeated"
        );
    }

    #[tokio::test]
    async fn a_tap_that_may_have_landed_is_not_retried() {
        let driver = save_button_driver();
        driver.set_error_coded(
            "tap",
            FailureCode::DeviceCompanionWedged,
            "request timed out",
        );
        let mut vars = VariableStore::new();
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_ctx(tmp.path());
        let step: Step =
            toml::from_str("action = \"tap\"\non_text = \"Save\"\nretry = 2\nretry_delay = 10\n")
                .expect("step");
        let err = execute_step_with_policy(&step, &driver, &mut vars, 5000, &ctx, &[])
            .await
            .expect_err("SHALL fail");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(FailureCode::DeviceCompanionWedged),
            "the code SHALL survive for companion recovery"
        );
        assert!(format!("{err:#}").contains("not retried"), "{err:#}");
        assert_eq!(taps(&driver), 1);
    }

    #[tokio::test]
    async fn a_tap_that_never_left_the_host_is_retried() {
        let driver = save_button_driver();
        driver.set_error_coded(
            "tap",
            FailureCode::DeviceCompanionUnreachable,
            "connection refused",
        );
        let mut vars = VariableStore::new();
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_ctx(tmp.path());
        let step: Step =
            toml::from_str("action = \"tap\"\non_text = \"Save\"\nretry = 2\nretry_delay = 10\n")
                .expect("step");
        let _ = execute_step_with_policy(&step, &driver, &mut vars, 5000, &ctx, &[]).await;
        assert_eq!(taps(&driver), 3);
    }

    // A step that fails while Android reports its app not responding SHALL
    // say so, keeping the failure's own code.
    #[tokio::test(start_paused = true)]
    async fn a_step_that_fails_during_an_anr_names_it() {
        let root = crate::actions::test_helpers::make_element(
            "View",
            golem_element::Bounds::new(0, 0, 375, 812),
        );
        let driver = golem_driver::MockPlatformDriver::new(root);
        driver.set_anr_packages(&["com.example.app"]);
        let mut vars = VariableStore::new();
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_ctx(tmp.path());
        let apps: Vec<golem_parser::AppConfig> =
            vec![toml::from_str("name = \"app\"\nbundle = \"com.example.app\"\n").expect("app")];
        let step: Step =
            toml::from_str("action = \"assert_visible\"\non_text = \"Counter\"\ntimeout = 500\n")
                .expect("step");
        let err = execute_step_with_policy(&step, &driver, &mut vars, 5000, &ctx, &apps)
            .await
            .expect_err("SHALL fail");
        let code = golem_events::extract_code(&err);
        assert!(
            format!("{err:#}").contains(
                "hint: Android reported that com.example.app wasn't responding (ANR) during this step"
            ),
            "{err:#}"
        );
        assert_eq!(
            code,
            Some(FailureCode::FlowElementNotFound),
            "the failure SHALL keep its own code; {err:#}"
        );
    }

    // 1. Step succeeds -> StepOutcome::Success
    // -----------------------------------------------------------------
    #[tokio::test]
    async fn step_succeeds_returns_success() {
        let step = make_step();
        let result = apply_policy(&step, DEFAULT_TIMEOUT_MS, |_| async { Ok(()) }).await;

        assert!(result.is_ok());
        assert_eq!(result.expect("should be ok"), StepOutcome::Success);
    }

    // -----------------------------------------------------------------
    // 2. Step fails with if_fail="error" -> returns Err
    // -----------------------------------------------------------------
    #[tokio::test]
    async fn step_fails_with_on_fail_error_returns_err() {
        let mut step = make_step();
        step.if_fail = Some("error".to_string());

        let result = apply_policy(&step, DEFAULT_TIMEOUT_MS, |_| async {
            Err(anyhow::anyhow!("element not found"))
        })
        .await;

        assert!(result.is_err());
        let err_msg = result.expect_err("should be err").to_string();
        assert!(
            err_msg.contains("element not found"),
            "error should propagate: {err_msg}"
        );
    }

    // -----------------------------------------------------------------
    // 3. Step fails with if_fail="warn" -> StepOutcome::Warning
    // -----------------------------------------------------------------
    #[tokio::test]
    async fn step_fails_with_on_fail_warn_returns_warning() {
        let mut step = make_step();
        step.if_fail = Some("warn".to_string());

        let result = apply_policy(&step, DEFAULT_TIMEOUT_MS, |_| async {
            Err(anyhow::anyhow!("something went wrong"))
        })
        .await;

        assert!(result.is_ok());
        match result.expect("should be ok") {
            StepOutcome::Warning { message, code } => {
                assert!(
                    message.contains("something went wrong"),
                    "warning message should contain error: {message}"
                );
                assert_eq!(
                    code,
                    FailureCode::Uncoded,
                    "untagged error SHALL fall back to Uncoded"
                );
            }
            other => panic!("expected Warning, got {other:?}"),
        }
    }

    // -----------------------------------------------------------------
    // 4. Step fails with if_fail="ignore" -> StepOutcome::Ignored
    // -----------------------------------------------------------------
    #[tokio::test]
    async fn step_fails_with_on_fail_ignore_returns_ignored() {
        let mut step = make_step();
        step.if_fail = Some("ignore".to_string());

        let result = apply_policy(&step, DEFAULT_TIMEOUT_MS, |_| async {
            Err(anyhow::anyhow!("ignored failure"))
        })
        .await;

        assert!(result.is_ok());
        assert!(
            matches!(result.expect("should be ok"), StepOutcome::Ignored { .. }),
            "if_fail=ignore SHALL yield Ignored"
        );
    }

    // -----------------------------------------------------------------
    // 5. Step timeout triggers failure
    // -----------------------------------------------------------------
    #[tokio::test]
    async fn step_timeout_triggers_failure() {
        let mut step = make_step();
        step.timeout = Some(50); // 50ms timeout
        step.if_fail = Some("error".to_string());

        let result = apply_policy(&step, DEFAULT_TIMEOUT_MS, |_| async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            Ok(())
        })
        .await;

        assert!(result.is_err());
        let err_msg = result.expect_err("should be err").to_string();
        assert!(
            err_msg.contains("timed out"),
            "error should mention timeout: {err_msg}"
        );
    }

    // -----------------------------------------------------------------
    // 6. Retry: step fails once then succeeds -> Success
    // -----------------------------------------------------------------
    #[tokio::test]
    async fn retry_fails_once_then_succeeds() {
        let mut step = make_step();
        step.retry = Some(2);
        step.retry_delay = Some(10); // fast for tests

        let attempt_count = Arc::new(AtomicU32::new(0));
        let count = Arc::clone(&attempt_count);

        let result = apply_policy(&step, DEFAULT_TIMEOUT_MS, move |_| {
            let count = Arc::clone(&count);
            async move {
                let attempt = count.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    Err(anyhow::anyhow!("first attempt fails"))
                } else {
                    Ok(())
                }
            }
        })
        .await;

        assert!(result.is_ok());
        assert_eq!(result.expect("should be ok"), StepOutcome::Success);
        assert_eq!(
            attempt_count.load(Ordering::SeqCst),
            2,
            "should have attempted twice"
        );
    }

    // -----------------------------------------------------------------
    // 7. Retry: step fails all retries -> if_fail applies
    // -----------------------------------------------------------------
    #[tokio::test]
    async fn retry_exhausted_applies_on_fail() {
        let mut step = make_step();
        step.retry = Some(2); // 3 total attempts (0, 1, 2)
        step.retry_delay = Some(10);
        step.if_fail = Some("warn".to_string());

        let attempt_count = Arc::new(AtomicU32::new(0));
        let count = Arc::clone(&attempt_count);

        let result = apply_policy(&step, DEFAULT_TIMEOUT_MS, move |_| {
            let count = Arc::clone(&count);
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                Err(anyhow::anyhow!("persistent failure"))
            }
        })
        .await;

        assert!(result.is_ok());
        match result.expect("should be ok") {
            StepOutcome::Warning { message, .. } => {
                assert!(message.contains("persistent failure"));
            }
            other => panic!("expected Warning, got {other:?}"),
        }
        assert_eq!(
            attempt_count.load(Ordering::SeqCst),
            3,
            "should have attempted 3 times (initial + 2 retries)"
        );
    }

    // -----------------------------------------------------------------
    // 8. Default if_fail is "error"
    // -----------------------------------------------------------------
    #[tokio::test]
    async fn default_on_fail_is_error() {
        let step = make_step(); // if_fail is None -> defaults to "error"

        let result = apply_policy(&step, DEFAULT_TIMEOUT_MS, |_| async {
            Err(anyhow::anyhow!("default policy"))
        })
        .await;

        assert!(result.is_err(), "default if_fail SHALL propagate as Err");
    }

    // -----------------------------------------------------------------
    // 9. Default timeout is used when step has no timeout
    // -----------------------------------------------------------------
    #[tokio::test]
    async fn default_timeout_is_used_when_step_has_no_timeout() {
        let step = make_step(); // timeout is None

        // Use a very short default timeout to verify it's applied
        let result = apply_policy(&step, 50, |_| async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            Ok(())
        })
        .await;

        assert!(result.is_err());
        let err_msg = result.expect_err("should be err").to_string();
        assert!(
            err_msg.contains("timed out"),
            "should use default timeout: {err_msg}"
        );
    }

    // -----------------------------------------------------------------
    // 10. Timeout with retry — each attempt gets its own timeout
    // -----------------------------------------------------------------
    #[tokio::test]
    async fn timeout_with_retry_each_attempt_has_own_timeout() {
        let mut step = make_step();
        step.timeout = Some(50);
        step.retry = Some(1); // 2 total attempts
        step.retry_delay = Some(10);
        step.if_fail = Some("warn".to_string());

        let attempt_count = Arc::new(AtomicU32::new(0));
        let count = Arc::clone(&attempt_count);

        let result = apply_policy(&step, DEFAULT_TIMEOUT_MS, move |_| {
            let count = Arc::clone(&count);
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(200)).await;
                Ok(())
            }
        })
        .await;

        assert!(result.is_ok());
        match result.expect("should be ok") {
            StepOutcome::Warning { message, code } => {
                assert!(message.contains("timed out"));
                assert_eq!(
                    code,
                    FailureCode::FlowStepTimeout,
                    "timeout warn SHALL carry F408"
                );
            }
            other => panic!("expected Warning, got {other:?}"),
        }
        assert_eq!(
            attempt_count.load(Ordering::SeqCst),
            2,
            "both attempts should have been tried"
        );
    }

    // -----------------------------------------------------------------
    // 11. Step-level timeout overrides default
    // -----------------------------------------------------------------
    #[tokio::test]
    async fn step_timeout_overrides_default() {
        let mut step = make_step();
        step.timeout = Some(500); // generous step timeout

        // Default is very short, but step timeout should override
        let result = apply_policy(&step, 1, |_| async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok(())
        })
        .await;

        assert!(result.is_ok());
        assert_eq!(result.expect("should be ok"), StepOutcome::Success);
    }

    // -----------------------------------------------------------------
    // 12. Action multiplier: tap = 2x, assert_visible = 2x, scroll = 6x
    // -----------------------------------------------------------------
    #[test]
    fn action_multiplier_values() {
        let tap = Step {
            action: "tap".into(),
            ..Default::default()
        };
        assert_eq!(effective_timeout(&tap, 5_000), 10_000);

        let assert_vis = Step {
            action: "assert_visible".into(),
            ..Default::default()
        };
        assert_eq!(effective_timeout(&assert_vis, 5_000), 10_000);

        let scroll = Step {
            action: "scroll".into(),
            ..Default::default()
        };
        assert_eq!(effective_timeout(&scroll, 5_000), 40_000);

        let launch = Step {
            action: "launch".into(),
            ..Default::default()
        };
        assert_eq!(effective_timeout(&launch, 5_000), 25_000);

        let bash = Step {
            action: "bash".into(),
            ..Default::default()
        };
        assert_eq!(effective_timeout(&bash, 5_000), 20_000);

        let email = Step {
            action: "await_email".into(),
            ..Default::default()
        };
        assert_eq!(effective_timeout(&email, 5_000), 240_000);
    }

    // -----------------------------------------------------------------
    // 13. auto_scroll forces 8x minimum
    // -----------------------------------------------------------------
    #[test]
    fn auto_scroll_forces_8x() {
        let mut step = Step {
            action: "tap".into(),
            ..Default::default()
        };
        step.auto_scroll = Some(true);
        // tap is normally 1x (5s), but auto_scroll forces 8x (40s)
        assert_eq!(effective_timeout(&step, 5_000), 40_000);
    }

    // -----------------------------------------------------------------
    // 13a. `within` bumps scrolling timeouts by 4x
    // -----------------------------------------------------------------
    #[test]
    fn within_adds_to_scroll_timeout() {
        let within = golem_parser::SelectorGroup {
            text: Some("Carousel".into()),
            ..Default::default()
        };

        // scroll without within stays at 8x = 40s.
        let scroll = Step {
            action: "scroll".into(),
            ..Default::default()
        };
        assert_eq!(effective_timeout(&scroll, 5_000), 40_000);

        // scroll with within bumps to 12x = 60s.
        let scroll_within = Step {
            action: "scroll".into(),
            within: Some(within.clone()),
            ..Default::default()
        };
        assert_eq!(effective_timeout(&scroll_within, 5_000), 60_000);

        // auto_scroll alone stays at 8x = 40s.
        let auto = Step {
            action: "tap".into(),
            auto_scroll: Some(true),
            ..Default::default()
        };
        assert_eq!(effective_timeout(&auto, 5_000), 40_000);

        // auto_scroll + within bumps to 12x = 60s.
        let auto_within = Step {
            action: "tap".into(),
            auto_scroll: Some(true),
            within: Some(within),
            ..Default::default()
        };
        assert_eq!(effective_timeout(&auto_within, 5_000), 60_000);
    }

    // -----------------------------------------------------------------
    // 14. Intrinsic duration: long_press extends timeout
    // -----------------------------------------------------------------
    #[test]
    fn long_press_duration_extends_timeout() {
        let mut step = Step {
            action: "long_press".into(),
            ..Default::default()
        };
        // Default long_press duration=1000, intrinsic=1000, floor=3000.
        // Multiplied=10000 (2x). max(10000, 3000) = 10000.
        assert_eq!(effective_timeout(&step, 5_000), 10_000);

        // long_press with duration=8000: intrinsic=8000, floor=10000,
        // multiplied=10000. max(10000, 10000) = 10000.
        step.params
            .insert("duration".to_string(), toml::Value::Integer(8_000));
        assert_eq!(effective_timeout(&step, 5_000), 10_000);
    }

    // -----------------------------------------------------------------
    // 15. Intrinsic duration: slow rotate extends timeout
    // -----------------------------------------------------------------
    #[test]
    fn slow_rotate_extends_timeout() {
        let mut step = Step {
            action: "rotate".into(),
            ..Default::default()
        };
        step.rotation = Some(720.0);
        step.velocity = Some(45.0);
        // 720/45 * 1000 = 16000 path + 72 steps * 100 = 7200 inject = 23200 intrinsic.
        // Floor = 25200 (intrinsic + 2000 settle).
        // Multiplied = 10000 (2x). max(10000, 25200) = 25200.
        assert_eq!(effective_timeout(&step, 5_000), 25_200);
    }

    // -----------------------------------------------------------------
    // 15b. Typical rotate (90° default velocity): 2x bucket floor wins
    // -----------------------------------------------------------------
    #[test]
    fn typical_rotate_uses_2x_bucket_floor() {
        let mut step = Step {
            action: "rotate".into(),
            ..Default::default()
        };
        step.rotation = Some(90.0);
        // velocity defaults to 180°/s
        // path = 90/180 * 1000 = 500ms; steps = max(9, 3) = 9; inject = 900ms.
        // intrinsic = 1400ms → +2000 settle = 3400ms.
        // 2x bucket floor = 10_000ms. max(10_000, 3400) = 10_000.
        assert_eq!(effective_timeout(&step, 5_000), 10_000);
    }

    // -----------------------------------------------------------------
    // 15c. -270° rotate (the case that was failing at 5s pre-fix)
    // -----------------------------------------------------------------
    #[test]
    fn rotate_270_clears_old_5s_failure() {
        let mut step = Step {
            action: "rotate".into(),
            ..Default::default()
        };
        step.rotation = Some(-270.0);
        // path = 270/180 * 1000 = 1500ms; steps = 27; inject = 2700ms.
        // intrinsic = 4200ms → +2000 = 6200ms.
        // 2x floor = 10_000ms. max = 10_000ms.
        // Pre-fix: 1x floor = 5_000ms → request_timeout 4500ms → companion's
        // 27-step sync injection blew past it → EF408 timeout. With 2x +
        // injection-aware intrinsic, the budget covers worst-case load.
        assert_eq!(effective_timeout(&step, 5_000), 10_000);
    }

    // -----------------------------------------------------------------
    // 16. Per-step timeout always wins over multiplier
    // -----------------------------------------------------------------
    #[test]
    fn step_timeout_overrides_multiplier() {
        let mut step = Step {
            action: "await_email".into(),
            ..Default::default()
        };
        step.timeout = Some(500);
        // await_email is 48x but step.timeout=500 wins
        assert_eq!(effective_timeout(&step, 5_000), 500);
    }

    // -----------------------------------------------------------------
    // 17. Unknown action gets 2x default
    // -----------------------------------------------------------------
    #[test]
    fn unknown_action_gets_2x() {
        let step = Step {
            action: "future_action".into(),
            ..Default::default()
        };
        assert_eq!(effective_timeout(&step, 5_000), 10_000);
    }

    // -----------------------------------------------------------------
    // 18. Type scales with input length
    // -----------------------------------------------------------------
    #[test]
    fn type_scales_with_input_length() {
        // Short input: 5 chars * 500ms = 2500ms intrinsic + 2s = 4500ms,
        // under 2x base (10000), no effect.
        let mut step = Step {
            action: "type".into(),
            ..Default::default()
        };
        step.input = Some("hello".to_string());
        assert_eq!(effective_timeout(&step, 5_000), 10_000); // 2x base

        // Long input: 80 chars * 500ms = 40000ms intrinsic + 2s = 42000,
        // exceeds 2x base (10000) — per-char dominates.
        step.input = Some("ab".repeat(40));
        assert_eq!(effective_timeout(&step, 5_000), 42_000);
    }

    // -----------------------------------------------------------------
    // 19. Type budgets for its input only
    // -----------------------------------------------------------------
    #[test]
    fn type_budgets_for_the_input_not_the_selector() {
        // A long field label adds nothing: only the typed text costs time.
        let mut step = Step {
            action: "type".into(),
            input: Some("hi".to_string()),
            ..Default::default()
        };
        step.on_text = Some("x".repeat(80));
        // 2 * 500 = 1000, + 6000 for the focus retry, + 2000 = 9000, under
        // 2x base → 10000.
        assert_eq!(effective_timeout(&step, 5_000), 10_000);
    }

    #[test]
    fn type_into_a_field_budgets_for_a_second_focus_tap() {
        let mut step = Step {
            action: "type".into(),
            input: Some("kbtype-find".to_string()),
            ..Default::default()
        };
        // No selector: types into the focused field, no tap to retry.
        // 11 * 500 = 5500 + 2000 = 7500, under 2x base.
        assert_eq!(effective_timeout(&step, 5_000), 10_000);
        // 5500 + 6000 (focus retry) + 2000.
        step.on_text = Some("Search".to_string());
        assert_eq!(effective_timeout(&step, 5_000), 13_500);
    }

    // -----------------------------------------------------------------
    // 20. *_http and open_link actions get 6x
    // -----------------------------------------------------------------
    #[test]
    fn http_and_open_link_get_6x() {
        for action in [
            "get_http",
            "post_http",
            "put_http",
            "patch_http",
            "delete_http",
            "open_link",
        ] {
            let step = Step {
                action: action.into(),
                ..Default::default()
            };
            assert_eq!(
                effective_timeout(&step, 5_000),
                30_000,
                "{action} SHALL get 6x = 30000ms",
            );
        }
    }

    // -----------------------------------------------------------------
    // 21. 1x instant actions use the bare base timeout
    // -----------------------------------------------------------------
    #[test]
    fn instant_actions_get_1x() {
        for action in [
            "screenshot",
            "add_media",
            "fail",
            "load_fixture",
            "push_notification",
            "log",
            "clear_data",
            "press",
            "set_dark_mode",
            "set_location",
            "hide_keyboard",
        ] {
            let step = Step {
                action: action.into(),
                ..Default::default()
            };
            assert_eq!(
                effective_timeout(&step, 5_000),
                5_000,
                "{action} SHALL get 1x = 5000ms",
            );
        }
    }

    #[test]
    fn launch_setting_notifications_gets_room_for_a_companion_restart() {
        let mut launch = Step {
            action: "launch".into(),
            ..Default::default()
        };
        let mut perms = toml::map::Map::new();
        perms.insert("camera".into(), toml::Value::String("ask".into()));
        launch
            .params
            .insert("permissions".into(), toml::Value::Table(perms.clone()));
        assert_eq!(effective_timeout(&launch, 5_000), 25_000);
        perms.insert("notifications".into(), toml::Value::String("deny".into()));
        launch
            .params
            .insert("permissions".into(), toml::Value::Table(perms));
        assert_eq!(effective_timeout(&launch, 5_000), 55_000);
    }

    // -----------------------------------------------------------------
    // 22. stop also gets 5x like launch
    // -----------------------------------------------------------------
    #[test]
    fn stop_gets_5x() {
        let step = Step {
            action: "stop".into(),
            ..Default::default()
        };
        assert_eq!(effective_timeout(&step, 5_000), 25_000);
    }

    // -----------------------------------------------------------------
    // 23. `within` bumps a non-scroll action only via auto_scroll path
    //     — a plain tap with `within` but no auto_scroll keeps 2x.
    // -----------------------------------------------------------------
    #[test]
    fn within_without_auto_scroll_on_tap_keeps_2x() {
        let within = golem_parser::SelectorGroup {
            text: Some("Box".into()),
            ..Default::default()
        };
        let step = Step {
            action: "tap".into(),
            within: Some(within),
            ..Default::default()
        };
        // tap maps to 2x = 10000; within_bump is only added inside the
        // scroll / auto_scroll arms, not the tap arm.
        assert_eq!(effective_timeout(&step, 5_000), 10_000);
    }

    // -----------------------------------------------------------------
    // 24. backspace intrinsic scales with count param (500ms each)
    // -----------------------------------------------------------------
    #[test]
    fn backspace_intrinsic_scales_with_count() {
        // Default count=1 → intrinsic 500 + 2000 = 2500, under 2x base.
        let mut step = Step {
            action: "backspace".into(),
            ..Default::default()
        };
        assert_eq!(effective_timeout(&step, 5_000), 10_000);

        // count=20 → 20*500 = 10000 intrinsic + 2000 = 12000 > 2x base.
        step.params
            .insert("count".to_string(), toml::Value::Integer(20));
        assert_eq!(effective_timeout(&step, 5_000), 12_000);

        // Negative count clamps to 0 → intrinsic 0, no floor effect.
        step.params
            .insert("count".to_string(), toml::Value::Integer(-5));
        assert_eq!(effective_timeout(&step, 5_000), 10_000);
    }

    // -----------------------------------------------------------------
    // 25. long_press negative duration clamps to 0 intrinsic
    // -----------------------------------------------------------------
    #[test]
    fn long_press_negative_duration_clamps() {
        let mut step = Step {
            action: "long_press".into(),
            ..Default::default()
        };
        step.params
            .insert("duration".to_string(), toml::Value::Integer(-100));
        // clamped to 0 intrinsic → no floor, 2x base = 10000.
        assert_eq!(effective_timeout(&step, 5_000), 10_000);
    }

    // -----------------------------------------------------------------
    // 26. swipe: 2-point (start+end) is instant; 3+ points use duration
    // -----------------------------------------------------------------
    #[test]
    fn swipe_intrinsic_depends_on_point_count() {
        let sel = golem_parser::SelectorGroup {
            text: Some("a".into()),
            ..Default::default()
        };

        // 2-point swipe (start + end) → intrinsic 0 → 2x base = 10000.
        let two = Step {
            action: "swipe".into(),
            start: Some(sel.clone()),
            end: Some(sel.clone()),
            ..Default::default()
        };
        assert_eq!(effective_timeout(&two, 5_000), 10_000);

        // 3-point swipe (start + end + 1 extra) with no duration → default
        // 300ms intrinsic + 2000 = 2300, under 2x base = 10000.
        let three = Step {
            action: "swipe".into(),
            start: Some(sel.clone()),
            end: Some(sel.clone()),
            points: vec![sel.clone()],
            ..Default::default()
        };
        assert_eq!(effective_timeout(&three, 5_000), 10_000);

        // 3-point swipe with a long duration that exceeds the 2x floor:
        // duration 20000 + 2000 settle = 22000 > 10000.
        let slow = Step {
            action: "swipe".into(),
            start: Some(sel.clone()),
            end: Some(sel.clone()),
            points: vec![sel.clone()],
            duration: Some(20_000),
            ..Default::default()
        };
        assert_eq!(effective_timeout(&slow, 5_000), 22_000);
    }

    // -----------------------------------------------------------------
    // 27. gesture intrinsic = total path duration (companions treat the
    //     finger duration as the whole-path time, not per-segment)
    // -----------------------------------------------------------------
    #[test]
    fn gesture_intrinsic_uses_total_duration() {
        let sel = golem_parser::SelectorGroup {
            text: Some("p".into()),
            ..Default::default()
        };

        // No fingers, default duration 300 intrinsic + 2000 = 2300, under 2x.
        let empty = Step {
            action: "gesture".into(),
            ..Default::default()
        };
        assert_eq!(effective_timeout(&empty, 5_000), 10_000);

        // A big total duration that clears the 2x floor regardless of how
        // many points the finger has: duration 20000 + 2000 = 22000 > 10000.
        let big = Step {
            action: "gesture".into(),
            duration: Some(20_000),
            fingers: vec![golem_parser::Finger {
                points: vec![
                    sel.clone(),
                    sel.clone(),
                    sel.clone(),
                    sel.clone(),
                    sel.clone(),
                ],
            }],
            ..Default::default()
        };
        assert_eq!(effective_timeout(&big, 5_000), 22_000);
    }

    // -----------------------------------------------------------------
    // 27a. multi-point gesture intrinsic == step.duration (total), not a
    //      per-segment product — point count SHALL NOT scale the floor.
    // -----------------------------------------------------------------
    #[test]
    fn gesture_intrinsic_independent_of_point_count() {
        let sel = golem_parser::SelectorGroup {
            text: Some("p".into()),
            ..Default::default()
        };

        // A 6-point finger with duration 30000. If the intrinsic were the
        // old per-segment product (5 * 30000 = 150000), the floor would be
        // 152000. With the total-duration semantics it is 30000 + 2000.
        let many_points = Step {
            action: "gesture".into(),
            duration: Some(30_000),
            fingers: vec![golem_parser::Finger {
                points: vec![
                    sel.clone(),
                    sel.clone(),
                    sel.clone(),
                    sel.clone(),
                    sel.clone(),
                    sel.clone(),
                ],
            }],
            ..Default::default()
        };
        assert_eq!(
            effective_timeout(&many_points, 5_000),
            32_000,
            "gesture floor SHALL be step.duration + 2s settle, independent of point count",
        );
    }

    // -----------------------------------------------------------------
    // 28. rotate with no rotation set → intrinsic 0, 2x floor wins
    // -----------------------------------------------------------------
    #[test]
    fn rotate_without_rotation_has_zero_intrinsic() {
        let step = Step {
            action: "rotate".into(),
            ..Default::default()
        };
        // rotation is None → intrinsic 0 → 2x base = 10000.
        assert_eq!(effective_timeout(&step, 5_000), 10_000);
    }

    // -----------------------------------------------------------------
    // 29. needs_post_settle: mutating actions yes, read-only no
    // -----------------------------------------------------------------
    #[test]
    fn needs_post_settle_mutating_vs_readonly() {
        for action in [
            "tap",
            "double_tap",
            "type",
            "backspace",
            "long_press",
            "swipe",
            "scroll",
            "hide_keyboard",
            "pinch",
            "rotate",
            "gesture",
            "press",
            "launch",
            "stop",
            "accept_alert",
            "dismiss_alert",
            "set_dark_mode",
            "set_location",
            "open_link",
        ] {
            let step = Step {
                action: action.into(),
                ..Default::default()
            };
            assert!(
                needs_post_settle(&step),
                "{action} SHALL require post-action settle",
            );
        }

        for action in [
            "assert_visible",
            "assert_not_visible",
            "read",
            "screenshot",
            "log",
            "get_http",
            "await_email",
        ] {
            let step = Step {
                action: action.into(),
                ..Default::default()
            };
            assert!(
                !needs_post_settle(&step),
                "{action} SHALL NOT require post-action settle",
            );
        }

        // But a read-only action with auto_scroll MAY have scrolled the UI, so
        // it SHALL settle (cache the post-scroll tree).
        let scrolling_assert = Step {
            action: "assert_visible".into(),
            auto_scroll: Some(true),
            ..Default::default()
        };
        assert!(
            needs_post_settle(&scrolling_assert),
            "an auto_scroll assert SHALL settle (it may have scrolled)",
        );
    }

    // -----------------------------------------------------------------
    // 30. double_tap is a mutating action: it gets both the 2x action
    //     multiplier AND requires post-action settle.
    // -----------------------------------------------------------------
    #[test]
    fn double_tap_gets_multiplier_and_post_settle() {
        let step = Step {
            action: "double_tap".into(),
            ..Default::default()
        };
        // 1. 2x action multiplier on the 5s base = 10_000ms.
        assert_eq!(
            effective_timeout(&step, 5_000),
            10_000,
            "double_tap SHALL get the 2x interaction multiplier",
        );
        // 2. double_tap mutates the UI, so it SHALL need post-settle.
        assert!(
            needs_post_settle(&step),
            "double_tap SHALL require post-action settle",
        );
    }

    // -----------------------------------------------------------------
    // 31. effective_timeout uses saturating_mul and caps the computed
    //     path at MAX_AUTO_TIMEOUT_MS; an explicit step.timeout is never
    //     capped.
    // -----------------------------------------------------------------
    #[test]
    fn dev_launch_timeout_gives_a_launch_the_lifecycle_budget_under_dev() {
        let launch = Step {
            action: "launch".into(),
            ..Default::default()
        };
        let base = effective_timeout(&launch, 5_000);
        assert_eq!(dev_launch_timeout(&launch, base, 5_000, false), base);
        assert_eq!(
            dev_launch_timeout(&launch, base, 5_000, true),
            crate::executor::lifecycle_timeout_ms(5_000, true)
        );
        let pinned = Step {
            timeout: Some(7_000),
            ..launch.clone()
        };
        assert_eq!(dev_launch_timeout(&pinned, 7_000, 5_000, true), 7_000);
        let tap = Step {
            action: "tap".into(),
            ..Default::default()
        };
        assert_eq!(dev_launch_timeout(&tap, 10_000, 5_000, true), 10_000);
    }

    #[test]
    fn effective_timeout_caps_and_saturates() {
        // 1. await_email is 48x; a huge base would overflow an unchecked
        //    multiply. saturating_mul avoids the panic, and the cap then
        //    clamps the result to MAX_AUTO_TIMEOUT_MS.
        let email = Step {
            action: "await_email".into(),
            ..Default::default()
        };
        assert_eq!(
            effective_timeout(&email, u64::MAX),
            MAX_AUTO_TIMEOUT_MS,
            "saturating multiply SHALL be capped at the 3h ceiling",
        );

        // 2. A long intrinsic (type) that would exceed the ceiling is also
        //    capped on the computed path.
        let mut typing = Step {
            action: "type".into(),
            ..Default::default()
        };
        typing.input = Some("x".repeat(1_000_000));
        assert_eq!(
            effective_timeout(&typing, 5_000),
            MAX_AUTO_TIMEOUT_MS,
            "computed intrinsic floor SHALL be capped at the 3h ceiling",
        );

        // 3. An explicit user-set timeout is returned verbatim, never capped.
        let mut explicit = Step {
            action: "await_email".into(),
            ..Default::default()
        };
        explicit.timeout = Some(MAX_AUTO_TIMEOUT_MS * 5);
        assert_eq!(
            effective_timeout(&explicit, 5_000),
            MAX_AUTO_TIMEOUT_MS * 5,
            "explicit step.timeout SHALL NOT be capped",
        );
    }
}

#[cfg(all(test, feature = "browser"))]
mod browser_capture_tests {
    use super::*;
    use crate::capture::CaptureConfig;

    /// A failing browser step files the browser as evidence, not the phone.
    ///
    /// The distinction is the whole of #110: before this, a `browse_*` failure
    /// saved a screenshot of an untouched mobile screen and dumped the mobile
    /// accessibility tree beside it — an artifact that says nothing about what
    /// broke. Drives a real Chrome (nextest `live_` group).
    #[tokio::test]
    async fn live_browser_failure_captures_the_tab_not_the_device() {
        if golem_browser::locate().is_err() {
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir SHALL be created");
        let config = CaptureConfig {
            screenshot_on_failure: true,
            write_to_disk: true,
            output_dir: tmp.path().to_path_buf(),
            flow_name: "browse".to_string(),
            device_name: "device".to_string(),
            ..CaptureConfig::default()
        };
        let mut ctx = crate::context::test_ctx(tmp.path());
        ctx.capture_config = &config;
        ctx.block_name = Some("portal");

        // Open a tab and put something on it, so the capture has a subject.
        {
            let mut slot = ctx.browser.lock().await;
            let open = golem_parser::Step {
                action: "browse_navigate".to_string(),
                params: std::collections::HashMap::from([(
                    "url".to_string(),
                    toml::Value::String("data:text/html,<h1>Portal</h1>".to_string()),
                )]),
                ..Default::default()
            };
            let mut vars = golem_vars::VariableStore::new();
            slot.run_step(&open, &mut vars, tmp.path(), tmp.path())
                .await
                .expect("the tab SHALL open");
        }

        // A browser step that cannot succeed: the element isn't there.
        let step = golem_parser::Step {
            action: "browse_tap".to_string(),
            timeout: Some(100),
            params: std::collections::HashMap::from([(
                "selector".to_string(),
                toml::Value::String("#absent".to_string()),
            )]),
            ..Default::default()
        };
        // Through the real policy path, so the branch that chooses browser
        // over device is what's under test — not just the helper it calls.
        let driver =
            golem_driver::MockPlatformDriver::new(crate::actions::test_helpers::make_element(
                "View",
                golem_element::Bounds::new(0, 0, 375, 812),
            ));
        let mut vars = golem_vars::VariableStore::new();
        let outcome = execute_step_with_policy(&step, &driver, &mut vars, 100, &ctx, &[]).await;
        assert!(outcome.is_err(), "the step SHALL fail: {outcome:?}");

        let dir = crate::capture::build_page_path(&config, "portal", 0, 0, 0, "error")
            .parent()
            .expect("capture paths SHALL have a directory")
            .to_path_buf();
        let files: Vec<String> = std::fs::read_dir(&dir)
            .expect("the capture directory SHALL exist")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            files.iter().any(|f| f.ends_with("_error.png")),
            "the failing tab SHALL be photographed: {files:?}"
        );
        assert!(
            files.iter().any(|f| f.ends_with("_page.json")),
            "a page sidecar SHALL sit beside it: {files:?}"
        );
        assert!(
            !files.iter().any(|f| f.ends_with("_tree.json")),
            "the mobile a11y tree SHALL NOT be dumped for a browser failure: {files:?}"
        );

        let sidecar = files
            .iter()
            .find(|f| f.ends_with("_page.json"))
            .expect("sidecar");
        let body =
            std::fs::read_to_string(dir.join(sidecar)).expect("the sidecar SHALL be readable");
        assert!(
            body.contains("browse_tap") && body.contains("Portal"),
            "the sidecar SHALL record the step and what the page showed: {body}"
        );

        let _ = ctx.browser.lock().await.close().await;
    }
}
