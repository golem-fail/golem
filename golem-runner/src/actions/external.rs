use std::collections::HashMap;

use super::alert_buttons::{self, Answer};
use anyhow::{bail, Result};
use golem_driver::PlatformDriver;
use golem_element::glob::glob_match;
use golem_email::{EtherealClient, ImapPoller};
use golem_parser::Step;
use golem_vars::{ScopeLevel, VarValue, VariableStore};
use regex::Regex;

use crate::context::ExecutionContext;

/// Open a deep link or URL on the device: in the app the step names, or, with
/// no `app`, in whichever app the OS picks for it.
pub(crate) async fn handle_open_link(
    step: &Step,
    driver: &dyn PlatformDriver,
    apps: &[golem_parser::AppConfig],
    platform: &str,
) -> Result<()> {
    let url = step
        .params
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            golem_events::coded(
                golem_events::FailureCode::ParseMissingParam,
                anyhow::anyhow!("open_link action requires 'url' param"),
            )
        })?;
    if step.app.is_some() {
        let bundle = crate::actions::app_lifecycle::resolve_app_bundle(
            step,
            apps,
            driver.browser_bundle(),
            platform,
        )?;
        return driver.open_url_in(url, bundle).await;
    }
    driver.open_url(url).await
}

/// Send a push notification to the device.
pub(crate) async fn handle_push_notification(
    step: &Step,
    driver: &dyn PlatformDriver,
) -> Result<()> {
    let title = step
        .params
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let body = step
        .params
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let payload = step.params.get("payload").and_then(|v| v.as_str());
    driver.push_notification(title, body, payload).await
}

/// `cmd.output()`, with the child leading its own process group, which is
/// killed if a cancelled run drops this future before the child exits.
async fn output_killing_group_on_cancel(
    mut cmd: tokio::process::Command,
) -> std::io::Result<std::process::Output> {
    let child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .spawn()?;
    let mut killer = golem_common::command::GroupKiller::new(&child);
    let output = child.wait_with_output().await?;
    killer.disarm();
    Ok(output)
}

/// Execute a shell command on the host via `sh -c`, optionally saving the output.
///
/// The command is read from the `run` param.
pub(crate) async fn handle_bash(
    step: &Step,
    vars: &mut VariableStore,
    ctx: &ExecutionContext<'_>,
) -> Result<()> {
    let command = step
        .params
        .get("run")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            golem_events::coded(
                golem_events::FailureCode::ParseMissingParam,
                anyhow::anyhow!("bash action requires 'run' param"),
            )
        })?;

    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c").arg(command);
    if let Some(env) = ctx.child_env {
        env.apply(&mut cmd);
    }
    let output = output_killing_group_on_cancel(cmd).await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        crate::fail_code!(
            golem_events::FailureCode::FlowExternalFailed,
            "Command failed with exit code {}: {}",
            output.status.code().unwrap_or(-1),
            stderr.trim()
        );
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();

    if let Some(ref var_name) = step.save_to {
        vars.set_in_scope(ScopeLevel::Flow, var_name, VarValue::string(&stdout));
    }

    Ok(())
}

/// Execute a project-scoped script file directly (not through `sh -c`).
///
/// - `script` param is required.
/// - Path traversal (`..`) is rejected.
/// - Leading `/` means relative to `ctx.project_root`, otherwise relative to `ctx.flow_dir`.
/// - Optional `args` array of arguments to pass.
/// - If `save_to` is set, stdout and exit_code are stored as an object.
pub(crate) async fn handle_run(
    step: &Step,
    vars: &mut VariableStore,
    ctx: &ExecutionContext<'_>,
) -> Result<()> {
    let script = step
        .params
        .get("script")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            golem_events::coded(
                golem_events::FailureCode::ParseMissingParam,
                anyhow::anyhow!("run action requires 'script' param"),
            )
        })?;

    // Reject path traversal
    if script.contains("..") {
        crate::fail_code!(
            golem_events::FailureCode::ParseMissingParam,
            "run action: path traversal ('..') is not allowed in script path"
        );
    }

    // Resolve the script path
    let script_path = if script.starts_with('/') {
        ctx.project_root.join(script.trim_start_matches('/'))
    } else {
        ctx.flow_dir.join(script)
    };

    // Check file exists
    if !script_path.exists() {
        crate::fail_code!(
            golem_events::FailureCode::ParseMissingParam,
            "run action: script not found: {}",
            script_path.display()
        );
    }

    // Parse optional args array
    let args: Vec<&str> = step
        .params
        .get("args")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();

    let mut cmd = tokio::process::Command::new(&script_path);
    cmd.args(&args);
    if let Some(env) = ctx.child_env {
        env.apply(&mut cmd);
    }

    let output = output_killing_group_on_cancel(cmd).await?;

    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();

    if let Some(ref var_name) = step.save_to {
        let mut obj = HashMap::new();
        obj.insert("stdout".to_string(), VarValue::string(&stdout));
        obj.insert(
            "exit_code".to_string(),
            VarValue::string(exit_code.to_string()),
        );
        vars.set_in_scope(ScopeLevel::Flow, var_name, VarValue::Object(obj));
    }

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        crate::fail_code!(
            golem_events::FailureCode::FlowExternalFailed,
            "Script failed with exit code {}: {}",
            exit_code,
            stderr.trim()
        );
    }

    Ok(())
}

/// Poll an IMAP inbox waiting for an email.
///
/// Reads inbox credentials from the variable store using the `inbox` param as a
/// namespace (e.g. inbox_name.imap_host, inbox_name.imap_port, etc.).
/// Optionally filters by `to` address. Applies `extract` regexes to capture
/// fields from the email body. Stores results under `save_to`.
/// The step's `recipient` glob when the polled email fails it, else `None`.
///
/// Split out of the action so the decision is testable without an IMAP
/// server — the action around it cannot be reached in a unit test, which is
/// how this filter stayed broken.
///
/// The param is `recipient`, not `to`, and cannot go back to being `to`:
/// `Step` declares `#[serde(alias = "to")] on`, so a step-level `to` binds to
/// the grouped selector and a string there fails the whole flow with
/// `invalid type: string, expected struct SelectorGroup`. The documented
/// `to` filter was therefore unreachable from the day it was written (#227).
fn recipient_mismatch<'a>(step: &'a Step, email_to: &str) -> Option<&'a str> {
    let filter = step.params.get("recipient").and_then(|v| v.as_str())?;
    (!glob_match(filter, email_to)).then_some(filter)
}

pub(crate) async fn handle_await_email(step: &Step, vars: &mut VariableStore) -> Result<()> {
    let inbox_name = step
        .params
        .get("inbox")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            golem_events::coded(
                golem_events::FailureCode::ParseMissingParam,
                anyhow::anyhow!("await_email action requires 'inbox' param"),
            )
        })?;

    // Look up inbox credentials from variable store
    let inbox_val = vars
        .resolve(inbox_name)
        .map_err(|_| {
            golem_events::coded(
                golem_events::FailureCode::ParseMissingParam,
                anyhow::anyhow!("await_email: inbox '{}' not found in variables", inbox_name),
            )
        })?
        .clone();

    let imap_host = inbox_val
        .get_path("imap_host")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            golem_events::coded(
                golem_events::FailureCode::ParseMissingParam,
                anyhow::anyhow!("await_email: {inbox_name}.imap_host not found"),
            )
        })?
        .to_string();
    let imap_port = inbox_val
        .get_path("imap_port")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            golem_events::coded(
                golem_events::FailureCode::ParseMissingParam,
                anyhow::anyhow!("await_email: {inbox_name}.imap_port not found or invalid"),
            )
        })?;
    let user = inbox_val
        .get_path("user")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            golem_events::coded(
                golem_events::FailureCode::ParseMissingParam,
                anyhow::anyhow!("await_email: {inbox_name}.user not found"),
            )
        })?
        .to_string();
    let pass = inbox_val
        .get_path("pass")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            golem_events::coded(
                golem_events::FailureCode::ParseMissingParam,
                anyhow::anyhow!("await_email: {inbox_name}.pass not found"),
            )
        })?
        .to_string();

    let timeout = step.timeout.unwrap_or(30000);

    let subject_pattern = step
        .params
        .get("subject")
        .and_then(|v| v.as_str())
        .unwrap_or("*");

    let poller = ImapPoller::new(imap_host, imap_port, user, pass);
    let email = poller.await_email(subject_pattern, timeout, 2000).await?;

    if let Some(filter) = recipient_mismatch(step, &email.to) {
        crate::fail_code!(
            golem_events::FailureCode::FlowExternalFailed,
            "await_email: recipient {:?} does not match filter {:?}",
            email.to,
            filter,
        );
    }

    // Apply extract regexes
    let mut extracted = HashMap::new();
    if let Some(extract_table) = step.params.get("extract").and_then(|v| v.as_table()) {
        for (key, pattern_val) in extract_table {
            if let Some(pattern_str) = pattern_val.as_str() {
                let re = Regex::new(pattern_str).map_err(|e| {
                    golem_events::coded(
                        golem_events::FailureCode::ParseMissingParam,
                        anyhow::anyhow!("await_email: invalid regex for '{key}': {e}"),
                    )
                })?;
                if let Some(caps) = re.captures(&email.body) {
                    let captured = caps
                        .get(1)
                        .map(|m| m.as_str())
                        .unwrap_or_else(|| caps.get(0).map_or("", |m| m.as_str()));
                    extracted.insert(key.clone(), VarValue::string(captured));
                }
            }
        }
    }

    // Store results
    if let Some(ref var_name) = step.save_to {
        let mut obj = HashMap::new();
        obj.insert("body".to_string(), VarValue::string(&email.body));
        obj.insert("subject".to_string(), VarValue::string(&email.subject));
        obj.insert("from".to_string(), VarValue::string(&email.from));
        obj.insert("to".to_string(), VarValue::string(&email.to));
        obj.insert("date".to_string(), VarValue::string(&email.date));
        for (k, v) in extracted {
            obj.insert(k, v);
        }
        vars.set_in_scope(ScopeLevel::Flow, var_name, VarValue::Object(obj));
    }

    Ok(())
}

