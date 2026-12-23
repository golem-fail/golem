use crate::common::{
    ambiguous_pages_note, build_backspace_body, build_gesture_body, build_long_press_body,
    build_swipe_body, build_tap_body, build_type_body, count_webviews_on_screen,
    find_webview_bounds, find_webview_size, parse_hierarchy, replace_webview_children,
    several_webviews_note, CompanionClient,
};
use crate::{PlatformDriver, ScreenshotResult};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use golem_element::Element;
use tokio::io::AsyncBufReadExt;

/// Whether `simctl terminate` failed because the app was not running: a
/// stopped app is what `stop` wants.
fn not_running(e: &anyhow::Error) -> bool {
    format!("{e:#}").contains("found nothing to terminate")
}

/// The `simctl privacy` services that put `permission` in `mode`.
/// `kTCCServiceUserTracking` is missing from `simctl privacy`'s help, but
/// `simctl` accepts it and it drives the App Tracking Transparency prompt.
/// `notifications` is not a `simctl privacy` service; see `ios_notifications_value`.
fn ios_simctl_tokens(permission: &str, mode: &str) -> Result<Vec<&'static str>> {
    Ok(match permission {
        "camera" => vec!["camera"],
        "microphone" => vec!["microphone"],
        "contacts" => vec!["contacts"],
        "calendar" => vec!["calendar"],
        "photos" => vec!["photos"],
        "tracking" => vec!["kTCCServiceUserTracking"],
        "location" => match mode {
            "always" => vec!["location-always"],
            // Refusing or clearing covers both, so an earlier `always` does
            // not survive.
            "deny" | "ask" => vec!["location", "location-always"],
            _ => vec!["location"],
        },
        other => bail!(
            "Unknown iOS permission: {other:?}. Known: camera, microphone, \
             location, contacts, calendar, photos, notifications, tracking."
        ),
    })
}

/// The `simctl privacy` action for a mode: `reset` returns the permission to
/// "not asked", so the app's next request prompts.
fn ios_simctl_verb(mode: &str) -> &'static str {
    match mode {
        "deny" => "revoke",
        "ask" => "reset",
        _ => "grant",
    }
}

/// `applesimutils`' value for `notifications` in a mode.
fn ios_notifications_value(mode: &str) -> &'static str {
    match mode {
        "allow" => "YES",
        "deny" => "NO",
        _ => "unset",
    }
}

/// Whether `applesimutils` is on `PATH`. Cached — the lookup is a `PATH` scan
/// and the answer can't change within a run. iOS-sim only; used to decide
/// whether a `photos` pre-grant can be applied prompt-free (`simctl privacy
/// grant photos` accepts the command but does NOT suppress the iOS 26
/// full-library prompt, so we never fall back to it for photos).
fn applesimutils_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        std::process::Command::new("applesimutils")
            .arg("--help")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

/// Install hint surfaced when a photos pre-grant needs `applesimutils` but it
/// isn't installed. Kept as a warning (not an error): the app will fall back to
/// the runtime prompt, which `accept_alert` handles.
const APPLESIMUTILS_INSTALL_HINT: &str = "brew tap wix/brew && brew install wix/brew/applesimutils";

/// Post-stop grace period on iOS. `simctl terminate` returns when the
/// kill signal is dispatched; the OS still needs time to release the
/// WKWebView's surface/GPU resources before a fresh launch can claim
/// them cleanly. 500ms is empirically enough to avoid the partial-init
/// race observed when stop and launch are back-to-back.
///
/// (The companion's `/launch` already blocks on
/// `XCUIApplication.wait(.runningForeground)` + first window +
/// staticTexts existence, so we don't need a Rust-side post-launch
/// grace — the HTTP response already waits for DOM render.)
const IOS_POST_STOP_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// Bounded window to await an in-flight WebKit Inspector setup before giving
/// up on enriching this hierarchy fetch. Without it, every fetch during setup
/// returns `Skip` and the caller's retry budget (typically 10s / ~4 fetches)
/// often expired before the inspector handshake completed on cold boot.
const IOS_WEBKIT_SETUP_AWAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Default gesture duration (ms) for a coordinate-to-coordinate swipe.
const IOS_DEFAULT_SWIPE_DURATION_MS: u64 = 300;

/// Post-grant/revoke TCC settle window. `simctl privacy` returns as soon as
/// the TCC change is written; iOS still needs a moment to settle it across
/// the privacy daemons. Without this sleep an immediately-following `launch`
/// races and the app is killed mid-startup when the entitlement check
/// resolves the stale state. ~750ms is the smallest value that survived a
/// repeated-run flake hunt on iPhone 17 sim.
const IOS_PERMISSION_TCC_SETTLE_GRACE: std::time::Duration = std::time::Duration::from_millis(750);

/// Grace period for `simctl recordVideo` to flush the mp4 moov atom after
/// its process exits.
const IOS_RECORDING_FLUSH_GRACE: std::time::Duration = std::time::Duration::from_millis(300);

/// Longest wait for `simctl recordVideo` to film its first frame. A loaded
/// host takes seconds. Past this the flow goes on: a video that starts late is
/// worth more than a flow that doesn't run.
const IOS_RECORDING_START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// iOS driver that communicates with an XCUITest companion server via HTTP.
///
/// The companion server runs inside the iOS simulator and exposes
/// endpoints for UI automation (tap, type, swipe, screenshot, etc.).
pub struct IosDriver {
    client: CompanionClient,
    device_id: String,
    bundle_id: String,
    /// True for real hardware, false for a simulator. Set from the
    /// resolved `DeviceInfo.physical` at driver-construction time so
    /// actions with a sim-only OS backdoor — `push_notification`,
    /// `clear_app_data`, `start_recording` — refuse loudly on real
    /// devices instead of surfacing an opaque `simctl` error.
    physical: bool,
    /// Read `bundle_id` on every hierarchy fetch, set by `reading_bundle`.
    /// Off for flow runs: a flow with several apps reads whichever one it
    /// launched last, which the companion tracks and this driver does not.
    pins_reads: bool,
    /// WebKit Inspector lifecycle for WKWebView DOM access.
    webkit: std::sync::Mutex<WebKitLifecycle>,
    /// The app whose WebView pages the inspector reads: the one launched last.
    webkit_bundle: std::sync::Mutex<String>,
    /// This driver's inspector connection id, the same on every reconnect.
    webkit_connection: String,
    webview_note: crate::common::WebviewNote,
    /// The inspector for a browser sheet's pages (sign-in, Safari view),
    /// which belong to `SafariViewService`, not the app. Its own connection,
    /// so the app's stays on the app's page while a sheet comes and goes.
    sheet_webkit: std::sync::Mutex<WebKitLifecycle>,
    sheet_connection: String,
    /// The last hierarchy read had a browser sheet over the app.
    sheet_up: std::sync::atomic::AtomicBool,
    /// Active `simctl io recordVideo` child + output path. Mirrors
    /// `AndroidDriver.recording` — `start_recording` spawns detached,
    /// `stop_recording` signals + waits for flush.
    recording: tokio::sync::Mutex<Option<IosRecordingState>>,
    /// Host instant of the last recording's SIGINT (≈ true video end), stamped
    /// in `stop_recording` before simctl's flush. Read via `last_recording_end`.
    last_rec_end: std::sync::Mutex<Option<std::time::Instant>>,
}

struct IosRecordingState {
    host_path: String,
    child: tokio::process::Child,
}

/// WebKit Inspector connection lifecycle — mirrors `CdpLifecycle` in android.rs.
enum WebKitLifecycle {
    /// Haven't seen a WKWebView yet — no inspector needed.
    Idle,
    /// Background setup task is running.
    SetupInProgress(tokio::sync::oneshot::Receiver<Option<WebKitState>>),
    /// Inspector is connected and ready.
    Ready(WebKitState),
    /// Connected, but the app it read was launched again or replaced:
    /// the next WebView sighting retargets this connection.
    Parked(WebKitState),
    /// Setup failed — will retry on next WebView sighting.
    Failed,
}

struct WebKitState {
    inspector: crate::webkit::WebKitInspector,
}

/// Convert a `Direction` to swipe coordinate deltas.
///
/// Uses a standard iPhone screen size (390x844) with the center as
/// the origin point and a 200pt gesture distance.
impl IosDriver {
    /// Create a new iOS driver targeting the companion server at the given port.
    pub fn new(device_id: String, bundle_id: String, port: u16, physical: bool) -> Self {
        let client = CompanionClient::new(port);
        let webkit_bundle = std::sync::Mutex::new(bundle_id.clone());
        Self {
            client,
            device_id,
            bundle_id,
            physical,
            pins_reads: false,
            webkit: std::sync::Mutex::new(WebKitLifecycle::Idle),
            webkit_bundle,
            webkit_connection: uuid::Uuid::new_v4().to_string().to_uppercase(),
            webview_note: crate::common::WebviewNote::default(),
            sheet_webkit: std::sync::Mutex::new(WebKitLifecycle::Idle),
            sheet_connection: uuid::Uuid::new_v4().to_string().to_uppercase(),
            sheet_up: std::sync::atomic::AtomicBool::new(false),
            recording: tokio::sync::Mutex::new(None),
            last_rec_end: std::sync::Mutex::new(None),
        }
    }

    /// Read `bundle_id` on every hierarchy fetch, instead of the app the
    /// companion launched last. For commands that read an app they never
    /// launched (`golem tree`, `probe`).
    pub fn reading_bundle(mut self) -> Self {
        self.pins_reads = !self.bundle_id.is_empty();
        self
    }

    fn webkit_target(&self) -> WebKitTarget {
        WebKitTarget {
            udid: self.device_id.clone(),
            bundle_id: self
                .webkit_bundle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            connection_id: self.webkit_connection.clone(),
        }
    }

    /// The inspector target for a browser sheet's pages.
    fn sheet_target(&self) -> WebKitTarget {
        WebKitTarget {
            udid: self.device_id.clone(),
            bundle_id: BROWSER_SHEET_BUNDLE.to_string(),
            connection_id: self.sheet_connection.clone(),
        }
    }

    /// Keep the app inspector's connection for the next app it reads, after
    /// the one it read was launched, replaced or stopped.
    fn park_webkit(&self) {
        let mut wk = self.webkit.lock().expect("webkit mutex poisoned");
        *wk = match std::mem::replace(&mut *wk, WebKitLifecycle::Idle) {
            WebKitLifecycle::Ready(state) | WebKitLifecycle::Parked(state) => {
                WebKitLifecycle::Parked(state)
            }
            _ => WebKitLifecycle::Idle,
        };
    }

    fn hierarchy_path(&self) -> String {
        if self.pins_reads {
            format!("/hierarchy?bundle_id={}", self.bundle_id)
        } else {
            "/hierarchy".to_string()
        }
    }

