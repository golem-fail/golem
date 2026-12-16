use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::Result;
use golem_driver::PlatformDriver;
use golem_events::CodeExt;
use golem_parser::{AppConfig, Step};

use crate::context::ExecutionContext;

/// Apply a permission map (`permission -> mode`) to an app, returning any
/// non-fatal warnings the driver surfaced (e.g. a photos pre-grant that
/// couldn't be applied prompt-free and will fall back to a runtime prompt).
///
/// The mode (`allow`/`deny`/`ask`/`limited`/`always`) is validated by
/// the parser/runner before it reaches here; the driver maps it to the platform
/// primitive (`simctl`/`applesimutils`/`pm`). Keys are applied in sorted order
/// so logs and `--seed` replay stay deterministic. The caller is responsible
/// for the app being stopped first: iOS TCC ignores grants made to a running
/// process. Shared by launch-time (`[[flow.apps]].permissions`) and the
/// `launch` action's per-launch `permissions`. A permission whose setting
/// kills the companion gets it restarted before this returns.
pub(crate) async fn apply_permissions_map(
    driver: &dyn PlatformDriver,
    bundle_id: &str,
    permissions: &HashMap<String, String>,
    ctx: &ExecutionContext<'_>,
) -> Result<Vec<String>> {
    let mut entries: Vec<(&String, &String)> = permissions.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let mut warnings = Vec::new();
    let mut companion_lost = false;
    for (permission, mode) in entries {
        if let Some(warning) = driver.set_permission(bundle_id, permission, mode).await? {
            warnings.push(warning);
        }
        companion_lost |= driver.permission_restarts_companion(permission);
    }
    if let (true, Some(recovery)) = (companion_lost, ctx.recovery) {
        // Attempt 0: a planned restart, not one of the recovery budget's.
        crate::executor::restart_and_emit(recovery, ctx, 0).await?;
    }
    Ok(warnings)
}

/// Parse the `launch` action's optional `permissions = { … }` table into a
/// shorthand→mode map. Absent → empty. A non-table value, or a non-string
/// entry, is a P422 authoring error.
fn parse_launch_permissions(step: &Step) -> Result<HashMap<String, String>> {
    let Some(value) = step.params.get("permissions") else {
        return Ok(HashMap::new());
    };
    let table = value.as_table().ok_or_else(|| {
        golem_events::coded(
            golem_events::FailureCode::ParseMissingParam,
            anyhow::anyhow!(
                "launch 'permissions' must be a table of shorthand = \"allow\"|\"deny\"|\"ask\""
            ),
        )
    })?;
    let mut map = HashMap::with_capacity(table.len());
    for (permission, mode) in table {
        let mode = mode.as_str().ok_or_else(|| {
            golem_events::coded(
                golem_events::FailureCode::ParseMissingParam,
                anyhow::anyhow!("launch permission '{permission}' mode must be a string"),
            )
        })?;
        golem_parser::permissions::validate_permission_entry(permission, mode).map_err(|msg| {
            golem_events::coded(
                golem_events::FailureCode::ParseMissingParam,
                anyhow::anyhow!("launch permissions: {msg}"),
            )
        })?;
        map.insert(permission.clone(), mode.to_string());
    }
    Ok(map)
}

/// The name a flow gives the device's browser without declaring it.
pub(crate) const BROWSER: &str = "browser";