/// Provision a fresh email inbox from a provider and save its connection
/// details as an object for later steps.
///
/// - `provider` (required): inbox provider. Only `ethereal` is built in;
///   any other value is an error (pluggable later).
/// - `save_to` (required): variable to store the inbox object under.
/// - `timeout` (optional): provisioning deadline in ms (default 15000).
///
/// The saved object exposes `address`, `user`, `pass`, `imap_host`,
/// `imap_port`, `smtp_host`, `smtp_port`. The `imap_*` / `user` / `pass`
/// fields are exactly what `await_email` reads from its `inbox` namespace,
/// so `save_to = "inbox"` feeds straight into `await_email { inbox = "inbox" }`.
///
/// Network I/O: non-deterministic and NOT replayed by `--seed`.
pub(crate) async fn handle_create_inbox(step: &Step, vars: &mut VariableStore) -> Result<()> {
    let provider = step
        .params
        .get("provider")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            golem_events::coded(
                golem_events::FailureCode::ParseMissingParam,
                anyhow::anyhow!("create_inbox action requires 'provider' param"),
            )
        })?;

    let save_to = step.save_to.as_ref().ok_or_else(|| {
        golem_events::coded(
            golem_events::FailureCode::ParseMissingParam,
            anyhow::anyhow!("create_inbox action requires 'save_to'"),
        )
    })?;

    let timeout_ms = step.timeout.unwrap_or(15000);

    let account = provision_inbox(provider, timeout_ms, EtherealClient::new()).await?;
    save_inbox(vars, save_to, &account);

    Ok(())
}

/// Provision an account from `provider`, bounded by `timeout_ms`. The
/// `ethereal` client is injected so tests can supply a mock HTTP backend.
async fn provision_inbox(
    provider: &str,
    timeout_ms: u64,
    ethereal: EtherealClient,
) -> Result<golem_email::EtherealAccount> {
    match provider {
        "ethereal" => tokio::time::timeout(
            std::time::Duration::from_millis(timeout_ms),
            ethereal.create_account(),
        )
        .await
        .map_err(|_| {
            golem_events::coded(
                golem_events::FailureCode::FlowExternalFailed,
                anyhow::anyhow!("create_inbox: provider 'ethereal' timed out after {timeout_ms}ms"),
            )
        })?
        .map_err(|e| {
            golem_events::coded(
                golem_events::FailureCode::FlowExternalFailed,
                anyhow::anyhow!("create_inbox: provider 'ethereal' failed: {e:#}"),
            )
        }),
        other => Err(golem_events::coded(
            golem_events::FailureCode::ParseUnknownAction,
            anyhow::anyhow!(
                "create_inbox: unknown provider '{other}' (only 'ethereal' is supported)"
            ),
        )),
    }
}

/// Build the inbox variable object from a provisioned account. `address`
/// mirrors `user` (the account login is the email address); ports are
/// stringified to match how `await_email` reads `imap_port`.
/// Save the inbox under `save_to`, its secret fields tagged. The provider
/// knows which fields are secret; a `secret` on the step adds more.
fn save_inbox(vars: &mut VariableStore, save_to: &str, account: &golem_email::EtherealAccount) {
    let inbox = inbox_object(account);
    for field in INBOX_SECRET_FIELDS {
        if let Some(value) = inbox.get_path(field) {
            crate::secrets::register_value(value, &format!("{save_to}.{field}"));
        }
    }
    vars.set_in_scope(ScopeLevel::Flow, save_to, inbox);
}

/// The fields of an inbox object that are always secret.
const INBOX_SECRET_FIELDS: &[&str] = &["pass"];

fn inbox_object(account: &golem_email::EtherealAccount) -> VarValue {
    let mut obj = HashMap::new();
    obj.insert("address".to_string(), VarValue::string(&account.user));
    obj.insert("user".to_string(), VarValue::string(&account.user));
    obj.insert("pass".to_string(), VarValue::string(&account.pass));
    obj.insert(
        "imap_host".to_string(),
        VarValue::string(&account.imap_host),
    );
    obj.insert(
        "imap_port".to_string(),
        VarValue::string(account.imap_port.to_string()),
    );
    obj.insert(
        "smtp_host".to_string(),
        VarValue::string(&account.smtp_host),
    );
    obj.insert(
        "smtp_port".to_string(),
        VarValue::string(account.smtp_port.to_string()),
    );
    VarValue::Object(obj)
}

/// Load a fixture file and store its variables under a namespace.
///
/// - `fixture` param: a `__fixtures__/` name, or a `/`-prefixed project file
/// - `as` param: namespace to store the fixture variables under
/// - `secret` param: `true` or a list of paths to mask
pub(crate) async fn handle_load_fixture(
    step: &Step,
    vars: &mut VariableStore,
    ctx: &ExecutionContext<'_>,
) -> Result<()> {
    let fixture_name = step
        .params
        .get("fixture")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            golem_events::coded(
                golem_events::FailureCode::ParseMissingParam,
                anyhow::anyhow!("load_fixture action requires 'fixture' param"),
            )
        })?;

    let namespace = step
        .params
        .get("as")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            golem_events::coded(
                golem_events::FailureCode::ParseMissingParam,
                anyhow::anyhow!("load_fixture action requires 'as' param"),
            )
        })?;

    let mut rng = ctx
        .rng
        .lock()
        .map_err(|e| anyhow::anyhow!("rng lock: {e}"))?;

    crate::fixture_loader::load_fixture_into_store(
        fixture_name,
        namespace,
        step.params.get("secret"),
        ctx.flow_dir,
        ctx.project_root,
        vars,
        &mut rng,
    )
}

/// Make an HTTP request and optionally save the response body.
pub(crate) async fn handle_http(step: &Step, vars: &mut VariableStore, method: &str) -> Result<()> {
    let url = step
        .params
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            golem_events::coded(
                golem_events::FailureCode::ParseMissingParam,
                anyhow::anyhow!("{} action requires 'url' param", step.action),
            )
        })?;

    // Reject unsupported methods before building the request (mirrors the
    // transport's own guard, but fails with a clear message up front).
    if !matches!(method, "GET" | "POST" | "PUT" | "PATCH" | "DELETE") {
        bail!("Unsupported HTTP method: {}", method);
    }

    let body = step
        .params
        .get("body")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    // Collect custom headers from params.
    let mut headers: Vec<(String, String)> = Vec::new();
    if let Some(table) = step.params.get("headers").and_then(|h| h.as_table()) {
        for (key, value) in table {
            if let Some(val_str) = value.as_str() {
                headers.push((key.clone(), val_str.to_string()));
            }
        }
    }

    let response = crate::http_transport::request(method, url, &headers, body.as_deref()).await?;

    if !response.is_success() {
        crate::fail_code!(
            golem_events::FailureCode::FlowExternalFailed,
            "HTTP {} {} returned status {}: {}",
            method,
            url,
            response.status,
            response.body
        );
    }

    if let Some(ref var_name) = step.save_to {
        vars.set_in_scope(ScopeLevel::Flow, var_name, VarValue::string(&response.body));
    }

    Ok(())
}

/// Immediately fail the flow with a message from the step's `text` field.
pub(crate) fn handle_fail(step: &Step) -> Result<()> {
    // `message` is the only field `fail` uses; it becomes the failure reason
    // shown in reports. `${…}` in it is resolved by the per-step interpolation
    // pass (params are interpolated) before this runs, so inline vars work.
    let message = step
        .params
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("Flow failed (no message provided)");
    crate::fail_code!(golem_events::FailureCode::FlowExplicitFail, "{}", message)
}

/// Accept the current alert, with the button `alert_buttons::pick` names.
pub(crate) async fn handle_accept_alert(
    step: &Step,
    driver: &dyn PlatformDriver,
    ctx: &crate::context::ExecutionContext<'_>,
) -> Result<()> {
    answer_alert(step, driver, ctx, Answer::Accept).await
}

/// Refuse the current alert, with the button `alert_buttons::pick` names.
pub(crate) async fn handle_dismiss_alert(
    step: &Step,
    driver: &dyn PlatformDriver,
    ctx: &crate::context::ExecutionContext<'_>,
) -> Result<()> {
    answer_alert(step, driver, ctx, Answer::Dismiss).await
}

/// How often an alert step asks again while no alert is up.
const ALERT_POLL: std::time::Duration = std::time::Duration::from_millis(250);

async fn answer_alert(
    step: &Step,
    driver: &dyn PlatformDriver,
    ctx: &crate::context::ExecutionContext<'_>,
    answer: Answer,
) -> Result<()> {
    let buttons_param = step_buttons(step)?;
    // Two-phase resolve:
    //
    // 1. In-app dialogs (JS confirms, WKWebView dialogs) show up in
    //    `get_hierarchy()` as alert/sheet elements — tap the positive
    //    button directly.
    // 2. OS-owned dialogs (deep-link "Open in <App>?", permission
    //    prompts) live in SpringBoard's process. The companion's
    //    `/accept-system-alert` queries that alert and taps the
    //    affirmative directly (`accept_system_alert`) — deterministic,
    //    unlike the UIInterruptionMonitor which iOS fires only at its
    //    own discretion. The `poke_for_system_alert` call remains as a
    //    fallback that nudges the monitor for dialogs the direct accept
    //    doesn't reach.
    //
    // Idempotent: if no alert surfaces, accept_alert fails — callers
    // who want optional behaviour (warm sims that have already
    // accepted the URL scheme) should set `if_fail = "ignore"`.
    //
    // No internal deadline: the step's timeout (via policy.rs's
    // `tokio::time::timeout`) governs how long we poll. The previous
    // hard-coded 5s gave up before alerts that appeared at ~5-6s
    // under sweep load, while the surrounding step still had budget
    // left to find them.
    loop {
        // The tree first, then SpringBoard: a SpringBoard alert the tree holds
        // is still up when SpringBoard is asked, so it is answered by label,
        // not tapped from the tree. Asking SpringBoard twice (before and after
        // the fetch) would close the same gap at ~2 s a query while an in-app
        // alert is up.
        //
        // A system prompt (iOS SpringBoard) blocks the app's own hierarchy
        // fetch, so this can error while the prompt is up: keep polling. But a
        // companion DEATH won't answer a re-poll: propagate
        // it so the step surfaces the death code (not a swallowed EF408) and the
        // step loop's commit-aware recovery can fire.
        let (alert, system_alert) = match crate::resolution::get_hierarchy_bounded(driver).await {
            Err(e) if crate::recovery::is_companion_death_err(&e) => return Err(e),
            Err(_) => (None, None),
            Ok((root, _meta)) => (
                golem_driver::common::find_app_alert(&root),
                golem_driver::common::find_system_alert(&root),
            ),
        };
        // SpringBoard answers its alert by label: the tree's last button is
        // not always the affirmative (the photo prompt's is the middle one).
        // Preferred over the poke below because the UI-interruption-monitor
        // fires only at iOS's discretion.
        // `CheckTree` on platforms without a system-alert layer.
        match answer_system_alert(driver, answer, &buttons_param, ctx).await? {
            SystemAlertStep::Done => return Ok(()),
            SystemAlertStep::Poll => {
                tokio::time::sleep(ALERT_POLL).await;
                continue;
            }
            SystemAlertStep::CheckTree => {}
            SystemAlertStep::Unanswered(e) => {
                if let Some(system_alert) = &system_alert {
                    return Err(system_alert_unanswered(answer, system_alert, &e));
                }
            }
        }
        // The tree's system alert is never tapped: a tap through the app
        // fires XCTest's interruption monitor, which accepts it whatever the
        // step asked. When the endpoint saw none, it has just closed: look
        // again.
        if let Some(alert) = alert.filter(|_| system_alert.is_none()) {
            return tap_alert_button(&alert, answer, &buttons_param, driver, ctx).await;
        }
        // Re-poke every iteration: a system permission prompt (iOS) appears
        // asynchronously after the triggering action, so a single early poke
        // can fire before the prompt is on screen and miss it entirely,
        // leaving the request hung. The interruption monitor only fires while
        // an alert is up, so repeated pokes reliably catch it whenever it
        // arrives. This path is reached ONLY when no in-app alert was found
        // (in-app alerts are tapped + returned above), so it can't disturb a
        // UIAlertController the test means to drive; the poke's own tap lands
        // at the app-frame top edge, clear of app UI. Not with `buttons`: the
        // monitor answers with its own labels, not the step's. Not to
        // dismiss: the monitor only accepts.
        if answer == Answer::Accept && buttons_param.is_empty() {
            let _ = driver.poke_for_system_alert().await;
        }
        tokio::time::sleep(ALERT_POLL).await;
    }
}