    /// Merge the one on-screen WebView's page into `raw`, through the
    /// inspector `lifecycle` reading `target`'s pages. Returns whether a DOM
    /// was merged, and the page's CSS safe-area inset (0 without one).
    async fn merge_page(
        &self,
        lifecycle: &std::sync::Mutex<WebKitLifecycle>,
        target: &WebKitTarget,
        raw: &mut serde_json::Value,
        safe_area_top: i32,
    ) -> (bool, i32) {
        let mut css_safe_area_top = 0;
        let mut dom_merged = false;
        let name_pages =
            target.bundle_id != crate::IOS_BROWSER && target.bundle_id != BROWSER_SHEET_BUNDLE;
        // One page is merged into one WebView: with several on screen,
        // nothing says which page is which, so none gets its DOM.
        let webviews = count_webviews_on_screen(raw);
        if webviews > 1 {
            self.webview_note.set(Some(several_webviews_note(webviews)));
        }
        let webview = (webviews == 1).then(|| find_webview_bounds(raw)).flatten();
        if let Some((wv_x, wv_y)) = webview {
            let wv_y = wv_y + safe_area_top;
            let wv_size = find_webview_size(raw);
            // Check WebKit state (short lock, no async while held)
            let webkit_action = {
                let mut wk = lifecycle.lock().expect("webkit mutex poisoned");
                match &mut *wk {
                    WebKitLifecycle::Idle => {
                        // First WebView sighting — kick off background setup
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        let target = target.clone();
                        golem_common::diag::spawn(async move {
                            let result = setup_webkit(target).await;
                            let _ = tx.send(result);
                        });
                        *wk = WebKitLifecycle::SetupInProgress(rx);
                        WebKitAction::Skip
                    }
                    WebKitLifecycle::SetupInProgress(_) => {
                        // Take ownership of the receiver so we can await it
                        // outside the mutex. We restore it (or transition)
                        // after the bounded wait below.
                        let placeholder = WebKitLifecycle::Failed;
                        let old = std::mem::replace(&mut *wk, placeholder);
                        if let WebKitLifecycle::SetupInProgress(rx) = old {
                            WebKitAction::AwaitSetup(rx)
                        } else {
                            WebKitAction::Skip
                        }
                    }
                    WebKitLifecycle::Ready(_) => {
                        // Take ownership of the state for async work
                        let old = std::mem::replace(&mut *wk, WebKitLifecycle::Failed);
                        if let WebKitLifecycle::Ready(state) = old {
                            WebKitAction::Enrich(state)
                        } else {
                            WebKitAction::Skip
                        }
                    }
                    WebKitLifecycle::Parked(_) => {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        if let WebKitLifecycle::Parked(state) =
                            std::mem::replace(&mut *wk, WebKitLifecycle::Failed)
                        {
                            let target = target.clone();
                            golem_common::diag::spawn(async move {
                                let _ = tx.send(retarget_webkit(state, target).await);
                            });
                        }
                        WebKitAction::AwaitSetup(rx)
                    }
                    WebKitLifecycle::Failed => {
                        // Retry — the app may have been relaunched
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        let target = target.clone();
                        golem_common::diag::spawn(async move {
                            let result = setup_webkit(target).await;
                            let _ = tx.send(result);
                        });
                        *wk = WebKitLifecycle::SetupInProgress(rx);
                        WebKitAction::Skip
                    }
                }
            }; // mutex dropped here

            // If setup is mid-flight, give it a bounded window to land so
            // the first hierarchy fetch after launch can actually enrich.
            // Without this, every fetch during setup returned Skip and the
            // caller's retry budget (typically 10s / ~4 fetches) often
            // expired before the inspector handshake completed on cold boot.
            let webkit_action = if let WebKitAction::AwaitSetup(mut rx) = webkit_action {
                match tokio::time::timeout(IOS_WEBKIT_SETUP_AWAIT_TIMEOUT, &mut rx).await {
                    Ok(Ok(Some(state))) => WebKitAction::Enrich(state),
                    Ok(Ok(None)) | Ok(Err(_)) => {
                        let mut wk = lifecycle.lock().expect("webkit mutex poisoned");
                        *wk = WebKitLifecycle::Failed;
                        WebKitAction::Skip
                    }
                    Err(_) => {
                        // Timed out — restore the in-flight receiver so a
                        // later fetch can continue waiting on the same
                        // background task instead of starting a new one.
                        let mut wk = lifecycle.lock().expect("webkit mutex poisoned");
                        *wk = WebKitLifecycle::SetupInProgress(rx);
                        WebKitAction::Skip
                    }
                }
            } else {
                webkit_action
            };

            // Now do async WebKit work outside the lock
            if let WebKitAction::Enrich(state) = webkit_action {
                if let Some((state, css)) = try_enrich(
                    raw,
                    state,
                    wv_x,
                    wv_y,
                    wv_size,
                    safe_area_top,
                    &self.webview_note,
                    name_pages,
                )
                .await
                {
                    dom_merged = css.is_some();
                    css_safe_area_top = css.unwrap_or(0);
                    // Put state back
                    let mut wk = lifecycle.lock().expect("webkit mutex poisoned");
                    *wk = WebKitLifecycle::Ready(state);
                } else {
                    // Inspector failed — reconnect immediately
                    if let Some(new_state) = setup_webkit(target.clone()).await {
                        if let Some((new_state, css)) = try_enrich(
                            raw,
                            new_state,
                            wv_x,
                            wv_y,
                            wv_size,
                            safe_area_top,
                            &self.webview_note,
                            name_pages,
                        )
                        .await
                        {
                            dom_merged = css.is_some();
                            css_safe_area_top = css.unwrap_or(0);
                            let mut wk = lifecycle.lock().expect("webkit mutex poisoned");
                            *wk = WebKitLifecycle::Ready(new_state);
                        } else {
                            let mut wk = lifecycle.lock().expect("webkit mutex poisoned");
                            *wk = WebKitLifecycle::Failed;
                        }
                    } else {
                        let mut wk = lifecycle.lock().expect("webkit mutex poisoned");
                        *wk = WebKitLifecycle::Failed;
                    }
                }
            }
        }
        (dom_merged, css_safe_area_top)
    }

    /// Return the base URL for the companion server.
    pub fn base_url(&self) -> String {
        self.client.base_url()
    }

    /// Check companion server health and return device info.
    pub async fn check_health(&self) -> anyhow::Result<crate::common::CompanionHealth> {
        self.client.check_health().await
    }

    /// Wait for companion to become healthy, polling with timeout.
    pub async fn wait_for_health(
        &self,
        timeout: std::time::Duration,
    ) -> anyhow::Result<crate::common::CompanionHealth> {
        self.client.wait_for_health(timeout).await
    }

    /// Return the device ID.
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// Return the bundle ID.
    pub fn bundle_id(&self) -> &str {
        &self.bundle_id
    }

    /// Evaluate JavaScript in the foreground WKWebView (best-effort).
    ///
    /// Returns `Ok(None)` when there's no inspectable WebView (native
    /// screen, app not yet launched, inspector connection not yet up,
    /// or eval failed). Used to push native-state changes into the
    /// page — e.g. `set_location` calling `__golemSetLocation` so the
    /// test app's UI reflects the new GPS coordinate.
    async fn eval_in_webview(&self, expression: &str) -> Option<String> {
        self.eval_in(&self.webkit, expression).await
    }

    /// Evaluate JavaScript in the page `lifecycle`'s inspector has open.
    async fn eval_in(
        &self,
        lifecycle: &std::sync::Mutex<WebKitLifecycle>,
        expression: &str,
    ) -> Option<String> {
        let mut state = {
            let mut wk = lifecycle.lock().expect("webkit mutex poisoned");
            match std::mem::replace(&mut *wk, WebKitLifecycle::Failed) {
                WebKitLifecycle::Ready(s) if s.inspector.has_page() => s,
                other => {
                    *wk = other;
                    return None;
                }
            }
        };
        let result = state.inspector.evaluate_js(expression).await;
        let mut wk = lifecycle.lock().expect("webkit mutex poisoned");
        match result {
            Ok(s) => {
                *wk = WebKitLifecycle::Ready(state);
                Some(s)
            }
            Err(e) => {
                golem_common::diag::debug(format!("[webkit] eval_in_webview failed: {e}"));
                *wk = WebKitLifecycle::Failed;
                None
            }
        }
    }

    /// Run an `xcrun simctl` subcommand.
    ///
    /// Every `simctl` call funnels through the single host `CoreSimulatorService`
    /// daemon, which is shared across all booted sims. Serialize host-wide so
    /// parallel iOS flows don't thrash it. Per-sim companion ops (tap/type/
    /// hierarchy/screenshot via XCUITest) are left parallel — each runs on its
    /// own sim's main thread.
    async fn simctl(&self, args: &[&str]) -> Result<String> {
        let run = tokio::process::Command::new("xcrun")
            .arg("simctl")
            .args(args)
            .output();
        let output = golem_common::host_queue::acquire_then_run(
            golem_common::host_queue::OpClass::Simctl,
            run,
        )
        .await
        .context("failed to spawn xcrun simctl")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(golem_events::coded(
                golem_events::FailureCode::DeviceDriverOpFailed,
                anyhow::anyhow!("xcrun simctl {args:?} failed: {stderr}"),
            ));
        }

        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Apply a single permission via `applesimutils --setPermissions`. Used
    /// only for the cases `simctl privacy` can't satisfy (photos prompt
    /// suppression / limited-library). `permission=value` uses applesimutils'
    /// own vocabulary (e.g. `photos=YES`, `photos=limited`).
    async fn applesimutils_set(
        &self,
        bundle_id: &str,
        permission: &str,
        value: &str,
    ) -> Result<()> {
        let spec = format!("{permission}={value}");
        let run = tokio::process::Command::new("applesimutils")
            .args([
                "--byId",
                &self.device_id,
                "--bundle",
                bundle_id,
                "--setPermissions",
                &spec,
            ])
            .output();
        let output = golem_common::host_queue::acquire_then_run(
            golem_common::host_queue::OpClass::Simctl,
            run,
        )
        .await
        .context("failed to spawn applesimutils")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(golem_events::coded(
                golem_events::FailureCode::DeviceDriverOpFailed,
                anyhow::anyhow!("applesimutils --setPermissions {spec:?} failed: {stderr}"),
            ));
        }
        // Same TCC settle window as simctl — the app launches right after.
        tokio::time::sleep(IOS_PERMISSION_TCC_SETTLE_GRACE).await;
        Ok(())
    }
}

/// Build the APNS payload JSON for `simctl push`.
///
/// With a `payload`, the caller-supplied JSON is spliced in verbatim
/// under a `custom` key alongside the `aps.alert`; without it, only the
/// `aps.alert` envelope is produced. `title`/`body` are interpolated raw
/// (callers pass test-controlled values; simctl reads this as a file).
fn build_apns_payload(title: &str, body: &str, payload: Option<&str>) -> Result<String> {
    let mut apns = serde_json::json!({ "aps": { "alert": { "title": title, "body": body } } });
    if let Some(custom) = payload {
        let custom: serde_json::Value = serde_json::from_str(custom)
            .with_context(|| format!("push_notification payload is not JSON: {custom}"))?;
        apns["custom"] = custom;
    }
    Ok(apns.to_string())
}

/// A string as a double-quoted JS string literal: JSON's string escaping
/// covers quotes, backslashes and line breaks.
fn js_string(body: &str) -> String {
    serde_json::Value::from(body).to_string()
}

/// Reject recording names containing shell-special characters.
///
/// The name is interpolated into a host filesystem path that `simctl`
/// consumes; caller-side `sanitize_filename` already strips these, so
/// this is belt-and-braces.
fn validate_recording_name(name: &str) -> Result<()> {
    if name
        .chars()
        .any(|c| c == '\'' || c == '"' || c == '$' || c == '`' || c == '/')
    {
        anyhow::bail!("invalid recording name {name:?}");
    }
    Ok(())
}

/// The dev launcher's resources, in a Debug build's `.app` only.
const IOS_DEV_LAUNCHER_BUNDLE: &str = "EXDevLauncher.bundle";

/// The dev-client scheme of an app with these schemes, which `has_launcher`
/// says carries [`IOS_DEV_LAUNCHER_BUNDLE`].
fn ios_dev_client_scheme(schemes: &[String], has_launcher: bool) -> Option<String> {
    has_launcher
        .then(|| crate::expo_dev_client_scheme(schemes).map(str::to_string))
        .flatten()
}

/// The schemes under `CFBundleURLTypes[].CFBundleURLSchemes` of an app's
/// `Info.plist`, in order.
fn info_plist_url_schemes(info: &plist::Value) -> Vec<String> {
    info.as_dictionary()
        .and_then(|d| d.get("CFBundleURLTypes"))
        .and_then(plist::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_dictionary()?.get("CFBundleURLSchemes")?.as_array())
        .flatten()
        .filter_map(|s| s.as_string().map(str::to_string))
        .collect()
}

/// Guard for the recursive wipe in `clear_app_data`: only clear a path that is
/// unmistakably a simulator app *data* container. Rejects empty, relative, or
/// stray paths so a malformed/empty `get_app_container` result can never point
/// the remove at the wrong place (root, cwd, a bundle container, etc.).
fn is_safe_container_path(path: &str) -> bool {
    !path.is_empty()
        && std::path::Path::new(path).is_absolute()
        && path.contains("/CoreSimulator/Devices/")
        && path.contains("/Containers/Data/Application/")
}

const CONTAINER_METADATA_PLIST: &str = ".com.apple.mobile_container_manager.metadata.plist";

/// The folders a fresh install's data container holds. A launch recreates only
/// `Library/` and the folders the system writes itself, so an app that writes
/// to `Documents/` or `tmp/` without creating it first would fail after a
/// clear, which a real user never meets.
const FRESH_CONTAINER_DIRS: &[&str] = &[
    "Documents",
    "Library",
    "Library/Caches",
    "Library/Preferences",
    "SystemData",
    "tmp",
];

/// Remove every entry of the data container except the container manager's
/// metadata plist, then recreate the fresh-install folders empty. Recreating
/// rather than emptying in place also repairs a folder that was already gone.
fn wipe_data_container(container: &std::path::Path) -> Result<()> {
    for entry in std::fs::read_dir(container)? {
        let entry = entry?;
        if entry.file_name() == CONTAINER_METADATA_PLIST {
            continue;
        }
        let path = entry.path();
        let removed = if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        removed.with_context(|| format!("removing {}", path.display()))?;
    }
    for dir in FRESH_CONTAINER_DIRS {
        let path = container.join(dir);
        std::fs::create_dir_all(&path).with_context(|| format!("creating {}", path.display()))?;
    }
    Ok(())
}

