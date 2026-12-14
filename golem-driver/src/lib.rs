//! Platform driver layer: the [`PlatformDriver`] trait and its
//! implementations translate golem's platform-agnostic actions (tap, type,
//! swipe, launch, screenshot, …) into HTTP calls against the on-device
//! companion agent, on both iOS ([`ios::IosDriver`]) and Android
//! ([`android::AndroidDriver`]).
//!
//! `golem-runner` drives flows purely against `dyn PlatformDriver`, so it
//! never needs to know which platform it's talking to. [`common`] holds the
//! shared companion-HTTP plumbing (`common::CompanionClient`) and hierarchy
//! response-parsing helpers used by both drivers; [`cdp`] and [`webkit`] add
//! WebView DOM enrichment over the Chrome DevTools Protocol (Android) and
//! the WebKit Inspector Protocol (iOS); [`ime`] manages golem's companion
//! Unicode input method (Android); [`commands`] builds host-side
//! `adb`/`simctl` command lines; and [`ios_display`] maps iOS device models
//! to their notch/corner geometry. [`MockPlatformDriver`] ([`mock`])
//! and the debug-only [`stub`] driver stand in for a real device in unit
//! and integration tests.
pub mod android;
pub mod cdp;
pub mod commands;
pub mod common;
pub mod ime;
pub mod ios;
pub mod logs;

/// Device-free stub driver for in-process integration tests. Only built in
/// dev/test binaries — never shipped in a release build — so the hidden
/// `--stub` path and this driver cannot be reached by end users.
#[cfg(debug_assertions)]
pub mod stub;

pub mod ios_display;
pub mod mock;
pub mod webkit;

pub use common::CompanionHealth;
pub use mock::MockPlatformDriver;

/// The device's browser on iOS, which a flow names `browser`.
pub const IOS_BROWSER: &str = "com.apple.mobilesafari";
/// The device's browser on Android, which a flow names `browser`.
pub const ANDROID_BROWSER: &str = "com.android.chrome";

/// What `accept_system_alert` / `dismiss_system_alert` did with an OS-owned
/// alert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemAlertAnswer {
    /// It tapped the alert's button with this label.
    Tapped(String),
    /// No system alert is up.
    NoAlert,
    /// A system alert is up, but none of its buttons is one golem knows for
    /// this answer. Lists the buttons' labels; empty while the alert is
    /// still animating in or out.
    Unknown(Vec<String>),
}

use async_trait::async_trait;
use golem_element::Element;

/// Direction for swipe and scroll gestures
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

/// A single finger path in a multi-touch gesture.
#[derive(Debug, Clone)]
pub struct GestureFinger {
    pub points: Vec<(i32, i32)>,
    pub duration_ms: u64,
}

/// Result of a screenshot capture
#[derive(Debug, Clone)]
pub struct ScreenshotResult {
    pub path: String,
    pub data: Vec<u8>,
}

/// The scheme prefix an Expo dev client registers: `exp+<slug>`.
const EXPO_DEV_CLIENT_SCHEME_PREFIX: &str = "exp+";

/// The `exp+<slug>` scheme among an app's URL schemes, if it has one.
pub fn expo_dev_client_scheme(schemes: &[String]) -> Option<&str> {
    schemes.iter().map(String::as_str).find(|s| {
        s.starts_with(EXPO_DEV_CLIENT_SCHEME_PREFIX)
            && s.len() > EXPO_DEV_CLIENT_SCHEME_PREFIX.len()
    })
}

/// Trait defining all platform interactions (iOS/Android)
/// Implemented by IosDriver and AndroidDriver, mocked for testing
#[async_trait]
pub trait PlatformDriver: Send + Sync {
    /// Get the full element hierarchy and metadata (keyboard state, etc.)
    async fn get_hierarchy(&self) -> anyhow::Result<(Element, common::HierarchyMeta)>;

    /// Tap at specific screen coordinates
    async fn tap(&self, x: i32, y: i32) -> anyhow::Result<()>;

    /// Long press at coordinates for a duration
    async fn long_press(&self, x: i32, y: i32, duration_ms: u64) -> anyhow::Result<()>;

    /// Type text into the currently focused field.
    ///
    /// The returned `Option<bool>` is the companion's post-mutation
    /// check: `Some(true)` means the field text did NOT change after the
    /// keystrokes (a slow IME may not have propagated the edit yet — the
    /// runner extends its next settle); `Some(false)` means the change
    /// was observed; `None` means no signal (iOS, an older companion, or
    /// the field couldn't be read).
    async fn type_text(&self, text: &str) -> anyhow::Result<Option<bool>>;

    /// Delete characters (backspace). Returns the same post-mutation
    /// check as [`type_text`](Self::type_text).
    async fn backspace(&self, count: u32) -> anyhow::Result<Option<bool>>;

    /// Perform a swipe between specific coordinates
    async fn swipe_coords(
        &self,
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
    ) -> anyhow::Result<()>;

    /// Pinch gesture at coordinates.
    async fn pinch(&self, x: i32, y: i32, scale: f64, velocity: f64) -> anyhow::Result<()>;

    /// Perform a multi-touch gesture (continuous paths, arbitrary multi-touch).
    /// Each finger has its own path of points and duration.
    async fn gesture(&self, fingers: Vec<GestureFinger>) -> anyhow::Result<()>;

    /// Take a screenshot
    async fn screenshot(&self) -> anyhow::Result<ScreenshotResult>;

    /// Hide the on-screen keyboard
    async fn hide_keyboard(&self) -> anyhow::Result<()>;

    /// Launch the app with the given bundle/package ID. Returns an
    /// optional warning string when the launch succeeded but the
    /// platform layer wants the next step to know about a soft race
    /// (e.g. iOS settle-probe timed out, app is foregrounded but DOM
    /// may not be painted yet). Callers should surface the warning
    /// as a `DriverWarning` substep — the launch itself is still ok.
    async fn launch_app(&self, bundle_id: &str) -> anyhow::Result<Option<String>>;

    /// Stop/force-kill the app
    async fn stop_app(&self, bundle_id: &str) -> anyhow::Result<()>;

    /// Wait up to `within` for the companion to take requests again, after
    /// one timed out. `Some(true)` once it does, `Some(false)` if it never
    /// does, `None` when the driver cannot tell.
    async fn wait_until_free(&self, _within: std::time::Duration) -> Option<bool> {
        None
    }

    /// Whether the companion answers its health check. `None` when the
    /// driver has no companion to ask (the stub).
    async fn companion_alive(&self) -> Option<bool> {
        None
    }

    /// Whether the app's process runs. `None` when the driver cannot tell
    /// (a physical iOS device, the stub).
    async fn app_running(&self, _bundle_id: &str) -> anyhow::Result<Option<bool>> {
        Ok(None)
    }

    /// The bundle id of the app in the foreground. `None` when the driver
    /// cannot tell.
    async fn foreground_app(&self) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    /// The `exp+<slug>` scheme of an installed Expo dev client: an app that
    /// registers it and carries the dev launcher. A release build of an app
    /// that depends on `expo-dev-client` registers the scheme too, but has no
    /// launcher. `None` when the app is not a dev client, or the driver cannot
    /// tell (a physical iOS device, the stub).
    async fn dev_client_scheme(&self, _bundle_id: &str) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    /// Clear app data/cache
    async fn clear_app_data(&self, bundle_id: &str) -> anyhow::Result<()>;

    /// Press a hardware button (home, back, volume_up, volume_down)
    async fn press_button(&self, button: &str) -> anyhow::Result<()>;