/// Resolve the app identifier from a step to a bundle ID.
///
/// The step's `app` field can be either:
/// - A friendly name defined in `[[flow.apps]]` (e.g. `"app"`) — resolved to the bundle ID.
/// - `"browser"`, the device's browser (`browser`, from the driver), unless the
///   flow gives it a bundle.
/// - A bundle ID directly (e.g. `"fail.golem.test"`) — used as-is.
///
/// If `apps` is empty or the name doesn't match, the value is treated as a bundle ID.
pub(crate) fn resolve_app_bundle<'a>(
    step: &'a Step,
    apps: &'a [AppConfig],
    browser: Option<&'static str>,
    platform: &str,
) -> Result<&'a str> {
    // No `app`: the flow's first app, which a session puts first.
    let app_ref = match step
        .app
        .as_deref()
        .or(apps.first().map(|a| a.name.as_str()))
    {
        Some(app) => app,
        None => {
            return Err(golem_events::coded(
                golem_events::FailureCode::ParseMissingParam,
                anyhow::anyhow!("No app specified for {} action", step.action),
            ))
        }
    };
    let builtin_browser = || {
        browser.ok_or_else(|| {
            golem_events::coded(
                golem_events::FailureCode::ParseMissingParam,
                anyhow::anyhow!(
                    "this device has no built-in browser; give one a bundle: \
                     [[apps]] name = \"browser\" bundle = \"…\""
                ),
            )
        })
    };

    // Try to resolve as a friendly name first.
    if let Some(config) = apps.iter().find(|a| a.name == app_ref) {
        let bundle = config
            .bundle_for(platform)
            .map_err(|e| golem_events::coded(golem_events::FailureCode::ParseMissingParam, e))?;
        if let Some(bundle) = bundle {
            return Ok(bundle);
        }
        if app_ref == BROWSER {
            return builtin_browser();
        }
        return Err(golem_events::coded(
            golem_events::FailureCode::ParseMissingParam,
            anyhow::anyhow!(
                "app '{}' has no bundle id — add one to [[flow.apps]] or to [[apps]] in golem.toml",
                config.name
            ),
        ));
    }
    if app_ref == BROWSER {
        return builtin_browser();
    }

    // Fall back to treating it as a direct bundle ID.
    Ok(app_ref)
}

/// Launch the app with the given bundle_id. Records wall-clock launch timing
/// on the execution context when perf capture is active.
pub(crate) async fn handle_launch(
    step: &Step,
    driver: &dyn PlatformDriver,
    apps: &[AppConfig],
    ctx: &ExecutionContext<'_>,
) -> Result<()> {
    let bundle_id = resolve_app_bundle(step, apps, driver.browser_bundle(), &ctx.platform())?;
    let permissions = parse_launch_permissions(step)?;
    // A launch carrying `permissions` is always a hard restart: iOS TCC only
    // applies grants to a stopped process, so the app must be terminated
    // before the grant and the launch must be a fresh start — a soft
    // foreground would read stale permission state. `restart = true` forces
    // the same path explicitly.
    if step.restart == Some(true) || !permissions.is_empty() {
        let _ = driver.stop_app(bundle_id).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if !permissions.is_empty() {
        for warning in apply_permissions_map(driver, bundle_id, &permissions, ctx).await? {
            ctx.substep(golem_events::SubstepEvent::DriverWarning { message: warning });
        }
    }
    let start = Instant::now();
    // `launch_app` includes the post-launch settle gate (node-count
    // stability via `await_first_frame`) so the OS-transition pause is
    // already absorbed there. Additional WebView-enrichment settle
    // runs out-of-band after this step returns (see policy.rs's
    // `needs_post_settle`), not inline — otherwise the launch step's
    // own timeout would absorb the wait.
    // A companion death mid-launch must keep its transport code (D505/D507) so
    // the step loop's recovery fires: a launch witnesses no mutation, so
    // recovery relaunches the companion and retries the launch. Coercing to
    // AppLifecycleFailed would mask the death code, and recovery — which keys
    // off `is_companion_death` — would never fire, hard-failing the step and
    // cascading every subsequent launch to connection-refused.
    let watch = crate::updates_check::begin(ctx.updates.as_deref(), driver, bundle_id).await;
    let warning = match crate::dev_client::launch_app(driver, bundle_id, ctx.dev).await {
        Err(e) if crate::recovery::is_companion_death_err(&e) => return Err(e),
        other => other.code(golem_events::FailureCode::AppLifecycleFailed)?,
    };
    let launch_ms = start.elapsed().as_millis() as u64;
    crate::updates_check::verify(watch).await?;
    ctx.substep(golem_events::SubstepEvent::AppLaunch {
        bundle: bundle_id.to_string(),
        duration_ms: launch_ms,
    });
    if let Some(message) = warning {
        ctx.substep(golem_events::SubstepEvent::DriverWarning { message });
    }
    if let Some(collector) = ctx.perf_collector {
        ctx.set_launch_ms(launch_ms);
        collector.set_active(bundle_id);
    }
    Ok(())
}

/// Stop/terminate the app.
pub(crate) async fn handle_stop(
    step: &Step,
    driver: &dyn PlatformDriver,
    apps: &[AppConfig],
    ctx: &ExecutionContext<'_>,
) -> Result<()> {
    let bundle_id = resolve_app_bundle(step, apps, driver.browser_bundle(), &ctx.platform())?;
    // As in `handle_launch`: a companion death mid-stop keeps its transport
    // code so recovery fires, rather than masking it as a stop failure.
    match driver.stop_app(bundle_id).await {
        Err(e) if crate::recovery::is_companion_death_err(&e) => return Err(e),
        other => other.code(golem_events::FailureCode::AppLifecycleFailed)?,
    };
    ctx.substep(golem_events::SubstepEvent::AppStop {
        bundle: bundle_id.to_string(),
    });
    // Brief pause for the OS to finish terminating the app — no hierarchy
    // fetch needed since the app is gone.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    if let Some(collector) = ctx.perf_collector {
        collector.clear_active(bundle_id);
    }
    Ok(())
}