/// Read the companion's `{<key>: bool, "button"?: label, "buttons"?: [label]}`
/// answer to `/accept-system-alert` or `/dismiss-system-alert`. `button` is
/// the label it tapped; `buttons` comes only while an alert is up that the
/// companion did not tap.
fn system_alert_answer(resp: &str, key: &str) -> Result<crate::SystemAlertAnswer> {
    let parsed: serde_json::Value = serde_json::from_str(resp)?;
    if parsed.get(key).and_then(|v| v.as_bool()).unwrap_or(false) {
        let label = parsed.get("button").and_then(|v| v.as_str()).unwrap_or("");
        return Ok(crate::SystemAlertAnswer::Tapped(label.to_string()));
    }
    Ok(match parsed.get("buttons").and_then(|v| v.as_array()) {
        Some(buttons) => crate::SystemAlertAnswer::Unknown(
            buttons
                .iter()
                .filter_map(|b| b.as_str().map(str::to_string))
                .collect(),
        ),
        None => crate::SystemAlertAnswer::NoAlert,
    })
}

/// Clip every node under a WebView to that WebView's visible bounds, so page
/// content scrolled past the WebView's edge isn't on screen. WebKit reports
/// its accessibility elements' `visibleFrame` unclipped, unlike UIKit's; a
/// node left with no area gets the zero `visible_bounds` the DOM walker uses
/// for off-screen elements.
fn clip_to_webviews(node: &mut Element, clip: Option<golem_element::Bounds>) {
    let clip = if node.is_webview() {
        let own = *node.effective_bounds();
        Some(clip.map_or(own, |c| c.intersect(&own)))
    } else {
        if let Some(c) = clip {
            let visible = node.effective_bounds().intersect(&c);
            node.visible_bounds = Some(if visible.area() > 0 {
                visible
            } else {
                golem_element::Bounds::new(0, 0, 0, 0)
            });
        }
        clip
    };
    for child in &mut node.children {
        clip_to_webviews(child, clip);
    }
}

/// WebKit's accessibility reports `hasFocus` on nearly every web node, so a
/// WebView read without its DOM says nothing true about focus. With the DOM,
/// `focused` comes from `document.activeElement`. Text fields keep theirs:
/// `type` taps a field again when it doesn't report focus after the first tap.
fn clear_webview_focus(node: &mut Element, in_webview: bool) {
    let in_webview = in_webview || node.is_webview();
    let field = matches!(
        node.element_type.as_str(),
        "text_field" | "secure_text_field" | "search_field" | "text_view"
    );
    if in_webview && !field {
        node.focused = false;
    }
    for child in &mut node.children {
        clear_webview_focus(child, in_webview);
    }
}

/// The SpringBoard alerts the companion reported with the hierarchy.
fn system_alerts(wrapper: &serde_json::Value) -> Result<Vec<Element>> {
    let Some(alerts) = wrapper.get("system_alerts").and_then(|v| v.as_array()) else {
        return Ok(Vec::new());
    };
    alerts
        .iter()
        .map(|a| Ok(parse_hierarchy(&serde_json::to_string(a)?)?.0))
        .collect()
}

/// Read `safe_area_top` from the companion hierarchy wrapper as an `i32`,
/// defaulting to 0 when absent or non-integer.
fn safe_area_top_from_wrapper(wrapper: &serde_json::Value) -> i32 {
    wrapper
        .get("safe_area_top")
        .and_then(|v| v.as_i64())
        .unwrap_or(0) as i32
}

/// Reconstruct the hierarchy wrapper around the (possibly enriched) tree
/// for `parse_hierarchy`.
///
/// Builds `{"tree": <raw>}` and copies the device-context keys
/// (`keyboard_height`, `safe_area_top`, `safe_area_bottom`,
/// `device_model`) from `original` when present. `css_safe_area_top` is the
/// diagnostic value from webview enrichment (0 when none); it's written only
/// when non-zero so `parse_hierarchy` leaves the field at its default
/// otherwise. Returns the serialized JSON string.
fn build_enriched_hierarchy(
    original: &serde_json::Value,
    raw: &serde_json::Value,
    css_safe_area_top: i32,
) -> Result<String> {
    let mut response = serde_json::json!({ "tree": raw });
    if let Some(obj) = original.as_object() {
        for key in [
            "keyboard_height",
            "safe_area_top",
            "safe_area_bottom",
            "device_model",
        ] {
            if let Some(val) = obj.get(key) {
                response[key] = val.clone();
            }
        }
    }
    if css_safe_area_top != 0 {
        response["css_safe_area_top"] = css_safe_area_top.into();
    }
    serde_json::to_string(&response).context("failed to serialize hierarchy")
}

/// Take Safari's own dialogs ("Open in …?", "cannot open the page") out of
/// its web view, as alerts. Safari draws them inside the web view, whose
/// children the page's DOM replaces, which would drop them.
fn lift_browser_dialogs(raw: &mut serde_json::Value) -> Vec<serde_json::Value> {
    fn lift(val: &mut serde_json::Value, in_web_view: bool, out: &mut Vec<serde_json::Value>) {
        let in_web_view =
            in_web_view || val.get("element_type").and_then(|v| v.as_str()) == Some("web_view");
        let children = if val.is_array() {
            val.as_array_mut()
        } else {
            val.get_mut("children").and_then(|c| c.as_array_mut())
        };
        let Some(children) = children else {
            return;
        };
        let mut kept = Vec::with_capacity(children.len());
        for mut child in children.drain(..) {
            if in_web_view && child.get("id").and_then(|v| v.as_str()) == Some("SFDialogView") {
                child["element_type"] = "alert".into();
                out.push(child);
            } else {
                lift(&mut child, in_web_view, out);
                kept.push(child);
            }
        }
        *children = kept;
    }
    let mut out = Vec::new();
    lift(raw, false, &mut out);
    out
}

/// Put `nodes` last under the first window, so they draw over the rest.
fn put_on_top(raw: &mut serde_json::Value, nodes: Vec<serde_json::Value>) {
    if nodes.is_empty() {
        return;
    }
    let window = match raw.as_array_mut() {
        Some(arr) => arr.first_mut(),
        None => Some(raw),
    };
    if let Some(children) = window
        .and_then(|w| w.get_mut("children"))
        .and_then(|c| c.as_array_mut())
    {
        children.extend(nodes);
    }
}

/// How far below its web view's top a browser sheet lays out its page: the
/// sheet's own top bar (Cancel, the address), not the status bar, sits over
/// the page's top.
fn sheet_page_inset(raw: &serde_json::Value) -> Option<i32> {
    fn bar_bottom(val: &serde_json::Value) -> Option<i64> {
        if let Some(arr) = val.as_array() {
            return arr.iter().find_map(bar_bottom);
        }
        if val.get("id").and_then(|v| v.as_str()) == Some("TopBrowserBar") {
            let b = val.get("bounds")?;
            return Some(b.get("y")?.as_i64()? + b.get("height")?.as_i64()?);
        }
        val.get("children").and_then(bar_bottom)
    }
    let (_, web_view_top) = find_webview_bounds(raw)?;
    let inset = i32::try_from(bar_bottom(raw)?).ok()? - web_view_top;
    (inset > 0).then_some(inset)
}

/// The process that shows a browser sheet over an app.
pub(crate) const BROWSER_SHEET_BUNDLE: &str = "com.apple.SafariViewService";

/// What to do with WebKit Inspector on this hierarchy call.
enum WebKitAction {
    Skip,
    Enrich(WebKitState),
    /// Background setup is mid-flight — block briefly to give it a chance
    /// to finish so the first few hierarchy fetches after a fresh launch
    /// actually see the WebView DOM instead of skipping past it.
    AwaitSetup(tokio::sync::oneshot::Receiver<Option<WebKitState>>),
}

/// Which app's pages the inspector reads, on which simulator.
#[derive(Clone)]
struct WebKitTarget {
    /// Constrains discovery to one simulator's socket when several sims are
    /// booted — without it, two drivers can pick the same socket and end up
    /// driving each other's WebView.
    udid: String,
    bundle_id: String,
    connection_id: String,
}

/// Set up WebKit Inspector: discover socket, connect, handshake, open the
/// app's page on screen if there is one.
async fn setup_webkit(target: WebKitTarget) -> Option<WebKitState> {
    match crate::webkit::WebKitInspector::connect(
        Some(&target.udid),
        &target.bundle_id,
        &target.connection_id,
    )
    .await
    {
        Ok((inspector, _)) => Some(WebKitState { inspector }),
        Err(e) => {
            golem_common::diag::debug(format!("[webkit] setup failed: {e}"));
            None
        }
    }
}

/// Point `state`'s connection at `target`'s app. None when it can't, which
/// drops the connection; the next WebView sighting opens a new one.
async fn retarget_webkit(mut state: WebKitState, target: WebKitTarget) -> Option<WebKitState> {
    match state.inspector.retarget(&target.bundle_id).await {
        Ok(_) => Some(state),
        Err(e) => {
            golem_common::diag::debug(format!("[webkit] retarget failed: {e}"));
            None
        }
    }
}

/// The run warning for a choice that leaves the WebView without its DOM.
/// `name_pages` is false for a browser: its other pages are the user's own
/// tabs, which run output must not name.
fn selection_note(selection: &crate::webkit::PageSelection, name_pages: bool) -> Option<String> {
    match selection.choice {
        crate::webkit::PageChoice::Ambiguous(n) => Some(ambiguous_pages_note(n)),
        crate::webkit::PageChoice::None if !selection.held.is_empty() => {
            let pages = if name_pages {
                format!("the WebView page {}", selection.held.join(", "))
            } else {
                format!("{} WebView page(s)", selection.held.len())
            };
            Some(format!(
                "{pages} is open in another inspector (Safari's Web Inspector, or \
                 another golem), so it answers only that one: golem reads the WebView through \
                 accessibility, without its DOM, until it is closed"
            ))
        }
        crate::webkit::PageChoice::None if !selection.unread.is_empty() => {
            let reason = &selection.unread[0].reason;
            let pages = if name_pages {
                let urls: Vec<&str> = selection.unread.iter().map(|p| p.url.as_str()).collect();
                format!("the WebView page {}", urls.join(", "))
            } else {
                format!("{} WebView page(s)", selection.unread.len())
            };
            Some(format!(
                "golem could not read {pages} ({reason}), so it reads the WebView through \
                 accessibility, without its DOM"
            ))
        }
        _ => None,
    }
}

/// Try to enrich a WebView node with the DOM of the app's page on screen.
/// Chooses the page again when the open one went off screen or is blank:
/// an app can keep a WebView alive off screen and show another.
/// Returns the WebKitState back (for reuse) plus, when a DOM was merged, the
/// CSS safe-area-top the page reported (diagnostic, 0 for non-cover pages);
/// None if the inspector connection was lost.
#[allow(clippy::too_many_arguments)]
async fn try_enrich(
    raw: &mut serde_json::Value,
    mut state: WebKitState,
    wv_x: i32,
    wv_y: i32,
    wv_size: Option<(i32, i32)>,
    safe_area_top: i32,
    note: &crate::common::WebviewNote,
    name_pages: bool,
) -> Option<(WebKitState, Option<i32>)> {
    use crate::webkit::DomRead;
    if state.inspector.has_page() {
        match crate::webkit::fetch_webview_dom(
            &mut state.inspector,
            wv_x,
            wv_y,
            wv_size,
            safe_area_top,
        )
        .await
        {
            DomRead::Dom(dom, css_safe_area_top) => {
                replace_webview_children(raw, dom);
                note.set(None);
                return Some((state, Some(css_safe_area_top)));
            }
            DomRead::Lost => return None,
            DomRead::NotShown => {}
        }
    }
    let pages = state.inspector.refresh_listing().await.ok()?;
    let selection = state.inspector.select_page(&pages).await.ok()?;
    note.set(selection_note(&selection, name_pages));
    if !state.inspector.has_page() {
        return Some((state, None));
    }
    match crate::webkit::fetch_webview_dom(&mut state.inspector, wv_x, wv_y, wv_size, safe_area_top)
        .await
    {
        DomRead::Dom(dom, css_safe_area_top) => {
            replace_webview_children(raw, dom);
            Some((state, Some(css_safe_area_top)))
        }
        DomRead::NotShown => Some((state, None)),
        DomRead::Lost => None,
    }
}

#[async_trait]
impl PlatformDriver for IosDriver {
    fn set_request_timeout(&self, timeout: std::time::Duration) {
        self.client.set_request_timeout(timeout);
    }

    fn reconnect(&self, port: u16) {
        self.client.reconnect(port);
    }