/// What the answer to a system alert leaves the step to do.
#[derive(Debug, PartialEq, Eq)]
enum SystemAlertStep {
    /// The system alert is answered and gone.
    Done,
    /// A system alert is up but not ready: ask again.
    Poll,
    /// SpringBoard has no alert up: tap the app's alert in the tree, if any.
    CheckTree,
    /// The endpoint failed. An alert the app draws can still be tapped from
    /// the tree; a system alert cannot.
    Unanswered(String),
}

/// Answer an OS-owned alert (iOS SpringBoard) by its button's label.
///
/// The tree holds a SpringBoard alert too, but its button is not tapped by
/// coordinates: a tap through the app while a system alert is up fires
/// XCTest's interruption monitor, which allows the alert and can block the
/// companion until the host restarts it. So an alert with no button that
/// `labels` (or, for accept, being its only button) picks fails at once,
/// listing its buttons. A companion death propagates
/// so recovery can engage.
///
/// An endpoint error is not polled: an endpoint that keeps failing would then
/// hold an in-app alert to the step timeout. The caller taps an in-app alert
/// from the tree, and fails on a system alert.
async fn answer_system_alert(
    driver: &dyn PlatformDriver,
    answer: Answer,
    buttons_param: &[String],
    ctx: &crate::context::ExecutionContext<'_>,
) -> Result<SystemAlertStep> {
    let labels = alert_buttons::labels(answer, buttons_param);
    let reply = match answer {
        Answer::Accept => driver.accept_system_alert(&labels).await,
        Answer::Dismiss => driver.dismiss_system_alert(&labels).await,
    };
    match reply {
        Ok(golem_driver::SystemAlertAnswer::Tapped(label)) => {
            let rule = alert_buttons::rule_of_label(&label, buttons_param, answer);
            ctx.substep(golem_events::SubstepEvent::AlertButton {
                label,
                rule: rule.as_str().to_string(),
            });
            wait_for_alert_gone(driver).await?;
            Ok(SystemAlertStep::Done)
        }
        Ok(golem_driver::SystemAlertAnswer::NoAlert) => Ok(SystemAlertStep::CheckTree),
        Ok(golem_driver::SystemAlertAnswer::Unknown(buttons)) if buttons.is_empty() => {
            Ok(SystemAlertStep::Poll)
        }
        Ok(golem_driver::SystemAlertAnswer::Unknown(buttons)) => {
            Err(alert_buttons::no_match_error(answer, &buttons))
        }
        Err(e) if crate::recovery::is_companion_death_err(&e) => Err(e),
        Err(e) => Ok(SystemAlertStep::Unanswered(format!("{e:#}"))),
    }
}

/// A system alert golem could not ask iOS to answer: tapping it through the
/// app would accept it, so the step fails, listing its buttons.
fn system_alert_unanswered(
    answer: Answer,
    alert: &golem_element::Element,
    error: &str,
) -> anyhow::Error {
    let buttons: Vec<String> = golem_driver::common::find_alert_buttons(alert)
        .iter()
        .map(|b| format!("{:?}", alert_buttons::label_of(b)))
        .collect();
    golem_events::coded(
        golem_events::FailureCode::FlowAlertInteraction,
        anyhow::anyhow!(
            "{} failed: iOS did not answer for its system alert {:?} ({error}), and a tap \
             through the app would accept it. Its buttons: {}",
            answer.action(),
            golem_driver::common::alert_texts(alert),
            buttons.join(", "),
        ),
    )
}

/// The step's `buttons`: labels tried before the built-in ones, in order.
fn step_buttons(step: &Step) -> Result<Vec<String>> {
    let Some(value) = step.params.get("buttons") else {
        return Ok(Vec::new());
    };
    let bad = || {
        golem_events::coded(
            golem_events::FailureCode::ParseMissingParam,
            anyhow::anyhow!("{} 'buttons' must be a list of labels", step.action),
        )
    };
    value
        .as_array()
        .ok_or_else(bad)?
        .iter()
        .map(|v| v.as_str().map(str::to_string).ok_or_else(bad))
        .collect()
}

/// Tap the alert button `answer` picks from the tree, or fail listing them.
async fn tap_alert_button(
    alert: &golem_element::Element,
    answer: Answer,
    buttons_param: &[String],
    driver: &dyn PlatformDriver,
    ctx: &crate::context::ExecutionContext<'_>,
) -> Result<()> {
    let buttons = golem_driver::common::find_alert_buttons(alert);
    if buttons.is_empty() {
        crate::fail_code!(
            golem_events::FailureCode::FlowAlertInteraction,
            "{} failed: no buttons found in alert",
            answer.action()
        );
    }
    let Some((btn, rule)) = alert_buttons::pick(&buttons, answer, buttons_param) else {
        let labels: Vec<String> = buttons
            .iter()
            .map(|b| alert_buttons::label_of(b).to_string())
            .collect();
        return Err(alert_buttons::no_match_error(answer, &labels));
    };
    ctx.substep(golem_events::SubstepEvent::AlertButton {
        label: alert_buttons::label_of(btn).to_string(),
        rule: rule.as_str().to_string(),
    });
    let b = btn.effective_bounds();
    let (x, y) = (b.center_x(), b.center_y());
    ctx.substep(golem_events::SubstepEvent::Tap {
        point: golem_events::Point { x, y },
        element_bounds: Some(golem_events::Rect {
            x: b.x,
            y: b.y,
            width: b.width,
            height: b.height,
        }),
    });
    driver.tap(x, y).await?;
    wait_for_alert_gone(driver).await
}