/// Clear app data/cache.
pub(crate) async fn handle_clear_data(
    step: &Step,
    driver: &dyn PlatformDriver,
    apps: &[AppConfig],
    platform: &str,
) -> Result<()> {
    let bundle_id = resolve_app_bundle(step, apps, driver.browser_bundle(), platform)?;
    driver.clear_app_data(bundle_id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::test_helpers::*;
    use crate::context::{test_ctx, TestHarness};
    use golem_driver::MockPlatformDriver;
    use golem_element::Bounds;
    use golem_events::{extract_code, EventKind, FailureCode, SubstepEvent};
    use std::path::Path;

    // ── launch action calls driver.launch_app ─────────────────────────

    #[tokio::test]
    async fn launch_action_calls_driver_launch_app() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        let ctx = test_ctx(Path::new("."));

        let mut step = make_step("launch");
        step.app = Some("com.example.app".to_string());

        handle_launch(&step, &driver, &[], &ctx)
            .await
            .expect("launch should succeed");

        let calls = driver.get_calls();
        let launch_calls: Vec<_> = calls.iter().filter(|c| c.0 == "launch_app").collect();
        assert_eq!(launch_calls.len(), 1);
        assert_eq!(launch_calls[0].1, vec!["com.example.app"]);
    }

    // ── launch permissions map applies before the launch ─────────────

    fn perms_param(pairs: &[(&str, &str)]) -> toml::Value {
        let mut table = toml::value::Table::new();
        for (k, v) in pairs {
            table.insert(k.to_string(), toml::Value::String(v.to_string()));
        }
        toml::Value::Table(table)
    }

    // A `launch` carrying `permissions` is a hard restart: stop -> apply -> launch.
    // `"allow"` grants, `"deny"` revokes; keys apply in sorted order.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn launch_with_permissions_stops_applies_then_launches() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        let ctx = test_ctx(Path::new("."));

        let mut step = make_step("launch");
        step.app = Some("com.example.app".to_string());
        step.params.insert(
            "permissions".to_string(),
            perms_param(&[
                ("microphone", "allow"),
                ("camera", "allow"),
                ("location", "deny"),
            ]),
        );

        handle_launch(&step, &driver, &[], &ctx)
            .await
            .expect("launch with permissions should succeed");

        let names: Vec<String> = driver.get_calls().into_iter().map(|c| c.0).collect();
        // Stop precedes the grants (iOS TCC needs a stopped process); launch is last.
        let stop_at = names
            .iter()
            .position(|n| n == "stop_app")
            .expect("must stop first");
        let launch_at = names
            .iter()
            .position(|n| n == "launch_app")
            .expect("must launch");
        assert!(stop_at < launch_at, "stop SHALL precede launch: {names:?}");

        let calls = driver.get_calls();
        let sets: Vec<_> = calls.iter().filter(|c| c.0 == "set_permission").collect();
        // Applied in sorted key order: camera, location, microphone — each
        // carrying its mode (grant/revoke is the driver's business now).
        assert_eq!(sets.len(), 3, "one set_permission per entry: {calls:?}");
        assert_eq!(sets[0].1, vec!["com.example.app", "camera", "allow"]);
        assert_eq!(sets[1].1, vec!["com.example.app", "location", "deny"]);
        assert_eq!(sets[2].1, vec!["com.example.app", "microphone", "allow"]);
        // Every permission is applied before the launch.
        let first_launch = calls
            .iter()
            .position(|c| c.0 == "launch_app")
            .expect("launch");
        assert!(
            calls
                .iter()
                .take(first_launch)
                .any(|c| c.0 == "set_permission"),
            "permissions SHALL be applied before launch: {names:?}"
        );
    }

    // A plain foreground launch (no permissions, no restart) does NOT stop first.
    #[tokio::test]
    async fn launch_without_permissions_is_soft_foreground() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        let ctx = test_ctx(Path::new("."));

        let mut step = make_step("launch");
        step.app = Some("com.example.app".to_string());

        handle_launch(&step, &driver, &[], &ctx)
            .await
            .expect("launch should succeed");

        let calls = driver.get_calls();
        assert!(
            calls.iter().all(|c| c.0 != "stop_app"),
            "soft foreground SHALL NOT stop the app: {calls:?}"
        );
        assert!(
            calls.iter().all(|c| c.0 != "set_permission"),
            "no permissions declared SHALL apply none: {calls:?}"
        );
    }

    // A malformed permission value (not "allow"/"deny") is a P422 authoring error.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn launch_with_bad_permission_mode_errors_p422() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        let ctx = test_ctx(Path::new("."));

        let mut step = make_step("launch");
        step.app = Some("com.example.app".to_string());
        step.params
            .insert("permissions".to_string(), perms_param(&[("camera", "yes")]));

        let err = handle_launch(&step, &driver, &[], &ctx)
            .await
            .expect_err("bad mode SHALL error");
        assert_eq!(
            extract_code(&err),
            Some(FailureCode::ParseMissingParam),
            "bad permission mode SHALL be coded P422, got: {err:#}"
        );
    }

    // A `permissions` param that isn't a table is a P422 authoring error.
    #[tokio::test]
    async fn launch_with_non_table_permissions_errors_p422() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        let ctx = test_ctx(Path::new("."));

        let mut step = make_step("launch");
        step.app = Some("com.example.app".to_string());
        step.params.insert(
            "permissions".to_string(),
            toml::Value::String("camera".to_string()),
        );

        let err = handle_launch(&step, &driver, &[], &ctx)
            .await
            .expect_err("non-table permissions SHALL error");
        assert_eq!(
            extract_code(&err),
            Some(FailureCode::ParseMissingParam),
            "non-table permissions SHALL be coded P422, got: {err:#}"
        );
        assert!(
            driver.get_calls().is_empty(),
            "SHALL NOT touch the driver on a malformed param: {:?}",
            driver.get_calls()
        );
    }

    // ── stop action calls driver.stop_app ─────────────────────────────

    // `handle_stop` includes a 2s `sleep` to let the OS finish
    // terminating; under paused-time tokio advances that instantly.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn stop_action_calls_driver_stop_app() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("stop");
        step.app = Some("com.example.app".to_string());

        let ctx = test_ctx(Path::new("."));
        handle_stop(&step, &driver, &[], &ctx)
            .await
            .expect("stop should succeed");

        let calls = driver.get_calls();
        let stop_calls: Vec<_> = calls.iter().filter(|c| c.0 == "stop_app").collect();
        assert_eq!(stop_calls.len(), 1);
        assert_eq!(stop_calls[0].1, vec!["com.example.app"]);
    }

    // ── lifecycle actions must not mask companion-death codes ─────────
    //
    // A companion force-quit mid-launch/stop surfaces as a transport-death
    // code (D505 connect-refused / D507 mid-exchange drop). handle_launch /
    // handle_stop must propagate that code raw so the step loop's recovery
    // fires; coercing it to AppLifecycleFailed (EA503) masks the death and
    // recovery — which keys off `is_companion_death` — never runs.

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn launch_propagates_companion_death_code_unmasked() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        driver.set_error_coded(
            "launch_app",
            FailureCode::DeviceCompanionDropped,
            "connection closed before message completed",
        );
        let ctx = test_ctx(Path::new("."));

        let mut step = make_step("launch");
        step.app = Some("com.example.app".to_string());

        let err = handle_launch(&step, &driver, &[], &ctx)
            .await
            .expect_err("launch death SHALL error");
        assert_eq!(
            extract_code(&err),
            Some(FailureCode::DeviceCompanionDropped),
            "launch SHALL propagate the death code raw, not mask it as EA503: {err:#}"
        );
    }

    #[tokio::test]
    async fn launch_non_death_error_is_coded_app_lifecycle_failed() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        driver.set_error("launch_app", "app crashed on launch");
        let ctx = test_ctx(Path::new("."));

        let mut step = make_step("launch");
        step.app = Some("com.example.app".to_string());

        let err = handle_launch(&step, &driver, &[], &ctx)
            .await
            .expect_err("launch failure SHALL error");
        assert_eq!(
            extract_code(&err),
            Some(FailureCode::AppLifecycleFailed),
            "a real (non-death) launch failure SHALL still be coded EA503: {err:#}"
        );
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn stop_propagates_companion_death_code_unmasked() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        driver.set_error_coded(
            "stop_app",
            FailureCode::DeviceCompanionUnreachable,
            "connection refused",
        );
        let ctx = test_ctx(Path::new("."));

        let mut step = make_step("stop");
        step.app = Some("com.example.app".to_string());

        let err = handle_stop(&step, &driver, &[], &ctx)
            .await
            .expect_err("stop death SHALL error");
        assert_eq!(
            extract_code(&err),
            Some(FailureCode::DeviceCompanionUnreachable),
            "stop SHALL propagate the death code raw, not mask it as EA503: {err:#}"
        );
    }

    // ── clear_data action calls driver.clear_app_data ─────────────────

    #[tokio::test]
    async fn clear_data_action_calls_driver_clear_app_data() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("clear_data");
        step.app = Some("com.example.app".to_string());

        handle_clear_data(&step, &driver, &[], "ios")
            .await
            .expect("clear_data should succeed");

        let calls = driver.get_calls();
        let clear_calls: Vec<_> = calls.iter().filter(|c| c.0 == "clear_app_data").collect();
        assert_eq!(clear_calls.len(), 1);
        assert_eq!(clear_calls[0].1, vec!["com.example.app"]);
    }

    // ── launch without app param returns error ────────────────────────

    #[tokio::test]
    async fn launch_without_app_param_returns_error() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let step = make_step("launch");
        // No app set

        let ctx = test_ctx(Path::new("."));
        let result = handle_launch(&step, &driver, &[], &ctx).await;
        assert!(result.is_err());
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("No app specified"),
            "error should mention no app specified, got: {err_msg}"
        );
    }

    // ── resolve_app_bundle ────────────────────────────────────────────

    fn app_config(name: &str, bundle: Option<&str>) -> AppConfig {
        AppConfig {
            name: name.to_string(),
            bundle: bundle.map(Into::into),
            devices: Vec::new(),
            install_script: None,
            install_timeout_ms: None,
            install_env: None,
            profile: None,
            permissions: Default::default(),
        }
    }

    // 1. A friendly name matching an apps entry SHALL resolve to that
    //    entry's bundle id, not the friendly name.
    #[test]
    fn resolve_app_bundle_takes_the_platforms_id_from_a_bundle_table() {
        let mut step = make_step("launch");
        step.app = Some("app".to_string());
        let mut app = app_config("app", None);
        app.bundle = Some(golem_parser::BundleId::PerPlatform {
            ios: Some("com.example.app".into()),
            android: None,
        });
        let apps = vec![app];
        assert_eq!(
            resolve_app_bundle(&step, &apps, None, "ios").expect("ios"),
            "com.example.app"
        );
        let err = resolve_app_bundle(&step, &apps, None, "android").expect_err("no android id");
        assert!(
            err.to_string()
                .contains("no android id in its bundle table"),
            "{err}"
        );
    }

    #[test]
    fn resolve_app_bundle_resolves_friendly_name_to_bundle() {
        let mut step = make_step("launch");
        step.app = Some("app".to_string());
        let apps = vec![app_config("app", Some("com.example.real"))];

        let resolved =
            resolve_app_bundle(&step, &apps, None, "ios").expect("friendly name SHALL resolve");
        assert_eq!(
            resolved, "com.example.real",
            "friendly name SHALL resolve to the configured bundle id"
        );
    }

    // 2. A matching friendly name whose entry has no bundle id SHALL be
    //    an error naming the offending app.
    #[test]
    fn resolve_app_bundle_errors_when_matched_app_has_no_bundle() {
        let mut step = make_step("launch");
        step.app = Some("myFriendlyApp".to_string());
        let apps = vec![app_config("myFriendlyApp", None)];

        let err =
            resolve_app_bundle(&step, &apps, None, "ios").expect_err("missing bundle SHALL error");
        let msg = format!("{err}");
        // A distinctive name proves the offending app id is interpolated,
        // not merely that the boilerplate "app '...'" text is present.
        assert!(
            msg.contains("has no bundle id") && msg.contains("'myFriendlyApp'"),
            "error SHALL name the offending app missing a bundle id, got: {msg}"
        );
    }

    // 3. An app value that matches no apps entry SHALL fall back to being
    //    treated as a direct bundle id (even when apps is non-empty).
    #[test]
    fn resolve_app_bundle_falls_back_to_direct_bundle_id() {
        let mut step = make_step("launch");
        step.app = Some("direct.bundle.id".to_string());
        let apps = vec![app_config("other", Some("com.example.other"))];

        let resolved = resolve_app_bundle(&step, &apps, None, "ios")
            .expect("unmatched value SHALL pass through");
        assert_eq!(
            resolved, "direct.bundle.id",
            "an unmatched app value SHALL be used verbatim as the bundle id"
        );
    }

    #[test]
    fn browser_names_the_devices_browser_unless_the_flow_gives_it_a_bundle() {
        let mut step = make_step("launch");
        step.app = Some("browser".to_string());
        let safari = Some("com.apple.mobilesafari");
        assert_eq!(
            resolve_app_bundle(&step, &[], safari, "ios").expect("SHALL resolve"),
            "com.apple.mobilesafari"
        );
        assert_eq!(
            resolve_app_bundle(&step, &[app_config("browser", None)], safari, "ios")
                .expect("a declared browser with no bundle SHALL still resolve"),
            "com.apple.mobilesafari"
        );
        assert_eq!(
            resolve_app_bundle(
                &step,
                &[app_config("browser", Some("com.example.otherbrowser"))],
                safari,
                "ios"
            )
            .expect("SHALL resolve"),
            "com.example.otherbrowser",
            "the flow's own browser SHALL win"
        );
        let err = resolve_app_bundle(&step, &[], None, "ios").expect_err("no browser SHALL error");
        assert!(err.to_string().contains("name = \"browser\""), "{err}");
    }

    // 4. The first matching apps entry SHALL win when names collide.
    #[test]
    fn resolve_app_bundle_uses_first_matching_entry() {
        let mut step = make_step("launch");
        step.app = Some("app".to_string());
        let apps = vec![
            app_config("app", Some("com.first")),
            app_config("app", Some("com.second")),
        ];

        let resolved =
            resolve_app_bundle(&step, &apps, None, "ios").expect("duplicate names SHALL resolve");
        assert_eq!(
            resolved, "com.first",
            "the first matching apps entry SHALL win"
        );
    }

    // A step without `app` SHALL take the flow's first app (a session's
    // own app is first).
    #[test]
    fn resolve_app_bundle_defaults_to_the_first_app() {
        let apps = vec![
            AppConfig {
                name: "app-b".into(),
                bundle: Some("fail.golem.testb".into()),
                devices: Vec::new(),
                install_script: None,
                install_timeout_ms: None,
                install_env: None,
                profile: None,
                permissions: Default::default(),
            },
            AppConfig {
                name: "app".into(),
                bundle: Some("fail.golem.test".into()),
                devices: Vec::new(),
                install_script: None,
                install_timeout_ms: None,
                install_env: None,
                profile: None,
                permissions: Default::default(),
            },
        ];
        let step = make_step("launch");
        assert_eq!(
            resolve_app_bundle(&step, &apps, None, "ios").expect("SHALL default"),
            "fail.golem.testb"
        );
    }

    // 5. A missing app value with no apps SHALL error and the message SHALL
    //    name the offending action.
    #[test]
    fn resolve_app_bundle_error_names_action() {
        let step = make_step("clear_data");
        let err = resolve_app_bundle(&step, &[], None, "ios").expect_err("missing app SHALL error");
        let msg = format!("{err}");
        assert!(
            msg.contains("No app specified") && msg.contains("clear_data"),
            "error SHALL name the action with no app, got: {msg}"
        );
    }

    // ── launch with restart stops first, then launches ────────────────

    // `handle_launch` with restart=true issues a stop_app before launch;
    // it also sleeps 1s, so run under paused time to keep this fast.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn launch_with_restart_stops_then_launches() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        let ctx = test_ctx(Path::new("."));

        let mut step = make_step("launch");
        step.app = Some("com.example.app".to_string());
        step.restart = Some(true);

        handle_launch(&step, &driver, &[], &ctx)
            .await
            .expect("restart launch SHALL succeed");

        let calls = driver.get_calls();
        let names: Vec<&str> = calls.iter().map(|c| c.0.as_str()).collect();
        let stop_pos = names
            .iter()
            .position(|&n| n == "stop_app")
            .expect("restart SHALL issue a stop_app");
        let launch_pos = names
            .iter()
            .position(|&n| n == "launch_app")
            .expect("restart SHALL still launch_app");
        assert!(
            stop_pos < launch_pos,
            "stop_app SHALL precede launch_app on restart"
        );
    }

    // ── launch resolves friendly name before launching ────────────────

    // 7. handle_launch SHALL launch the resolved bundle id, not the
    //    friendly name, when an apps entry matches.
    #[tokio::test]
    async fn launch_resolves_friendly_name_before_launching() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        let ctx = test_ctx(Path::new("."));

        let mut step = make_step("launch");
        step.app = Some("app".to_string());
        let apps = vec![app_config("app", Some("com.example.resolved"))];

        handle_launch(&step, &driver, &apps, &ctx)
            .await
            .expect("launch SHALL succeed");

        let calls = driver.get_calls();
        let launch_calls: Vec<_> = calls.iter().filter(|c| c.0 == "launch_app").collect();
        assert_eq!(launch_calls.len(), 1, "exactly one launch_app SHALL fire");
        assert_eq!(
            launch_calls[0].1,
            vec!["com.example.resolved"],
            "launch SHALL use the resolved bundle id"
        );
    }

    // ── launch without perf collector does not record launch_ms ───────

    // 8. With no perf collector active, handle_launch SHALL NOT store a
    //    launch duration on the context.
    #[tokio::test]
    async fn launch_without_perf_collector_does_not_store_launch_ms() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        let ctx = test_ctx(Path::new("."));

        let mut step = make_step("launch");
        step.app = Some("com.example.app".to_string());

        handle_launch(&step, &driver, &[], &ctx)
            .await
            .expect("launch SHALL succeed");

        assert_eq!(
            ctx.take_launch_ms(),
            None,
            "no perf collector SHALL mean no recorded launch_ms"
        );
    }

    // ── failure propagation (#35) ─────────────────────────────────────

    // 9. A failing driver.launch_app SHALL propagate as an error tagged
    //    AppLifecycleFailed, with the driver message preserved.
    #[tokio::test]
    async fn launch_failure_propagates_with_app_lifecycle_code() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        driver.set_error("launch_app", "device offline");
        let ctx = test_ctx(Path::new("."));

        let mut step = make_step("launch");
        step.app = Some("com.example.app".to_string());

        let err = handle_launch(&step, &driver, &[], &ctx)
            .await
            .expect_err("launch_app failure SHALL propagate as an error");
        assert_eq!(
            extract_code(&err),
            Some(FailureCode::AppLifecycleFailed),
            "launch failure SHALL be tagged AppLifecycleFailed"
        );
        let msg = format!("{err:#}");
        assert!(
            msg.contains("device offline"),
            "launch failure SHALL preserve the driver message, got: {msg}"
        );
    }

    // 10. A failing driver.stop_app SHALL propagate as an error tagged
    //     AppLifecycleFailed, with the driver message preserved.
    //
    // `handle_stop` only sleeps 2s *after* a successful stop, so the
    // failing path returns immediately — no paused-time flavor needed.
    #[tokio::test]
    async fn stop_failure_propagates_with_app_lifecycle_code() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        driver.set_error("stop_app", "terminate refused");
        let ctx = test_ctx(Path::new("."));

        let mut step = make_step("stop");
        step.app = Some("com.example.app".to_string());

        let err = handle_stop(&step, &driver, &[], &ctx)
            .await
            .expect_err("stop_app failure SHALL propagate as an error");
        assert_eq!(
            extract_code(&err),
            Some(FailureCode::AppLifecycleFailed),
            "stop failure SHALL be tagged AppLifecycleFailed"
        );
        let msg = format!("{err:#}");
        assert!(
            msg.contains("terminate refused"),
            "stop failure SHALL preserve the driver message, got: {msg}"
        );
    }

    // 11. A failing driver.clear_app_data SHALL propagate the raw driver
    //     error verbatim (handle_clear_data does not re-tag it).
    #[tokio::test]
    async fn clear_data_failure_propagates_driver_error() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        // "clear_data" is the documented shorthand for clear_app_data.
        driver.set_error("clear_data", "wipe denied");

        let mut step = make_step("clear_data");
        step.app = Some("com.example.app".to_string());

        let err = handle_clear_data(&step, &driver, &[], "ios")
            .await
            .expect_err("clear_app_data failure SHALL propagate as an error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("wipe denied"),
            "clear_data failure SHALL surface the driver message, got: {msg}"
        );
    }

    // 12. When launch fails, the success-path substeps SHALL NOT fire and
    //     the perf collector SHALL NOT be marked active for the bundle.
    #[tokio::test]
    async fn launch_failure_does_not_emit_substeps_or_activate_perf() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        driver.set_error("launch_app", "boom");

        let tmp = tempfile::tempdir().expect("SHALL create temp dir");
        let raw = crate::perf::RawPerfData::default();
        let mut harness = TestHarness::new(tmp.path(), &[("com.example.app".to_string(), raw)]);
        {
            let ctx = harness.ctx();
            let mut step = make_step("launch");
            step.app = Some("com.example.app".to_string());

            handle_launch(&step, &driver, &[], &ctx)
                .await
                .expect_err("launch_app failure SHALL propagate");

            // launch_ms is only stored on the perf-success path.
            assert_eq!(
                ctx.take_launch_ms(),
                None,
                "a failed launch SHALL NOT record launch_ms"
            );
        }
        // No AppLaunch / DriverWarning substep SHALL have been emitted.
        while let Some(event) = harness.try_recv() {
            assert!(
                !matches!(
                    event.kind,
                    EventKind::Substep(SubstepEvent::AppLaunch { .. })
                        | EventKind::Substep(SubstepEvent::DriverWarning { .. })
                ),
                "a failed launch SHALL NOT emit AppLaunch or DriverWarning substeps"
            );
        }
    }

    // ── launch-warning surfacing (#36) ────────────────────────────────

    // 13. A non-fatal launch warning (Ok(Some(_))) SHALL surface as a
    //     DriverWarning substep while the launch step still succeeds.
    #[tokio::test]
    async fn launch_warning_surfaces_as_driver_warning_substep() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        driver.set_launch_warning("settle-probe timed out");

        let tmp = tempfile::tempdir().expect("SHALL create temp dir");
        let raw = crate::perf::RawPerfData::default();
        let mut harness = TestHarness::new(tmp.path(), &[("com.example.app".to_string(), raw)]);
        {
            let ctx = harness.ctx();
            let mut step = make_step("launch");
            step.app = Some("com.example.app".to_string());

            handle_launch(&step, &driver, &[], &ctx)
                .await
                .expect("a launch warning SHALL NOT fail the step");
        }

        let mut saw_warning = false;
        while let Some(event) = harness.try_recv() {
            if let EventKind::Substep(SubstepEvent::DriverWarning { message }) = event.kind {
                assert_eq!(
                    message, "settle-probe timed out",
                    "the surfaced warning SHALL carry the driver's message"
                );
                saw_warning = true;
            }
        }
        assert!(
            saw_warning,
            "a launch warning SHALL surface as a DriverWarning substep"
        );
    }

    // 14. With no launch warning set, launch SHALL NOT emit any
    //     DriverWarning substep.
    #[tokio::test]
    async fn launch_without_warning_emits_no_driver_warning() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let tmp = tempfile::tempdir().expect("SHALL create temp dir");
        let raw = crate::perf::RawPerfData::default();
        let mut harness = TestHarness::new(tmp.path(), &[("com.example.app".to_string(), raw)]);
        {
            let ctx = harness.ctx();
            let mut step = make_step("launch");
            step.app = Some("com.example.app".to_string());

            handle_launch(&step, &driver, &[], &ctx)
                .await
                .expect("launch SHALL succeed");
        }

        while let Some(event) = harness.try_recv() {
            assert!(
                !matches!(
                    event.kind,
                    EventKind::Substep(SubstepEvent::DriverWarning { .. })
                ),
                "no warning SHALL mean no DriverWarning substep"
            );
        }
    }
}