    async fn get_hierarchy(&self) -> Result<(Element, crate::common::HierarchyMeta)> {
        let text = self.client.get_text(&self.hierarchy_path()).await?;
        let wrapper: serde_json::Value =
            serde_json::from_str(&text).context("failed to parse hierarchy JSON")?;

        // Extract tree from wrapper (companion sends {"tree": [...], ...})
        let mut raw = wrapper.get("tree").cloned().unwrap_or(wrapper.clone());

        // Check if hierarchy contains a WKWebView
        // CSS getBoundingClientRect() returns coordinates relative to the web
        // viewport, which starts below the safe area. Add safe_area_top so DOM
        // coordinates match the native accessibility tree (screen coordinates).
        let safe_area_top = safe_area_top_from_wrapper(&wrapper);
        let dialogs = lift_browser_dialogs(&mut raw);
        let sheet = wrapper.get("browser_sheet").cloned();
        self.sheet_up
            .store(sheet.is_some(), std::sync::atomic::Ordering::Relaxed);
        // Under a browser sheet the app's page is covered, and merging it
        // would hold the inspector on a page the user can't reach.
        let (dom_merged, css_safe_area_top) = match sheet {
            Some(_) => (false, 0),
            None => {
                self.merge_page(&self.webkit, &self.webkit_target(), &mut raw, safe_area_top)
                    .await
            }
        };

        put_on_top(&mut raw, dialogs);
        // Reconstruct wrapper with enriched tree for parse_hierarchy
        let original: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        let enriched_str = build_enriched_hierarchy(&original, &raw, css_safe_area_top)?;
        let (mut root, meta) = parse_hierarchy(&enriched_str)?;
        clip_to_webviews(&mut root, None);
        if !dom_merged {
            clear_webview_focus(&mut root, false);
        }
        if let Some(mut sheet) = sheet {
            let target = self.sheet_target();
            let inset = sheet_page_inset(&sheet).unwrap_or(safe_area_top);
            let (merged, css) = self
                .merge_page(&self.sheet_webkit, &target, &mut sheet, inset)
                .await;
            let (mut sheet_root, _) =
                parse_hierarchy(&build_enriched_hierarchy(&original, &sheet, css)?)?;
            clip_to_webviews(&mut sheet_root, None);
            if !merged {
                clear_webview_focus(&mut sheet_root, false);
            }
            crate::common::cover_with_sheet(&mut root, sheet_root);
        }
        crate::common::cover_with_alerts(&mut root, system_alerts(&wrapper)?);
        Ok((root, meta))
    }

    async fn poke_for_system_alert(&self) -> Result<()> {
        // No-op XCUI query on the test app. iOS only invokes the
        // harness's UI-interruption-monitor when an XCUI query is
        // attempted against the app and a foreign dialog is blocking
        // it. Polling /hierarchy via WebKit Inspector doesn't count;
        // a real XCUI query does, without synthesising any input.
        self.client
            .post_json("/poke-interruption-monitor", "{}")
            .await?;
        Ok(())
    }

    async fn accept_system_alert(&self, labels: &[String]) -> Result<crate::SystemAlertAnswer> {
        let body = serde_json::json!({ "labels": labels, "only_button": true }).to_string();
        let resp = self.client.post_json("/accept-system-alert", &body).await?;
        system_alert_answer(&resp, "accepted")
    }

    async fn dismiss_system_alert(&self, labels: &[String]) -> Result<crate::SystemAlertAnswer> {
        let body = serde_json::json!({ "labels": labels, "only_button": false }).to_string();
        let resp = self
            .client
            .post_json("/dismiss-system-alert", &body)
            .await?;
        system_alert_answer(&resp, "dismissed")
    }

    async fn tap(&self, x: i32, y: i32) -> Result<()> {
        let body = build_tap_body(x, y)?;
        self.client.post_json("/tap", &body).await?;
        Ok(())
    }

    async fn long_press(&self, x: i32, y: i32, duration_ms: u64) -> Result<()> {
        let body = build_long_press_body(x, y, duration_ms)?;
        self.client.post_json("/longpress", &body).await?;
        Ok(())
    }

    async fn type_text(&self, text: &str) -> Result<Option<bool>> {
        let body = build_type_body(text)?;
        self.client.post_json("/type", &body).await?;
        // XCUITest reads the field's `value` synchronously, so the
        // Android slow-IME race doesn't manifest here — no verify signal.
        Ok(None)
    }

    async fn backspace(&self, count: u32) -> Result<Option<bool>> {
        let body = build_backspace_body(count)?;
        self.client.post_json("/backspace", &body).await?;
        Ok(None)
    }

    async fn swipe_coords(&self, from_x: i32, from_y: i32, to_x: i32, to_y: i32) -> Result<()> {
        let body = build_swipe_body(from_x, from_y, to_x, to_y, IOS_DEFAULT_SWIPE_DURATION_MS)?;
        self.client.post_json("/swipe", &body).await?;
        Ok(())
    }

    async fn pinch(&self, x: i32, y: i32, scale: f64, velocity: f64) -> Result<()> {
        let body =
            serde_json::json!({ "x": x, "y": y, "scale": scale, "velocity": velocity }).to_string();
        self.client.post_json("/pinch", &body).await?;
        Ok(())
    }

    async fn gesture(&self, fingers: Vec<crate::GestureFinger>) -> Result<()> {
        let body = build_gesture_body(&fingers)?;
        self.client.post_json("/gesture", &body).await?;
        Ok(())
    }

    async fn screenshot(&self) -> Result<ScreenshotResult> {
        let data = self.client.get_bytes("/screenshot").await?;
        Ok(ScreenshotResult {
            path: String::new(),
            data,
        })
    }

    async fn hide_keyboard(&self) -> Result<()> {
        // Prefer blurring the focused DOM element via the WebKit Inspector:
        // it directly tells the WebView to relinquish focus, which iOS
        // honours by dismissing the soft keyboard. The companion's
        // coordinate-tap fallback is best-effort — a tap inside a Tauri
        // WebView lands on whatever HTML is at that point, which may be
        // the status bar inset (no effect) or another focusable element
        // (refocuses instead of blurring).
        // The keyboard belongs to the page the user typed into: a browser
        // sheet's while one is up, not the app's page under it.
        let page = if self.sheet_up.load(std::sync::atomic::Ordering::Relaxed) {
            &self.sheet_webkit
        } else {
            &self.webkit
        };
        if self
            .eval_in(
                page,
                "(()=>{const a=document.activeElement;if(a&&a.blur)a.blur();return ''})()",
            )
            .await
            .is_some()
        {
            return Ok(());
        }
        self.client.post_json("/hide-keyboard", "{}").await?;
        Ok(())
    }

    async fn launch_app(&self, bundle_id: &str) -> Result<Option<String>> {
        let body = serde_json::json!({ "bundle_id": bundle_id }).to_string();
        let response = self.client.post_json("/launch", &body).await?;
        // Companion's /launch returns a `warning` field when the
        // staticTexts settle probe times out — the launch still
        // succeeded but the WebView's first paint may not be ready.
        // Surface as a DriverWarning substep upstream so when the
        // next step fails, the root cause isn't a mystery. Returns
        // ok so canvas-only apps (no static text on first paint)
        // can still proceed.
        let warning = serde_json::from_str::<serde_json::Value>(&response)
            .ok()
            .and_then(|json| {
                json.get("warning")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            });
        self.park_webkit();
        *self.webkit_bundle.lock().unwrap_or_else(|e| e.into_inner()) = bundle_id.to_string();
        // Settle gate: companion's /launch returns when the OS has spawned
        // the app, not when the UI is interactive. Wait for the first
        // interactive frame so the next action doesn't race accessibility
        // tree population.
        // The gate may also report a "webview DOM not ready" warning; prefer
        // the companion's own settle-probe warning when both fire.
        let gate_warning = self.await_first_frame().await?;
        Ok(warning.or(gate_warning))
    }

    async fn stop_app(&self, bundle_id: &str) -> Result<()> {
        // `simctl terminate` actually kills the process. The companion's
        // in-process `/stop` only suspends, which leaves the WKWebView
        // alive — repeated stop+launch cycles then stack new WebViews
        // on top of the suspended ones, and taps land on a frontmost
        // dead surface that never dispatches events to the live DOM.
        match self
            .simctl(&["terminate", &self.device_id, bundle_id])
            .await
        {
            Err(e) if not_running(&e) => return Ok(()),
            r => r?,
        };
        // simctl returns when the kill signal is sent, not when the
        // OS has actually torn down the process + its WKWebView
        // resources. A `launch` that races that teardown sometimes
        // gets a half-initialised WebView. Small grace is cheap.
        tokio::time::sleep(IOS_POST_STOP_GRACE).await;
        self.park_webkit();
        Ok(())
    }