    /// Set dark mode
    async fn set_dark_mode(&self, enabled: bool) -> anyhow::Result<()>;

    /// Mock GPS location
    async fn set_location(&self, lat: f64, lon: f64) -> anyhow::Result<()>;

    /// Open a URL/deep link
    async fn open_url(&self, url: &str) -> anyhow::Result<()>;

    /// Open `url` in the app `bundle_id`, not whichever app the OS picks for
    /// it, and read that app from now on.
    async fn open_url_in(&self, _url: &str, _bundle_id: &str) -> anyhow::Result<()> {
        anyhow::bail!("opening a URL in a given app is not supported here")
    }

    /// The device's browser, which a flow names `browser`: Safari on iOS,
    /// Chrome on Android.
    fn browser_bundle(&self) -> Option<&'static str> {
        None
    }

    /// Send a push notification
    async fn push_notification(
        &self,
        title: &str,
        body: &str,
        payload: Option<&str>,
    ) -> anyhow::Result<()>;

    /// Add media to device library
    async fn add_media(&self, path: &str) -> anyhow::Result<()>;

    /// Set an app permission to a mode: `allow`/`deny`/`ask` (universal),
    /// `limited` (photos), or `always` (location background). The
    /// `(permission, mode)` pair is pre-validated by the parser/runner. Returns
    /// an optional warning (e.g. a pre-grant that couldn't be fully applied and
    /// will fall back to a runtime prompt) — non-fatal, surfaced as a substep.
    async fn set_permission(
        &self,
        bundle_id: &str,
        permission: &str,
        mode: &str,
    ) -> anyhow::Result<Option<String>>;

    /// Whether setting `permission` kills the companion, so it must be
    /// restarted before the next request. Default: `false`.
    fn permission_restarts_companion(&self, _permission: &str) -> bool {
        false
    }

    /// Start screen recording
    async fn start_recording(&self, name: &str) -> anyhow::Result<()>;

    /// Stop screen recording
    async fn stop_recording(&self) -> anyhow::Result<String>;

    /// Host monotonic instant of the most recent recording's true end — the
    /// on-device stop signal (SIGINT), stamped inside `stop_recording` *before*
    /// the driver's own moov-flush + file-pull latency (which can be ~1s and
    /// would rewind any extracted frame into prior motion). `None` if
    /// unsupported or no recording has run. Anchors a11y/trace frame extraction
    /// to the real video end, robust to variable adb roundtrip on real devices.
    fn last_recording_end(&self) -> Option<std::time::Instant> {
        None
    }

    /// The device log lines of app `bundle_id` since `since`, oldest first.
    /// Reads the host side of the device only, never the companion, so it
    /// works while an action is stuck on a hung app.
    async fn app_logs(
        &self,
        _bundle_id: &str,
        _since: std::time::SystemTime,
    ) -> anyhow::Result<Vec<logs::LogLine>> {
        anyhow::bail!("app logs are not supported on this device")
    }

    /// The packages the device reported as not responding (ANR) since
    /// `since`. Empty where the platform has no such report: iOS kills a
    /// hung app without one.
    async fn anr_packages_since(
        &self,
        _since: std::time::SystemTime,
    ) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Remove adb port forwards (Android-only; no-op on iOS)
    async fn remove_port_forwards(&self) -> anyhow::Result<()>;

    /// Poke a no-op interaction on the test app to give XCTest a chance
    /// to invoke its UI-interruption-monitor handler (iOS only). The
    /// monitor auto-dismisses OS-owned dialogs (deep-link "Open in
    /// <App>?" confirms, permission prompts) without cross-app XCUI
    /// queries — see the roadmap entry on UIInterruptionMonitor for
    /// why we can't query SpringBoard directly. Default: no-op (the
    /// concept is iOS-XCUITest-specific).
    async fn poke_for_system_alert(&self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Directly accept an OS-owned system alert (iOS SpringBoard permission
    /// prompt / deep-link confirm) by tapping the button with the first of
    /// `labels` it has, else its only button.
    /// Deterministic alternative to `poke_for_system_alert`, whose
    /// UI-interruption-monitor fires only at iOS's discretion and misses the
    /// photo prompt often enough to be flaky. Default: `NoAlert`
    /// (iOS-XCUITest-specific; other platforms surface their permission
    /// prompts through the normal hierarchy or pre-grant).
    async fn accept_system_alert(&self, _labels: &[String]) -> anyhow::Result<SystemAlertAnswer> {
        Ok(SystemAlertAnswer::NoAlert)
    }

    /// The negative of `accept_system_alert`: tap the button with the first
    /// of `labels` the alert has. Default: `NoAlert`.
    async fn dismiss_system_alert(&self, _labels: &[String]) -> anyhow::Result<SystemAlertAnswer> {
        Ok(SystemAlertAnswer::NoAlert)
    }

    /// Prepare to type `text` into the next-focused field. Called by the
    /// runner BEFORE the focus tap, so any input-method switch is in
    /// place when the field gains focus. Android uses this to activate
    /// golem's IME, which must precede the focus tap so the field's
    /// input connection binds to it. Default: no-op (iOS `typeText` is
    /// Unicode-capable; mock drivers need nothing).
    async fn prepare_type(&self, _text: &str) -> anyhow::Result<()> {
        Ok(())
    }

    /// Set a per-HTTP-request timeout on the driver's companion client.
    /// Called by the runner before each step so a wedged companion fails
    /// fast at the connection layer rather than burning the outer
    /// `tokio::time::timeout` budget. Default: no-op (mock drivers).
    fn set_request_timeout(&self, _timeout: std::time::Duration) {}

    /// Point the driver's companion client at a companion now listening on
    /// `port`. Called by the step-level recovery path after it restarts a
    /// force-quit companion (which comes back on a *new* port): the driver
    /// object stays the same, only its base URL is swapped. Default: no-op
    /// (mock/stub drivers hold no live socket). Real drivers forward to
    /// `CompanionClient::reconnect`.
    fn reconnect(&self, _port: u16) {}

    /// Wait for the UI to finish rendering after a launch. Polls
    /// `get_hierarchy()` and returns once the tree is non-empty AND
    /// stable across two consecutive polls — i.e. the first interactive
    /// screen has rendered.
    ///
    /// This is the post-launch settle gate. Without it, the first action
    /// after `launch_app` races against the OS finishing the spawn /
    /// the app drawing its first frame / the accessibility tree
    /// populating. See the `Audit existing flake roadmap entries` task
    /// — three e2e flakes (cold-boot iOS Submit timeout, tap_roundtrip
    /// "+", WebView first action) all share this single root cause.
    ///
    /// Settle conditions:
    /// - tree node count ≥ [`AWAIT_FIRST_FRAME_MIN_NODES`] (filters
    ///   out splash screens / pre-render states)
    /// - same count observed across 2 consecutive polls (UI has stopped
    ///   re-rendering)
    ///
    /// Returns `Ok(None)` on settle OR on deadline. Returns `Ok(Some(warning))`
    /// when the gate proceeded at its deadline with a WebView still unhydrated
    /// — a launch warning the caller surfaces instead of a silent stall. Never
    /// fails launch: if the gate is wrong, the downstream action's own timeout
    /// catches genuinely broken cases.
    async fn await_first_frame(&self) -> anyhow::Result<Option<String>> {
        await_first_frame_default(self).await
    }
}

/// Minimum node count to consider a tree to represent a real first screen.
/// Set above the typical splash / status-bar-only state — empirical
/// observation on iOS sims shows pre-render snapshots in the 5-15 range
/// (status bar, navigation chrome, transition overlays). Real first
/// screens land at 30-100+ nodes. 20 is a conservative cut.
pub const AWAIT_FIRST_FRAME_MIN_NODES: usize = 20;

/// Poll interval for the settle gate. 200ms balances responsiveness
/// (settle in 400ms typical) against companion load (5 polls/sec).
pub const AWAIT_FIRST_FRAME_POLL_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(200);

/// Hard deadline for native screens. Beyond this we proceed anyway — the
/// downstream action's own timeout will catch genuinely broken UI states.
pub const AWAIT_FIRST_FRAME_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// Extended deadline used once a WebView node is detected. The native
/// accessibility tree settles long before the webview DOM hydrates (CDP /
/// WebKit Inspector enrichment), so a webview-bearing launch is given more
/// budget to render its first page before the gate gives up. A page that
/// never hydrates within this window proceeds with a launch warning.
///
/// Kept under the runner's launch budget (5 × the default 5s step timeout):
/// a deadline past it is never reached, and the launch fails with a timeout
/// that blames the companion instead of proceeding with the warning.
pub const AWAIT_FIRST_FRAME_WEBVIEW_DEADLINE: std::time::Duration =
    std::time::Duration::from_secs(20);

/// A WebView DOM unchanged for this long counts as rendered, however small:
/// a page with only a handful of elements never reaches
/// [`AWAIT_FIRST_FRAME_WEBVIEW_MIN_NODES`] and would otherwise wait out the
/// whole deadline on every launch.
pub const AWAIT_FIRST_FRAME_WEBVIEW_STABLE: std::time::Duration = std::time::Duration::from_secs(3);

/// The smallest WebView subtree, host node included, that the stability
/// rule accepts. Below it the DOM is the host plus at most an empty document
/// shell, which can sit unchanged for seconds while the page still loads.
pub const AWAIT_FIRST_FRAME_WEBVIEW_STABLE_MIN_NODES: usize = 4;

/// Minimum WebView-subtree node count to consider the page hydrated. An
/// unrendered WebView is just the host node (and at most an empty document
/// shell); a real first screen has many more DOM nodes. Below this the gate
/// treats the webview as not-yet-ready and keeps waiting. Heuristic — the
/// extended deadline + launch warning is the backstop if a genuinely tiny
/// page never crosses it.
pub const AWAIT_FIRST_FRAME_WEBVIEW_MIN_NODES: usize = 10;

/// Number of consecutive stable polls required to declare settle.
const STABLE_POLLS_REQUIRED: u32 = 2;

/// Default settle implementation — shared between iOS and Android since
/// both use the same `get_hierarchy` companion endpoint. Drivers can
/// override `await_first_frame` to add platform-specific signals (e.g.
/// WebKit Inspector readiness on iOS WebView screens) but for native
/// flows this is sufficient.
async fn await_first_frame_default(
    driver: &(impl PlatformDriver + ?Sized),
) -> anyhow::Result<Option<String>> {
    await_settle(driver, AWAIT_FIRST_FRAME_WEBVIEW_STABLE).await
}

/// How long a small page opened by `open_url_in` must hold still. Shorter
/// than a launch's [`AWAIT_FIRST_FRAME_WEBVIEW_STABLE`]: the page is the
/// step's whole result, and the next step polls for its own target anyway.
pub const AWAIT_OPENED_PAGE_STABLE: std::time::Duration = std::time::Duration::from_secs(1);

/// [`PlatformDriver::await_first_frame`] for a page `open_url_in` just
/// opened in another app.
pub(crate) async fn await_opened_page(
    driver: &(impl PlatformDriver + ?Sized),
) -> anyhow::Result<Option<String>> {
    await_settle(driver, AWAIT_OPENED_PAGE_STABLE).await
}

async fn await_settle(
    driver: &(impl PlatformDriver + ?Sized),
    webview_stable: std::time::Duration,
) -> anyhow::Result<Option<String>> {
    // Use `tokio::time::Instant` (not `std::time`) so this respects
    // tokio's paused-time test mode. Otherwise unit tests that simulate
    // the deadline would burn real wall-clock.
    let start = tokio::time::Instant::now();
    let mut prev_count: usize = 0;
    let mut stable_polls: u32 = 0;
    // Whether any poll has seen a WebView node, and that webview's most
    // recent subtree size. Drives the extended deadline + the not-ready
    // warning. The native a11y tree settles long before the webview DOM
    // hydrates, so a webview launch needs both a longer budget and an
    // explicit hydration check — not just native-frame stability.
    let mut webview_seen = false;
    let mut last_webview_count: usize = 0;
    let mut webview_stable_since: Option<tokio::time::Instant> = None;
    loop {
        // The deadline extends once a WebView is detected: webview launches
        // legitimately take longer to render their first page than native.
        let deadline = if webview_seen {
            AWAIT_FIRST_FRAME_WEBVIEW_DEADLINE
        } else {
            AWAIT_FIRST_FRAME_DEADLINE
        };
        if start.elapsed() >= deadline {
            // A webview that never hydrated within the window: proceed (the
            // downstream action still gets its own timeout) but surface a
            // warning so a sparse-tree start is a labelled diagnostic, not a
            // mystery 120s scroll thrash.
            if webview_seen && last_webview_count < AWAIT_FIRST_FRAME_WEBVIEW_MIN_NODES {
                let warning = format!(
                    "webview DOM not ready after {:?} ({last_webview_count} nodes) — first action may run against an unrendered page",
                    start.elapsed()
                );
                golem_common::diag::debug(format!("[launch] {warning}"));
                return Ok(Some(warning));
            }
            golem_common::diag::debug(format!(
                    "[launch] settle deadline reached after {:?}, last seen {prev_count} nodes — proceeding anyway",
                    start.elapsed()
                ));
            return Ok(None);
        }
        let (count, webview_count) = match driver.get_hierarchy().await {
            Ok((tree, _)) => (tree.node_count(), tree.webview_subtree_count()),
            // Tree-fetch errors mid-launch are common (companion port
            // briefly unresponsive). Treat as 0 nodes and keep polling
            // — bubbling the error would fail launch entirely.
            Err(_) => (0, None),
        };
        if let Some(wc) = webview_count {
            let unchanged = webview_seen && wc == last_webview_count && count == prev_count;
            if !unchanged || wc < AWAIT_FIRST_FRAME_WEBVIEW_STABLE_MIN_NODES {
                webview_stable_since = None;
            } else if webview_stable_since
                .get_or_insert_with(tokio::time::Instant::now)
                .elapsed()
                >= webview_stable
            {
                golem_common::diag::debug(format!(
                        "[launch] small webview page settled in {:?} ({wc} DOM nodes, unchanged for {:?})",
                        start.elapsed(),
                        webview_stable
                    ));
                return Ok(None);
            }
            webview_seen = true;
            last_webview_count = wc;
        }
        // A webview screen is "ready" only once its DOM subtree is non-trivial;
        // a native screen (no webview) is always ready on this axis.
        let webview_ready = match webview_count {
            Some(wc) => wc >= AWAIT_FIRST_FRAME_WEBVIEW_MIN_NODES,
            None => true,
        };
        if count >= AWAIT_FIRST_FRAME_MIN_NODES && count == prev_count && webview_ready {
            stable_polls += 1;
            if stable_polls >= STABLE_POLLS_REQUIRED {
                golem_common::diag::debug(format!(
                    "[launch] UI settled in {:?} ({count} nodes)",
                    start.elapsed()
                ));
                return Ok(None);
            }
        } else {
            stable_polls = 0;
        }
        prev_count = count;
        tokio::time::sleep(AWAIT_FIRST_FRAME_POLL_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_element::Bounds;
    use std::sync::Mutex;

    fn schemes(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn dev_client_scheme_finds_the_exp_plus_scheme() {
        assert_eq!(
            expo_dev_client_scheme(&schemes(&["com.example.app", "exp+example-app"])),
            Some("exp+example-app")
        );
    }

    #[test]
    fn dev_client_scheme_is_none_for_an_app_without_one() {
        assert_eq!(
            expo_dev_client_scheme(&schemes(&["com.example.app", "exp"])),
            None
        );
        assert_eq!(expo_dev_client_scheme(&schemes(&["exp+"])), None);
        assert_eq!(expo_dev_client_scheme(&[]), None);
    }

    fn make_element(element_type: &str, bounds: Bounds) -> Element {
        Element {
            element_type: element_type.to_string(),
            text: None,
            accessibility_label: None,
            accessibility_id: None,
            placeholder: None,
            enabled: true,
            checked: false,
            clickable: true,
            focused: false,
            bounds,
            visible_bounds: None,
            hit_points: vec![],
            drawing_order: None,
            children: Vec::new(),
        }
    }

    fn default_hierarchy() -> Element {
        make_element("View", Bounds::new(0, 0, 375, 812))
    }

    #[tokio::test]
    async fn mock_records_tap_calls_with_coordinates() {
        let driver = MockPlatformDriver::new(default_hierarchy());

        driver.tap(100, 200).await.expect("tap failed");
        driver.tap(50, 75).await.expect("tap failed");

        let calls = driver.get_calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "tap");
        assert_eq!(calls[0].1, vec!["100", "200"]);
        assert_eq!(calls[1].0, "tap");
        assert_eq!(calls[1].1, vec!["50", "75"]);
    }

    #[tokio::test]
    async fn mock_returns_configured_hierarchy() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let button = make_element("Button", Bounds::new(10, 10, 100, 44));
        root.children.push(button);

        let driver = MockPlatformDriver::new(root);

        let hierarchy = driver.get_hierarchy().await.expect("get_hierarchy failed");
        assert_eq!(hierarchy.0.element_type, "View");
        assert_eq!(hierarchy.0.children.len(), 1);
        assert_eq!(hierarchy.0.children[0].element_type, "Button");

        // Update hierarchy and verify it changes
        let new_root = make_element("Screen", Bounds::new(0, 0, 390, 844));
        driver.set_hierarchy(new_root);

        let updated = driver.get_hierarchy().await.expect("get_hierarchy failed");
        assert_eq!(updated.0.element_type, "Screen");
        assert!(updated.0.children.is_empty());
    }

    #[tokio::test]
    async fn mock_records_type_text_calls() {
        let driver = MockPlatformDriver::new(default_hierarchy());

        driver
            .type_text("hello world")
            .await
            .expect("type_text failed");
        driver.type_text("goodbye").await.expect("type_text failed");

        let calls = driver.get_calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "type_text");
        assert_eq!(calls[0].1, vec!["hello world"]);
        assert_eq!(calls[1].0, "type_text");
        assert_eq!(calls[1].1, vec!["goodbye"]);
    }

    // ── MockPlatformDriver additive capabilities ───────────────────

    #[tokio::test]
    async fn mock_set_error_makes_method_return_err() {
        let driver = MockPlatformDriver::new(default_hierarchy());

        driver.set_error("tap", "boom");
        let err = driver.tap(1, 2).await.expect_err("tap SHALL return Err");
        assert_eq!(err.to_string(), "boom");

        // Other methods stay Ok.
        driver
            .launch_app("com.x")
            .await
            .expect("launch SHALL be Ok");
    }

    #[tokio::test]
    async fn mock_clear_error_restores_ok() {
        let driver = MockPlatformDriver::new(default_hierarchy());

        driver.set_error("get_hierarchy", "down");
        driver
            .get_hierarchy()
            .await
            .expect_err("get_hierarchy SHALL fail while error set");

        driver.clear_error("get_hierarchy");
        driver
            .get_hierarchy()
            .await
            .expect("get_hierarchy SHALL succeed after clear_error");
    }

    #[tokio::test]
    async fn mock_error_accepts_shorthand_method_names() {
        let driver = MockPlatformDriver::new(default_hierarchy());

        driver.set_error("clear_data", "no");
        driver
            .clear_app_data("com.x")
            .await
            .expect_err("clear_data shorthand SHALL inject into clear_app_data");

        driver.set_error("swipe", "no");
        driver
            .swipe_coords(0, 0, 1, 1)
            .await
            .expect_err("swipe shorthand SHALL inject into swipe_coords");
    }

    #[tokio::test]
    async fn mock_push_hierarchy_pops_fifo_then_falls_back() {
        let steady = make_element("Steady", Bounds::new(0, 0, 10, 10));
        let driver = MockPlatformDriver::new(steady);

        driver.push_hierarchy(make_element("First", Bounds::new(0, 0, 1, 1)));
        driver.push_hierarchy(make_element("Second", Bounds::new(0, 0, 1, 1)));

        let a = driver.get_hierarchy().await.expect("get_hierarchy");
        assert_eq!(a.0.element_type, "First");
        let b = driver.get_hierarchy().await.expect("get_hierarchy");
        assert_eq!(b.0.element_type, "Second");

        // Queue drained → falls back to steady hierarchy.
        let c = driver.get_hierarchy().await.expect("get_hierarchy");
        assert_eq!(c.0.element_type, "Steady");
        let d = driver.get_hierarchy().await.expect("get_hierarchy");
        assert_eq!(d.0.element_type, "Steady");
    }

    #[tokio::test]
    async fn mock_set_launch_warning_surfaces_in_launch_app() {
        let driver = MockPlatformDriver::new(default_hierarchy());

        // Default: no warning.
        assert_eq!(driver.launch_app("com.x").await.expect("launch"), None);

        driver.set_launch_warning("settle-probe timed out");
        assert_eq!(
            driver.launch_app("com.x").await.expect("launch"),
            Some("settle-probe timed out".to_string())
        );
    }

    #[tokio::test]
    async fn mock_set_recording_path_overrides_default() {
        let driver = MockPlatformDriver::new(default_hierarchy());

        // Default path preserved for existing tests.
        assert_eq!(
            driver.stop_recording().await.expect("stop"),
            "mock_recording.mp4"
        );

        driver.set_recording_path("/tmp/custom.mp4");
        assert_eq!(
            driver.stop_recording().await.expect("stop"),
            "/tmp/custom.mp4"
        );
    }

    #[test]
    fn direction_enum_equality() {
        assert_eq!(Direction::Up, Direction::Up);
        assert_eq!(Direction::Down, Direction::Down);
        assert_eq!(Direction::Left, Direction::Left);
        assert_eq!(Direction::Right, Direction::Right);

        assert_ne!(Direction::Up, Direction::Down);
        assert_ne!(Direction::Left, Direction::Right);
        assert_ne!(Direction::Up, Direction::Left);
    }

    // ── await_first_frame settle gate ──────────────────────────────
    //
    // Drives the gate against synthetic hierarchies whose node counts
    // change over time so we can exercise the splash → first-screen
    // settle path without a real device.

    /// Build a hierarchy with `child_count` direct children (so total
    /// `node_count` == `child_count + 1`).
    fn tree_with_children(child_count: usize) -> Element {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        root.children = (0..child_count)
            .map(|_| make_element("Button", Bounds::new(0, 0, 10, 10)))
            .collect();
        root
    }

    /// Mock that returns a different hierarchy on each `get_hierarchy`
    /// call, drawn from a queue. After the queue empties, every
    /// subsequent call returns the last element. Used to drive the
    /// settle algorithm through scripted node-count progressions.
    struct SequencedMock {
        queue: Mutex<Vec<Element>>,
    }

    impl SequencedMock {
        fn new(progression: Vec<usize>) -> Self {
            // Reverse so we can `pop()` cheaply from the end as the
            // queue advances.
            let mut frames: Vec<Element> =
                progression.into_iter().map(tree_with_children).collect();
            frames.reverse();
            Self {
                queue: Mutex::new(frames),
            }
        }
    }

    #[async_trait]
    impl PlatformDriver for SequencedMock {
        async fn get_hierarchy(&self) -> anyhow::Result<(Element, common::HierarchyMeta)> {
            let tree = {
                let mut q = self.queue.lock().expect("lock poisoned");
                if q.len() > 1 {
                    q.pop().expect("non-empty")
                } else {
                    // Last element: return without removing so subsequent
                    // calls keep returning the steady-state tree.
                    q.last().cloned().unwrap_or_else(|| tree_with_children(0))
                }
            };
            Ok((tree, common::HierarchyMeta::default()))
        }
        async fn tap(&self, _x: i32, _y: i32) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn long_press(&self, _x: i32, _y: i32, _d: u64) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn type_text(&self, _t: &str) -> anyhow::Result<Option<bool>> {
            unimplemented!()
        }
        async fn backspace(&self, _c: u32) -> anyhow::Result<Option<bool>> {
            unimplemented!()
        }
        async fn swipe_coords(&self, _: i32, _: i32, _: i32, _: i32) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn pinch(&self, _x: i32, _y: i32, _s: f64, _v: f64) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn gesture(&self, _f: Vec<GestureFinger>) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn screenshot(&self) -> anyhow::Result<ScreenshotResult> {
            unimplemented!()
        }
        async fn hide_keyboard(&self) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn launch_app(&self, _b: &str) -> anyhow::Result<Option<String>> {
            unimplemented!()
        }
        async fn stop_app(&self, _b: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn clear_app_data(&self, _b: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn press_button(&self, _b: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn set_dark_mode(&self, _e: bool) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn set_location(&self, _: f64, _: f64) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn open_url(&self, _u: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn push_notification(&self, _: &str, _: &str, _: Option<&str>) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn add_media(&self, _p: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn set_permission(
            &self,
            _b: &str,
            _p: &str,
            _m: &str,
        ) -> anyhow::Result<Option<String>> {
            unimplemented!()
        }
        async fn start_recording(&self, _n: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn stop_recording(&self) -> anyhow::Result<String> {
            unimplemented!()
        }
        async fn remove_port_forwards(&self) -> anyhow::Result<()> {
            unimplemented!()
        }
    }

    // Helper picks a child count safely above the MIN_NODES threshold so
    // the gate accepts the resulting tree as a real first screen.
    fn above_threshold() -> usize {
        AWAIT_FIRST_FRAME_MIN_NODES + 10
    }

    fn below_threshold() -> usize {
        AWAIT_FIRST_FRAME_MIN_NODES.saturating_sub(5)
    }

    /// Build a tree with `native` plain children PLUS a WebView node whose DOM
    /// subtree has `dom` descendants. Total native count = native + 1 (root)
    /// + 1 (webview node); webview_subtree_count = 1 + dom.
    fn tree_with_webview(native: usize, dom: usize) -> Element {
        let mut root = tree_with_children(native);
        let mut wv = make_element("web_view", Bounds::new(0, 0, 300, 600));
        wv.children = (0..dom)
            .map(|_| make_element("div", Bounds::new(0, 0, 10, 10)))
            .collect();
        root.children.push(wv);
        root
    }

    /// Like `SequencedMock` but each frame is a webview tree: the progression
    /// gives the DOM-descendant count per poll (native chrome held above the
    /// node threshold so only webview hydration is under test).
    struct WebviewSequencedMock {
        queue: Mutex<Vec<Element>>,
    }

    impl WebviewSequencedMock {
        fn new(dom_progression: Vec<usize>) -> Self {
            let mut frames: Vec<Element> = dom_progression
                .into_iter()
                .map(|dom| tree_with_webview(above_threshold(), dom))
                .collect();
            frames.reverse();
            Self {
                queue: Mutex::new(frames),
            }
        }
    }

    #[async_trait]
    impl PlatformDriver for WebviewSequencedMock {
        async fn get_hierarchy(&self) -> anyhow::Result<(Element, common::HierarchyMeta)> {
            let tree = {
                let mut q = self.queue.lock().expect("lock poisoned");
                if q.len() > 1 {
                    q.pop().expect("non-empty")
                } else {
                    q.last()
                        .cloned()
                        .unwrap_or_else(|| tree_with_webview(above_threshold(), 0))
                }
            };
            Ok((tree, common::HierarchyMeta::default()))
        }
        async fn tap(&self, _x: i32, _y: i32) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn long_press(&self, _x: i32, _y: i32, _d: u64) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn type_text(&self, _t: &str) -> anyhow::Result<Option<bool>> {
            unimplemented!()
        }
        async fn backspace(&self, _c: u32) -> anyhow::Result<Option<bool>> {
            unimplemented!()
        }
        async fn swipe_coords(&self, _: i32, _: i32, _: i32, _: i32) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn pinch(&self, _x: i32, _y: i32, _s: f64, _v: f64) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn gesture(&self, _f: Vec<GestureFinger>) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn screenshot(&self) -> anyhow::Result<ScreenshotResult> {
            unimplemented!()
        }
        async fn hide_keyboard(&self) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn launch_app(&self, _b: &str) -> anyhow::Result<Option<String>> {
            unimplemented!()
        }
        async fn stop_app(&self, _b: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn clear_app_data(&self, _b: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn press_button(&self, _b: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn set_dark_mode(&self, _e: bool) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn set_location(&self, _: f64, _: f64) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn open_url(&self, _u: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn push_notification(&self, _: &str, _: &str, _: Option<&str>) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn add_media(&self, _p: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn set_permission(
            &self,
            _b: &str,
            _p: &str,
            _m: &str,
        ) -> anyhow::Result<Option<String>> {
            unimplemented!()
        }
        async fn start_recording(&self, _n: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn stop_recording(&self) -> anyhow::Result<String> {
            unimplemented!()
        }
        async fn remove_port_forwards(&self) -> anyhow::Result<()> {
            unimplemented!()
        }
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn await_first_frame_returns_when_count_stabilises_above_threshold() {
        // Splash (0) → small below-threshold render → real screen (high
        // count) → stable. Expect settle on the second stable poll.
        let high = above_threshold();
        let driver = SequencedMock::new(vec![0, below_threshold(), high, high, high]);
        let start = tokio::time::Instant::now();
        driver
            .await_first_frame()
            .await
            .expect("async operation SHALL succeed");
        // Each poll is 200ms; we need at least 4 polls (0 → below →
        // high → high stable).
        assert!(
            start.elapsed() >= AWAIT_FIRST_FRAME_POLL_INTERVAL * 3,
            "settle SHALL wait through the splash + settle window: {:?}",
            start.elapsed()
        );
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn await_first_frame_ignores_stable_below_threshold() {
        // Tree stays below the threshold for many polls — settle SHALL
        // keep waiting. Then jumps above + stable.
        let low = below_threshold();
        let high = above_threshold();
        let driver = SequencedMock::new(vec![low, low, low, low, high, high]);
        let start = tokio::time::Instant::now();
        driver
            .await_first_frame()
            .await
            .expect("async operation SHALL succeed");
        // 5 transitions before stability means 5 polls minimum.
        assert!(start.elapsed() >= AWAIT_FIRST_FRAME_POLL_INTERVAL * 4);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn await_first_frame_returns_at_deadline_without_settle() {
        // Tree drains to a steady value, so settle DOES eventually fire.
        // We assert only that we returned within the deadline window.
        let high = above_threshold();
        let driver = SequencedMock::new(vec![high, high + 1, high + 2, high + 3, high + 4]);
        let start = tokio::time::Instant::now();
        driver
            .await_first_frame()
            .await
            .expect("async operation SHALL succeed");
        assert!(start.elapsed() <= AWAIT_FIRST_FRAME_DEADLINE + AWAIT_FIRST_FRAME_POLL_INTERVAL);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn await_first_frame_does_not_settle_below_min_nodes() {
        // Tree stabilises below the threshold — settle SHALL wait until
        // the deadline (and then return Ok anyway).
        let driver = SequencedMock::new(vec![below_threshold()]);
        let start = tokio::time::Instant::now();
        driver
            .await_first_frame()
            .await
            .expect("async operation SHALL succeed");
        assert!(
            start.elapsed() >= AWAIT_FIRST_FRAME_DEADLINE,
            "below-threshold tree SHALL wait until deadline: {:?}",
            start.elapsed()
        );
    }

    // ── settle gate: webview hydration ─────────────────────────────

    // A webview whose DOM hydrates (sparse → above the webview threshold,
    // then stable) settles cleanly with no warning, even though the native
    // node count was above-threshold the whole time. Guards the scenario
    // where native chrome alone would have settled the gate too early.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn await_first_frame_waits_for_webview_dom_then_settles() {
        let ready = AWAIT_FIRST_FRAME_WEBVIEW_MIN_NODES + 20;
        // DOM: empty for several polls, then hydrates and holds.
        let driver = WebviewSequencedMock::new(vec![0, 0, 0, ready, ready, ready]);
        let start = tokio::time::Instant::now();
        let warning = driver
            .await_first_frame()
            .await
            .expect("async operation SHALL succeed");
        assert!(
            warning.is_none(),
            "a hydrated webview SHALL not warn: {warning:?}"
        );
        assert!(
            start.elapsed() >= AWAIT_FIRST_FRAME_POLL_INTERVAL * 3,
            "settle SHALL wait through the unhydrated polls: {:?}",
            start.elapsed()
        );
        assert!(
            start.elapsed() < AWAIT_FIRST_FRAME_WEBVIEW_DEADLINE,
            "a webview that hydrates SHALL settle before the extended deadline: {:?}",
            start.elapsed()
        );
    }

    // A native-stable tree with a webview that never hydrates SHALL NOT settle
    // at the 10s native deadline — it waits for the extended webview deadline,
    // then proceeds with a "webview DOM not ready" warning.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn await_first_frame_extends_deadline_and_warns_for_sparse_webview() {
        // DOM stays empty (below the webview threshold) forever.
        let driver = WebviewSequencedMock::new(vec![0]);
        let start = tokio::time::Instant::now();
        let warning = driver
            .await_first_frame()
            .await
            .expect("async operation SHALL succeed");
        assert!(
            start.elapsed() >= AWAIT_FIRST_FRAME_WEBVIEW_DEADLINE,
            "a sparse webview SHALL wait the extended deadline, not the 10s native one: {:?}",
            start.elapsed()
        );
        let warning = warning.expect("a never-hydrated webview SHALL surface a launch warning");
        assert!(
            warning.contains("webview DOM not ready"),
            "warning SHALL name the cause: {warning}"
        );
    }

    // A small page (a heading, a count, two buttons) never reaches the
    // webview node minimum. Once its DOM holds still it SHALL settle, well
    // inside the runner's launch budget, rather than wait out the deadline.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn await_first_frame_settles_a_small_stable_webview() {
        let small = AWAIT_FIRST_FRAME_WEBVIEW_MIN_NODES - 3;
        let driver = WebviewSequencedMock::new(vec![0, small]);
        let start = tokio::time::Instant::now();
        let warning = driver
            .await_first_frame()
            .await
            .expect("async operation SHALL succeed");
        assert!(
            warning.is_none(),
            "a rendered small page SHALL not warn: {warning:?}"
        );
        assert!(
            start.elapsed() >= AWAIT_FIRST_FRAME_WEBVIEW_STABLE,
            "it SHALL wait for the DOM to hold still: {:?}",
            start.elapsed()
        );
        assert!(
            start.elapsed() < AWAIT_FIRST_FRAME_WEBVIEW_STABLE * 2,
            "it SHALL settle once stable, not at the deadline: {:?}",
            start.elapsed()
        );
    }

    // A page `open_url_in` opened settles after a shorter still spell than a
    // launch's.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn await_opened_page_settles_a_small_page_sooner_than_a_launch() {
        let small = AWAIT_FIRST_FRAME_WEBVIEW_MIN_NODES - 3;
        let driver = WebviewSequencedMock::new(vec![0, small]);
        let start = tokio::time::Instant::now();
        let warning = await_opened_page(&driver)
            .await
            .expect("async operation SHALL succeed");
        assert!(warning.is_none(), "{warning:?}");
        assert!(
            start.elapsed() >= AWAIT_OPENED_PAGE_STABLE,
            "{:?}",
            start.elapsed()
        );
        assert!(
            start.elapsed() < AWAIT_FIRST_FRAME_WEBVIEW_STABLE,
            "{:?}",
            start.elapsed()
        );
    }

    // A bare document shell can sit unchanged while the page still loads, so
    // stability alone SHALL NOT settle it.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn await_first_frame_does_not_settle_a_stable_empty_shell() {
        // DOM children; the subtree count adds the host node, so this is one
        // node short of the minimum.
        let shell = AWAIT_FIRST_FRAME_WEBVIEW_STABLE_MIN_NODES - 2;
        let driver = WebviewSequencedMock::new(vec![shell]);
        let start = tokio::time::Instant::now();
        let warning = driver
            .await_first_frame()
            .await
            .expect("async operation SHALL succeed");
        assert!(start.elapsed() >= AWAIT_FIRST_FRAME_WEBVIEW_DEADLINE);
        assert!(warning.is_some(), "a shell that never renders SHALL warn");
    }

    // A small DOM that keeps changing is still rendering; the stability
    // window SHALL restart on every change.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn await_first_frame_restarts_the_stability_window_on_change() {
        let base = AWAIT_FIRST_FRAME_WEBVIEW_STABLE_MIN_NODES;
        // Changes every poll for 4s (20 polls), then holds.
        let mut seq: Vec<usize> = (0..20).map(|i| base + (i % 2)).collect();
        seq.push(base);
        let driver = WebviewSequencedMock::new(seq);
        let start = tokio::time::Instant::now();
        driver
            .await_first_frame()
            .await
            .expect("async operation SHALL succeed");
        assert!(
            start.elapsed()
                >= AWAIT_FIRST_FRAME_POLL_INTERVAL * 20 + AWAIT_FIRST_FRAME_WEBVIEW_STABLE,
            "settle SHALL count stability from the last change: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn the_webview_deadline_fits_inside_the_default_launch_budget() {
        // The runner's launch budget at the default 5s step timeout.
        let launch_budget = std::time::Duration::from_secs(25);
        assert!(AWAIT_FIRST_FRAME_WEBVIEW_DEADLINE < launch_budget);
    }

    // ── settle gate: error + reset paths ───────────────────────────

    /// Mock whose `get_hierarchy` always errors, exercising the
    /// `Err(_) => 0` branch in the settle loop. A driver that can never
    /// produce a tree SHALL never settle and SHALL bail at the deadline
    /// (returning Ok, not surfacing the error).
    struct ErroringMock;

    #[async_trait]
    impl PlatformDriver for ErroringMock {
        async fn get_hierarchy(&self) -> anyhow::Result<(Element, common::HierarchyMeta)> {
            anyhow::bail!("companion port unresponsive")
        }
        async fn tap(&self, _x: i32, _y: i32) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn long_press(&self, _x: i32, _y: i32, _d: u64) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn type_text(&self, _t: &str) -> anyhow::Result<Option<bool>> {
            unimplemented!()
        }
        async fn backspace(&self, _c: u32) -> anyhow::Result<Option<bool>> {
            unimplemented!()
        }
        async fn swipe_coords(&self, _: i32, _: i32, _: i32, _: i32) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn pinch(&self, _x: i32, _y: i32, _s: f64, _v: f64) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn gesture(&self, _f: Vec<GestureFinger>) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn screenshot(&self) -> anyhow::Result<ScreenshotResult> {
            unimplemented!()
        }
        async fn hide_keyboard(&self) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn launch_app(&self, _b: &str) -> anyhow::Result<Option<String>> {
            unimplemented!()
        }
        async fn stop_app(&self, _b: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn clear_app_data(&self, _b: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn press_button(&self, _b: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn set_dark_mode(&self, _e: bool) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn set_location(&self, _: f64, _: f64) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn open_url(&self, _u: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn push_notification(&self, _: &str, _: &str, _: Option<&str>) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn add_media(&self, _p: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn set_permission(
            &self,
            _b: &str,
            _p: &str,
            _m: &str,
        ) -> anyhow::Result<Option<String>> {
            unimplemented!()
        }
        async fn start_recording(&self, _n: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn stop_recording(&self) -> anyhow::Result<String> {
            unimplemented!()
        }
        async fn remove_port_forwards(&self) -> anyhow::Result<()> {
            unimplemented!()
        }
    }

    // 1. A perpetually-erroring hierarchy fetch is treated as 0 nodes and
    //    never settles; the gate SHALL still return Ok at the deadline.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn await_first_frame_treats_hierarchy_error_as_zero_nodes() {
        let driver = ErroringMock;
        let start = tokio::time::Instant::now();
        driver
            .await_first_frame()
            .await
            .expect("settle SHALL return Ok even when hierarchy always errors");
        assert!(
            start.elapsed() >= AWAIT_FIRST_FRAME_DEADLINE,
            "erroring tree SHALL wait until the deadline: {:?}",
            start.elapsed()
        );
    }

    // 2. A single stable poll above threshold is NOT enough: when the count
    //    changes after one match, the stable-poll counter SHALL reset and
    //    settle SHALL only fire once two CONSECUTIVE equal polls land.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn await_first_frame_resets_stable_counter_on_count_change() {
        let high = above_threshold();
        // high, high (1 stable match) → high+1 (reset) → high+1, high+1
        // (settle on the 2nd consecutive match of the new value).
        let driver = SequencedMock::new(vec![high, high, high + 1, high + 1, high + 1]);
        let start = tokio::time::Instant::now();
        driver
            .await_first_frame()
            .await
            .expect("settle SHALL eventually fire");
        // The first stable run is broken by the high+1 change, so settle
        // cannot have fired before the 4th poll (>= 3 intervals elapsed).
        assert!(
            start.elapsed() >= AWAIT_FIRST_FRAME_POLL_INTERVAL * 3,
            "a changed count SHALL reset the stable counter: {:?}",
            start.elapsed()
        );
    }

    // ── MockPlatformDriver: call recording for every method ────────

    // 1. long_press records x, y and duration in order.
    #[tokio::test]
    async fn mock_records_long_press_with_duration() {
        let driver = MockPlatformDriver::new(default_hierarchy());
        driver
            .long_press(12, 34, 750)
            .await
            .expect("long_press failed");
        let calls = driver.get_calls();
        assert_eq!(calls.len(), 1, "exactly one call SHALL be recorded");
        assert_eq!(calls[0].0, "long_press");
        assert_eq!(calls[0].1, vec!["12", "34", "750"]);
    }

    // 2. backspace records its count.
    #[tokio::test]
    async fn mock_records_backspace_count() {
        let driver = MockPlatformDriver::new(default_hierarchy());
        driver.backspace(5).await.expect("backspace failed");
        let calls = driver.get_calls();
        assert_eq!(calls[0].0, "backspace");
        assert_eq!(calls[0].1, vec!["5"], "backspace SHALL record its count");
    }

    // 3. swipe_coords records all four coordinates in from→to order.
    #[tokio::test]
    async fn mock_records_swipe_coords() {
        let driver = MockPlatformDriver::new(default_hierarchy());
        driver.swipe_coords(1, 2, 3, 4).await.expect("swipe failed");
        let calls = driver.get_calls();
        assert_eq!(calls[0].0, "swipe_coords");
        assert_eq!(calls[0].1, vec!["1", "2", "3", "4"]);
    }

    // 4. pinch records coordinates plus scale and velocity as floats.
    #[tokio::test]
    async fn mock_records_pinch_scale_and_velocity() {
        let driver = MockPlatformDriver::new(default_hierarchy());
        driver.pinch(50, 60, 2.0, 1.5).await.expect("pinch failed");
        let calls = driver.get_calls();
        assert_eq!(calls[0].0, "pinch");
        assert_eq!(calls[0].1, vec!["50", "60", "2", "1.5"]);
    }

    // 5. gesture summarises each finger as "<n>pts@<ms>ms", one arg per
    //    finger, preserving order.
    #[tokio::test]
    async fn mock_records_gesture_finger_summary() {
        let driver = MockPlatformDriver::new(default_hierarchy());
        let fingers = vec![
            GestureFinger {
                points: vec![(0, 0), (1, 1), (2, 2)],
                duration_ms: 300,
            },
            GestureFinger {
                points: vec![(9, 9)],
                duration_ms: 100,
            },
        ];
        driver.gesture(fingers).await.expect("gesture failed");
        let calls = driver.get_calls();
        assert_eq!(calls[0].0, "gesture");
        assert_eq!(calls[0].1, vec!["3pts@300ms", "1pts@100ms"]);
    }

    // 6. screenshot records exactly one no-arg "screenshot" call.
    #[tokio::test]
    async fn mock_screenshot_records_noarg_call() {
        let driver = MockPlatformDriver::new(default_hierarchy());
        driver.screenshot().await.expect("screenshot failed");
        let calls = driver.get_calls();
        assert_eq!(calls.len(), 1, "exactly one call SHALL be recorded");
        assert_eq!(
            calls[0].0, "screenshot",
            "the call SHALL be named screenshot"
        );
        assert!(
            calls[0].1.is_empty(),
            "screenshot SHALL record no arguments"
        );
    }

    // 7. push_notification with no payload records only title + body.
    #[tokio::test]
    async fn mock_push_notification_without_payload() {
        let driver = MockPlatformDriver::new(default_hierarchy());
        driver
            .push_notification("T", "B", None)
            .await
            .expect("push failed");
        let calls = driver.get_calls();
        assert_eq!(calls[0].0, "push_notification");
        assert_eq!(
            calls[0].1,
            vec!["T", "B"],
            "absent payload SHALL omit the third arg"
        );
    }

    // 8. push_notification with a payload appends it as a third arg.
    #[tokio::test]
    async fn mock_push_notification_with_payload() {
        let driver = MockPlatformDriver::new(default_hierarchy());
        driver
            .push_notification("T", "B", Some("{\"k\":1}"))
            .await
            .expect("push failed");
        let calls = driver.get_calls();
        assert_eq!(
            calls[0].1,
            vec!["T", "B", "{\"k\":1}"],
            "present payload SHALL be appended as the third arg"
        );
    }

    // 9. stop_recording records exactly one no-arg "stop_recording" call.
    #[tokio::test]
    async fn mock_stop_recording_records_noarg_call() {
        let driver = MockPlatformDriver::new(default_hierarchy());
        driver
            .stop_recording()
            .await
            .expect("stop_recording failed");
        let calls = driver.get_calls();
        assert_eq!(calls.len(), 1, "exactly one call SHALL be recorded");
        assert_eq!(
            calls[0].0, "stop_recording",
            "the call SHALL be named stop_recording"
        );
        assert!(
            calls[0].1.is_empty(),
            "stop_recording SHALL record no arguments"
        );
    }

    // 10. The remaining single/double-string-arg methods all record their
    //     name and arguments verbatim.
    #[tokio::test]
    async fn mock_records_remaining_methods_verbatim() {
        let driver = MockPlatformDriver::new(default_hierarchy());
        let launch_warning = driver.launch_app("com.x").await.expect("launch failed");
        assert!(
            launch_warning.is_none(),
            "mock launch_app SHALL surface no warning"
        );
        driver.stop_app("com.x").await.expect("stop failed");
        driver.clear_app_data("com.x").await.expect("clear failed");
        driver.press_button("home").await.expect("press failed");
        driver.set_dark_mode(true).await.expect("dark failed");
        driver.set_location(1.5, -2.5).await.expect("loc failed");
        driver.open_url("https://x").await.expect("url failed");
        driver.add_media("/tmp/a.png").await.expect("media failed");
        driver
            .set_permission("com.x", "camera", "allow")
            .await
            .expect("grant failed");
        driver
            .set_permission("com.x", "location", "always")
            .await
            .expect("revoke failed");
        driver.start_recording("rec").await.expect("rec failed");
        driver.remove_port_forwards().await.expect("ports failed");

        let calls = driver.get_calls();
        let expected: Vec<(&str, Vec<&str>)> = vec![
            ("launch_app", vec!["com.x"]),
            ("stop_app", vec!["com.x"]),
            ("clear_app_data", vec!["com.x"]),
            ("press_button", vec!["home"]),
            ("set_dark_mode", vec!["true"]),
            ("set_location", vec!["1.5", "-2.5"]),
            ("open_url", vec!["https://x"]),
            ("add_media", vec!["/tmp/a.png"]),
            ("set_permission", vec!["com.x", "camera", "allow"]),
            ("set_permission", vec!["com.x", "location", "always"]),
            ("start_recording", vec!["rec"]),
            ("remove_port_forwards", vec![]),
        ];
        assert_eq!(calls.len(), expected.len());
        for (i, (name, args)) in expected.iter().enumerate() {
            assert_eq!(&calls[i].0, name, "call {i} name SHALL match");
            assert_eq!(&calls[i].1, args, "call {i} args SHALL match");
        }
    }

    // ── MockPlatformDriver: keyboard height + call bookkeeping ─────

    // 12. set_keyboard_height is reflected in the next get_hierarchy meta.
    #[tokio::test]
    async fn mock_get_hierarchy_reports_keyboard_height() {
        let driver = MockPlatformDriver::new(default_hierarchy());
        driver.set_keyboard_height(291);
        let (_, meta) = driver.get_hierarchy().await.expect("get_hierarchy failed");
        assert_eq!(
            meta.keyboard_height, 291,
            "meta SHALL reflect the configured keyboard height"
        );
    }

    // 13. hide_keyboard records the call and zeroes the keyboard height so
    //     the next get_hierarchy reports 0.
    #[tokio::test]
    async fn mock_hide_keyboard_zeroes_height() {
        let driver = MockPlatformDriver::new(default_hierarchy());
        driver.set_keyboard_height(300);
        driver.hide_keyboard().await.expect("hide_keyboard failed");
        let (_, meta) = driver.get_hierarchy().await.expect("get_hierarchy failed");
        assert_eq!(
            meta.keyboard_height, 0,
            "hide_keyboard SHALL zero the keyboard height"
        );
        // The call log holds hide_keyboard then get_hierarchy.
        let calls = driver.get_calls();
        assert_eq!(calls[0].0, "hide_keyboard");
    }

    // 14. clear_calls empties the recorded-call log without affecting
    //     subsequent recording.
    #[tokio::test]
    async fn mock_clear_calls_resets_log() {
        let driver = MockPlatformDriver::new(default_hierarchy());
        driver.tap(1, 1).await.expect("tap failed");
        assert_eq!(driver.get_calls().len(), 1);
        driver.clear_calls();
        assert!(
            driver.get_calls().is_empty(),
            "clear_calls SHALL empty the log"
        );
        driver.tap(2, 2).await.expect("tap failed");
        assert_eq!(
            driver.get_calls().len(),
            1,
            "recording SHALL resume after clear_calls"
        );
    }

    // ── default trait methods (no-op implementations) ──────────────

    // 15. poke_for_system_alert's default impl is a no-op that returns Ok
    //     and records nothing.
    #[tokio::test]
    async fn mock_poke_for_system_alert_is_noop_ok() {
        let driver = MockPlatformDriver::new(default_hierarchy());
        driver
            .poke_for_system_alert()
            .await
            .expect("poke SHALL be a no-op Ok");
        assert!(
            driver.get_calls().is_empty(),
            "default poke SHALL record nothing"
        );
    }

    #[tokio::test]
    async fn mock_system_alert_answers_no_alert_until_set() {
        let driver = MockPlatformDriver::new(default_hierarchy());
        assert_eq!(
            driver
                .accept_system_alert(&[])
                .await
                .expect("accept_system_alert SHALL be Ok"),
            SystemAlertAnswer::NoAlert
        );
        driver.set_system_alert(SystemAlertAnswer::Tapped("OK".into()));
        assert_eq!(
            driver
                .dismiss_system_alert(&[])
                .await
                .expect("dismiss_system_alert SHALL be Ok"),
            SystemAlertAnswer::Tapped("OK".into())
        );
    }

    // 16. set_request_timeout's default impl is a no-op that records
    //     nothing and does not panic.
    #[test]
    fn mock_set_request_timeout_is_noop() {
        let driver = MockPlatformDriver::new(default_hierarchy());
        driver.set_request_timeout(std::time::Duration::from_secs(3));
        assert!(
            driver.get_calls().is_empty(),
            "default set_request_timeout SHALL record nothing"
        );
    }

    // ── plain value-type derives ───────────────────────────────────
}