/// Block until the alert window is gone from the hierarchy. Called
/// after `accept_alert` / `dismiss_alert` taps a button — without
/// this, the next step can race a still-dismissing alert: `find_alert`
/// in a subsequent `dismiss_alert` re-matches the lingering window and
/// taps a phantom Cancel that no-ops, then the action returns "success"
/// in tens of ms and the test moves on while the underlying app is
/// actually mid-animation. Subsequent `Show X` tap then races the
/// closing overlay and the new alert never reaches the foreground.
async fn wait_for_alert_gone(driver: &dyn PlatformDriver) -> Result<()> {
    // Bounded poll. The step's surrounding timeout is the hard cap;
    // this loop short-circuits as soon as the alert leaves. A 2.5s
    // ceiling matches the typical native AlertDialog dismiss animation
    // on Android (mostly 200-500ms in practice).
    //
    // Hierarchy fetch errors are tolerated mid-loop: between an alert
    // tap and the next window gaining focus, Android can briefly have
    // no active window and return a 500 "no active window" — that
    // transient state is consistent with the alert being gone, so we
    // count it as success.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(2500);
    while tokio::time::Instant::now() < deadline {
        match crate::resolution::get_hierarchy_bounded(driver).await {
            Ok((root, _meta)) => {
                if golem_driver::common::find_alert(&root).is_none() {
                    return Ok(());
                }
            }
            Err(_) => {
                // Transient "no active window" or similar — treat as
                // "alert is gone". Don't fail the action over it.
                return Ok(());
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::test_helpers::*;
    use crate::context::test_ctx;
    use golem_driver::MockPlatformDriver;
    use golem_element::Bounds;
    use std::path::Path;

    // ── open_link calls driver.open_url ───────────────────────────────

    #[tokio::test]
    async fn open_link_calls_driver_open_url() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("open_link");
        step.params.insert(
            "url".to_string(),
            toml::Value::String("myapp://profile/123".to_string()),
        );

        handle_open_link(&step, &driver, &[], "ios")
            .await
            .expect("open_link should succeed");

        let calls = driver.get_calls();
        let ol_calls: Vec<_> = calls.iter().filter(|c| c.0 == "open_url").collect();
        assert_eq!(ol_calls.len(), 1);
        assert_eq!(ol_calls[0].1, vec!["myapp://profile/123"]);
    }

    #[tokio::test]
    async fn open_link_with_an_app_opens_the_url_in_that_app() {
        let driver = MockPlatformDriver::new(make_element("View", Bounds::new(0, 0, 375, 812)));
        let mut step = make_step("open_link");
        step.params.insert(
            "url".to_string(),
            toml::Value::String("https://example.com/".to_string()),
        );
        step.app = Some("browser".into());
        handle_open_link(&step, &driver, &[], "ios")
            .await
            .expect("open_link SHALL succeed");
        let calls = driver.get_calls();
        let opened: Vec<_> = calls
            .iter()
            .filter(|c| c.0.starts_with("open_url"))
            .collect();
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].0, "open_url_in");
        assert_eq!(
            opened[0].1,
            vec!["https://example.com/", "com.example.browser"]
        );
    }

    // ── push_notification calls driver.push_notification ──────────────

    #[tokio::test]
    async fn push_notification_calls_driver_push_notification() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("push_notification");
        step.params.insert(
            "title".to_string(),
            toml::Value::String("Test Title".to_string()),
        );
        step.params.insert(
            "body".to_string(),
            toml::Value::String("Test Body".to_string()),
        );
        step.params.insert(
            "payload".to_string(),
            toml::Value::String("notification.json".to_string()),
        );

        handle_push_notification(&step, &driver)
            .await
            .expect("push_notification should succeed");

        let calls = driver.get_calls();
        let pn_calls: Vec<_> = calls
            .iter()
            .filter(|c| c.0 == "push_notification")
            .collect();
        assert_eq!(pn_calls.len(), 1);
        assert_eq!(
            pn_calls[0].1,
            vec!["Test Title", "Test Body", "notification.json"]
        );
    }

    // ── bash/run executes command and captures output ─────────────────

    #[tokio::test]
    async fn bash_takes_the_child_env_in_place_of_this_process_env() {
        let mut vars = make_vars();
        let dir = tempfile::tempdir().expect("tempdir");
        // Set here and absent from the child env: a daemon's own variable.
        std::env::set_var("GOLEM_DAEMON_ONLY", "leak");
        let child_env = golem_common::command::ChildEnv {
            cwd: Some(dir.path().to_path_buf()),
            vars: vec![
                ("PATH".into(), std::env::var("PATH").unwrap_or_default()),
                ("GOLEM_CLIENT".into(), "client".into()),
            ],
        };
        let ctx = crate::context::ExecutionContext {
            child_env: Some(&child_env),
            ..crate::context::test_ctx(std::path::Path::new("."))
        };
        let mut step = make_step("bash");
        step.params.insert(
            "run".into(),
            toml::Value::String("echo \"$GOLEM_CLIENT:${GOLEM_DAEMON_ONLY:-}:$(pwd -P)\"".into()),
        );
        step.save_to = Some("out".into());

        handle_bash(&step, &mut vars, &ctx).await.expect("bash");

        let want = format!(
            "client::{}",
            dir.path().canonicalize().expect("canonical").display()
        );
        assert_eq!(vars.get("out"), Some(&VarValue::string(&want)));
    }

    #[tokio::test]
    async fn bash_executes_command_and_captures_output() {
        let mut vars = make_vars();

        let mut step = make_step("bash");
        step.params.insert(
            "run".to_string(),
            toml::Value::String("echo hello".to_string()),
        );

        handle_bash(
            &step,
            &mut vars,
            &crate::context::test_ctx(std::path::Path::new(".")),
        )
        .await
        .expect("bash should succeed");

        // No save_to, so no variable should be set
        assert!(!vars.has("output"));
    }

    // ── bash with save_to stores result in vars ──────────────────────

    #[tokio::test]
    async fn bash_with_save_to_stores_result_in_vars() {
        let mut vars = make_vars();

        let mut step = make_step("bash");
        step.params.insert(
            "run".to_string(),
            toml::Value::String("echo hello".to_string()),
        );
        step.save_to = Some("output".to_string());

        handle_bash(
            &step,
            &mut vars,
            &crate::context::test_ctx(std::path::Path::new(".")),
        )
        .await
        .expect("bash should succeed");

        let saved = vars.get("output").expect("output variable should exist");
        assert_eq!(saved, &VarValue::string("hello"));
    }

    // ── http action (hermetic via the transport seam) ─────────────────
    mod http {
        use super::*;
        use crate::http_transport::{set_test_transport, CannedHttp, FakeHttpTransport};
        use std::sync::Arc;

        #[tokio::test]
        async fn get_success_stores_body_in_save_to() {
            let fake = Arc::new(FakeHttpTransport::new());
            fake.expect("GET", "https://api/x", CannedHttp::ok("{\"ok\":true}"));
            let _g = set_test_transport(fake);

            let mut vars = make_vars();
            let mut step = make_step("http");
            step.params.insert(
                "url".to_string(),
                toml::Value::String("https://api/x".to_string()),
            );
            step.save_to = Some("resp".to_string());

            handle_http(&step, &mut vars, "GET")
                .await
                .expect("2xx GET SHALL succeed");
            assert_eq!(
                vars.get("resp").expect("resp SHALL be set"),
                &VarValue::string("{\"ok\":true}")
            );
        }

        #[tokio::test]
        async fn non_2xx_status_fails_the_step() {
            let fake = Arc::new(FakeHttpTransport::new());
            fake.expect(
                "GET",
                "https://api/x",
                CannedHttp::status(503, "unavailable"),
            );
            let _g = set_test_transport(fake);

            let mut vars = make_vars();
            let mut step = make_step("http");
            step.params.insert(
                "url".to_string(),
                toml::Value::String("https://api/x".to_string()),
            );

            let err = handle_http(&step, &mut vars, "GET")
                .await
                .expect_err("a 5xx status SHALL fail the step");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("503") && msg.contains("unavailable"),
                "got: {msg}"
            );
        }

        #[tokio::test]
        async fn post_sends_body_and_custom_headers() {
            let fake = Arc::new(FakeHttpTransport::new());
            fake.expect("POST", "https://api/x", CannedHttp::status(201, "created"));
            let _g = set_test_transport(fake.clone());

            let mut vars = make_vars();
            let mut step = make_step("http");
            step.params.insert(
                "url".to_string(),
                toml::Value::String("https://api/x".to_string()),
            );
            step.params.insert(
                "body".to_string(),
                toml::Value::String("{\"n\":1}".to_string()),
            );
            let mut headers = toml::value::Table::new();
            headers.insert(
                "X-Token".to_string(),
                toml::Value::String("secret".to_string()),
            );
            step.params
                .insert("headers".to_string(), toml::Value::Table(headers));

            handle_http(&step, &mut vars, "POST")
                .await
                .expect("201 SHALL be treated as success");

            let rec = fake.recorded();
            assert_eq!(rec.len(), 1);
            assert_eq!(rec[0].method, "POST");
            assert_eq!(rec[0].body.as_deref(), Some("{\"n\":1}"));
            assert!(
                rec[0]
                    .headers
                    .contains(&("X-Token".to_string(), "secret".to_string())),
                "custom header SHALL be forwarded: {:?}",
                rec[0].headers
            );
        }

        #[tokio::test]
        async fn missing_url_param_errors() {
            let mut vars = make_vars();
            let step = make_step("http");
            let err = handle_http(&step, &mut vars, "GET")
                .await
                .expect_err("missing url SHALL error");
            assert!(format!("{err:#}").contains("requires 'url'"));
        }

        #[tokio::test]
        async fn unsupported_method_errors_before_transport() {
            let fake = Arc::new(FakeHttpTransport::new());
            let _g = set_test_transport(fake.clone());

            let mut vars = make_vars();
            let mut step = make_step("http");
            step.params.insert(
                "url".to_string(),
                toml::Value::String("https://api/x".to_string()),
            );
            let err = handle_http(&step, &mut vars, "TRACE")
                .await
                .expect_err("an unsupported method SHALL error");
            assert!(format!("{err:#}").contains("Unsupported HTTP method"));
            assert!(
                fake.recorded().is_empty(),
                "no request SHALL be issued for an unsupported method"
            );
        }
    }

    // ── await_email recipient filter (#227) ───────────────────────

    fn email_step(params: &[(&str, &str)]) -> Step {
        let mut step = Step {
            action: "await_email".to_string(),
            ..Default::default()
        };
        for (k, v) in params {
            step.params
                .insert((*k).to_string(), toml::Value::String((*v).to_string()));
        }
        step
    }

    #[test]
    fn recipient_filter_reads_the_recipient_param() {
        assert_eq!(
            recipient_mismatch(&email_step(&[("recipient", "a@b.example")]), "a@b.example"),
            None,
            "an exact match SHALL pass"
        );
        assert_eq!(
            recipient_mismatch(&email_step(&[("recipient", "*@b.example")]), "x@b.example"),
            None,
            "the filter SHALL be a glob"
        );
        assert_eq!(
            recipient_mismatch(&email_step(&[("recipient", "a@b.example")]), "c@d.example"),
            Some("a@b.example"),
            "a mismatch SHALL be reported, carrying the filter for the message"
        );
    }

    #[test]
    fn no_recipient_param_filters_nothing() {
        assert_eq!(
            recipient_mismatch(&email_step(&[]), "anyone@example.com"),
            None
        );
    }

    /// The param used to be `to`, which no flow could ever set — `Step`
    /// aliases `to` onto the grouped selector. Reading `to` again would
    /// resurrect a filter that silently never applies, so pin the key:
    /// a step carrying only `to` SHALL behave as though no filter was given.
    #[test]
    fn a_to_param_is_not_the_recipient_filter() {
        assert_eq!(
            recipient_mismatch(&email_step(&[("to", "a@b.example")]), "c@d.example"),
            None,
            "`to` SHALL NOT be read as the recipient filter"
        );
    }

    // ── run action executes a project-scoped script file ──────────────

    #[tokio::test]
    async fn run_action_executes_script_file() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let script_path = tmp.path().join("hello.sh");
        std::fs::write(&script_path, "#!/bin/sh\necho world\n").expect("write script");

        // Make executable
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
                .expect("set permissions");
        }

        let mut vars = make_vars();
        let ctx = test_ctx(tmp.path());

        let mut step = make_step("run");
        step.params.insert(
            "script".to_string(),
            toml::Value::String("hello.sh".to_string()),
        );
        step.save_to = Some("result".to_string());

        handle_run(&step, &mut vars, &ctx)
            .await
            .expect("run should succeed");

        let saved = vars.get("result").expect("result variable should exist");
        let obj = saved.as_object().expect("result SHALL be an object");
        assert_eq!(
            obj.get("stdout"),
            Some(&VarValue::string("world")),
            "stdout SHALL contain the script output"
        );
    }

    // ── get_http dispatches correctly ────────────────────────────────

    #[tokio::test]
    async fn get_http_requires_url_param() {
        let mut vars = make_vars();

        let step = make_step("get_http");
        // No url param

        let result = handle_http(&step, &mut vars, "GET").await;
        assert!(result.is_err());
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("requires 'url' param"),
            "error should mention url param required, got: {err_msg}"
        );
    }

    // ── post_http dispatches correctly ───────────────────────────────

    #[tokio::test]
    async fn post_http_requires_url_param() {
        let mut vars = make_vars();

        let step = make_step("post_http");
        // No url param

        let result = handle_http(&step, &mut vars, "POST").await;
        assert!(result.is_err());
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("requires 'url' param"),
            "error should mention url param required, got: {err_msg}"
        );
    }

    // ── fail action always returns error with message ────────────────

    #[tokio::test]
    async fn fail_action_always_returns_error_with_message() {
        let mut step = make_step("fail");
        step.params.insert(
            "message".to_string(),
            toml::Value::String("Should not reach here".to_string()),
        );

        let result = handle_fail(&step);
        assert!(result.is_err());
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("Should not reach here"),
            "error should contain the fail message, got: {err_msg}"
        );
    }

    // ── open_link without url param returns error ─────────────────────

    #[tokio::test]
    async fn open_link_without_url_returns_error() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let step = make_step("open_link");
        // No url param

        let result = handle_open_link(&step, &driver, &[], "ios").await;
        assert!(result.is_err());
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("url"),
            "error should mention url param, got: {err_msg}"
        );
    }

    // ── bash without run param returns error ──────────────────────────

    #[tokio::test]
    async fn bash_without_run_param_returns_error() {
        let mut vars = make_vars();

        let step = make_step("bash");
        // No run param

        let result = handle_bash(
            &step,
            &mut vars,
            &crate::context::test_ctx(std::path::Path::new(".")),
        )
        .await;
        assert!(result.is_err());
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("run"),
            "error SHALL mention 'run' param, got: {err_msg}"
        );
    }

    // ── dismiss_alert tests ───────────────────────────────────────────

    // A tree read that fails, as one can while a system prompt comes up,
    // SHALL be polled again, not fail the step; as accept_alert does.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn dismiss_alert_reads_the_tree_again_after_a_failed_read() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let mut alert = make_element("Alert", Bounds::new(50, 200, 275, 150));
        alert.children.push(make_element_with_text(
            "Button",
            "Cancel",
            Bounds::new(60, 310, 80, 30),
        ));
        root.children.push(alert);
        let driver = MockPlatformDriver::new(root);
        driver.set_error_on_calls(
            "get_hierarchy",
            golem_events::FailureCode::FlowStepTimeout,
            "tree read timed out",
            &[1],
        );
        let ctx = test_ctx(Path::new("."));
        handle_dismiss_alert(&make_step("dismiss_alert"), &driver, &ctx)
            .await
            .expect("dismiss_alert SHALL ride out one failed read");
        assert_eq!(
            driver.get_calls().iter().filter(|c| c.0 == "tap").count(),
            1
        );
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn dismiss_alert_taps_first_button() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let mut alert = make_element("Alert", Bounds::new(50, 200, 275, 150));
        let cancel_btn = make_element_with_text("Button", "Cancel", Bounds::new(60, 310, 80, 30));
        let ok_btn = make_element_with_text("Button", "OK", Bounds::new(200, 310, 80, 30));
        alert.children.push(cancel_btn);
        alert.children.push(ok_btn);
        root.children.push(alert);
        let driver = MockPlatformDriver::new(root);

        let step = make_step("dismiss_alert");
        let ctx = test_ctx(Path::new("."));
        handle_dismiss_alert(&step, &driver, &ctx)
            .await
            .expect("dismiss_alert SHALL succeed");

        let calls = driver.get_calls();
        let tap_calls: Vec<_> = calls.iter().filter(|c| c.0 == "tap").collect();
        assert_eq!(tap_calls.len(), 1, "SHALL tap exactly one button");
        // First button (Cancel) center: x=60+40=100, y=310+15=325
        assert_eq!(
            tap_calls[0].1,
            vec!["100", "325"],
            "SHALL tap first button (negative)"
        );
    }

    // ── accept_alert tests ───────────────────────────────────────────

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn accept_alert_taps_last_button() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let mut alert = make_element("Alert", Bounds::new(50, 200, 275, 150));
        let cancel_btn = make_element_with_text("Button", "Cancel", Bounds::new(60, 310, 80, 30));
        let ok_btn = make_element_with_text("Button", "OK", Bounds::new(200, 310, 80, 30));
        alert.children.push(cancel_btn);
        alert.children.push(ok_btn);
        root.children.push(alert);
        let driver = MockPlatformDriver::new(root);

        let step = make_step("accept_alert");
        let ctx = test_ctx(Path::new("."));
        handle_accept_alert(&step, &driver, &ctx)
            .await
            .expect("accept_alert SHALL succeed");

        let calls = driver.get_calls();
        let tap_calls: Vec<_> = calls.iter().filter(|c| c.0 == "tap").collect();
        assert_eq!(tap_calls.len(), 1, "SHALL tap exactly one button");
        // Last button (OK) center: x=200+40=240, y=310+15=325
        assert_eq!(
            tap_calls[0].1,
            vec!["240", "325"],
            "SHALL tap last button (positive)"
        );
    }

    // An OS-owned system prompt has no in-app alert in the hierarchy;
    // accept_alert SHALL accept it via `accept_system_alert` (the direct
    // SpringBoard path) without a coordinate tap, then return.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn accept_alert_uses_system_alert_when_no_in_app_alert() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        driver.set_system_alert(golem_driver::SystemAlertAnswer::Tapped("Allow".into()));

        let step = make_step("accept_alert");
        let ctx = test_ctx(Path::new("."));
        handle_accept_alert(&step, &driver, &ctx)
            .await
            .expect("accept_alert SHALL succeed via the system-alert path");

        let calls = driver.get_calls();
        assert!(
            calls.iter().any(|c| c.0 == "accept_system_alert"),
            "SHALL call accept_system_alert"
        );
        assert!(
            !calls.iter().any(|c| c.0 == "tap"),
            "SHALL NOT coordinate-tap when the system alert accepts directly"
        );
    }

    // A system alert sits in the tree too; its buttons SHALL never be tapped
    // through the app. One golem has no label for fails at once.
    async fn unknown_system_alert_fails(action: &str) {
        let driver = MockPlatformDriver::new(root_with_alert());
        driver.set_system_alert(golem_driver::SystemAlertAnswer::Unknown(vec![
            "Keep".into(),
            "Discard".into(),
        ]));
        let step = make_step(action);
        let ctx = test_ctx(Path::new("."));
        let run = async {
            match action {
                "accept_alert" => handle_accept_alert(&step, &driver, &ctx).await,
                _ => handle_dismiss_alert(&step, &driver, &ctx).await,
            }
        };
        let err = tokio::time::timeout(std::time::Duration::from_secs(1), run)
            .await
            .expect("SHALL fail at once, not poll to the step timeout")
            .expect_err("an unknown system alert SHALL fail the step");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(golem_events::FailureCode::FlowAlertInteraction)
        );
        let msg = format!("{err:#}");
        assert!(
            msg.contains(r#"Its buttons: "Keep", "Discard""#),
            "SHALL list the alert's buttons, got: {msg}"
        );
        assert!(
            !driver.get_calls().iter().any(|c| c.0 == "tap"),
            "SHALL NOT tap the system alert through the app"
        );
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn dismiss_alert_fails_at_once_on_an_unknown_system_alert() {
        unknown_system_alert_fails("dismiss_alert").await;
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn accept_alert_fails_at_once_on_an_unknown_system_alert() {
        unknown_system_alert_fails("accept_alert").await;
    }

    // A system alert that is still animating has no button labels yet. It
    // SHALL be asked again, never tapped through the app from the tree.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn dismiss_alert_waits_out_a_system_alert_without_labels() {
        let driver = MockPlatformDriver::new(root_with_alert());
        driver.set_system_alert(golem_driver::SystemAlertAnswer::Unknown(vec![]));
        let step = make_step("dismiss_alert");
        let ctx = test_ctx(Path::new("."));
        let polled = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            handle_dismiss_alert(&step, &driver, &ctx),
        )
        .await;
        assert!(polled.is_err(), "SHALL keep polling until the step timeout");
        let calls = driver.get_calls();
        assert!(!calls.iter().any(|c| c.0 == "tap"), "SHALL NOT tap");
        assert!(
            calls
                .iter()
                .filter(|c| c.0 == "dismiss_system_alert")
                .count()
                > 1,
            "SHALL ask SpringBoard again"
        );
    }

    // The tree's alert is tapped only when SpringBoard, asked after the
    // tree fetch, has no alert: a system alert in that tree is still up then
    // and is answered by label instead.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn dismiss_alert_asks_springboard_after_the_tree_fetch() {
        let driver = MockPlatformDriver::new(root_with_alert());
        let step = make_step("dismiss_alert");
        let ctx = test_ctx(Path::new("."));
        handle_dismiss_alert(&step, &driver, &ctx)
            .await
            .expect("an in-app alert SHALL be dismissed");
        let calls: Vec<_> = driver
            .get_calls()
            .into_iter()
            .map(|c| c.0)
            .filter(|n| ["get_hierarchy", "dismiss_system_alert", "tap"].contains(&n.as_str()))
            .take(3)
            .collect();
        assert_eq!(calls, vec!["get_hierarchy", "dismiss_system_alert", "tap"]);
    }

    // An endpoint that keeps failing (a gateway timeout) SHALL not hold an
    // in-app alert to the step timeout.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn accept_alert_taps_an_in_app_alert_when_springboard_errors() {
        let driver = MockPlatformDriver::new(root_with_alert());
        driver.set_error("accept_system_alert", "504 accept-system-alert timed out");
        let step = make_step("accept_alert");
        let ctx = test_ctx(Path::new("."));
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            handle_accept_alert(&step, &driver, &ctx),
        )
        .await
        .expect("SHALL not poll to the step timeout")
        .expect("the in-app alert SHALL be accepted");
        assert!(driver.get_calls().iter().any(|c| c.0 == "tap"));
    }

    fn root_with_system_alert() -> golem_element::Element {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        root.children.push(make_element_with_text(
            "Button",
            "Submit",
            Bounds::new(10, 100, 100, 44),
        ));
        let mut alert = make_element("Alert", Bounds::new(50, 200, 275, 150));
        alert.children.push(make_element_with_text(
            "StaticText",
            "Open in “App”?",
            Bounds::new(60, 210, 255, 20),
        ));
        alert.children.push(make_element_with_text(
            "Button",
            "Cancel",
            Bounds::new(60, 310, 80, 30),
        ));
        alert.children.push(make_element_with_text(
            "Button",
            "Open",
            Bounds::new(200, 310, 80, 30),
        ));
        golem_driver::common::cover_with_alerts(&mut root, vec![alert]);
        root
    }

    // #465: a tap through the app on a system alert fires XCTest's
    // interruption monitor, which accepts it. With the endpoint failing, the
    // step SHALL fail listing the buttons, and tap nothing.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn dismiss_alert_never_taps_a_system_alert_when_springboard_errors() {
        let driver = MockPlatformDriver::new(root_with_system_alert());
        driver.set_error("dismiss_system_alert", "504 dismiss-system-alert timed out");
        let step = make_step("dismiss_alert");
        let ctx = test_ctx(Path::new("."));
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            handle_dismiss_alert(&step, &driver, &ctx),
        )
        .await
        .expect("SHALL fail at once, not poll to the step timeout")
        .expect_err("an unanswerable system alert SHALL fail the step");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("\"Cancel\", \"Open\""),
            "SHALL list its buttons: {msg}"
        );
        assert_eq!(
            golem_events::extract_code(&err),
            Some(golem_events::FailureCode::FlowAlertInteraction)
        );
        assert!(
            !driver.get_calls().iter().any(|c| c.0 == "tap"),
            "SHALL tap nothing through the app"
        );
    }

    // SpringBoard reporting no alert while the tree still holds one means it
    // has just closed: look again, never tap it.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_system_alert_springboard_no_longer_reports_is_not_tapped() {
        let driver = MockPlatformDriver::new(make_element("View", Bounds::new(0, 0, 375, 812)));
        driver.push_hierarchy(root_with_system_alert());
        let step = make_step("accept_alert");
        let ctx = test_ctx(Path::new("."));
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            handle_accept_alert(&step, &driver, &ctx),
        )
        .await;
        assert!(!driver.get_calls().iter().any(|c| c.0 == "tap"));
    }

    fn id_button(id: &str, label: &str, x: i32) -> golem_element::Element {
        let mut b = make_element_with_text("Button", label, Bounds::new(x, 1500, 100, 100));
        b.accessibility_id = Some(id.to_string());
        b
    }

    fn picked(buttons: &[golem_element::Element], answer: Answer) -> String {
        alert_buttons::pick(buttons, answer, &[])
            .expect("SHALL pick a button")
            .0
            .text
            .clone()
            .unwrap_or_default()
    }

    #[test]
    fn a_permission_prompt_is_answered_by_its_button_ids() {
        // Android 11+ order: the refusal is last, so accept-by-position
        // would refuse.
        let camera = [
            id_button(
                "permission_allow_foreground_only_button",
                "While using the app",
                0,
            ),
            id_button("permission_allow_one_time_button", "Only this time", 100),
            id_button("permission_deny_button", "Don’t allow", 200),
        ];
        assert_eq!(picked(&camera, Answer::Accept), "While using the app");
        assert_eq!(picked(&camera, Answer::Dismiss), "Don’t allow");
        let notifications = [
            id_button("permission_allow_button", "Allow", 0),
            id_button(
                "permission_deny_and_dont_ask_again_button",
                "Don’t allow",
                100,
            ),
        ];
        assert_eq!(picked(&notifications, Answer::Accept), "Allow");
        assert_eq!(picked(&notifications, Answer::Dismiss), "Don’t allow");
    }

    #[test]
    fn a_framework_dialog_is_answered_by_its_button_ids_in_any_language() {
        // Neutral first: refusing by position would tap "Plus tard".
        let dialog = [
            id_button("android:id/button3", "Plus tard", 0),
            id_button("android:id/button2", "Annuler", 100),
            id_button("android:id/button1", "Oui", 200),
        ];
        assert_eq!(picked(&dialog, Answer::Accept), "Oui");
        assert_eq!(picked(&dialog, Answer::Dismiss), "Annuler");
    }

    // An in-tree alert no rule picks a button of SHALL fail at once, tap
    // nothing, and show the step with `buttons` to paste; with `buttons`
    // it SHALL tap the named one.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn an_alert_with_unknown_buttons_fails_until_buttons_names_one() {
        let mut root = make_element("FrameLayout", Bounds::new(28, 733, 1024, 988));
        root.children = vec![
            id_button("permission_new_kind_button", "Keep", 133),
            id_button("permission_other_button", "Discard", 333),
        ];
        let driver = MockPlatformDriver::new(root);
        let ctx = test_ctx(Path::new("."));
        let err = handle_accept_alert(&make_step("accept_alert"), &driver, &ctx)
            .await
            .expect_err("SHALL fail");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(golem_events::FailureCode::FlowAlertInteraction)
        );
        let msg = format!("{err:#}");
        assert!(msg.contains(r#"Its buttons: "Keep", "Discard""#), "{msg}");
        assert!(msg.contains(r#"buttons = ["Keep"]"#), "{msg}");
        assert!(!driver.get_calls().iter().any(|c| c.0 == "tap"));

        let mut step = make_step("accept_alert");
        step.params.insert(
            "buttons".into(),
            toml::Value::Array(vec![toml::Value::String("discard".into())]),
        );
        handle_accept_alert(&step, &driver, &ctx)
            .await
            .expect("SHALL tap the named button");
        let taps: Vec<_> = driver
            .get_calls()
            .into_iter()
            .filter(|c| c.0 == "tap")
            .collect();
        assert_eq!(taps[0].1, vec!["383", "1550"], "SHALL tap \"Discard\"");
    }

    #[test]
    fn buttons_must_be_a_list_of_labels() {
        let mut step = make_step("dismiss_alert");
        step.params
            .insert("buttons".into(), toml::Value::String("Cancel".into()));
        let err = step_buttons(&step).expect_err("a string SHALL be refused");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(golem_events::FailureCode::ParseMissingParam)
        );
    }

    // `buttons` reaches the companion first, ahead of the built-in labels.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn buttons_go_to_springboard_ahead_of_the_built_in_labels() {
        let driver = MockPlatformDriver::new(make_element("View", Bounds::new(0, 0, 375, 812)));
        let mut step = make_step("accept_alert");
        step.params.insert(
            "buttons".into(),
            toml::Value::Array(vec![toml::Value::String("Autoriser".into())]),
        );
        let ctx = test_ctx(Path::new("."));
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            handle_accept_alert(&step, &driver, &ctx),
        )
        .await;
        let calls = driver.get_calls();
        let sent = calls
            .iter()
            .find(|c| c.0 == "accept_system_alert")
            .expect("SHALL ask SpringBoard");
        assert_eq!(sent.1[0], "Autoriser");
        assert!(
            sent.1.contains(&"Allow".to_string()),
            "built-ins SHALL follow"
        );
    }

    #[test]
    fn a_dialog_without_ids_is_answered_by_built_in_labels() {
        let dialog = [
            make_element_with_text("Button", "Cancel", Bounds::new(0, 0, 10, 10)),
            make_element_with_text("Button", "OK", Bounds::new(20, 0, 10, 10)),
        ];
        assert_eq!(picked(&dialog, Answer::Accept), "OK");
        assert_eq!(picked(&dialog, Answer::Dismiss), "Cancel");
    }

    // On Android the permission prompt is the active window, inset from the
    // screen; accept_alert SHALL tap its grant, not its last button.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn accept_alert_grants_an_android_permission_prompt() {
        let mut root = make_element("FrameLayout", Bounds::new(28, 733, 1024, 988));
        root.children = vec![
            id_button(
                "permission_allow_foreground_only_button",
                "While using the app",
                133,
            ),
            id_button("permission_allow_one_time_button", "Only this time", 333),
            id_button("permission_deny_button", "Don’t allow", 533),
        ];
        let driver = MockPlatformDriver::new(root);
        let step = make_step("accept_alert");
        let ctx = test_ctx(Path::new("."));
        handle_accept_alert(&step, &driver, &ctx)
            .await
            .expect("accept_alert SHALL succeed");
        let taps: Vec<_> = driver
            .get_calls()
            .into_iter()
            .filter(|c| c.0 == "tap")
            .collect();
        assert_eq!(taps.len(), 1);
        assert_eq!(
            taps[0].1,
            vec!["183", "1550"],
            "SHALL tap \"While using the app\""
        );
    }

    #[test]
    fn the_tracking_prompt_is_refused_and_accepted_by_label() {
        let att = [
            make_element_with_text("Button", "Ask App Not to Track", Bounds::new(0, 0, 1, 1)),
            make_element_with_text("Button", "Allow", Bounds::new(0, 0, 1, 1)),
        ];
        assert_eq!(picked(&att, Answer::Dismiss), "Ask App Not to Track");
        assert_eq!(picked(&att, Answer::Accept), "Allow");
    }

    // Bug 4: a companion death during the accept_alert poll loop's hierarchy
    // fetch SHALL propagate the death code (so the step loop's recovery fires),
    // NOT be swallowed and spun on until the step deadline (→ EF408).
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn accept_alert_propagates_companion_death_from_hierarchy() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        driver.set_error_coded(
            "get_hierarchy",
            golem_events::FailureCode::DeviceCompanionUnreachable,
            "connection refused",
        );

        let step = make_step("accept_alert");
        let ctx = test_ctx(Path::new("."));
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            handle_accept_alert(&step, &driver, &ctx),
        )
        .await
        .expect("accept_alert SHALL return promptly on a death, not spin to the deadline")
        .expect_err("a companion death SHALL surface as an Err, not be swallowed");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(golem_events::FailureCode::DeviceCompanionUnreachable),
            "the death code SHALL propagate so recovery can engage (not EF408)"
        );
    }

    // Bug 4: a coded companion death from `accept_system_alert` SHALL propagate
    // rather than being `.unwrap_or(false)`-swallowed into another poll cycle.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn accept_alert_propagates_companion_death_from_system_alert() {
        // No in-app alert in the tree → the loop falls through to
        // accept_system_alert, which dies.
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        driver.set_error_coded(
            "accept_system_alert",
            golem_events::FailureCode::DeviceCompanionDropped,
            "connection closed before message completed",
        );

        let step = make_step("accept_alert");
        let ctx = test_ctx(Path::new("."));
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            handle_accept_alert(&step, &driver, &ctx),
        )
        .await
        .expect("accept_alert SHALL return promptly on a death, not spin to the deadline")
        .expect_err("a companion death SHALL surface as an Err, not be swallowed");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(golem_events::FailureCode::DeviceCompanionDropped),
            "a coded death from accept_system_alert SHALL propagate, not become false"
        );
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn dismiss_alert_fails_when_no_alert() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let step = make_step("dismiss_alert");
        let ctx = test_ctx(Path::new("."));
        // dismiss_alert polls until step timeout for an alert. With no
        // alert present, the action either errors out (preserved fast
        // path) or polls until the wall-clock cap below trips.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            handle_dismiss_alert(&step, &driver, &ctx),
        )
        .await;
        if let Ok(Ok(_)) = result {
            panic!("dismiss_alert SHALL NOT succeed when no alert is displayed")
        }
    }

    // ── run action path validation tests ──────────────────────────────

    #[tokio::test]
    async fn run_action_rejects_path_traversal() {
        let mut vars = make_vars();
        let ctx = test_ctx(Path::new("."));

        let mut step = make_step("run");
        step.params.insert(
            "script".to_string(),
            toml::Value::String("../etc/passwd".to_string()),
        );

        let result = handle_run(&step, &mut vars, &ctx).await;
        assert!(result.is_err(), "run SHALL reject path traversal");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("path traversal"),
            "error SHALL mention path traversal, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn run_action_rejects_nonexistent_script() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let mut vars = make_vars();
        let ctx = test_ctx(tmp.path());

        let mut step = make_step("run");
        step.params.insert(
            "script".to_string(),
            toml::Value::String("nonexistent.sh".to_string()),
        );

        let result = handle_run(&step, &mut vars, &ctx).await;
        assert!(result.is_err(), "run SHALL fail when script does not exist");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("not found"),
            "error SHALL mention script not found, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn run_action_without_script_param_returns_error() {
        let mut vars = make_vars();
        let ctx = test_ctx(Path::new("."));

        let step = make_step("run");
        // No script param

        let result = handle_run(&step, &mut vars, &ctx).await;
        assert!(result.is_err(), "run SHALL require 'script' param");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("script"),
            "error SHALL mention 'script' param, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn run_action_resolves_leading_slash_to_project_root() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let script_path = tmp.path().join("scripts").join("tool.sh");
        std::fs::create_dir_all(script_path.parent().expect("has parent")).expect("create dir");
        std::fs::write(&script_path, "#!/bin/sh\necho rooted\n").expect("write script");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
                .expect("set permissions");
        }

        let mut vars = make_vars();
        let ctx = test_ctx(tmp.path());

        let mut step = make_step("run");
        step.params.insert(
            "script".to_string(),
            toml::Value::String("/scripts/tool.sh".to_string()),
        );
        step.save_to = Some("out".to_string());

        handle_run(&step, &mut vars, &ctx)
            .await
            .expect("run SHALL resolve leading / to project_root");

        let saved = vars.get("out").expect("out variable should exist");
        let obj = saved.as_object().expect("result SHALL be an object");
        assert_eq!(
            obj.get("stdout"),
            Some(&VarValue::string("rooted")),
            "stdout SHALL contain the script output"
        );
    }

    // ── await_email requires inbox param ──────────────────────────────

    #[tokio::test]
    async fn await_email_requires_inbox_param() {
        let mut vars = make_vars();

        let step = make_step("await_email");
        // No inbox param

        let result = handle_await_email(&step, &mut vars).await;
        assert!(result.is_err(), "await_email SHALL require 'inbox' param");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("inbox"),
            "error SHALL mention 'inbox' param, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn await_email_fails_when_inbox_not_in_vars() {
        let mut vars = make_vars();

        let mut step = make_step("await_email");
        step.params.insert(
            "inbox".to_string(),
            toml::Value::String("test_inbox".to_string()),
        );

        let result = handle_await_email(&step, &mut vars).await;
        assert!(
            result.is_err(),
            "await_email SHALL fail when inbox not in vars"
        );
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("not found"),
            "error SHALL mention inbox not found, got: {err_msg}"
        );
    }

    // ── load_fixture requires params ──────────────────────────────────

    #[tokio::test]
    async fn load_fixture_requires_fixture_param() {
        let mut vars = make_vars();
        let ctx = test_ctx(Path::new("."));

        let step = make_step("load_fixture");
        // No fixture param

        let result = handle_load_fixture(&step, &mut vars, &ctx).await;
        assert!(
            result.is_err(),
            "load_fixture SHALL require 'fixture' param"
        );
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("fixture"),
            "error SHALL mention 'fixture' param, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn load_fixture_requires_as_param() {
        let mut vars = make_vars();
        let ctx = test_ctx(Path::new("."));

        let mut step = make_step("load_fixture");
        step.params.insert(
            "fixture".to_string(),
            toml::Value::String("some_fixture".to_string()),
        );
        // No 'as' param

        let result = handle_load_fixture(&step, &mut vars, &ctx).await;
        assert!(result.is_err(), "load_fixture SHALL require 'as' param");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("as"),
            "error SHALL mention 'as' param, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn load_fixture_loads_vars_into_store() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let fixtures_dir = tmp.path().join("__fixtures__");
        std::fs::create_dir_all(&fixtures_dir).expect("create fixtures dir");
        std::fs::write(
            fixtures_dir.join("user.toml"),
            "[vars]\nemail = \"test@example.com\"\nname = \"Test User\"\n",
        )
        .expect("write fixture");

        let mut vars = make_vars();
        let ctx = test_ctx(tmp.path());

        let mut step = make_step("load_fixture");
        step.params.insert(
            "fixture".to_string(),
            toml::Value::String("user".to_string()),
        );
        step.params
            .insert("as".to_string(), toml::Value::String("account".to_string()));

        handle_load_fixture(&step, &mut vars, &ctx)
            .await
            .expect("load_fixture SHALL succeed");

        let account = vars
            .resolve("account")
            .expect("account SHALL exist in store");
        let obj = account.as_object().expect("account SHALL be an object");
        assert_eq!(
            obj.get("email"),
            Some(&VarValue::string("test@example.com")),
            "email SHALL be loaded from fixture"
        );
        assert_eq!(
            obj.get("name"),
            Some(&VarValue::string("Test User")),
            "name SHALL be loaded from fixture"
        );
    }

    // ── push_notification defaults missing title/body to empty ─────────

    // 1. With no params at all, title and body default to "" and payload to None.
    #[tokio::test]
    async fn push_notification_defaults_missing_params() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let step = make_step("push_notification");
        // No title/body/payload params

        handle_push_notification(&step, &driver)
            .await
            .expect("push_notification SHALL succeed with defaults");

        let calls = driver.get_calls();
        let pn_calls: Vec<_> = calls
            .iter()
            .filter(|c| c.0 == "push_notification")
            .collect();
        assert_eq!(pn_calls.len(), 1, "SHALL call push_notification once");
        // payload is None → mock represents it as empty/omitted; title and
        // body SHALL be the empty-string defaults.
        assert_eq!(pn_calls[0].1[0], "", "title SHALL default to empty string");
        assert_eq!(pn_calls[0].1[1], "", "body SHALL default to empty string");
    }

    // ── bash failure path ──────────────────────────────────────────────

    // 2. A command with a non-zero exit code SHALL fail the action and the
    //    error SHALL surface the exit code.
    #[tokio::test]
    async fn bash_nonzero_exit_returns_error() {
        let mut vars = make_vars();

        let mut step = make_step("bash");
        step.params
            .insert("run".to_string(), toml::Value::String("exit 3".to_string()));

        let result = handle_bash(
            &step,
            &mut vars,
            &crate::context::test_ctx(std::path::Path::new(".")),
        )
        .await;
        assert!(result.is_err(), "bash SHALL fail on non-zero exit");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("exit code 3"),
            "error SHALL surface the exit code, got: {err_msg}"
        );
    }

    // ── run action passes args to the script ───────────────────────────

    // 3. The `args` array SHALL be forwarded to the executed script.
    #[tokio::test]
    async fn run_action_forwards_args() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let script_path = tmp.path().join("echo_args.sh");
        std::fs::write(&script_path, "#!/bin/sh\necho \"$1-$2\"\n").expect("write script");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
                .expect("set permissions");
        }

        let mut vars = make_vars();
        let ctx = test_ctx(tmp.path());

        let mut step = make_step("run");
        step.params.insert(
            "script".to_string(),
            toml::Value::String("echo_args.sh".to_string()),
        );
        step.params.insert(
            "args".to_string(),
            toml::Value::Array(vec![
                toml::Value::String("alpha".to_string()),
                toml::Value::String("beta".to_string()),
            ]),
        );
        step.save_to = Some("result".to_string());

        handle_run(&step, &mut vars, &ctx)
            .await
            .expect("run SHALL succeed and forward args");

        let saved = vars.get("result").expect("result variable should exist");
        let obj = saved.as_object().expect("result SHALL be an object");
        assert_eq!(
            obj.get("stdout"),
            Some(&VarValue::string("alpha-beta")),
            "args SHALL be forwarded to the script in order"
        );
    }

    // ── run action failure path saves output then errors ───────────────

    // 4. On a non-zero script exit, save_to SHALL still be populated with the
    //    exit_code, and the action SHALL then return an error.
    #[tokio::test]
    async fn run_action_failure_saves_exit_code_then_errors() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let script_path = tmp.path().join("fail.sh");
        std::fs::write(&script_path, "#!/bin/sh\necho partial\nexit 7\n").expect("write script");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
                .expect("set permissions");
        }

        let mut vars = make_vars();
        let ctx = test_ctx(tmp.path());

        let mut step = make_step("run");
        step.params.insert(
            "script".to_string(),
            toml::Value::String("fail.sh".to_string()),
        );
        step.save_to = Some("result".to_string());

        let result = handle_run(&step, &mut vars, &ctx).await;
        assert!(result.is_err(), "run SHALL fail on non-zero exit");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("exit code 7"),
            "error SHALL surface exit code, got: {err_msg}"
        );

        // save_to SHALL be populated before the failure is reported.
        let saved = vars
            .get("result")
            .expect("result SHALL be saved on failure");
        let obj = saved.as_object().expect("result SHALL be an object");
        assert_eq!(
            obj.get("exit_code"),
            Some(&VarValue::string("7")),
            "exit_code SHALL be saved as a string"
        );
        assert_eq!(
            obj.get("stdout"),
            Some(&VarValue::string("partial")),
            "stdout SHALL be captured even on failure"
        );
    }

    // ── http unsupported method bails ──────────────────────────────────

    // 5. An unrecognised HTTP method SHALL bail before any network access.
    #[tokio::test]
    async fn http_unsupported_method_bails() {
        let mut vars = make_vars();

        let mut step = make_step("http_options");
        step.params.insert(
            "url".to_string(),
            toml::Value::String("http://127.0.0.1:0/".to_string()),
        );

        let result = handle_http(&step, &mut vars, "OPTIONS").await;
        assert!(result.is_err(), "unsupported method SHALL error");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("Unsupported HTTP method"),
            "error SHALL mention unsupported method, got: {err_msg}"
        );
    }

    // ── fail action default message ────────────────────────────────────

    // 6. With no message param, handle_fail SHALL use the default message.
    #[tokio::test]
    async fn fail_action_uses_default_message_when_no_message() {
        let step = make_step("fail");
        // No message param set

        let result = handle_fail(&step);
        assert!(result.is_err(), "fail SHALL always error");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("Flow failed (no message provided)"),
            "error SHALL use the default message, got: {err_msg}"
        );
    }

    // ── accept_alert with single button taps that button ───────────────

    // 7. A single-button alert SHALL have its only button tapped by accept.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn accept_alert_single_button_taps_only_button() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let mut alert = make_element("Alert", Bounds::new(50, 200, 275, 150));
        let ok_btn = make_element_with_text("Button", "OK", Bounds::new(60, 310, 200, 30));
        alert.children.push(ok_btn);
        root.children.push(alert);
        let driver = MockPlatformDriver::new(root);

        let step = make_step("accept_alert");
        let ctx = test_ctx(Path::new("."));
        handle_accept_alert(&step, &driver, &ctx)
            .await
            .expect("accept_alert SHALL succeed for single-button alert");

        let calls = driver.get_calls();
        let tap_calls: Vec<_> = calls.iter().filter(|c| c.0 == "tap").collect();
        assert_eq!(tap_calls.len(), 1, "SHALL tap the only button");
        // Only button center: x=60+100=160, y=310+15=325
        assert_eq!(
            tap_calls[0].1,
            vec!["160", "325"],
            "SHALL tap the sole button"
        );
    }

    // ── accept_alert fails when alert has no buttons ───────────────────

    // 8. An alert element with no button children SHALL make accept_alert fail.
    #[tokio::test]
    async fn accept_alert_no_buttons_fails() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let alert = make_element("Alert", Bounds::new(50, 200, 275, 150));
        root.children.push(alert);
        let driver = MockPlatformDriver::new(root);

        let step = make_step("accept_alert");
        let ctx = test_ctx(Path::new("."));
        let result = handle_accept_alert(&step, &driver, &ctx).await;
        assert!(result.is_err(), "accept_alert SHALL fail with no buttons");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("no buttons found"),
            "error SHALL mention no buttons, got: {err_msg}"
        );
    }

    // ── dismiss_alert fails when alert has no buttons ──────────────────

    // 9. An alert element with no button children SHALL make dismiss_alert fail.
    #[tokio::test]
    async fn dismiss_alert_no_buttons_fails() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let alert = make_element("Alert", Bounds::new(50, 200, 275, 150));
        root.children.push(alert);
        let driver = MockPlatformDriver::new(root);

        let step = make_step("dismiss_alert");
        let ctx = test_ctx(Path::new("."));
        let result = handle_dismiss_alert(&step, &driver, &ctx).await;
        assert!(result.is_err(), "dismiss_alert SHALL fail with no buttons");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("no buttons found"),
            "error SHALL mention no buttons, got: {err_msg}"
        );
    }

    // ── await_email reports missing inbox credential fields ────────────

    // 10. When the inbox var exists but lacks imap_host, the action SHALL
    //     fail naming the missing field.
    #[tokio::test]
    async fn await_email_fails_when_inbox_missing_imap_host() {
        let mut vars = make_vars();
        // Inbox object present, but no imap_host key.
        vars.set_in_scope(
            ScopeLevel::Flow,
            "test_inbox",
            VarValue::object(vec![("imap_port", VarValue::string("993"))]),
        );

        let mut step = make_step("await_email");
        step.params.insert(
            "inbox".to_string(),
            toml::Value::String("test_inbox".to_string()),
        );

        let result = handle_await_email(&step, &mut vars).await;
        assert!(result.is_err(), "await_email SHALL fail without imap_host");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("imap_host"),
            "error SHALL name the missing imap_host field, got: {err_msg}"
        );
    }

    // 11. A present-but-non-numeric imap_port SHALL be rejected as invalid.
    #[tokio::test]
    async fn await_email_fails_when_imap_port_invalid() {
        let mut vars = make_vars();
        vars.set_in_scope(
            ScopeLevel::Flow,
            "test_inbox",
            VarValue::object(vec![
                ("imap_host", VarValue::string("imap.example.com")),
                ("imap_port", VarValue::string("not-a-number")),
            ]),
        );

        let mut step = make_step("await_email");
        step.params.insert(
            "inbox".to_string(),
            toml::Value::String("test_inbox".to_string()),
        );

        let result = handle_await_email(&step, &mut vars).await;
        assert!(
            result.is_err(),
            "await_email SHALL reject invalid imap_port"
        );
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("imap_port"),
            "error SHALL name the imap_port field, got: {err_msg}"
        );
    }

    // ── alert/hierarchy-change path: wait_for_alert_gone observes the
    //    alert leaving the tree across successive get_hierarchy calls ────

    /// Build a root containing a two-button alert (Cancel, OK).
    fn root_with_alert() -> golem_element::Element {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let mut alert = make_element("Alert", Bounds::new(50, 200, 275, 150));
        let cancel_btn = make_element_with_text("Button", "Cancel", Bounds::new(60, 310, 80, 30));
        let ok_btn = make_element_with_text("Button", "OK", Bounds::new(200, 310, 80, 30));
        alert.children.push(cancel_btn);
        alert.children.push(ok_btn);
        root.children.push(alert);
        root
    }

    // 12. After accept_alert taps the positive button, wait_for_alert_gone
    //     SHALL observe the alert leaving the hierarchy on a subsequent
    //     get_hierarchy and return promptly (not spin to its deadline).
    //     The mock's FIFO queue models the alert disappearing: the first
    //     get_hierarchy (the resolve loop) sees the alert, and the next one
    //     (wait_for_alert_gone) sees an alert-free tree.
    #[tokio::test]
    async fn accept_alert_returns_when_hierarchy_loses_alert() {
        let driver = MockPlatformDriver::new(make_element("View", Bounds::new(0, 0, 375, 812)));
        // First get_hierarchy: alert present → accept_alert taps OK.
        driver.push_hierarchy(root_with_alert());
        // Steady fallback (after the queue drains) is an alert-free View, so
        // wait_for_alert_gone's first poll sees no alert and returns.

        let step = make_step("accept_alert");
        let ctx = test_ctx(Path::new("."));

        // A tight wall-clock cap proves we did NOT spin to the 2.5s
        // wait_for_alert_gone deadline: the hierarchy change short-circuits.
        let outcome = tokio::time::timeout(
            std::time::Duration::from_millis(1500),
            handle_accept_alert(&step, &driver, &ctx),
        )
        .await
        .expect("accept_alert SHALL return before the 2.5s alert-gone deadline");
        outcome.expect("accept_alert SHALL succeed once the alert leaves the tree");

        let calls = driver.get_calls();
        let tap_calls: Vec<_> = calls.iter().filter(|c| c.0 == "tap").collect();
        assert_eq!(tap_calls.len(), 1, "SHALL tap exactly one button");
        // Last button (OK) center: x=200+40=240, y=310+15=325.
        assert_eq!(
            tap_calls[0].1,
            vec!["240", "325"],
            "SHALL tap the positive (last) button"
        );
        // wait_for_alert_gone SHALL have polled the hierarchy again after the
        // tap (more than the single resolve fetch).
        let gh_calls = calls.iter().filter(|c| c.0 == "get_hierarchy").count();
        assert!(
            gh_calls >= 2,
            "SHALL re-poll get_hierarchy in wait_for_alert_gone, got {gh_calls}"
        );
    }

    // 13. dismiss_alert taps the negative button, then wait_for_alert_gone
    //     SHALL keep polling while the alert lingers (mid-dismiss
    //     animation) and return only once a later get_hierarchy shows the
    //     alert is gone. The FIFO queue models the alert persisting for one
    //     extra poll after the tap before the alert-free tree appears.
    #[tokio::test]
    async fn dismiss_alert_polls_until_lingering_alert_clears() {
        let driver = MockPlatformDriver::new(make_element("View", Bounds::new(0, 0, 375, 812)));
        // 1st get_hierarchy (resolve loop): alert present → tap Cancel.
        driver.push_hierarchy(root_with_alert());
        // 2nd get_hierarchy (wait_for_alert_gone, first poll): alert still
        // present mid-dismiss → loop continues.
        driver.push_hierarchy(root_with_alert());
        // 3rd+ get_hierarchy: queue drained → steady alert-free View, so the
        // poll sees no alert and returns.

        let step = make_step("dismiss_alert");
        let ctx = test_ctx(Path::new("."));

        let outcome = tokio::time::timeout(
            std::time::Duration::from_millis(2000),
            handle_dismiss_alert(&step, &driver, &ctx),
        )
        .await
        .expect("dismiss_alert SHALL return before the 2.5s alert-gone deadline");
        outcome.expect("dismiss_alert SHALL succeed once the lingering alert clears");

        let calls = driver.get_calls();
        let tap_calls: Vec<_> = calls.iter().filter(|c| c.0 == "tap").collect();
        assert_eq!(tap_calls.len(), 1, "SHALL tap exactly one button");
        // First button (Cancel) center: x=60+40=100, y=310+15=325.
        assert_eq!(
            tap_calls[0].1,
            vec!["100", "325"],
            "SHALL tap the negative (first) button"
        );
        // resolve fetch + at least two wait_for_alert_gone polls (lingering,
        // then clear).
        let gh_calls = calls.iter().filter(|c| c.0 == "get_hierarchy").count();
        assert!(
            gh_calls >= 3,
            "SHALL re-poll get_hierarchy until the alert clears, got {gh_calls}"
        );
    }

    // ── create_inbox ──────────────────────────────────────────────────

    const ETHEREAL_FIXTURE: &str = r#"{
        "user": "abc123@ethereal.email",
        "pass": "s3cretP4ss",
        "smtp": { "host": "smtp.ethereal.email", "port": 587, "secure": false },
        "imap": { "host": "imap.ethereal.email", "port": 993, "secure": true }
    }"#;

    struct StubHttp(&'static str);

    #[async_trait::async_trait]
    impl golem_email::HttpClient for StubHttp {
        async fn post(&self, _url: &str) -> Result<String> {
            Ok(self.0.to_string())
        }
    }

    fn stub_ethereal() -> EtherealClient {
        EtherealClient::with_http_client(Box::new(StubHttp(ETHEREAL_FIXTURE)))
    }

    // provision_inbox with the ethereal provider returns a parsed account.
    #[tokio::test]
    async fn provision_inbox_ethereal_maps_account() {
        let account = provision_inbox("ethereal", 15000, stub_ethereal())
            .await
            .expect("ethereal provisioning SHALL succeed with a valid response");
        assert_eq!(account.user, "abc123@ethereal.email");
        assert_eq!(account.imap_host, "imap.ethereal.email");
        assert_eq!(account.imap_port, 993);
    }

    // An unknown provider SHALL error rather than silently doing nothing.
    #[tokio::test]
    async fn provision_inbox_unknown_provider_errors() {
        let err = provision_inbox("mailhog", 15000, stub_ethereal())
            .await
            .expect_err("an unknown provider SHALL error");
        assert!(
            format!("{err:#}").contains("unknown provider 'mailhog'"),
            "error SHALL name the unknown provider: {err:#}"
        );
    }

    // The saved object SHALL expose the exact fields await_email reads from
    // its inbox namespace (imap_host/imap_port/user/pass), plus address==user
    // and stringified ports.
    #[test]
    fn inbox_object_exposes_await_email_contract() {
        let account =
            golem_email::EtherealAccount::from_api_response(ETHEREAL_FIXTURE).expect("parse");
        let obj = inbox_object(&account);
        let get = |k: &str| {
            obj.get_path(k)
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| panic!("missing field {k}"))
        };
        assert_eq!(get("address"), "abc123@ethereal.email");
        assert_eq!(get("user"), "abc123@ethereal.email");
        assert_eq!(get("pass"), "s3cretP4ss");
        assert_eq!(get("imap_host"), "imap.ethereal.email");
        assert_eq!(get("imap_port"), "993");
        assert_eq!(get("smtp_host"), "smtp.ethereal.email");
        assert_eq!(get("smtp_port"), "587");
    }

    #[test]
    fn a_saved_inbox_masks_its_password() {
        let account =
            golem_email::EtherealAccount::from_api_response(ETHEREAL_FIXTURE).expect("parse");
        let mut vars = make_vars();
        save_inbox(&mut vars, "inbox", &account);
        assert_eq!(
            golem_common::secrets::mask("user abc123@ethereal.email pass s3cretP4ss"),
            "user abc123@ethereal.email pass ${inbox.pass}"
        );
    }

    // handle_create_inbox SHALL require a provider param (fails before any I/O).
    #[tokio::test]
    async fn create_inbox_missing_provider_errors() {
        let mut vars = make_vars();
        let mut step = make_step("create_inbox");
        step.save_to = Some("inbox".to_string());
        let err = handle_create_inbox(&step, &mut vars)
            .await
            .expect_err("missing provider SHALL error");
        assert!(format!("{err:#}").contains("requires 'provider'"));
    }

    // handle_create_inbox SHALL require save_to (the inbox is useless unbound).
    #[tokio::test]
    async fn create_inbox_missing_save_to_errors() {
        let mut vars = make_vars();
        let mut step = make_step("create_inbox");
        step.params.insert(
            "provider".to_string(),
            toml::Value::String("ethereal".to_string()),
        );
        let err = handle_create_inbox(&step, &mut vars)
            .await
            .expect_err("missing save_to SHALL error");
        assert!(format!("{err:#}").contains("requires 'save_to'"));
    }
}