    async fn wait_until_free(&self, within: std::time::Duration) -> Option<bool> {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            if self.client.main_thread_free().await {
                return Some(true);
            }
            if tokio::time::Instant::now() >= deadline {
                return Some(false);
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }

    async fn companion_alive(&self) -> Option<bool> {
        Some(self.client.check_health().await.is_ok())
    }

    async fn app_running(&self, bundle_id: &str) -> Result<Option<bool>> {
        if self.physical {
            return Ok(None);
        }
        let out = self
            .simctl(&["spawn", &self.device_id, "launchctl", "list"])
            .await?;
        Ok(Some(launchctl_runs(&out, bundle_id)))
    }

    async fn app_logs(
        &self,
        bundle_id: &str,
        since: std::time::SystemTime,
    ) -> Result<Vec<crate::logs::LogLine>> {
        if self.physical {
            bail!(
                "app_logs is simulator-only on iOS — `{}` is a physical device, \
                 whose log `simctl` can't read",
                self.device_id
            );
        }
        let container = self
            .simctl(&["get_app_container", &self.device_id, bundle_id])
            .await?;
        let info = std::path::Path::new(container.trim()).join("Info.plist");
        let exe = plist::Value::from_file(&info)
            .ok()
            .and_then(|v| {
                v.as_dictionary()?
                    .get("CFBundleExecutable")?
                    .as_string()
                    .map(str::to_string)
            })
            .with_context(|| format!("no CFBundleExecutable in {}", info.display()))?;
        let quote = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
        // XCUITest logs every accessibility snapshot the companion takes
        // under the app's process: thousands of lines that are golem's, not
        // the app's. A process killed by a signal logs nothing itself;
        // SpringBoard's exit line is where its crash shows.
        let predicate = format!(
            "(process == \"{}\" AND subsystem != \"com.apple.dt.xctest\") OR \
             (process == \"SpringBoard\" AND eventMessage BEGINSWITH \"Process exited: \" \
             AND eventMessage CONTAINS \"app<{}>:\")",
            quote(&exe),
            quote(bundle_id)
        );
        // Without `--start`, `log show` reads the whole log store.
        let start = format!(
            "@{}",
            since
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
        );
        // Not through `simctl()`'s host-wide queue: `log show` only reads,
        // and queueing it would hold app_logs behind the stuck simctl call
        // it is meant to explain.
        let argv = [
            "simctl",
            "spawn",
            &self.device_id,
            "log",
            "show",
            "--style",
            "ndjson",
            "--info",
            "--start",
            &start,
            "--predicate",
            &predicate,
        ];
        let output = golem_common::command::output_argv("xcrun", &argv)
            .await
            .context("failed to spawn xcrun simctl")?;
        if !output.status.success() {
            bail!(
                "xcrun simctl spawn log show failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let text = String::from_utf8_lossy(&output.stdout);
        Ok(crate::logs::parse_os_log(&text))
    }

    async fn clear_app_data(&self, bundle_id: &str) -> Result<()> {
        // Wipe the app's data container in place, keeping the app installed, so
        // a flow can relaunch and observe the reset — the same shape as Android
        // `pm clear`. `simctl uninstall` (the obvious alternative) removes the
        // app entirely, and no in-flow action can reinstall it, so the
        // clear -> relaunch -> assert cycle would be impossible on iOS.
        //
        // Scope: clears the *data* container (Documents, Library — incl. WebKit
        // localStorage —, tmp; see `wipe_data_container`) and resets the app's TCC/privacy grants (below),
        // matching Android `pm clear`'s data + permissions reset. Keychain items
        // and app-group containers live outside the data container and are not
        // cleared — no simctl reset exists for them; irrelevant to apps that
        // don't use them.
        //
        // Simulator-only: the data container is a host path we can clear.
        // `get_app_container` on a physical device returns an on-device path
        // this can't reach, so physical iOS data-clear is unsupported.
        if self.physical {
            bail!(
                "clear_data is simulator-only on iOS — `{}` is a physical \
                 device, whose data container the host can't reach. Reset \
                 state via the app's own UI or a reinstall; see \
                 docs/actions-reference.md §clear_data.",
                self.device_id,
            );
        }
        // Terminate first so WebKit flushes and no live process rewrites the
        // container after the wipe. Ignore errors — the app may not be running.
        let _ = self
            .simctl(&["terminate", &self.device_id, bundle_id])
            .await;

        let container = self
            .simctl(&["get_app_container", &self.device_id, bundle_id, "data"])
            .await?;
        let container = container.trim();
        if !is_safe_container_path(container) {
            return Err(golem_events::coded(
                golem_events::FailureCode::DeviceDriverOpFailed,
                anyhow::anyhow!("refusing to clear unexpected container path: {container:?}"),
            ));
        }

        wipe_data_container(std::path::Path::new(container))
            .with_context(|| format!("clearing data container {container}"))?;

        // Reset the app's TCC/privacy grants so permission state also starts
        // clean (parity with Android `pm clear`). Scoped to this bundle — not a
        // device-wide `reset all` — so other apps' grants are untouched. Same
        // TCC settle window as grant/revoke so an immediately-following launch
        // doesn't race the privacy daemons.
        self.simctl(&["privacy", &self.device_id, "reset", "all", bundle_id])
            .await?;
        tokio::time::sleep(IOS_PERMISSION_TCC_SETTLE_GRACE).await;
        Ok(())
    }

    async fn press_button(&self, button: &str) -> Result<()> {
        // `xcrun simctl ui <udid> home` was removed in Xcode 26 / iOS
        // 26.4 — `simctl ui` only takes `appearance`, `increase_contrast`
        // etc. now. Route through the companion's `XCUIDevice.shared
        // .press(.home)` instead, which is version-stable.
        let body = serde_json::json!({ "button": button }).to_string();
        self.client.post_json("/press", &body).await?;
        Ok(())
    }

    async fn set_dark_mode(&self, enabled: bool) -> Result<()> {
        if self.physical {
            bail!(
                "set_dark_mode is simulator-only on iOS — `{}` is a physical \
                 device, and `simctl ui appearance` can't address one. Set \
                 the appearance in Settings on the device, or gate the step \
                 on `_hardware`; see docs/actions-reference.md §set_dark_mode.",
                self.device_id,
            );
        }
        let style = if enabled { "dark" } else { "light" };
        self.simctl(&["ui", &self.device_id, "appearance", style])
            .await?;
        Ok(())
    }

    async fn set_location(&self, lat: f64, lon: f64) -> Result<()> {
        if self.physical {
            bail!(
                "set_location is simulator-only on iOS — `{}` is a physical \
                 device, and `simctl location` can't address one. Mocking GPS \
                 on real hardware needs a signed location provider, which is \
                 outside this action's scope; gate the step on `_hardware`. \
                 See docs/actions-reference.md §set_location.",
                self.device_id,
            );
        }
        self.simctl(&["location", &self.device_id, "set", &format!("{lat},{lon}")])
            .await?;
        // The test app's `DeviceState.svelte` exposes a manual hook
        // (`window.__golemSetLocation`) rather than subscribing to
        // `navigator.geolocation` (which would need a permission grant
        // first). Poke the hook so the rendered "Location:" row reflects
        // the simctl coords. Best-effort: native screens / apps without
        // the hook quietly no-op.
        let _ = self
            .eval_in_webview(&format!(
                "window.__golemSetLocation && window.__golemSetLocation({lat}, {lon})"
            ))
            .await;
        Ok(())
    }

    async fn dev_client_scheme(&self, bundle_id: &str) -> Result<Option<String>> {
        if self.physical {
            return Ok(None);
        }
        let app = self
            .simctl(&["get_app_container", &self.device_id, bundle_id, "app"])
            .await?;
        let app = std::path::Path::new(app.trim());
        let plist = app.join("Info.plist");
        let value = plist::Value::from_file(&plist)
            .with_context(|| format!("reading {}", plist.display()))?;
        Ok(ios_dev_client_scheme(
            &info_plist_url_schemes(&value),
            app.join(IOS_DEV_LAUNCHER_BUNDLE).is_dir(),
        ))
    }

    async fn open_url(&self, url: &str) -> Result<()> {
        self.simctl(&["openurl", &self.device_id, url]).await?;
        Ok(())
    }

    fn browser_bundle(&self) -> Option<&'static str> {
        Some(crate::IOS_BROWSER)
    }

    async fn open_url_in(&self, url: &str, bundle_id: &str) -> Result<()> {
        let body = serde_json::json!({ "url": url, "bundle_id": bundle_id }).to_string();
        self.client.post_json("/open-url", &body).await?;
        // As after a launch: the pages to read are now this app's.
        self.park_webkit();
        *self.webkit_bundle.lock().unwrap_or_else(|e| e.into_inner()) = bundle_id.to_string();
        let _ = crate::await_opened_page(self).await;
        Ok(())
    }

    async fn push_notification(
        &self,
        title: &str,
        body: &str,
        payload: Option<&str>,
    ) -> Result<()> {
        // Refuse on physical devices — `simctl push` is sim-only. Real
        // APNS delivery needs provisioning + Apple's push servers + a
        // device token, which is outside this action's scope. See
        // docs/actions-reference.md §push_notification for the cross-device pattern using
        // `branch` + `*_http` to your own APNS backend.
        if self.physical {
            bail!(
                "push_notification is sim-only on iOS — `{}` is a \
                 physical device. Compose phys delivery via post_http \
                 to your APNS backend, gated by a branch on `_hardware`.",
                self.device_id,
            );
        }
        // Build an APNS payload JSON and push via simctl
        let apns_payload = build_apns_payload(title, body, payload)?;

        // Write payload to a temp file, then push
        let tmp = std::env::temp_dir().join(format!("golem_push_{}.json", std::process::id()));
        tokio::fs::write(&tmp, &apns_payload)
            .await
            .context("writing push payload to temp file")?;

        let tmp_str = tmp.to_str().context("temp path is not valid UTF-8")?;

        let result = self
            .simctl(&["push", &self.device_id, &self.bundle_id, tmp_str])
            .await;

        // Clean up temp file regardless of result
        let _ = tokio::fs::remove_file(&tmp).await;

        result?;

        // Mirror the `set_location` pattern: simctl push delivers an
        // APNS payload to the OS, but the test app's
        // `DeviceState.svelte` reads the rendered "Notification:" row
        // from a `window.__golemSetNotification` hook (Tauri's
        // notification plugin gets us tokens but doesn't surface
        // foreground deliveries to JS). Poke the hook so the asserted
        // text appears. Best-effort: native screens / apps without
        // the hook quietly no-op. Pass the body — that's what the
        // test asserts on with `right_of "Notification:"`.
        let _ = self
            .eval_in_webview(&format!(
                "window.__golemSetNotification && window.__golemSetNotification({})",
                js_string(body)
            ))
            .await;
        Ok(())
    }

    async fn add_media(&self, path: &str) -> Result<()> {
        if self.physical {
            bail!(
                "add_media is simulator-only on iOS — `{}` is a physical \
                 device, and `simctl addmedia` can't address one. Put the \
                 fixture in the device's library ahead of the run, or gate \
                 the step on `_hardware`; see docs/actions-reference.md \
                 §add_media.",
                self.device_id,
            );
        }
        self.simctl(&["addmedia", &self.device_id, path]).await?;
        Ok(())
    }

    /// applesimutils restarts SpringBoard to apply notification settings,
    /// and the restart takes the XCUITest runner down with it.
    fn permission_restarts_companion(&self, permission: &str) -> bool {
        permission == "notifications"
    }

    async fn set_permission(
        &self,
        bundle_id: &str,
        permission: &str,
        mode: &str,
    ) -> Result<Option<String>> {
        if self.physical {
            bail!(
                "permissions are simulator-only on iOS — `{}` is a physical \
                 device, whose privacy settings `simctl` can't change. Run the \
                 flow on a simulator (`hardware = \"virtual\"` on its devices), \
                 or branch on `_hardware`.",
                self.device_id,
            );
        }
        // `simctl privacy` has no notifications service; applesimutils does.
        // Without it the step fails rather than test a state it didn't set.
        if permission == "notifications" {
            if !applesimutils_available() {
                bail!(
                    "notifications on iOS needs applesimutils, which isn't \
                     installed. Install: {APPLESIMUTILS_INSTALL_HINT}"
                );
            }
            self.applesimutils_set(bundle_id, "notifications", ios_notifications_value(mode))
                .await?;
            return Ok(None);
        }
        // photos + grant is the one case `simctl privacy` can't satisfy on iOS
        // 26 — it accepts `grant photos` but the full-library prompt still
        // fires. applesimutils suppresses it; without applesimutils we must NOT
        // fall back to simctl (silent flake), so warn and let the runtime
        // prompt fire (accept_alert covers it).
        if permission == "photos" && matches!(mode, "allow" | "limited") {
            if applesimutils_available() {
                let value = if mode == "limited" { "limited" } else { "YES" };
                self.applesimutils_set(bundle_id, "photos", value).await?;
                return Ok(None);
            }
            return Ok(Some(format!(
                "iOS photos pre-grant needs applesimutils (simctl can't suppress the \
                 iOS 26 photo-library prompt); it isn't installed, so the app will \
                 prompt at runtime — accept it with `accept_alert`. Install: {APPLESIMUTILS_INSTALL_HINT}"
            )));
        }

        let verb = ios_simctl_verb(mode);
        for token in ios_simctl_tokens(permission, mode)? {
            self.simctl(&["privacy", &self.device_id, verb, token, bundle_id])
                .await?;
        }
        // See IOS_PERMISSION_TCC_SETTLE_GRACE: a `launch` immediately after
        // would otherwise race the privacy daemons.
        tokio::time::sleep(IOS_PERMISSION_TCC_SETTLE_GRACE).await;
        Ok(None)
    }

    async fn start_recording(&self, name: &str) -> Result<()> {
        if self.physical {
            anyhow::bail!(
                "iOS screen recording only works on simulators today \
                 — `simctl io recordVideo` is sim-only"
            );
        }
        let mut guard = self.recording.lock().await;
        if guard.is_some() {
            anyhow::bail!("start_recording called while a recording is already in progress");
        }
        // Reject shell-special chars in the name. Caller-side
        // `sanitize_filename` already strips these; belt-and-braces.
        validate_recording_name(name)?;
        let host_path = std::env::temp_dir()
            .join(format!("golem-rec-{}-{}.mp4", self.device_id, name))
            .to_string_lossy()
            .to_string();
        // Best-effort cleanup of any stale file at this path so simctl
        // doesn't refuse to overwrite.
        let _ = std::fs::remove_file(&host_path);
        let mut child = tokio::process::Command::new("xcrun")
            .args(["simctl", "io", &self.device_id, "recordVideo", &host_path])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            // A flow aborted mid-recording (its client disconnected) drops
            // the driver without stopping the recording.
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("spawning simctl recordVideo for {host_path}"))?;
        if let Some(stderr) = child.stderr.take() {
            let mut lines = tokio::io::BufReader::new(stderr).lines();
            if let Ok(started) =
                tokio::time::timeout(IOS_RECORDING_START_TIMEOUT, recording_started(&mut lines))
                    .await
            {
                started?;
            }
            // Not dropped here: simctl writes to this pipe again when it stops,
            // and a closed one could end it before the file is complete.
            tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        }
        *guard = Some(IosRecordingState { host_path, child });
        Ok(())
    }

    async fn stop_recording(&self) -> Result<String> {
        let mut guard = self.recording.lock().await;
        let Some(mut state) = guard.take() else {
            // No active recording — `cleanup.rs` calls this as an
            // idempotent safety net, so absence is not an error.
            return Ok(String::new());
        };
        // simctl listens for SIGINT to flush the mp4 trailer cleanly.
        // `tokio::process::Child::kill` sends SIGKILL on Unix, which
        // truncates the file — so signal explicitly via `kill -INT`.
        if let Some(pid) = state.child.id() {
            let _ = tokio::process::Command::new("kill")
                .args(["-INT", &pid.to_string()])
                .stdout(std::process::Stdio::null())
                .status()
                .await;
        }
        // The video ends ≈ here (SIGINT sent) — stamp before the wait + flush
        // below so frame extraction can anchor on the true end.
        if let Ok(mut g) = self.last_rec_end.lock() {
            *g = Some(std::time::Instant::now());
        }
        // Wait for simctl to finish writing. `wait` reaps the child.
        let _ = state.child.wait().await;
        // simctl can take a moment to flush the moov atom after exit.
        tokio::time::sleep(IOS_RECORDING_FLUSH_GRACE).await;
        if !std::path::Path::new(&state.host_path).exists() {
            anyhow::bail!(
                "simctl recordVideo exited but {} is missing",
                state.host_path
            );
        }
        Ok(state.host_path)
    }

    fn last_recording_end(&self) -> Option<std::time::Instant> {
        self.last_rec_end.lock().ok().and_then(|g| *g)
    }

    async fn remove_port_forwards(&self) -> Result<()> {
        Ok(()) // Not applicable to iOS
    }
}

// ===========================================================================
// Tests
// ===========================================================================

/// Read simctl's stderr up to the line it writes once the first frame is
/// filmed. An end before that line is a refusal, and its last line says why.
async fn recording_started<R: tokio::io::AsyncBufRead + Unpin>(
    lines: &mut tokio::io::Lines<R>,
) -> Result<()> {
    let mut last = String::new();
    while let Some(line) = lines.next_line().await? {
        if line.contains("Recording started") {
            return Ok(());
        }
        if !line.trim().is_empty() {
            last = line;
        }
    }
    anyhow::bail!("simctl recordVideo did not start: {last}")
}

/// Whether `launchctl list` on a simulator shows `bundle` with a pid: an
/// app's line is `PID STATUS UIKitApplication:<bundle>[…]`, with `-` for
/// the pid once it exits.
fn launchctl_runs(listing: &str, bundle: &str) -> bool {
    let label = format!("UIKitApplication:{bundle}[");
    listing.lines().any(|l| {
        let mut cols = l.split_whitespace();
        let pid = cols.next().unwrap_or_default();
        let name = cols.nth(1).unwrap_or_default();
        name.starts_with(&label) && pid.parse::<u32>().is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn a_recording_has_started_once_simctl_films_a_frame() {
        let (mut simctl, golem) = tokio::io::duplex(256);
        let mut lines = tokio::io::BufReader::new(golem).lines();
        simctl
            .write_all(b"Note: No display specified.\n")
            .await
            .expect("write");
        let early = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            recording_started(&mut lines),
        )
        .await;
        assert!(early.is_err(), "the note is not the start");

        simctl
            .write_all(b"Recording started\n")
            .await
            .expect("write");
        recording_started(&mut lines).await.expect("started");
    }

    #[tokio::test]
    async fn a_refused_recording_says_why() {
        let stderr: &[u8] =
            b"Note: No display specified.\nHost recording is already in progress\n\n";
        let err = recording_started(&mut stderr.lines())
            .await
            .expect_err("refused");
        assert!(
            err.to_string()
                .contains("Host recording is already in progress"),
            "{err}"
        );
    }

    #[test]
    fn terminating_an_app_that_is_not_running_is_a_stopped_app() {
        let e = anyhow::anyhow!(
            "xcrun simctl [\"terminate\", \"A73E\", \"com.x\"] failed: Simulator device failed to terminate com.example.x.\nfound nothing to terminate"
        );
        assert!(not_running(&e));
        assert!(!not_running(&anyhow::anyhow!("Invalid device: A73E")));
    }

    #[test]
    fn simctl_privacy_per_mode() {
        assert_eq!(ios_simctl_verb("allow"), "grant");
        assert_eq!(ios_simctl_verb("always"), "grant");
        assert_eq!(ios_simctl_verb("limited"), "grant");
        assert_eq!(ios_simctl_verb("deny"), "revoke");
        assert_eq!(ios_simctl_verb("ask"), "reset");
        assert_eq!(
            ios_simctl_tokens("tracking", "ask").expect("known"),
            vec!["kTCCServiceUserTracking"]
        );
        assert_eq!(
            ios_simctl_tokens("location", "always").expect("known"),
            vec!["location-always"]
        );
        for mode in ["deny", "ask"] {
            assert_eq!(
                ios_simctl_tokens("location", mode).expect("known"),
                vec!["location", "location-always"],
                "{mode} SHALL cover background location too"
            );
        }
        assert!(
            ios_simctl_tokens("notifications", "allow").is_err(),
            "not a simctl service"
        );
    }

    #[tokio::test]
    async fn permissions_on_a_physical_iphone_fail_with_a_hint() {
        let driver = IosDriver::new("REAL-UDID".into(), "app".into(), 0, true);
        for (permission, mode) in [("camera", "allow"), ("notifications", "ask")] {
            let err = driver
                .set_permission("app", permission, mode)
                .await
                .expect_err("a physical iPhone SHALL refuse");
            let msg = format!("{err}");
            assert!(msg.contains("simulator-only"), "{msg}");
            assert!(msg.contains("hardware = \"virtual\""), "{msg}");
        }
    }

    #[test]
    fn notifications_values_per_mode() {
        assert_eq!(ios_notifications_value("allow"), "YES");
        assert_eq!(ios_notifications_value("deny"), "NO");
        assert_eq!(ios_notifications_value("ask"), "unset");
    }

    #[test]
    fn system_alert_answer_reads_the_companion_reply() {
        use crate::SystemAlertAnswer as A;
        let read = |r: &str| system_alert_answer(r, "dismissed").expect("valid JSON");
        assert_eq!(
            read(r#"{"dismissed":true,"button":"Don’t Allow"}"#),
            A::Tapped("Don’t Allow".into())
        );
        assert_eq!(read(r#"{"dismissed":false}"#), A::NoAlert);
        assert_eq!(
            read(r#"{"dismissed":false,"buttons":["Keep","Discard"]}"#),
            A::Unknown(vec!["Keep".into(), "Discard".into()])
        );
        assert_eq!(
            read(r#"{"dismissed":false,"buttons":[]}"#),
            A::Unknown(vec![]),
            "an alert still animating SHALL not read as no alert"
        );
        assert_eq!(read(r#"{"accepted":true}"#), A::NoAlert, "key SHALL match");
    }

    #[test]
    fn launchctl_shows_whether_the_app_runs() {
        let listing = "PID\tStatus\tLabel\n15918\t0\tUIKitApplication:fail.golem.test[c13c][rb-legacy]\n-\t1\tUIKitApplication:crashed.app[aa01][rb-legacy]\n";
        assert!(launchctl_runs(listing, "fail.golem.test"));
        assert!(
            !launchctl_runs(listing, "crashed.app"),
            "an exited app has no pid"
        );
        assert!(
            !launchctl_runs(listing, "fail.golem"),
            "a prefix SHALL not match"
        );
    }
    use golem_element::Bounds;

    #[test]
    fn wipe_data_container_keeps_the_plist_and_leaves_the_fresh_install_folders_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(root.join(CONTAINER_METADATA_PLIST), b"meta").expect("plist");
        std::fs::create_dir_all(root.join("Documents/db")).expect("docs");
        std::fs::write(root.join("Documents/db/store.sqlite"), b"x").expect("file");
        std::fs::create_dir_all(root.join("Library/Caches/WebKit")).expect("cache");
        std::fs::create_dir_all(root.join("Library/Preferences")).expect("prefs dir");
        std::fs::write(root.join("Library/Preferences/com.example.app.plist"), b"p")
            .expect("prefs");
        std::fs::create_dir_all(root.join("Library/SplashBoard")).expect("splash");
        std::fs::write(root.join("stray.txt"), b"s").expect("stray");
        // tmp/ and SystemData/ already missing, as after an earlier clear.

        wipe_data_container(root).expect("wipe");

        let mut found: Vec<String> = Vec::new();
        for entry in walk(root) {
            found.push(
                entry
                    .strip_prefix(root)
                    .expect("under root")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        found.sort();
        let mut want: Vec<String> = FRESH_CONTAINER_DIRS.iter().map(|d| d.to_string()).collect();
        want.push(CONTAINER_METADATA_PLIST.to_string());
        want.sort();
        assert_eq!(
            found, want,
            "only the plist and the empty fresh-install folders SHALL remain"
        );
        assert_eq!(
            std::fs::read(root.join(CONTAINER_METADATA_PLIST)).expect("plist kept"),
            b"meta"
        );
    }

    fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir).expect("read_dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                out.extend(walk(&path));
            }
            out.push(path);
        }
        out
    }

    #[test]
    fn info_plist_url_schemes_lists_every_registered_scheme() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.app</string>
  <key>CFBundleURLTypes</key>
  <array>
    <dict><key>CFBundleURLSchemes</key><array><string>com.example.app</string></array></dict>
    <dict><key>CFBundleURLName</key><string>dev</string>
          <key>CFBundleURLSchemes</key><array><string>exp+example-app</string></array></dict>
  </array>
</dict></plist>"#;
        let value = plist::Value::from_reader_xml(xml.as_bytes()).expect("plist");
        assert_eq!(
            info_plist_url_schemes(&value),
            vec!["com.example.app".to_string(), "exp+example-app".to_string()]
        );
    }

    #[test]
    fn ios_dev_client_scheme_needs_the_dev_launcher() {
        let schemes = vec!["com.example.app".to_string(), "exp+example-app".to_string()];
        assert_eq!(
            ios_dev_client_scheme(&schemes, true).as_deref(),
            Some("exp+example-app")
        );
        assert_eq!(
            ios_dev_client_scheme(&schemes, false),
            None,
            "a Release build registers the scheme but has no launcher"
        );
        assert_eq!(ios_dev_client_scheme(&schemes[..1], true), None);
    }

    #[test]
    fn info_plist_url_schemes_is_empty_without_url_types() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>CFBundleIdentifier</key><string>com.example.app</string></dict></plist>"#;
        let value = plist::Value::from_reader_xml(xml.as_bytes()).expect("plist");
        assert!(info_plist_url_schemes(&value).is_empty());
    }

    // -----------------------------------------------------------------------
    // 0. Physical-device refusals name the action and point somewhere useful
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn clear_app_data_refuses_on_a_physical_device() {
        // Port 0 is never dialled: the guard fires before any companion or
        // simctl call, which is the point — the user gets golem's wording.
        let driver = IosDriver::new(
            "PHYS-UDID".to_string(),
            "com.example.app".to_string(),
            0,
            true,
        );

        let err = driver
            .clear_app_data("com.example.app")
            .await
            .expect_err("clear_data SHALL refuse on physical iOS");
        let msg = err.to_string();

        assert!(
            msg.contains("PHYS-UDID"),
            "error SHALL name the device: {msg}"
        );
        assert!(
            msg.contains("docs/actions-reference.md"),
            "error SHALL point at the documented limitation: {msg}"
        );
    }

    // The device controls are simctl-backed like clear_data, so they refuse
    // the same way. Driven as a table: the interesting part is that each
    // message names its own action, not that three near-identical tests exist.
    //
    // Port 0 again: the guards fire before any companion or simctl call.
    // auto_cleanup drives set_dark_mode and set_location after every flow, so
    // on physical iOS these run once per flow and must not reach for I/O.
    #[tokio::test]
    async fn sim_only_device_controls_refuse_on_a_physical_device() {
        let driver = IosDriver::new(
            "PHYS-UDID".to_string(),
            "com.example.app".to_string(),
            0,
            true,
        );

        let results = [
            ("set_dark_mode", driver.set_dark_mode(true).await),
            (
                "set_location",
                driver.set_location(37.7749, -122.4194).await,
            ),
            ("add_media", driver.add_media("/tmp/photo.jpg").await),
        ];

        for (action, result) in results {
            let Err(err) = result else {
                panic!("`{action}` SHALL refuse on physical iOS");
            };
            let msg = err.to_string();

            assert!(
                msg.contains(action),
                "error SHALL name the action `{action}`: {msg}"
            );
            assert!(
                msg.contains("PHYS-UDID"),
                "`{action}` error SHALL name the device: {msg}"
            );
            assert!(
                msg.contains("docs/actions-reference.md"),
                "`{action}` error SHALL point at the documented limitation: {msg}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // 1. Parse hierarchy JSON into Element tree
    // -----------------------------------------------------------------------
    #[test]
    fn parse_hierarchy_basic() {
        let json = r#"{
            "element_type": "View",
            "text": null,
            "id": "root",
            "placeholder": null,
            "enabled": true,
            "checked": false,
            "clickable": false,
            "focused": false,
            "bounds": { "x": 0, "y": 0, "width": 390, "height": 844 },
            "children": [
                {
                    "element_type": "Button",
                    "text": "Login",
                    "id": "login_btn",
                    "placeholder": null,
                    "enabled": true,
                    "checked": false,
                    "clickable": true,
                    "focused": false,
                    "bounds": { "x": 100, "y": 400, "width": 190, "height": 44 },
                    "children": []
                }
            ]
        }"#;

        let element = parse_hierarchy(json).expect("should parse");
        assert_eq!(element.0.element_type, "View");
        assert_eq!(element.0.accessibility_id.as_deref(), Some("root"));
        assert_eq!(element.0.children.len(), 1);

        let btn = &element.0.children[0];
        assert_eq!(btn.element_type, "Button");
        assert_eq!(btn.text.as_deref(), Some("Login"));
        assert_eq!(btn.accessibility_id.as_deref(), Some("login_btn"));
        assert!(btn.clickable);
        assert_eq!(btn.bounds, Bounds::new(100, 400, 190, 44));
    }

    /// A common app shape: a native header and tab bar around a
    /// WebView whose accessibility children run down the whole page.
    fn embedded_webview_screen() -> Element {
        fn node(
            ty: &str,
            text: &str,
            b: [i32; 4],
            children: Vec<serde_json::Value>,
        ) -> serde_json::Value {
            let bounds = serde_json::json!({ "x": b[0], "y": b[1], "width": b[2], "height": b[3] });
            serde_json::json!({
                "element_type": ty, "text": text, "enabled": true, "checked": false,
                "clickable": true, "focused": false, "bounds": bounds,
                "visible_bounds": bounds, "children": children,
            })
        }
        let page = vec![
            node("text", "heading", [16, 460, 370, 71], vec![]),
            node("button", "card", [33, 694, 160, 119], vec![]),
            node("image", "logo", [185, 852, 32, 33], vec![]),
            node("image", "footer", [185, 8118, 32, 33], vec![]),
        ];
        let inner = node("web_view", "", [0, 116, 402, 675], page);
        let tree = node(
            "window",
            "",
            [0, 0, 402, 874],
            vec![
                node("text", "header", [0, 60, 402, 40], vec![]),
                node("web_view", "", [0, 116, 402, 675], vec![inner]),
                node("button", "tab", [0, 791, 134, 48], vec![]),
            ],
        );
        let mut root = parse_hierarchy(&tree.to_string()).expect("parse").0;
        clip_to_webviews(&mut root, None);
        root
    }

    #[test]
    fn webview_content_past_the_webview_edge_is_not_on_screen() {
        let root = embedded_webview_screen();
        let visible =
            golem_element::filter_viewport(&root, &golem_element::Viewport::from_root(&root));
        let on_screen = |text: &str| {
            visible
                .children
                .iter()
                .find(|e| e.text.as_deref() == Some(text))
                .map(|e| *e.effective_bounds())
        };
        assert_eq!(on_screen("heading"), Some(Bounds::new(16, 460, 370, 71)));
        assert_eq!(
            on_screen("card"),
            Some(Bounds::new(33, 694, 160, 97)),
            "a card straddling the WebView's bottom edge SHALL be cut at it"
        );
        assert_eq!(on_screen("logo"), None, "under the native tab bar");
        assert_eq!(on_screen("footer"), None, "far down the page");
        assert!(on_screen("header").is_some() && on_screen("tab").is_some());
    }

    #[test]
    fn web_content_read_without_its_dom_is_never_focused() {
        fn focus_all(e: &mut Element) {
            e.focused = true;
            e.children.iter_mut().for_each(focus_all);
        }
        fn focused(e: &Element, out: &mut Vec<String>) {
            if e.focused {
                out.push(e.text.clone().unwrap_or_default());
            }
            e.children.iter().for_each(|c| focused(c, out));
        }
        let mut root = embedded_webview_screen();
        let page = &mut root.children[1].children[0].children;
        let mut field = page[0].clone();
        field.element_type = "text_field".into();
        field.text = Some("search".into());
        page.push(field);
        focus_all(&mut root);
        clear_webview_focus(&mut root, false);
        let mut still = Vec::new();
        focused(&root, &mut still);
        assert_eq!(
            still,
            vec!["", "header", "search", "tab"],
            "native nodes and web text fields SHALL keep their focus"
        );
    }

    // -----------------------------------------------------------------------
    // 2. Parse empty hierarchy (leaf element with no children)
    // -----------------------------------------------------------------------
    #[test]
    fn parse_hierarchy_empty_children() {
        let json = r#"{
            "element_type": "View",
            "text": null,
            "id": null,
            "placeholder": null,
            "enabled": true,
            "checked": false,
            "clickable": false,
            "focused": false,
            "bounds": { "x": 0, "y": 0, "width": 375, "height": 812 }
        }"#;

        let element = parse_hierarchy(json).expect("should parse");
        assert_eq!(element.0.element_type, "View");
        assert!(element.0.children.is_empty());
    }

    // -----------------------------------------------------------------------
    // 3. Parse hierarchy with nested children
    // -----------------------------------------------------------------------
    #[test]
    fn parse_hierarchy_deeply_nested() {
        let json = r#"{
            "element_type": "Window",
            "text": null,
            "id": null,
            "placeholder": null,
            "enabled": true,
            "checked": false,
            "clickable": false,
            "focused": false,
            "bounds": { "x": 0, "y": 0, "width": 390, "height": 844 },
            "children": [{
                "element_type": "View",
                "text": null,
                "id": "container",
                "placeholder": null,
                "enabled": true,
                "checked": false,
                "clickable": false,
                "focused": false,
                "bounds": { "x": 0, "y": 44, "width": 390, "height": 800 },
                "children": [{
                    "element_type": "Label",
                    "text": "Hello",
                    "id": null,
                    "placeholder": null,
                    "enabled": true,
                    "checked": false,
                    "clickable": false,
                    "focused": false,
                    "bounds": { "x": 20, "y": 100, "width": 350, "height": 24 },
                    "children": []
                }]
            }]
        }"#;

        let element = parse_hierarchy(json).expect("should parse");
        assert_eq!(element.0.element_type, "Window");
        assert_eq!(element.0.children.len(), 1);
        assert_eq!(element.0.children[0].element_type, "View");
        assert_eq!(element.0.children[0].children.len(), 1);
        assert_eq!(element.0.children[0].children[0].element_type, "Label");
        assert_eq!(
            element.0.children[0].children[0].text.as_deref(),
            Some("Hello")
        );
    }

    // -----------------------------------------------------------------------
    // 4. Parse screenshot response (bytes)
    // -----------------------------------------------------------------------
    #[test]
    fn screenshot_result_from_bytes() {
        let png_bytes: Vec<u8> = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        let result = ScreenshotResult {
            path: String::new(),
            data: png_bytes.clone(),
        };
        assert_eq!(result.data, png_bytes);
        assert!(result.path.is_empty());
    }

    // -----------------------------------------------------------------------
    // 5. Tap request serialization
    // -----------------------------------------------------------------------
    #[test]
    fn tap_request_serialization() {
        let body = build_tap_body(150, 300).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("parse");
        assert_eq!(parsed["x"], 150);
        assert_eq!(parsed["y"], 300);
    }

    // -----------------------------------------------------------------------
    // 6. Type text request serialization
    // -----------------------------------------------------------------------
    #[test]
    fn type_text_request_serialization() {
        let body = build_type_body("hello world").expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("parse");
        assert_eq!(parsed["text"], "hello world");
    }

    #[test]
    fn type_text_request_with_special_chars() {
        let body = build_type_body("line1\nline2\ttab").expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("parse");
        assert_eq!(parsed["text"], "line1\nline2\ttab");
    }

    // -----------------------------------------------------------------------
    // 7. Swipe body serialization
    // -----------------------------------------------------------------------
    #[test]
    fn swipe_body_serialization() {
        let body = build_swipe_body(10, 20, 30, 40, 500).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("parse");
        assert_eq!(parsed["from_x"], 10);
        assert_eq!(parsed["from_y"], 20);
        assert_eq!(parsed["to_x"], 30);
        assert_eq!(parsed["to_y"], 40);
        assert_eq!(parsed["duration_ms"], 500);
    }

    // -----------------------------------------------------------------------
    // 8. Long press request serialization
    // -----------------------------------------------------------------------
    #[test]
    fn long_press_request_serialization() {
        let body = build_long_press_body(200, 400, 1500).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("parse");
        assert_eq!(parsed["x"], 200);
        assert_eq!(parsed["y"], 400);
        assert_eq!(parsed["duration_ms"], 1500);
    }

    // -----------------------------------------------------------------------
    // 9. IosDriver new() sets correct base URL
    // -----------------------------------------------------------------------
    #[test]
    fn ios_driver_new_sets_base_url() {
        let driver = IosDriver::new(
            "ABCD-1234".to_string(),
            "com.example.app".to_string(),
            8222,
            false,
        );
        assert_eq!(driver.base_url(), "http://localhost:8222");
        assert_eq!(driver.device_id(), "ABCD-1234");
        assert_eq!(driver.bundle_id(), "com.example.app");
    }

    #[test]
    fn ios_driver_new_custom_port() {
        let driver = IosDriver::new(
            "device-99".to_string(),
            "com.example.test.bundle".to_string(),
            9999,
            true,
        );
        assert_eq!(driver.base_url(), "http://localhost:9999");
    }

    #[test]
    fn hierarchy_reads_the_last_launched_app_unless_pinned() {
        let driver = || IosDriver::new("D".into(), "com.example.app".into(), 8222, false);
        assert_eq!(driver().hierarchy_path(), "/hierarchy");
        assert_eq!(
            driver().reading_bundle().hierarchy_path(),
            "/hierarchy?bundle_id=com.example.app"
        );
        let unnamed = IosDriver::new("D".into(), String::new(), 8222, false).reading_bundle();
        assert_eq!(unnamed.hierarchy_path(), "/hierarchy");
    }

    // reconnect swaps the base URL in place (mid-flow companion restart on a
    // new port) — the driver object stays the same, only its port changes.
    #[test]
    fn reconnect_updates_base_url_in_place() {
        use crate::PlatformDriver;
        let driver = IosDriver::new(
            "ABCD-1234".to_string(),
            "com.example.app".to_string(),
            8222,
            false,
        );
        assert_eq!(driver.base_url(), "http://localhost:8222");
        PlatformDriver::reconnect(&driver, 8299);
        assert_eq!(
            driver.base_url(),
            "http://localhost:8299",
            "reconnect SHALL point the client at the new companion port"
        );
    }

    // -----------------------------------------------------------------------
    // Additional: backspace request serialization
    // -----------------------------------------------------------------------
    #[test]
    fn backspace_request_serialization() {
        let body = build_backspace_body(5).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("parse");
        assert_eq!(parsed["count"], 5);
    }

    // -----------------------------------------------------------------------
    // ios_simctl_tokens — (permission, mode) → simctl privacy services
    // -----------------------------------------------------------------------
    #[test]
    fn token_known_permissions_match_simctl_tokens() {
        // simctl `privacy` accepts these exact strings as service tokens.
        for (permission, expected) in [
            ("camera", "camera"),
            ("microphone", "microphone"),
            ("contacts", "contacts"),
            ("calendar", "calendar"),
            ("photos", "photos"),
        ] {
            assert_eq!(
                ios_simctl_tokens(permission, "allow").expect("known permission"),
                vec![expected],
                "iOS {permission:?} SHALL map to simctl token {expected:?}",
            );
        }
    }

    #[test]
    fn token_location_folds_mode_into_token() {
        assert_eq!(
            ios_simctl_tokens("location", "allow").expect("location allow"),
            vec!["location"]
        );
    }

    #[test]
    fn token_unknown_permission_errors_loudly() {
        let err = ios_simctl_tokens("locaiton", "allow").expect_err("unknown SHALL error");
        let msg = format!("{err}");
        assert!(
            msg.contains("locaiton"),
            "should echo the bad key, got: {msg}"
        );
        assert!(msg.contains("Known"), "should list known set, got: {msg}");
    }

    #[test]
    fn token_rejects_removed_and_dropped_keys() {
        // location-always is no longer a key (use location=always).
        assert!(ios_simctl_tokens("location-always", "allow").is_err());
        assert!(ios_simctl_tokens("location-when-in-use", "inuse").is_err());
        assert!(ios_simctl_tokens("photo-library", "allow").is_err());
    }

    #[test]
    fn token_is_case_sensitive_and_untrimmed() {
        assert!(ios_simctl_tokens("Camera", "allow").is_err());
        assert!(ios_simctl_tokens("CAMERA", "allow").is_err());
        assert!(ios_simctl_tokens(" camera", "allow").is_err());
        assert!(ios_simctl_tokens("camera ", "allow").is_err());
        assert!(ios_simctl_tokens("", "allow").is_err());
    }

    // 5. Post-stop grace SHALL be a real, bounded teardown window: nonzero
    //    (a zero grace would race the WKWebView release and reintroduce the
    //    half-initialised WebView bug the sleep guards against) yet short
    //    enough to keep stop+launch cycles cheap. Asserting the property
    //    rather than restating the literal keeps the invariant meaningful.
    #[test]
    fn ios_post_stop_grace_is_a_bounded_nonzero_window() {
        // 5a. Nonzero — the sleep must actually yield teardown time.
        assert!(
            IOS_POST_STOP_GRACE > std::time::Duration::ZERO,
            "post-stop grace SHALL be nonzero so simctl teardown can complete \
             before the next launch (got {IOS_POST_STOP_GRACE:?})",
        );
        // 5b. Bounded — a grace this large would make stop+launch cycles
        //     needlessly slow; the documented window is sub-second.
        assert!(
            IOS_POST_STOP_GRACE < std::time::Duration::from_secs(1),
            "post-stop grace SHALL stay under 1s to keep stop+launch cycles \
             cheap (got {IOS_POST_STOP_GRACE:?})",
        );
    }

    // -----------------------------------------------------------------------
    // build_apns_payload — APNS JSON envelope for `simctl push`
    // -----------------------------------------------------------------------

    // 1. Without a custom payload, only the `aps.alert` envelope is built,
    //    and the result SHALL be valid JSON carrying title + body.
    #[test]
    fn apns_payload_without_custom_is_alert_only() {
        let s = build_apns_payload("Hi", "Body text", None).expect("payload");
        let parsed: serde_json::Value =
            serde_json::from_str(&s).expect("payload SHALL be valid JSON");
        assert_eq!(parsed["aps"]["alert"]["title"], "Hi");
        assert_eq!(parsed["aps"]["alert"]["body"], "Body text");
        assert!(
            parsed.get("custom").is_none(),
            "no `custom` key SHALL be present without a payload, got: {s}",
        );
    }

    // 2. With a custom payload, the caller JSON goes under `custom`
    //    alongside the alert envelope, whatever its JSON type.
    #[test]
    fn apns_payload_with_custom_puts_it_under_custom() {
        let s = build_apns_payload("T", "B", Some(r#"{"k":42}"#)).expect("payload");
        let parsed: serde_json::Value =
            serde_json::from_str(&s).expect("payload SHALL be valid JSON");
        assert_eq!(parsed["aps"]["alert"]["title"], "T");
        assert_eq!(parsed["aps"]["alert"]["body"], "B");
        assert_eq!(parsed["custom"]["k"], 42, "got: {s}");
        let s = build_apns_payload("T", "B", Some("[1,2,3]")).expect("payload");
        let parsed: serde_json::Value = serde_json::from_str(&s).expect("valid JSON");
        assert_eq!(parsed["custom"], serde_json::json!([1, 2, 3]));
    }

    // 3. Quotes, backslashes and line breaks in title and body SHALL come
    //    through as the same text.
    #[test]
    fn apns_payload_escapes_title_and_body() {
        let title = "Say \"hi\" \\o/";
        let body = "line one\nline \"two\"";
        let s = build_apns_payload(title, body, None).expect("payload");
        let parsed: serde_json::Value =
            serde_json::from_str(&s).expect("payload SHALL be valid JSON");
        assert_eq!(parsed["aps"]["alert"]["title"], title);
        assert_eq!(parsed["aps"]["alert"]["body"], body);
    }

    // 4. A custom payload that is not JSON SHALL fail with its text, not
    //    produce a file simctl rejects.
    #[test]
    fn apns_payload_refuses_a_custom_payload_that_is_not_json() {
        let err = build_apns_payload("T", "B", Some("{k: 1}")).expect_err("not JSON");
        assert!(err.to_string().contains("{k: 1}"), "{err}");
    }

    // -----------------------------------------------------------------------
    // js_string — a double-quoted JS string literal
    // -----------------------------------------------------------------------

    #[test]
    fn js_string_quotes_and_escapes_the_body() {
        assert_eq!(js_string("hello world"), r#""hello world""#);
        assert_eq!(js_string("say \"hi\""), r#""say \"hi\"""#);
        assert_eq!(js_string("a\\b\nc"), r#""a\\b\nc""#);
    }

    // -----------------------------------------------------------------------
    // validate_recording_name — reject shell-special chars
    // -----------------------------------------------------------------------

    // 1. A clean alphanumeric/dash/underscore name SHALL be accepted.
    #[test]
    fn validate_recording_name_accepts_clean_name() {
        validate_recording_name("flow_tap-01").expect("clean recording name SHALL be accepted");
    }

    // 2. Each shell-special character SHALL be rejected, and the error SHALL
    //    echo the offending name (debug-quoted).
    #[test]
    fn validate_recording_name_rejects_each_special_char() {
        for bad in ["a'b", "a\"b", "a$b", "a`b", "a/b"] {
            let err =
                validate_recording_name(bad).expect_err("shell-special char SHALL be rejected");
            let msg = format!("{err}");
            assert!(
                msg.contains("invalid recording name"),
                "error SHALL name the failure for {bad:?}, got: {msg}",
            );
        }
    }

    // 3. An empty name has no special chars and SHALL be accepted (the
    //    validation only screens for shell-special characters).
    #[test]
    fn validate_recording_name_accepts_empty() {
        validate_recording_name("").expect("empty name has no special chars");
    }

    // -----------------------------------------------------------------------
    // safe_area_top_from_wrapper — i64 -> i32 with default 0
    // -----------------------------------------------------------------------

    // 1. A present integer SHALL be read and narrowed to i32.
    #[test]
    fn safe_area_top_reads_integer() {
        let w = serde_json::json!({ "safe_area_top": 47 });
        assert_eq!(safe_area_top_from_wrapper(&w), 47);
    }

    // 2. A missing key SHALL default to 0.
    #[test]
    fn safe_area_top_missing_defaults_zero() {
        let w = serde_json::json!({ "other": 1 });
        assert_eq!(safe_area_top_from_wrapper(&w), 0);
    }

    // 3. A non-integer value (e.g. a float or string) SHALL default to 0
    //    rather than coercing — `as_i64` returns None for those.
    #[test]
    fn safe_area_top_non_integer_defaults_zero() {
        let w_float = serde_json::json!({ "safe_area_top": 12.5 });
        assert_eq!(safe_area_top_from_wrapper(&w_float), 0);
        let w_str = serde_json::json!({ "safe_area_top": "10" });
        assert_eq!(safe_area_top_from_wrapper(&w_str), 0);
    }

    // -----------------------------------------------------------------------
    // build_enriched_hierarchy — wrap tree + copy device-context keys
    // -----------------------------------------------------------------------

    // 1. The raw tree SHALL be nested under `tree`, and present device-context
    //    keys SHALL be copied from the original wrapper.
    #[test]
    fn build_enriched_hierarchy_copies_context_keys() {
        let original = serde_json::json!({
            "tree": [],
            "keyboard_height": 300,
            "safe_area_top": 47,
            "safe_area_bottom": 34,
            "device_model": "iPhone17,1",
            "extraneous": "ignored",
        });
        let raw = serde_json::json!({ "element_type": "View" });
        let s = build_enriched_hierarchy(&original, &raw, 62).expect("serialization SHALL succeed");
        let parsed: serde_json::Value =
            serde_json::from_str(&s).expect("result SHALL be valid JSON");
        assert_eq!(parsed["tree"]["element_type"], "View");
        assert_eq!(parsed["keyboard_height"], 300);
        assert_eq!(parsed["safe_area_top"], 47);
        assert_eq!(parsed["safe_area_bottom"], 34);
        assert_eq!(parsed["device_model"], "iPhone17,1");
        assert_eq!(
            parsed["css_safe_area_top"], 62,
            "a non-zero css safe-area SHALL be recorded as a diagnostic"
        );
        assert!(
            parsed.get("extraneous").is_none(),
            "only the whitelisted device-context keys SHALL be copied, got: {s}",
        );
    }

    // 2. Missing context keys SHALL simply be absent — no defaults injected.
    #[test]
    fn build_enriched_hierarchy_omits_missing_keys() {
        let original = serde_json::json!({ "tree": [] });
        let raw = serde_json::json!({ "element_type": "Window" });
        let s = build_enriched_hierarchy(&original, &raw, 0).expect("serialization SHALL succeed");
        let parsed: serde_json::Value =
            serde_json::from_str(&s).expect("result SHALL be valid JSON");
        assert_eq!(parsed["tree"]["element_type"], "Window");
        assert!(parsed.get("keyboard_height").is_none());
        assert!(parsed.get("safe_area_top").is_none());
        assert!(
            parsed.get("css_safe_area_top").is_none(),
            "a zero css safe-area SHALL be omitted so parse leaves the default"
        );
    }

    // 3. A non-object `original` (e.g. the default Null from a parse failure)
    //    SHALL still produce a valid `{"tree": ...}` wrapper with no context.
    #[test]
    fn build_enriched_hierarchy_non_object_original() {
        let original = serde_json::Value::Null;
        let raw = serde_json::json!([{ "element_type": "Leaf" }]);
        let s = build_enriched_hierarchy(&original, &raw, 0).expect("serialization SHALL succeed");
        let parsed: serde_json::Value =
            serde_json::from_str(&s).expect("result SHALL be valid JSON");
        assert_eq!(parsed["tree"][0]["element_type"], "Leaf");
        assert!(parsed.get("safe_area_top").is_none());
    }

    #[test]
    fn safe_container_path_accepts_real_data_container() {
        assert!(is_safe_container_path(
            "/Users/x/Library/Developer/CoreSimulator/Devices/ABC-123/data/Containers/Data/Application/DEF-456"
        ));
    }

    #[test]
    fn safe_container_path_rejects_dangerous_paths() {
        // Empty / relative / root / non-container paths must never be cleared.
        assert!(!is_safe_container_path(""));
        assert!(!is_safe_container_path("/"));
        assert!(!is_safe_container_path(
            "data/Containers/Data/Application/X"
        )); // relative
        assert!(!is_safe_container_path("/Users/x/project")); // no simulator markers
                                                              // A bundle (app) container is absolute + under CoreSimulator but is NOT
                                                              // the data container — clearing it would delete the installed app.
        assert!(!is_safe_container_path(
            "/Users/x/Library/Developer/CoreSimulator/Devices/ABC/data/Containers/Bundle/Application/DEF"
        ));
    }

    #[test]
    fn a_browser_sheets_page_starts_below_its_own_top_bar() {
        let node = |ty: &str, id: &str, y: i64, h: i64, children: serde_json::Value| {
            serde_json::json!({"element_type": ty, "id": id, "children": children,
                "bounds": {"x": 0, "y": y, "width": 402, "height": h}})
        };
        let sheet = serde_json::json!([node(
            "window",
            "",
            0,
            874,
            serde_json::json!([
                node("other", "TopBrowserBar", 72, 70, serde_json::json!([])),
                node("web_view", "", 72, 802, serde_json::json!([])),
            ])
        )]);
        assert_eq!(sheet_page_inset(&sheet), Some(70));

        let no_bar = serde_json::json!([node(
            "window",
            "",
            0,
            874,
            serde_json::json!([node("web_view", "", 72, 802, serde_json::json!([])),])
        )]);
        assert_eq!(
            sheet_page_inset(&no_bar),
            None,
            "SHALL fall back to the safe area"
        );
    }

    #[test]
    fn safaris_dialog_is_lifted_out_of_the_web_view_as_an_alert() {
        let node = |ty: &str, id: &str, children: serde_json::Value| {
            serde_json::json!({"element_type": ty, "id": id, "children": children,
                "bounds": {"x": 0, "y": 0, "width": 402, "height": 874}})
        };
        let mut raw = serde_json::json!([node(
            "window",
            "",
            serde_json::json!([node(
                "web_view",
                "WebView",
                serde_json::json!([
                    node("other", "page", serde_json::json!([])),
                    node(
                        "other",
                        "SFDialogView",
                        serde_json::json!([node("button", "", serde_json::json!([]))])
                    ),
                ])
            ),])
        )]);
        let dialogs = lift_browser_dialogs(&mut raw);
        assert_eq!(dialogs.len(), 1);
        assert_eq!(dialogs[0]["element_type"], "alert");
        assert_eq!(
            raw[0]["children"][0]["children"].as_array().map(Vec::len),
            Some(1),
            "the dialog SHALL leave the web view"
        );
        put_on_top(&mut raw, dialogs);
        assert_eq!(raw[0]["children"][1]["id"], "SFDialogView");

        let mut app = serde_json::json!([node(
            "window",
            "",
            serde_json::json!([node("other", "SFDialogView", serde_json::json!([])),])
        )]);
        assert!(
            lift_browser_dialogs(&mut app).is_empty(),
            "a view outside a web view SHALL stay where it is"
        );
    }

    #[test]
    fn a_browsers_held_pages_are_counted_not_named() {
        let selection = crate::webkit::PageSelection {
            choice: crate::webkit::PageChoice::None,
            held: vec!["https://example.com/inbox".into()],
            unread: vec![],
        };
        let app = selection_note(&selection, true).expect("note");
        assert!(app.contains("https://example.com/inbox"), "{app}");
        let browser = selection_note(&selection, false).expect("note");
        assert!(!browser.contains("example.com"), "{browser}");
        assert!(browser.starts_with("1 WebView page(s)"), "{browser}");
    }

    #[test]
    fn a_page_that_failed_to_answer_is_not_blamed_on_another_inspector() {
        let selection = crate::webkit::PageSelection {
            choice: crate::webkit::PageChoice::None,
            held: vec![],
            unread: vec![crate::webkit::UnreadPage {
                url: "https://example.com/inbox".into(),
                reason: "no Runtime here".into(),
            }],
        };
        let app = selection_note(&selection, true).expect("note");
        assert!(app.contains("https://example.com/inbox"), "{app}");
        assert!(app.contains("no Runtime here"), "{app}");
        assert!(!app.contains("another inspector"), "{app}");
        let browser = selection_note(&selection, false).expect("note");
        assert!(!browser.contains("example.com"), "{browser}");
    }
}
