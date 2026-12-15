use crate::common::{
    build_backspace_body, build_gesture_body, build_long_press_body, build_swipe_body,
    build_tap_body, build_type_body, parse_hierarchy, parse_text_unchanged, CompanionClient,
};
use crate::{PlatformDriver, ScreenshotResult};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use golem_element::Element;

/// Android driver that communicates with an Instrumentation companion server via HTTP.
///
/// The companion server runs on the Android device/emulator (port 8223, forwarded
/// via `adb forward`) and exposes endpoints for UI automation (tap, type, swipe,
/// screenshot, etc.) — the same surface as the iOS companion.
pub struct AndroidDriver {
    client: CompanionClient,
    device_serial: String,
    package_name: String,
    /// True for real hardware, false for an emulator. Set from the
    /// resolved `DeviceInfo.physical` at driver-construction time so
    /// actions that have an emu-only OS backdoor (currently
    /// `push_notification`) can refuse loudly on real devices.
    physical: bool,
    /// CDP lifecycle: None → SetupInProgress → Ready | Failed
    cdp: std::sync::Mutex<CdpLifecycle>,
    /// The app whose pages CDP reads: the one launched, or opened a URL in,
    /// last. A flow can move from the app to the browser and back.
    cdp_package: std::sync::Mutex<String>,
    webview_note: crate::common::WebviewNote,
    /// Active screenrecord state. `start_recording` spawns a detached
    /// `adb shell screenrecord` child and stashes the device-side path
    /// and child handle; `stop_recording` signals the child, waits for
    /// flush, and pulls the .mp4 to host tmp.
    recording: tokio::sync::Mutex<Option<RecordingState>>,
    /// Host instant of the last recording's SIGINT (≈ true video end), stamped
    /// in `stop_recording` before the flush+pull latency. Read via
    /// `last_recording_end` to anchor frame extraction.
    last_rec_end: std::sync::Mutex<Option<std::time::Instant>>,
    /// Set once the golem IME has been activated on this device
    /// (lazily, the first time a flow types). Fast-path guard
    /// so later types in the same flow skip the `ime enable`/`ime set`
    /// roundtrips. The cross-process record lives in `.golem/` (see
    /// `ime` module).
    ime_active: std::sync::atomic::AtomicBool,
}

struct RecordingState {
    device_path: String,
    child: tokio::process::Child,
}

/// Fallback per-axis pixel cap for `screenrecord`, used only when the device
/// doesn't report its real encoder ceiling (see `recording_size`). Many AVC
/// encoders (the emulator's in particular) reject frames larger than this and
/// silently fall back to a letterboxed 720p — half-resolution and
/// geometrically wrong. 2560 is the emulator's observed ceiling and a safe
/// floor for real hardware (which usually encodes native).
const MAX_REC_AXIS: u32 = 2560;

/// SDK level for Android 13 ("Tiramisu"). Below this, photo access needs
/// the legacy `READ_EXTERNAL_STORAGE` permission; at and above it,
/// `READ_MEDIA_IMAGES` takes over.
const SDK_ANDROID_13: u32 = 33;

/// SDK level for Android 14 ("Upside Down Cake"). At and above this,
/// photo access additionally needs `READ_MEDIA_VISUAL_USER_SELECTED`
/// for the user-curated subset.
const SDK_ANDROID_14: u32 = 34;

/// Swipe gesture duration (ms) for dominantly-horizontal swipes — slower
/// so gesture velocity stays below Chromium's fling threshold, avoiding
/// overshoot past intermediate `scroll-snap` points.
const SWIPE_DURATION_HORIZONTAL_MS: u64 = 700;

/// Swipe gesture duration (ms) for dominantly-vertical swipes — snappier,
/// since vertical scrolling is deterministic by gesture distance.
const SWIPE_DURATION_VERTICAL_MS: u64 = 300;

/// How long `eval_in_webview` blocks waiting for an in-flight CDP setup
/// to land before giving up and returning `None` for this call.
const CDP_SETUP_WAIT_TIMEOUT_SECS: u64 = 3;

/// Max attempts for `/hide-keyboard` when the companion reports itself
/// wedged — one retry after a short backoff before treating a
/// persistent wedge as a soft success.
const HIDE_KEYBOARD_MAX_ATTEMPTS: i32 = 2;

/// Backoff (seconds) between `/hide-keyboard` retry attempts.
const HIDE_KEYBOARD_RETRY_BACKOFF_SECS: u64 = 1;

/// Backoff (ms) before retrying `am start -W` after a `Status: timeout`
/// response, giving dexopt/GC/JIT warm-up time to land.
const LAUNCH_APP_TIMEOUT_RETRY_DELAY_MS: u64 = 500;

/// How long `open_url` keeps retrying its deep-link poke while the screen
/// shows a WebView whose page doesn't answer yet.
const OPEN_URL_POKE_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);
const OPEN_URL_POKE_RETRY: std::time::Duration = std::time::Duration::from_millis(300);

/// Delay (ms) after SIGINT-ing `screenrecord` to let the device finalise
/// the mp4 (moov atom write) before the file is pulled.
const RECORDING_FLUSH_DELAY_MS: u64 = 800;

/// Parse `wm size` output into `(width, height)`. Prefers an `Override size`
/// line (a forced display size) over the `Physical size` line. `None` when no
/// `WxH` is parseable.
fn parse_wm_size(out: &str) -> Option<(u32, u32)> {
    let line = out
        .lines()
        .find(|l| l.contains("Override size"))
        .or_else(|| out.lines().find(|l| l.contains("Physical size")))?;
    let dims = line.rsplit(':').next()?.trim();
    let (w, h) = dims.split_once('x')?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

/// Scale `(w, h)` so the longest axis is `<= max_axis`, preserving aspect, with
/// even dimensions (h264 4:2:0 needs even width/height). `None` when the display
/// already fits (record native — let `screenrecord` choose) or the dims are
/// degenerate.
fn fit_recording_size(w: u32, h: u32, max_axis: u32) -> Option<(u32, u32)> {
    if w == 0 || h == 0 || max_axis < 2 {
        return None;
    }
    let longest = w.max(h);
    if longest <= max_axis {
        return None;
    }
    let scale = f64::from(max_axis) / f64::from(longest);
    // Floor to even so the result never exceeds the cap.
    let ew = ((w as f64 * scale) as u32) & !1;
    let eh = ((h as f64 * scale) as u32) & !1;
    if ew < 2 || eh < 2 {
        return None;
    }
    Some((ew, eh))
}

enum CdpLifecycle {
    /// Haven't seen a WebView yet — no CDP needed.
    Idle,
    /// Background setup task is running.
    SetupInProgress(tokio::sync::oneshot::Receiver<Option<CdpState>>),
    /// CDP is ready — use for enrichment.
    Ready(CdpState),
    /// CDP setup failed — don't retry.
    Failed,
}

struct CdpState {
    port: u16,
}

/// Decide the swipe gesture duration (ms) for the given coordinates.
///
/// Horizontal swipes get a longer duration so the gesture velocity stays
/// below Chromium's fling threshold (~400 CSS px/sec). Above that,
/// `scroll-snap-type: x mandatory` carousels glide past several snap points
/// per swipe, making it impossible to land on a specific intermediate card.
/// Vertical swipes keep the snappier 300ms since the page and non-snap inner
/// lists scroll deterministically by gesture distance, and a slower swipe
/// just adds latency.
fn swipe_duration_ms(from_x: i32, from_y: i32, to_x: i32, to_y: i32) -> u64 {
    let dx_abs = (to_x - from_x).abs();
    let dy_abs = (to_y - from_y).abs();
    if dx_abs > dy_abs {
        SWIPE_DURATION_HORIZONTAL_MS
    } else {
        SWIPE_DURATION_VERTICAL_MS
    }
}

/// Map a cross-platform permission shorthand (e.g. `camera`, `location`)
/// to the Android `pm grant` permission constant. Pass-through anything
/// already starting with `android.permission.`.
/// Map a shorthand permission name to one or more Android permission
/// identifiers. Returns `Err` on unknown shorthands so a typo like
/// `"locaiton"` fails loudly instead of silently being forwarded to
/// `pm grant`, where it errors on-device with a less actionable message.
///
/// `sdk_int` is the device's `ro.build.version.sdk` value — used to
/// pick the right grouping for the `photos` shorthand, which changed
/// shape across Android 12 → 13 → 14.
fn normalize_android_permission(permission: &str, mode: &str, sdk_int: u32) -> Result<Vec<String>> {
    if permission.starts_with("android.permission.") {
        return Ok(vec![permission.to_string()]);
    }
    let perms: Vec<&str> = match permission {
        "camera" => vec!["android.permission.CAMERA"],
        "microphone" => vec!["android.permission.RECORD_AUDIO"],
        // `location = "always"` needs both foreground and background fine
        // location on Android 10+; `allow` (foreground) grants FINE only.
        // Granting only FINE_LOCATION for `always` leaves the app blocked
        // from background updates.
        "location" => match mode {
            "always" => vec![
                "android.permission.ACCESS_FINE_LOCATION",
                "android.permission.ACCESS_BACKGROUND_LOCATION",
            ],
            // Refusing or clearing covers the whole group, so a background
            // grant left by an earlier `always` does not survive.
            "deny" | "ask" => vec![
                "android.permission.ACCESS_FINE_LOCATION",
                "android.permission.ACCESS_COARSE_LOCATION",
                "android.permission.ACCESS_BACKGROUND_LOCATION",
            ],
            _ => vec!["android.permission.ACCESS_FINE_LOCATION"],
        },
        "contacts" => vec!["android.permission.READ_CONTACTS"],
        "calendar" => vec!["android.permission.READ_CALENDAR"],
        // Photo access changed shape across Android versions:
        //   • Android 12 and below (SDK ≤ 32): READ_EXTERNAL_STORAGE
        //   • Android 13 (SDK 33):              READ_MEDIA_IMAGES
        //   • Android 14+ (SDK ≥ 34):           also
        //     READ_MEDIA_VISUAL_USER_SELECTED for the user-curated subset
        // `photos = "limited"` maps to the user-selected subset alone on
        // Android 14+ (the platform's partial-access grant); on older SDKs
        // there's no partial grant, so it behaves as full `photos`.
        "photos" => {
            if mode == "limited" && sdk_int >= SDK_ANDROID_14 {
                vec!["android.permission.READ_MEDIA_VISUAL_USER_SELECTED"]
            } else if sdk_int >= SDK_ANDROID_14 {
                vec![
                    "android.permission.READ_MEDIA_IMAGES",
                    "android.permission.READ_MEDIA_VISUAL_USER_SELECTED",
                ]
            } else if sdk_int >= SDK_ANDROID_13 {
                vec!["android.permission.READ_MEDIA_IMAGES"]
            } else {
                vec!["android.permission.READ_EXTERNAL_STORAGE"]
            }
        }
        // A runtime permission from Android 13; below it notifications are on
        // and the app never asks.
        "notifications" if sdk_int >= SDK_ANDROID_13 => {
            vec!["android.permission.POST_NOTIFICATIONS"]
        }
        "notifications" if mode == "deny" => bail!(
            "notifications = \"deny\" needs Android 13 or later: below it, \
             notifications are not a runtime permission (SDK {sdk_int})"
        ),
        // Android has no tracking prompt; one flow serves both platforms.
        "notifications" | "tracking" => vec![],
        other => bail!(
            "Unknown Android permission shorthand: {other:?}. Known shorthands: \
             camera, microphone, location, contacts, calendar, photos, \
             notifications, tracking. Or pass a full `android.permission.*` string."
        ),
    };
    Ok(perms.into_iter().map(String::from).collect())
}

/// The `pm` calls that put one permission in `mode`. The `user-set` and
/// `user-fixed` flags are what the OS records when the user refuses: with
/// both set the app gets no prompt. A bare `pm revoke` leaves them clear, so
/// the next request prompts again.
fn android_permission_commands(bundle_id: &str, perm: &str, mode: &str) -> Vec<Vec<String>> {
    let pm = |args: &[&str]| -> Vec<String> {
        ["shell", "pm"]
            .iter()
            .chain(args)
            .map(|a| a.to_string())
            .collect()
    };
    let flags = ["user-set", "user-fixed"];
    let with_flags = |verb: &str| -> Vec<String> {
        let mut v = pm(&[verb, bundle_id, perm]);
        v.extend(flags.iter().map(|f| f.to_string()));
        v
    };
    match mode {
        "deny" => vec![
            pm(&["revoke", bundle_id, perm]),
            with_flags("set-permission-flags"),
        ],
        "ask" => vec![
            pm(&["revoke", bundle_id, perm]),
            with_flags("clear-permission-flags"),
        ],
        // A grant leaves the flags of an earlier refusal, so they are cleared.
        _ => vec![
            pm(&["grant", bundle_id, perm]),
            with_flags("clear-permission-flags"),
        ],
    }
}

/// Wrap a string in single quotes for safe interpolation into a
/// device-side shell command, escaping any embedded single quotes
/// via the `'\''` close-reopen sequence. Used by `push_notification`
/// where adb shell concatenates remaining args before re-tokenising.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// The URL schemes in the `Schemes:` block of `dumpsys package`'s activity
/// resolver table, in order. Each scheme heads its own line there, ending
/// in `:`; the activity and filter lines under it are indented further.
/// The scheme the dev launcher's sign-in activity registers. Its manifest is
/// in the launcher's debug source set, so only a Debug build has it.
const ANDROID_DEV_LAUNCHER_SCHEME: &str = "expo-dev-launcher";

/// The dev-client scheme of an app with these schemes: it needs the dev
/// launcher's own scheme too, which a release build does not register.
fn android_dev_client_scheme(schemes: &[String]) -> Option<String> {
    schemes
        .iter()
        .any(|s| s == ANDROID_DEV_LAUNCHER_SCHEME)
        .then(|| crate::expo_dev_client_scheme(schemes).map(str::to_string))
        .flatten()
}

fn dumpsys_url_schemes(dumpsys: &str) -> Vec<String> {
    let mut schemes = Vec::new();
    let mut lines = dumpsys.lines();
    let Some(header) = lines.by_ref().find(|l| l.trim() == "Schemes:") else {
        return schemes;
    };
    let header_indent = header.len() - header.trim_start().len();
    let mut scheme_indent = None;
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent <= header_indent {
            break;
        }
        let entry_indent = *scheme_indent.get_or_insert(indent);
        if indent == entry_indent {
            if let Some(name) = line.trim().strip_suffix(':') {
                schemes.push(name.to_string());
            }
        }
    }
    schemes
}

/// First character `input text` cannot type, with its char index.
///
/// `input text` handles printable ASCII only; newlines are fine because
/// the companion splits on them and presses Enter between lines. Anything
/// else (other control chars, non-ASCII) must be rejected before typing.
fn first_untypeable_char(text: &str) -> Option<(usize, char)> {
    text.chars()
        .enumerate()
        .find(|&(_, c)| c != '\n' && !(' '..='~').contains(&c))
}

/// Build the adb command arguments for launching an app via monkey.
#[cfg(test)]
fn build_launch_app_args(serial: &str, package: &str) -> Vec<String> {
    vec![
        "-s".to_string(),
        serial.to_string(),
        "shell".to_string(),
        "monkey".to_string(),
        "-p".to_string(),
        package.to_string(),
        "-c".to_string(),
        "android.intent.category.LAUNCHER".to_string(),
        "1".to_string(),
    ]
}

/// Build the adb command arguments for setting location.
///
/// Note: the `emu geo fix` command takes longitude before latitude.
#[cfg(test)]
fn build_set_location_args(serial: &str, lat: f64, lon: f64) -> Vec<String> {
    vec![
        "-s".to_string(),
        serial.to_string(),
        "emu".to_string(),
        "geo".to_string(),
        "fix".to_string(),
        lon.to_string(),
        lat.to_string(),
    ]
}

impl AndroidDriver {
    /// `since` as a `logcat -T` start time. A real device's clock can
    /// drift from the host's, so `since` is measured back from the device's
    /// own now. `date` prints whole seconds; the extra second covers the cut.
    async fn logcat_start(&self, since: std::time::SystemTime) -> Result<String> {
        let device_now: f64 = self
            .adb(&["shell", "date", "+%s"])
            .await?
            .trim()
            .parse()
            .context("reading the device clock")?;
        let back = since.elapsed().unwrap_or_default().as_secs_f64();
        Ok(format!("{:.3}", (device_now - back - 1.0).max(0.0)))
    }

    /// Create a new Android driver targeting the companion server at the given port.
    pub fn new(device_serial: String, package_name: String, port: u16, physical: bool) -> Self {
        Self {
            client: CompanionClient::new(port),
            device_serial,
            cdp_package: std::sync::Mutex::new(package_name.clone()),
            package_name,
            physical,
            cdp: std::sync::Mutex::new(CdpLifecycle::Idle),
            webview_note: crate::common::WebviewNote::default(),
            recording: tokio::sync::Mutex::new(None),
            last_rec_end: std::sync::Mutex::new(None),
            ime_active: std::sync::atomic::AtomicBool::new(false),
        }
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

    /// Return the device serial.
    pub fn device_serial(&self) -> &str {
        &self.device_serial
    }

    /// Return the package name.
    pub fn package_name(&self) -> &str {
        &self.package_name
    }

    /// Evaluate JavaScript in the foreground WebView (best-effort).
    ///
    /// Returns `Ok(None)` when CDP isn't connected (no WebView yet, or
    /// the previous attempt failed). When background CDP setup is
    /// mid-flight, the call blocks for up to 3s waiting for it to land
    /// rather than silently no-op'ing — open_url's cold-start path
    /// would otherwise race CDP-ready and miss its
    /// `__golemSetDeepLink` poke, leaving the rendered "Deep Link:"
    /// row blank.
    ///
    /// Used to push native-state changes into the page — e.g.
    /// `set_location` calling `__golemSetLocation` so the test app's
    /// rendered "Location:" row reflects the new GPS coordinate.
    async fn eval_in_webview(&self, expression: &str) -> Option<String> {
        enum Initial {
            Ready(u16),
            Setup(tokio::sync::oneshot::Receiver<Option<CdpState>>),
            NotReady,
        }
        let initial = {
            let mut cdp = self.cdp.lock().expect("cdp mutex poisoned");
            match &mut *cdp {
                CdpLifecycle::Ready(state) => Initial::Ready(state.port),
                CdpLifecycle::SetupInProgress(_) => {
                    // Take ownership of the receiver so the await
                    // below happens outside the lock. The cell is
                    // restored (or transitioned) once the timeout
                    // resolves.
                    let placeholder = CdpLifecycle::Failed;
                    let old = std::mem::replace(&mut *cdp, placeholder);
                    if let CdpLifecycle::SetupInProgress(rx) = old {
                        Initial::Setup(rx)
                    } else {
                        Initial::NotReady
                    }
                }
                _ => Initial::NotReady,
            }
        };
        let port = match initial {
            Initial::Ready(p) => p,
            Initial::Setup(mut rx) => {
                let res = tokio::time::timeout(
                    std::time::Duration::from_secs(CDP_SETUP_WAIT_TIMEOUT_SECS),
                    &mut rx,
                )
                .await;
                let mut cdp = self.cdp.lock().expect("cdp mutex poisoned");
                match res {
                    Ok(Ok(Some(state))) => {
                        let p = state.port;
                        *cdp = CdpLifecycle::Ready(state);
                        p
                    }
                    Ok(Ok(None)) | Ok(Err(_)) => {
                        *cdp = CdpLifecycle::Failed;
                        return None;
                    }
                    Err(_) => {
                        // Timed out — restore the in-flight receiver
                        // so the next caller continues the wait
                        // rather than spawning a fresh setup.
                        *cdp = CdpLifecycle::SetupInProgress(rx);
                        return None;
                    }
                }
            }
            Initial::NotReady => return None,
        };
        let page_id = match crate::cdp::choose_page(port).await {
            Ok(crate::cdp::PageChoice::One(id)) => id,
            _ => return None,
        };
        match crate::cdp::evaluate_js(port, &page_id, expression, false).await {
            Ok(s) => Some(s),
            Err(e) => {
                golem_common::diag::debug(format!("[cdp] eval_in_webview failed: {e}"));
                // A dead socket stays dead: set CDP up again on the next use.
                *self.cdp.lock().expect("cdp mutex poisoned") = CdpLifecycle::Failed;
                None
            }
        }
    }

    /// Forget the CDP connection: the app's process, and its devtools socket
    /// with it, is gone.
    fn reset_cdp(&self) {
        *self.cdp.lock().expect("cdp mutex poisoned") = CdpLifecycle::Idle;
    }

    /// Point CDP at `package`'s pages, forgetting the connection to another
    /// app's.
    fn read_pages_of(&self, package: &str) {
        let mut current = self.cdp_package.lock().expect("cdp package poisoned");
        if *current != package {
            *current = package.to_string();
            drop(current);
            self.reset_cdp();
        }
    }

    fn cdp_package(&self) -> String {
        self.cdp_package
            .lock()
            .expect("cdp package poisoned")
            .clone()
    }

    /// Run an `adb` subcommand targeting this device.
    async fn adb(&self, args: &[&str]) -> Result<String> {
        let mut argv: Vec<&str> = Vec::with_capacity(args.len() + 2);
        argv.push("-s");
        argv.push(&self.device_serial);
        argv.extend_from_slice(args);
        let output = golem_common::command::output_argv("adb", &argv)
            .await
            .context("failed to spawn adb")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(golem_events::coded(
                golem_events::FailureCode::DeviceDriverOpFailed,
                anyhow::anyhow!("adb -s {} {args:?} failed: {stderr}", self.device_serial),
            ));
        }

        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Read the device's API level (`ro.build.version.sdk`). Used by
    /// `normalize_android_permission` to pick SDK-conditional groupings
    /// (the `photos` shorthand in particular). Two extra adb roundtrips
    /// per grant/revoke is acceptable — these actions aren't on a hot
    /// path. Caching would shave the second one but adds mutable state
    /// to the driver for negligible benefit at typical flow scale.
    async fn sdk_int(&self) -> Result<u32> {
        let out = self
            .adb(&["shell", "getprop", "ro.build.version.sdk"])
            .await?;
        out.trim()
            .parse::<u32>()
            .with_context(|| format!("parsing ro.build.version.sdk={out:?}"))
    }

    /// Best-effort aspect-preserving `screenrecord --size` for this device.
    /// `None` → record at native (the display fits the encoder, or we couldn't
    /// read the display size — in which case `screenrecord` picks its own).
    /// Reads `wm size` (rotation-agnostic physical dims) and `user_rotation`,
    /// swapping the axes for landscape so the requested aspect matches what
    /// `screenrecord` will actually capture.
    async fn recording_size(&self) -> Option<(u32, u32)> {
        // Three independent device reads — run them concurrently.
        let (wm, rotation_raw, health) = tokio::join!(
            self.adb(&["shell", "wm", "size"]),
            self.adb(&["shell", "settings", "get", "system", "user_rotation"]),
            self.client.check_health(),
        );
        let (mut w, mut h) = parse_wm_size(&wm.ok()?)?;
        let rotation = rotation_raw
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);
        // 90°/270° (rotation 1/3) → recorded surface is landscape.
        if rotation == 1 || rotation == 3 {
            std::mem::swap(&mut w, &mut h);
        }
        // The encoder's real ceiling, reported by the companion via MediaCodec
        // VideoCapabilities (min of the two axes → one safe cap); fall back to
        // the conservative heuristic when the device doesn't report it.
        let cap = health
            .ok()
            .and_then(|h| {
                h.max_recording_width
                    .zip(h.max_recording_height)
                    .map(|(mw, mh)| mw.min(mh))
            })
            .unwrap_or(MAX_REC_AXIS);
        fit_recording_size(w, h, cap)
    }
}

/// Give Chrome's page a WebView node to merge its DOM into. Chrome draws the
/// page in its compositor, with no `android.webkit.WebView`, under the same
/// container as its toolbar; replacing that container's children would drop
/// the toolbar. The node covers the page area: below the toolbar while it
/// shows (it slides away on scroll), above the bottom inset.
fn add_browser_page_node(raw: &mut serde_json::Value) {
    fn id_is(node: &serde_json::Value, name: &str) -> bool {
        node.get("resourceId")
            .and_then(|v| v.as_str())
            .is_some_and(|id| id.ends_with(&format!(":id/{name}")))
    }
    fn rect(node: &serde_json::Value) -> Option<(i64, i64, i64, i64)> {
        let b = node.get("bounds")?;
        let n = |k: &str| b.get(k).and_then(|v| v.as_i64());
        Some((n("left")?, n("top")?, n("right")?, n("bottom")?))
    }
    fn find<'a>(node: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
        if let Some(arr) = node.as_array() {
            return arr.iter().find_map(|n| find(n, name));
        }
        if id_is(node, name) {
            return Some(node);
        }
        node.get("children").and_then(|c| find(c, name))
    }
    fn find_mut<'a>(
        node: &'a mut serde_json::Value,
        name: &str,
    ) -> Option<&'a mut serde_json::Value> {
        if node.is_array() {
            return node
                .as_array_mut()?
                .iter_mut()
                .find_map(|n| find_mut(n, name));
        }
        if id_is(node, name) {
            return Some(node);
        }
        find_mut(node.get_mut("children")?, name)
    }
    let Some((left, top, right, bottom)) = find(raw, "compositor_view_holder").and_then(rect)
    else {
        return;
    };
    let page_top = find(raw, "control_container")
        .and_then(rect)
        .map(|(_, _, _, b)| b)
        .filter(|b| (top..bottom).contains(b))
        .unwrap_or(top);
    let page_bottom = find(raw, "edge_to_edge_bottom_chin")
        .and_then(rect)
        .map(|(_, t, _, _)| t)
        .filter(|t| (page_top..bottom).contains(t))
        .unwrap_or(bottom);
    let page = serde_json::json!({
        "class": "android.webkit.WebView",
        "bounds": {"left": left, "top": page_top, "right": right, "bottom": page_bottom},
        "children": [],
    });
    if let Some(holder) = find_mut(raw, "compositor_view_holder") {
        match holder.get_mut("children").and_then(|c| c.as_array_mut()) {
            Some(children) => children.push(page),
            None => holder["children"] = serde_json::json!([page]),
        }
    }
}

/// Chrome's first-run screens, each by an id only it shows and the id of the
/// button that gets past it: ids, not labels, so any language works.
const CHROME_FIRST_RUN: [(&str, &str); 3] = [
    // "Make Chrome your own": stay signed out.
    ("signin_fre_dismiss_button", "signin_fre_dismiss_button"),
    // Terms of service, on older Chrome.
    ("terms_accept", "terms_accept"),
    // "Chrome notifications make things easier": no thanks.
    ("notification_permission_rationale_title", "negative_button"),
];

/// The button that gets past the Chrome first-run screen on show, if one is.
fn chrome_first_run_button(root: &Element) -> Option<&Element> {
    fn by_id<'a>(e: &'a Element, id: &str) -> Option<&'a Element> {
        if e.accessibility_id.as_deref() == Some(id) {
            return Some(e);
        }
        e.children.iter().find_map(|c| by_id(c, id))
    }
    CHROME_FIRST_RUN
        .iter()
        .find_map(|(marker, button)| by_id(root, marker).and(by_id(root, button)))
        .or_else(|| {
            by_id(root, "custom_view_not_in_scrollable")
                .filter(|v| is_id_less_content(v))
                .and(by_id(root, "negative_button"))
        })
}

/// Newer Chrome draws its notifications screen with no ids of its own, in the
/// dialog a page's `confirm()` also uses. A `confirm()` leaves that custom
/// view empty, and a site's permission prompt uses another one, with ids.
fn is_id_less_content(view: &Element) -> bool {
    fn id_less(e: &Element) -> bool {
        e.accessibility_id.is_none() && e.children.iter().all(id_less)
    }
    !view.children.is_empty() && view.children.iter().all(id_less)
}

/// Get past the screens Chrome shows the first time it opens, before the
/// page. Done by tapping, not with Chrome's `--disable-fre` flag: that needs
/// Chrome set as the device's one debug app, which outlives the run and
/// would replace a debug app the user set, and it puts a banner over every
/// page.
async fn dismiss_browser_first_run(driver: &AndroidDriver) {
    for _ in 0..CHROME_FIRST_RUN.len() {
        let Ok((root, _)) = driver.get_hierarchy().await else {
            return;
        };
        let Some(button) = chrome_first_run_button(&root) else {
            return;
        };
        let (x, y) = button.tap_point();
        if driver.tap(x, y).await.is_err() {
            return;
        }
        let _ = driver.await_first_frame().await;
    }
}

/// What to do with CDP on this hierarchy call.
enum CdpAction {
    Skip,
    Enrich(u16), // port
}

/// Set up CDP: discover socket, ADB forward.
/// Cleans up any previous forward before creating a new one.
async fn setup_cdp(device_serial: &str, package_name: &str) -> Option<CdpState> {
    // Clean up stale CDP forwards from previous sessions
    crate::cdp::cleanup_stale_forwards(device_serial).await;

    let socket_name = crate::cdp::find_webview_socket(device_serial, package_name).await?;
    let port = crate::cdp::setup_forward(device_serial, &socket_name)
        .await
        .ok()?;
    Some(CdpState { port })
}

/// Try to enrich a WebView node with CDP DOM data, from the page on screen.
/// Returns false if CDP failed (caller should reset state for recovery).
async fn try_enrich(
    raw: &mut serde_json::Value,
    port: u16,
    wv_left: i32,
    wv_top: i32,
    note: &crate::common::WebviewNote,
) -> bool {
    // Chosen on every read: the page on screen changes without the WebView
    // node changing, when an app keeps a WebView alive off screen.
    let page_id = match crate::cdp::choose_page(port).await {
        Ok(crate::cdp::PageChoice::One(id)) => id,
        Ok(crate::cdp::PageChoice::None) => return true,
        Ok(crate::cdp::PageChoice::Ambiguous(n)) => {
            note.set(Some(ambiguous_pages_note(n)));
            return true;
        }
        Err(_) => return false,
    };
    note.set(None);
    let dom_json = match crate::cdp::evaluate_dom_js_cached(port, &page_id).await {
        Ok(json) => json,
        Err(_) => return false, // Dead socket — signal recovery
    };

    let wrapper = match serde_json::from_str::<serde_json::Value>(&dom_json) {
        Ok(w) => w,
        Err(_) => return false,
    };

    if let Some(meta) = wrapper.get("meta") {
        let url = meta.get("url").and_then(|v| v.as_str()).unwrap_or("");

        // Skip enrichment if the page hasn't loaded yet — don't replace
        // valid accessibility tree data with an empty/blank page.
        if url == "about:blank" || url.is_empty() {
            return true; // CDP is working, just not ready — don't reset state
        }
    }

    if let Some(mut tree) = wrapper.get("tree").cloned() {
        // JS reports CSS pixels; Android accessibility tree uses device pixels.
        // Scale by dpr to match.
        let dpr = wrapper
            .get("meta")
            .and_then(|m| m.get("dpr"))
            .and_then(|v| v.as_f64())
            .unwrap_or(1.0);
        if dpr > 1.0 {
            crate::cdp::scale_bounds_by_dpr(&mut tree, dpr);
        }
        crate::cdp::offset_bounds(&mut tree, wv_left, wv_top);
        replace_webview_children(raw, tree);
    }
    true
}

use crate::common::{
    ambiguous_pages_note, count_webviews_on_screen, find_webview_bounds, replace_webview_children,
    several_webviews_note,
};

#[async_trait]
impl PlatformDriver for AndroidDriver {
    fn set_request_timeout(&self, timeout: std::time::Duration) {
        self.client.set_request_timeout(timeout);
    }

    fn reconnect(&self, port: u16) {
        self.client.reconnect(port);
    }

    async fn get_hierarchy(&self) -> Result<(Element, crate::common::HierarchyMeta)> {
        let text = self.client.get_text("/hierarchy").await?;
        let wrapper: serde_json::Value =
            serde_json::from_str(&text).context("failed to parse hierarchy JSON")?;

        // Extract tree from wrapper (companion sends {"tree": {...}, "keyboard_height": N})
        let mut raw = wrapper.get("tree").cloned().unwrap_or(wrapper);

        if crate::cdp::is_chrome(&self.cdp_package()) {
            add_browser_page_node(&mut raw);
        }
        // One page is merged into one WebView: with several on screen,
        // nothing says which page is which, so none gets its DOM.
        let webviews = count_webviews_on_screen(&raw);
        if webviews > 1 {
            self.webview_note.set(Some(several_webviews_note(webviews)));
        }
        let webview = (webviews == 1).then(|| find_webview_bounds(&raw)).flatten();
        if let Some((wv_left, wv_top)) = webview {
            // Check CDP state (short lock, no async while held)
            let cdp_action = {
                let mut cdp = self.cdp.lock().expect("cdp mutex poisoned");
                match &mut *cdp {
                    CdpLifecycle::Idle => {
                        // First WebView sighting — kick off background setup
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        let serial = self.device_serial.clone();
                        let pkg = self.cdp_package();
                        golem_common::diag::spawn(async move {
                            let result = setup_cdp(&serial, &pkg).await;
                            let _ = tx.send(result);
                        });
                        *cdp = CdpLifecycle::SetupInProgress(rx);
                        CdpAction::Skip // Return accessibility tree this time
                    }
                    CdpLifecycle::SetupInProgress(rx) => {
                        match rx.try_recv() {
                            Ok(Some(state)) => {
                                let port = state.port;
                                *cdp = CdpLifecycle::Ready(state);
                                CdpAction::Enrich(port)
                            }
                            Ok(None) => {
                                *cdp = CdpLifecycle::Failed;
                                CdpAction::Skip
                            }
                            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                                CdpAction::Skip // Still setting up
                            }
                            Err(_) => {
                                *cdp = CdpLifecycle::Failed;
                                CdpAction::Skip
                            }
                        }
                    }
                    CdpLifecycle::Ready(state) => CdpAction::Enrich(state.port),
                    CdpLifecycle::Failed => {
                        // Retry — the app may have been relaunched with a new WebView
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        let serial = self.device_serial.clone();
                        let pkg = self.cdp_package();
                        golem_common::diag::spawn(async move {
                            let result = setup_cdp(&serial, &pkg).await;
                            let _ = tx.send(result);
                        });
                        *cdp = CdpLifecycle::SetupInProgress(rx);
                        CdpAction::Skip
                    }
                }
            }; // mutex dropped here

            // Now do async CDP work outside the lock
            if let CdpAction::Enrich(port) = cdp_action {
                if !try_enrich(&mut raw, port, wv_left, wv_top, &self.webview_note).await {
                    // CDP failed (dead socket, app restart). Reconnect immediately
                    // rather than deferring to background — the caller is already
                    // waiting for hierarchy data.
                    if let Some(new_state) =
                        setup_cdp(&self.device_serial, &self.cdp_package()).await
                    {
                        try_enrich(
                            &mut raw,
                            new_state.port,
                            wv_left,
                            wv_top,
                            &self.webview_note,
                        )
                        .await;
                        let mut cdp = self.cdp.lock().expect("cdp mutex poisoned");
                        *cdp = CdpLifecycle::Ready(new_state);
                    } else {
                        let mut cdp = self.cdp.lock().expect("cdp mutex poisoned");
                        *cdp = CdpLifecycle::Failed;
                    }
                }
            }
        }

        // Reconstruct the wrapper with the enriched tree for parse_hierarchy
        let original: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        let mut response = serde_json::json!({ "tree": raw });
        if let Some(obj) = original.as_object() {
            for key in [
                "keyboard_height",
                "safe_area_top",
                "safe_area_bottom",
                "cutouts",
                "rounded_corners",
            ] {
                if let Some(val) = obj.get(key) {
                    response[key] = val.clone();
                }
            }
        }
        let enriched_str =
            serde_json::to_string(&response).context("failed to serialize hierarchy")?;
        parse_hierarchy(&enriched_str)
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

    async fn prepare_type(&self, _text: &str) -> Result<()> {
        // Not only for non-ASCII text: under the user's keyboard, `input
        // text` key events pass through its autocorrect ("signin." becomes
        // "signing."), and golem's IME passes them to the field untouched.
        crate::ime::ensure_active(&self.device_serial, &self.ime_active).await
    }

    async fn type_text(&self, text: &str) -> Result<Option<bool>> {
        // prepare_type activates the IME; this guards a caller that types
        // without the prepare hook.
        crate::ime::ensure_active(&self.device_serial, &self.ime_active).await?;
        // `input text` is ASCII-only, so other text is committed by the IME.
        // ASCII keeps `input text`: an app that listens for key presses
        // still sees them, and the companion reports whether the field
        // changed.
        if first_untypeable_char(text).is_some() {
            crate::ime::commit_text(&self.device_serial, text).await?;
            // The IME commit path bypasses the /type verify — no signal.
            return Ok(None);
        }
        let body = build_type_body(text)?;
        let resp = self.client.post_json("/type", &body).await?;
        Ok(parse_text_unchanged(&resp))
    }

    async fn backspace(&self, count: u32) -> Result<Option<bool>> {
        let body = build_backspace_body(count)?;
        let resp = self.client.post_json("/backspace", &body).await?;
        Ok(parse_text_unchanged(&resp))
    }

    async fn swipe_coords(&self, from_x: i32, from_y: i32, to_x: i32, to_y: i32) -> Result<()> {
        let duration = swipe_duration_ms(from_x, from_y, to_x, to_y);
        let body = build_swipe_body(from_x, from_y, to_x, to_y, duration)?;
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
        // Framebuffer bytes stream over the shared adb transport; serialize
        // host-wide so concurrent captures don't saturate it.
        let data = golem_common::host_queue::acquire_then_run(
            golem_common::host_queue::OpClass::Screenshot,
            self.client.get_bytes("/screenshot"),
        )
        .await?;
        Ok(ScreenshotResult {
            path: String::new(),
            data,
        })
    }

    async fn hide_keyboard(&self) -> Result<()> {
        // A Pixel-class companion under multi-flow load can wedge on the
        // `dumpsys input_method` walk. The companion now caps that with an
        // internal deadline and replies `{"status":"ok","wedged":true}`
        // instead of hanging; the request may also just time out at the
        // transport. Treat both as transient and retry once with a short
        // backoff. After the retry a persistent transport error
        // propagates, but a persistent `wedged` flag is a soft success —
        // hiding the keyboard is best-effort, and a genuinely wedged
        // companion is caught by the next hierarchy fetch's wedge path.
        let mut last_err = None;
        for attempt in 0..HIDE_KEYBOARD_MAX_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(
                    HIDE_KEYBOARD_RETRY_BACKOFF_SECS,
                ))
                .await;
            }
            match self.client.post_json("/hide-keyboard", "{}").await {
                Ok(resp) => {
                    let wedged = serde_json::from_str::<serde_json::Value>(&resp)
                        .ok()
                        .and_then(|v| v.get("wedged").and_then(|w| w.as_bool()))
                        .unwrap_or(false);
                    if !wedged {
                        return Ok(());
                    }
                }
                Err(e) => last_err = Some(e),
            }
        }
        match last_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    async fn launch_app(&self, bundle_id: &str) -> Result<Option<String>> {
        self.read_pages_of(bundle_id);
        // Collapse the notification / Quick Settings shade if it was
        // left pulled down — swipe-style HID gestures landing near
        // the top edge can accidentally drag it open, and the app
        // we're about to launch would then be invisible underneath.
        // Best-effort; harmless if the shade was already closed.
        let _ = self.adb(&["shell", "cmd", "statusbar", "collapse"]).await;
        // `-W` waits for the activity to come up, returns Status / Activity
        // lines on success. Without it, `am start` returns immediately
        // after queueing the intent, and the `await_first_frame` settle
        // gate can mistakenly stabilise on the Android home screen if
        // the activity-start was rejected (e.g. after `press button="back"`
        // killed the activity and the launch races a still-tearing-down
        // task). The synchronous wait surfaces the failure here instead
        // of leaking it into the next step's element resolver.
        //
        // `-n` needs the launcher activity's name, which the app chooses
        // (NativeScript's is `com.tns.NativeScriptActivity`), so ask the
        // package manager. `.MainActivity` is only the fallback for a
        // resolver that answers nothing usable.
        let resolved = self
            .adb(&[
                "shell",
                "cmd",
                "package",
                "resolve-activity",
                "--brief",
                "-c",
                "android.intent.category.LAUNCHER",
                bundle_id,
            ])
            .await
            .ok();
        let component = resolved
            .as_deref()
            .and_then(|out| parse_launcher_component(out, bundle_id))
            .unwrap_or_else(|| format!("{bundle_id}/.MainActivity"));
        let am_start = || async {
            self.adb(&[
                "shell",
                "am",
                "start",
                "-W",
                "-a",
                "android.intent.action.MAIN",
                "-c",
                "android.intent.category.LAUNCHER",
                "-n",
                &component,
            ])
            .await
        };
        let mut out = am_start().await?;
        // `am start -W` always prints a `Status:` line; success is
        // `Status: ok`. The "Activity not started, its current task
        // has been brought to the front" warning (the safe case
        // where the task was already running) is followed by
        // `Status: ok` too — only treat the absence of `Status: ok`
        // as a real failure.
        //
        // `Status: timeout` shows up sporadically on loaded emulators
        // when dexopt / GC delays the activity's first draw past the
        // 10s `am -W` wait. Retry once: the second attempt almost
        // always succeeds because the JIT / activity record is now
        // warm. We deliberately do not retry other failure shapes
        // (e.g. "Unable to resolve activity") since those are
        // deterministic.
        if out.contains("Status: timeout") {
            tokio::time::sleep(std::time::Duration::from_millis(
                LAUNCH_APP_TIMEOUT_RETRY_DELAY_MS,
            ))
            .await;
            out = am_start().await?;
        }
        if !out.contains("Status: ok") {
            bail!("am start failed for {bundle_id}: {}", out.trim());
        }
        // Settle gate: `am start` returns when the start intent is queued,
        // not when the app is interactive. Poll the UI tree until the
        // first interactive frame stabilises so the next action doesn't
        // race accessibility tree population.
        // Surfaces a "webview DOM not ready" warning when the gate proceeds
        // at its deadline with the page still unhydrated; otherwise `None`.
        let warning = self.await_first_frame().await?;
        if crate::cdp::is_chrome(bundle_id) {
            dismiss_browser_first_run(self).await;
        }
        Ok(warning)
    }

    async fn stop_app(&self, bundle_id: &str) -> Result<()> {
        self.reset_cdp();
        self.adb(&["shell", "am", "force-stop", bundle_id]).await?;
        Ok(())
    }

    async fn companion_alive(&self) -> Option<bool> {
        Some(self.client.check_health().await.is_ok())
    }

    async fn app_running(&self, bundle_id: &str) -> Result<Option<bool>> {
        // `pidof` exits 1 when nothing runs; `|| true` keeps that an answer.
        let out = self
            .adb(&["shell", "pidof", bundle_id, "||", "true"])
            .await?;
        Ok(Some(!out.trim().is_empty()))
    }

    async fn foreground_app(&self) -> Result<Option<String>> {
        let out = self
            .adb(&["shell", "dumpsys", "activity", "activities"])
            .await?;
        Ok(resumed_package(&out))
    }

    async fn app_logs(
        &self,
        bundle_id: &str,
        since: std::time::SystemTime,
    ) -> Result<Vec<crate::logs::LogLine>> {
        let listing = self
            .adb(&["shell", "pm", "list", "packages", "-U", bundle_id])
            .await?;
        let uid = crate::logs::package_uid(&listing, bundle_id).ok_or_else(|| {
            anyhow::anyhow!("`{bundle_id}` is not installed on {}", self.device_serial)
        })?;
        let start = self.logcat_start(since).await?;
        let text = self
            .adb(&[
                "shell",
                "logcat",
                "-d",
                "-b",
                "main,system,crash",
                "-v",
                "epoch,uid",
                "-T",
                &start,
            ])
            .await?;
        Ok(crate::logs::parse_logcat(&text, uid, bundle_id))
    }

    async fn anr_packages_since(&self, since: std::time::SystemTime) -> Result<Vec<String>> {
        let start = self.logcat_start(since).await?;
        let text = self
            .adb(&[
                "shell",
                "logcat",
                "-d",
                "-b",
                "main,system,crash",
                "-v",
                "epoch",
                "-T",
                &start,
                "-e",
                "ANR in ",
            ])
            .await?;
        Ok(crate::logs::anr_packages(&text))
    }

    async fn clear_app_data(&self, bundle_id: &str) -> Result<()> {
        // `pm clear` kills the app too.
        self.reset_cdp();
        self.adb(&["shell", "pm", "clear", bundle_id]).await?;
        Ok(())
    }

    async fn press_button(&self, button: &str) -> Result<()> {
        let keyevent = match button {
            "home" => "HOME",
            "back" => "BACK",
            "volume_up" => "VOLUME_UP",
            "volume_down" => "VOLUME_DOWN",
            other => {
                return Err(golem_events::coded(
                    golem_events::FailureCode::ParseMissingParam,
                    anyhow::anyhow!("unsupported button on Android: {other}"),
                ));
            }
        };
        self.adb(&["shell", "input", "keyevent", keyevent]).await?;
        Ok(())
    }

    async fn set_dark_mode(&self, enabled: bool) -> Result<()> {
        let mode = if enabled { "yes" } else { "no" };
        self.adb(&["shell", "cmd", "uimode", "night", mode]).await?;
        Ok(())
    }

    async fn set_location(&self, lat: f64, lon: f64) -> Result<()> {
        // Note: `emu geo fix` takes longitude before latitude
        self.adb(&["emu", "geo", "fix", &lon.to_string(), &lat.to_string()])
            .await?;
        // Mirror the iOS hook: poke `window.__golemSetLocation` so the
        // test app's rendered "Location:" row updates without needing
        // a granted geolocation permission. Native screens / apps
        // without the hook quietly no-op.
        let _ = self
            .eval_in_webview(&format!(
                "window.__golemSetLocation && window.__golemSetLocation({lat}, {lon})"
            ))
            .await;
        Ok(())
    }

    fn browser_bundle(&self) -> Option<&'static str> {
        Some(crate::ANDROID_BROWSER)
    }

    async fn dev_client_scheme(&self, bundle_id: &str) -> Result<Option<String>> {
        let out = self
            .adb(&["shell", "dumpsys", "package", bundle_id])
            .await?;
        Ok(android_dev_client_scheme(&dumpsys_url_schemes(&out)))
    }

    async fn open_url_in(&self, url: &str, bundle_id: &str) -> Result<()> {
        self.read_pages_of(bundle_id);
        let quoted = shell_quote(url);
        let out = self
            .adb(&[
                "shell",
                "am",
                "start",
                "-W",
                "-a",
                "android.intent.action.VIEW",
                "-d",
                &quoted,
                "-p",
                bundle_id,
            ])
            .await?;
        if !out.contains("Status: ok") {
            bail!("opening {url} in {bundle_id} failed: {}", out.trim());
        }
        let _ = self.await_first_frame().await;
        dismiss_browser_first_run(self).await;
        Ok(())
    }

    async fn open_url(&self, url: &str) -> Result<()> {
        // `-W` waits for the activity the link starts to draw, so the settle
        // below sees the app, not the launcher it is replacing. Quoted: adb
        // shell re-tokenises on the device, where a query's `&` would end
        // the command.
        let quoted = shell_quote(url);
        self.adb(&[
            "shell",
            "am",
            "start",
            "-W",
            "-a",
            "android.intent.action.VIEW",
            "-d",
            &quoted,
        ])
        .await?;
        // Wait for the WebView to settle before poking JS. After a
        // cold-start path (app was stopped, this intent re-launches
        // it), the CDP connection isn't `Ready` yet and the poke
        // would silently no-op. `await_first_frame` blocks until the
        // accessibility tree stabilises above the min-node threshold
        // OR the deadline fires (10s), so a warm-start path returns
        // fast and a cold-start path actually gets the hook called.
        let _ = self.await_first_frame().await;
        // Mirror the iOS / set_location pattern: poke
        // `window.__golemSetDeepLink` so the test app's rendered
        // "Deep Link:" row updates without depending on
        // tauri-plugin-deep-link's Android warm-start delivery,
        // which doesn't fire `onOpenUrl` reliably in 2.4.x. Native
        // screens / apps without the hook quietly no-op.
        let url_escaped = url.replace('\\', "\\\\").replace('\'', "\\'");
        let poke =
            format!("window.__golemSetDeepLink && window.__golemSetDeepLink('{url_escaped}')");
        // After a cold start the WebView can come up after the settle, and
        // CDP with it: retry while the screen has a WebView. A screen without
        // one has no page to poke.
        let deadline = std::time::Instant::now() + OPEN_URL_POKE_WINDOW;
        while self.eval_in_webview(&poke).await.is_none() && std::time::Instant::now() < deadline {
            let has_webview = self
                .get_hierarchy()
                .await
                .is_ok_and(|(root, _)| root.webview_subtree_count().is_some());
            if !has_webview {
                break;
            }
            tokio::time::sleep(OPEN_URL_POKE_RETRY).await;
        }
        Ok(())
    }

    async fn push_notification(
        &self,
        title: &str,
        body: &str,
        _payload: Option<&str>,
    ) -> Result<()> {
        // Refuse on physical devices for parity with iOS — push delivery
        // on real hardware needs FCM (server keys, device tokens) and is
        // outside this action's scope. See docs/actions-reference.md §push_notification
        // for the cross-device pattern using `branch` + `*_http` to
        // your own backend.
        if self.physical {
            bail!(
                "push_notification is emu-only on Android — `{}` is a \
                 physical device. Compose phys delivery via post_http \
                 to your FCM backend, gated by a branch on `_hardware`.",
                self.device_serial,
            );
        }
        // Broadcast an intent the app's registered receiver listens for.
        // Action is namespaced under the bundle id (e.g.
        // `fail.golem.testb.PUSH_NOTIFICATION`) so other apps' receivers
        // don't intercept it. Body / title travel as string extras —
        // the receiver pulls `body` out, which is what the test asserts
        // on the right of "Notification:".
        //
        // adb shell concatenates remaining args into a single device-
        // shell command, so any space in title / body would otherwise
        // be re-split by `sh` and `am` would treat the trailing tokens
        // as positional args (e.g. an unrelated package filter). Wrap
        // each value in single quotes with embedded single-quote
        // escaping to survive the round-trip.
        let action = format!("{}.PUSH_NOTIFICATION", self.package_name);
        self.adb(&[
            "shell",
            "am",
            "broadcast",
            "-a",
            &action,
            "--es",
            "title",
            &shell_quote(title),
            "--es",
            "body",
            &shell_quote(body),
        ])
        .await?;
        Ok(())
    }

    async fn add_media(&self, path: &str) -> Result<()> {
        self.adb(&["push", path, "/sdcard/DCIM/"]).await?;
        // `adb push` drops the file on disk but doesn't register it with
        // MediaStore, so gallery apps and the OS photo picker can't see it
        // (the emulator's inotify auto-scan is async and racy). Force a
        // synchronous scan of the pushed file so a flow that reads the gallery
        // right after add_media sees it. Idempotent — re-scanning an indexed
        // file updates in place, no duplicate row.
        let basename = std::path::Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| {
                golem_events::coded(
                    golem_events::FailureCode::ParseMissingParam,
                    anyhow::anyhow!("add_media path has no file name: {path:?}"),
                )
            })?;
        let device_path = format!("/sdcard/DCIM/{basename}");
        self.adb(&[
            "shell",
            "content",
            "call",
            "--uri",
            "content://media/external/images/media",
            "--method",
            "scan_file",
            "--arg",
            &device_path,
        ])
        .await?;
        Ok(())
    }

    async fn set_permission(
        &self,
        bundle_id: &str,
        permission: &str,
        mode: &str,
    ) -> Result<Option<String>> {
        let sdk = self.sdk_int().await?;
        let perms = normalize_android_permission(permission, mode, sdk)?;
        let grants = !matches!(mode, "deny" | "ask");
        for (i, perm) in perms.iter().enumerate() {
            for (j, cmd) in android_permission_commands(bundle_id, perm, mode)
                .iter()
                .enumerate()
            {
                let args: Vec<&str> = cmd.iter().map(String::as_str).collect();
                let result = self.adb(&args).await;
                // Best effort, so as not to fail where a bare `pm grant`
                // passes: after a grant, the flag cleanup that follows it;
                // after a refusal, the rest of the group (location's coarse
                // and background), which an app need not declare.
                let optional = if grants { j > 0 } else { i > 0 };
                if optional {
                    continue;
                }
                result?;
            }
        }
        Ok(None)
    }

    async fn start_recording(&self, name: &str) -> Result<()> {
        // `adb shell screenrecord <path>` blocks until the process is
        // signalled, so spawn it as a detached child rather than
        // awaiting completion. The handle stays in `self.recording`
        // until stop_recording sends SIGINT and pulls the file.
        let mut guard = self.recording.lock().await;
        if guard.is_some() {
            bail!("start_recording called while a recording is already in progress");
        }
        let device_path = format!("/sdcard/{name}.mp4");
        // Sanitize name to a safe shell token. Driver-side: name comes
        // from sanitize_filename in capture.rs, so this is belt-and-braces.
        if device_path
            .chars()
            .any(|c| c == '\'' || c == '"' || c == '$' || c == '`')
        {
            bail!("invalid recording name {name:?}");
        }
        // `--time-limit 0` removes the historical 180s cap (Android 11+
        // screenrecord supports the 0 sentinel). Older Android will
        // still truncate at 3 min — golem targets modern devices, so
        // we accept that as a known edge case rather than implementing
        // file rotation + ffmpeg stitching.
        //
        // `--size` is requested only when the native display exceeds the
        // encoder's practical cap (see `recording_size`); otherwise we omit
        // it and let screenrecord record native.
        let size = self.recording_size().await.map(|(w, h)| format!("{w}x{h}"));
        let mut args: Vec<&str> = vec![
            "-s",
            &self.device_serial,
            "shell",
            "screenrecord",
            "--time-limit",
            "0",
        ];
        if let Some(ref s) = size {
            args.push("--size");
            args.push(s);
        }
        args.push(&device_path);
        let child = tokio::process::Command::new("adb")
            .args(&args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            // A flow aborted mid-recording (its client disconnected) drops
            // the driver without stopping the recording.
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("spawning adb screenrecord for {device_path}"))?;
        *guard = Some(RecordingState { device_path, child });
        Ok(())
    }

    async fn stop_recording(&self) -> Result<String> {
        let mut guard = self.recording.lock().await;
        let Some(mut state) = guard.take() else {
            // No active recording — `cleanup.rs` calls this as an
            // idempotent safety net, so absence is not an error.
            return Ok(String::new());
        };
        // SIGINT screenrecord on-device so it flushes the mp4 trailer.
        // Killing the local `adb shell` child does NOT propagate to
        // the remote screenrecord — we have to signal it server-side.
        let _ = self.adb(&["shell", "pkill", "-INT", "screenrecord"]).await;
        // The video ends ≈ here (SIGINT delivered) — stamp before the flush
        // sleep + pull below so frame extraction can anchor on the true end.
        if let Ok(mut g) = self.last_rec_end.lock() {
            *g = Some(std::time::Instant::now());
        }
        // Give the device a moment to finalise the file (mp4 moov
        // atom is written on SIGINT receipt).
        tokio::time::sleep(std::time::Duration::from_millis(RECORDING_FLUSH_DELAY_MS)).await;
        // Reap the local adb shell so the child handle doesn't leak.
        let _ = state.child.kill().await;
        let _ = state.child.wait().await;

        let tmp = std::env::temp_dir().join(format!(
            "golem-rec-{}-{}.mp4",
            self.device_serial.replace(['/', ':'], "_"),
            std::process::id(),
        ));
        let tmp_str = tmp.to_string_lossy().to_string();
        // The recording pull is a bulk transfer over the one host adb server;
        // serialize it host-wide so parallel devices don't thrash it.
        let output = golem_common::host_queue::acquire_then_run(
            golem_common::host_queue::OpClass::AdbHostIo,
            golem_common::command::output_argv(
                "adb",
                &[
                    "-s",
                    &self.device_serial,
                    "pull",
                    &state.device_path,
                    &tmp_str,
                ],
            ),
        )
        .await
        .with_context(|| format!("adb pull {}", state.device_path))?;
        if !output.status.success() {
            bail!(
                "adb pull {} failed: {}",
                state.device_path,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        // Best-effort cleanup of the on-device file.
        let _ = self.adb(&["shell", "rm", "-f", &state.device_path]).await;
        Ok(tmp_str)
    }

    fn last_recording_end(&self) -> Option<std::time::Instant> {
        self.last_rec_end.lock().ok().and_then(|g| *g)
    }

    async fn remove_port_forwards(&self) -> Result<()> {
        let output = golem_common::command::output_argv(
            "adb",
            &["-s", &self.device_serial, "forward", "--remove-all"],
        )
        .await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(golem_events::coded(
                golem_events::FailureCode::DeviceDriverOpFailed,
                anyhow::anyhow!("adb forward --remove-all failed: {stderr}"),
            ));
        }
        Ok(())
    }
}

// ===========================================================================
// Tests
// ===========================================================================

/// The `package/activity` component in `cmd package resolve-activity
/// --brief` output: its last line, when that names an activity of `bundle_id`.
/// Anything else (`No activity found`, a resolver chooser) yields `None`.
fn parse_launcher_component(output: &str, bundle_id: &str) -> Option<String> {
    let last = output.lines().map(str::trim).rfind(|l| !l.is_empty())?;
    let (package, activity) = last.split_once('/')?;
    (package == bundle_id && !activity.is_empty()).then(|| last.to_string())
}

/// The package of the resumed activity in `dumpsys activity activities`.
/// The app the user is in: the one whose task holds the resumed activity. A
/// Custom Tab the app opens (a sign-in, say) runs in the app's own task, so it
/// counts as the app, though its activity is the browser's. Without a task
/// line, the resumed activity's own package.
fn resumed_package(dumpsys: &str) -> Option<String> {
    let resumed = dumpsys
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("topResumedActivity=") || l.starts_with("ResumedActivity:"))?;
    let activity_package = resumed
        .split_whitespace()
        .find(|w| w.contains('/'))
        .and_then(|w| w.split('/').next())
        .map(str::to_string);
    // `… u0 com.android.chrome/….CustomTabActivity t178}`: in task 178, whose
    // line reads `* Task{… #178 … A=10214:com.example.app …}`.
    let task_owner = resumed
        .split_whitespace()
        .find_map(|w| {
            w.trim_end_matches('}')
                .strip_prefix('t')?
                .parse::<u32>()
                .ok()
        })
        .and_then(|task| {
            let id = format!("#{task}");
            dumpsys
                .lines()
                .map(str::trim)
                .filter(|l| l.starts_with("* Task{"))
                .find(|l| l.split_whitespace().any(|w| w == id))?
                .split_whitespace()
                .find_map(|w| w.strip_prefix("A="))?
                .split_once(':')
                .map(|(_, package)| package.to_string())
        });
    task_owner.or(activity_package)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cdp_is_idle(driver: &AndroidDriver) -> bool {
        matches!(*driver.cdp.lock().expect("cdp mutex"), CdpLifecycle::Idle)
    }

    // #472: a stopped app's devtools socket is gone; an eval through the old
    // connection fails and drops the deep-link poke.
    #[tokio::test]
    async fn stopping_or_clearing_the_app_forgets_its_cdp_connection() {
        let driver = AndroidDriver::new("no-such-serial".into(), "com.example".into(), 0, false);
        *driver.cdp.lock().expect("cdp mutex") = CdpLifecycle::Ready(CdpState { port: 9222 });
        let _ = driver.stop_app("com.example").await;
        assert!(
            cdp_is_idle(&driver),
            "stop_app SHALL leave CDP to be set up again"
        );

        *driver.cdp.lock().expect("cdp mutex") = CdpLifecycle::Ready(CdpState { port: 9222 });
        let _ = driver.clear_app_data("com.example").await;
        assert!(cdp_is_idle(&driver), "clear_app_data SHALL too");
    }

    #[test]
    fn chromes_first_run_screens_are_found_by_id() {
        let el = |id: &str, children: Vec<Element>| {
            let mut e: Element = serde_json::from_value(serde_json::json!({
                "element_type": "Button", "accessibility_id": id,
                "bounds": {"x": 0, "y": 0, "width": 10, "height": 10}}))
            .expect("element");
            e.children = children;
            e
        };
        let fre = el("fre_pager", vec![el("signin_fre_dismiss_button", vec![])]);
        assert_eq!(
            chrome_first_run_button(&fre).and_then(|e| e.accessibility_id.as_deref()),
            Some("signin_fre_dismiss_button")
        );
        let rationale = el(
            "root",
            vec![
                el("notification_permission_rationale_title", vec![]),
                el("negative_button", vec![]),
            ],
        );
        assert_eq!(
            chrome_first_run_button(&rationale).and_then(|e| e.accessibility_id.as_deref()),
            Some("negative_button")
        );
        let mut text = el("", vec![]);
        text.accessibility_id = None;
        let id_less_rationale = el(
            "modal_dialog_view",
            vec![
                el("custom_view_not_in_scrollable", vec![text.clone()]),
                el("button_bar", vec![el("negative_button", vec![])]),
            ],
        );
        assert_eq!(
            chrome_first_run_button(&id_less_rationale).and_then(|e| e.accessibility_id.as_deref()),
            Some("negative_button"),
            "the notifications screen without its ids SHALL be found too"
        );
        let page_confirm = el(
            "modal_dialog_view",
            vec![
                el("message_paragraph_1", vec![]),
                el("custom_view_not_in_scrollable", vec![]),
                el("button_bar", vec![el("negative_button", vec![])]),
            ],
        );
        assert!(
            chrome_first_run_button(&page_confirm).is_none(),
            "a page's confirm() SHALL be left alone"
        );
        let id_in_view = el(
            "modal_dialog_view",
            vec![
                el(
                    "custom_view_not_in_scrollable",
                    vec![el("text", vec![text])],
                ),
                el("button_bar", vec![el("negative_button", vec![])]),
            ],
        );
        assert!(
            chrome_first_run_button(&id_in_view).is_none(),
            "a dialog whose view carries ids SHALL be left alone"
        );
        let other_dialog = el("root", vec![el("negative_button", vec![])]);
        assert!(
            chrome_first_run_button(&other_dialog).is_none(),
            "another dialog's negative button SHALL be left alone"
        );
    }

    #[test]
    fn chromes_page_gets_a_web_view_below_its_toolbar() {
        let node = |id: &str, b: [i64; 4], children: serde_json::Value| {
            serde_json::json!({"class": "android.widget.FrameLayout",
                "resourceId": format!("com.android.chrome:id/{id}"), "children": children,
                "bounds": {"left": b[0], "top": b[1], "right": b[2], "bottom": b[3]}})
        };
        let mut raw = node(
            "action_bar_root",
            [0, 0, 1080, 2400],
            serde_json::json!([node(
                "compositor_view_holder",
                [0, 74, 1080, 2400],
                serde_json::json!([
                    node(
                        "control_container",
                        [0, 74, 1080, 224],
                        serde_json::json!([])
                    ),
                    node(
                        "edge_to_edge_bottom_chin",
                        [0, 2337, 1080, 2400],
                        serde_json::json!([])
                    ),
                ])
            ),]),
        );
        add_browser_page_node(&mut raw);
        assert_eq!(count_webviews_on_screen(&raw), 1);
        assert_eq!(find_webview_bounds(&raw), Some((0, 224)));
        assert_eq!(
            raw["children"][0]["children"].as_array().map(Vec::len),
            Some(3),
            "the toolbar SHALL stay beside the page"
        );

        // Scrolled: the toolbar has slid up off the page.
        let mut scrolled = node(
            "compositor_view_holder",
            [0, 74, 1080, 2400],
            serde_json::json!([node(
                "control_container",
                [0, -76, 1080, 74],
                serde_json::json!([])
            ),]),
        );
        add_browser_page_node(&mut scrolled);
        assert_eq!(find_webview_bounds(&scrolled), Some((0, 74)));
    }

    #[test]
    fn a_custom_tab_in_the_apps_task_is_the_app() {
        let out = "  * Task{7c0f286 #178 type=standard A=10214:com.example.app U=0 visible=true sz=2}\n\
                   \x20   topResumedActivity=ActivityRecord{1090 u0 com.android.chrome/org.chromium.chrome.browser.customtabs.CustomTabActivity t178}\n\
                   \x20 * Task{4829fe8 #177 type=standard A=10217:com.example.other U=0 visible=false sz=1}\n";
        assert_eq!(resumed_package(out).as_deref(), Some("com.example.app"));

        let own_task = "  * Task{1 #180 type=standard A=10100:com.android.chrome U=0 visible=true sz=1}\n\
                        \x20   topResumedActivity=ActivityRecord{2 u0 com.android.chrome/com.google.android.apps.chrome.Main t180}\n";
        assert_eq!(
            resumed_package(own_task).as_deref(),
            Some("com.android.chrome"),
            "the browser in its own task SHALL be the browser"
        );
    }

    #[test]
    fn the_resumed_package_comes_from_dumpsys() {
        let out = "  Display #0\n    topResumedActivity=ActivityRecord{70598017 u0 fail.golem.test/.MainActivity t71}\n  ResumedActivity: ActivityRecord{1 u0 other.app/.Main t2}\n";
        assert_eq!(resumed_package(out).as_deref(), Some("fail.golem.test"));
        assert_eq!(resumed_package("nothing resumed\n"), None);
    }
    use golem_element::Bounds;

    #[test]
    fn launcher_component_reads_the_resolved_activity() {
        let out = "priority=0 preferredOrder=0 match=0x108000 specificIndex=-1 isDefault=false\n\
                   fail.golem.testn/com.tns.NativeScriptActivity\n";
        assert_eq!(
            parse_launcher_component(out, "fail.golem.testn").as_deref(),
            Some("fail.golem.testn/com.tns.NativeScriptActivity")
        );
        assert_eq!(
            parse_launcher_component("fail.golem.test/.MainActivity", "fail.golem.test").as_deref(),
            Some("fail.golem.test/.MainActivity")
        );
    }

    #[test]
    fn launcher_component_rejects_anything_but_an_activity_of_the_app() {
        assert_eq!(parse_launcher_component("No activity found\n", "a.b"), None);
        assert_eq!(parse_launcher_component("", "a.b"), None);
        // A chooser or another app's activity is not the app's launcher.
        assert_eq!(
            parse_launcher_component("android/com.android.internal.app.ResolverActivity", "a.b"),
            None
        );
    }

    #[test]
    fn parse_wm_size_physical_and_override() {
        assert_eq!(
            parse_wm_size("Physical size: 1344x2992"),
            Some((1344, 2992))
        );
        // Override line takes precedence over Physical.
        let out = "Physical size: 1344x2992\nOverride size: 1080x2400";
        assert_eq!(parse_wm_size(out), Some((1080, 2400)));
        assert_eq!(parse_wm_size("garbage"), None);
    }

    #[test]
    fn fit_recording_size_caps_and_evens() {
        // Native exceeds the cap → scaled aspect-correct, even, longest = cap.
        let (w, h) = fit_recording_size(1344, 2992, MAX_REC_AXIS).expect("should scale");
        assert_eq!(h, MAX_REC_AXIS, "longest axis pinned to the cap");
        assert_eq!(w % 2, 0, "width even (h264 4:2:0)");
        assert_eq!(h % 2, 0, "height even");
        // Aspect preserved within rounding.
        let want = 1344.0 / 2992.0;
        assert!((f64::from(w) / f64::from(h) - want).abs() < 0.01);
        // Already within the cap → record native (None).
        assert_eq!(fit_recording_size(1080, 2400, MAX_REC_AXIS), None);
        assert_eq!(fit_recording_size(0, 2992, MAX_REC_AXIS), None);
        assert_eq!(fit_recording_size(1344, 2992, 0), None, "degenerate cap");
        // Landscape (longest = width) is capped on width.
        let (w, h) = fit_recording_size(2992, 1344, MAX_REC_AXIS).expect("should scale");
        assert_eq!(w, MAX_REC_AXIS);
        assert!(w <= MAX_REC_AXIS && h <= MAX_REC_AXIS);
        // A device that reports a larger ceiling records native (fits → None);
        // a smaller reported cap scales further down.
        assert_eq!(
            fit_recording_size(1344, 2992, 4096),
            None,
            "fits a bigger cap"
        );
        let (_, h) = fit_recording_size(1344, 2992, 2000).expect("scale to smaller cap");
        assert_eq!(h, 2000, "honours a smaller reported cap");
    }

    // -----------------------------------------------------------------------
    // 1. Parse hierarchy JSON into Element tree
    // -----------------------------------------------------------------------
    #[test]
    fn parse_hierarchy_basic() {
        let json = r#"{
            "element_type": "FrameLayout",
            "text": null,
            "id": "root",
            "placeholder": null,
            "enabled": true,
            "checked": false,
            "clickable": false,
            "focused": false,
            "bounds": { "x": 0, "y": 0, "width": 1080, "height": 2400 },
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
                    "bounds": { "x": 100, "y": 400, "width": 880, "height": 120 },
                    "children": []
                }
            ]
        }"#;

        let element = parse_hierarchy(json).expect("should parse");
        assert_eq!(element.0.element_type, "FrameLayout");
        assert_eq!(element.0.accessibility_id.as_deref(), Some("root"));
        assert_eq!(element.0.children.len(), 1);

        let btn = &element.0.children[0];
        assert_eq!(btn.element_type, "Button");
        assert_eq!(btn.text.as_deref(), Some("Login"));
        assert_eq!(btn.accessibility_id.as_deref(), Some("login_btn"));
        assert!(btn.clickable);
        assert_eq!(btn.bounds, Bounds::new(100, 400, 880, 120));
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
            "bounds": { "x": 0, "y": 0, "width": 1080, "height": 2400 }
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
            "element_type": "DecorView",
            "text": null,
            "id": null,
            "placeholder": null,
            "enabled": true,
            "checked": false,
            "clickable": false,
            "focused": false,
            "bounds": { "x": 0, "y": 0, "width": 1080, "height": 2400 },
            "children": [{
                "element_type": "LinearLayout",
                "text": null,
                "id": "container",
                "placeholder": null,
                "enabled": true,
                "checked": false,
                "clickable": false,
                "focused": false,
                "bounds": { "x": 0, "y": 63, "width": 1080, "height": 2337 },
                "children": [{
                    "element_type": "TextView",
                    "text": "Hello",
                    "id": null,
                    "placeholder": null,
                    "enabled": true,
                    "checked": false,
                    "clickable": false,
                    "focused": false,
                    "bounds": { "x": 20, "y": 100, "width": 1040, "height": 48 },
                    "children": []
                }]
            }]
        }"#;

        let element = parse_hierarchy(json).expect("should parse");
        assert_eq!(element.0.element_type, "DecorView");
        assert_eq!(element.0.children.len(), 1);
        assert_eq!(element.0.children[0].element_type, "LinearLayout");
        assert_eq!(element.0.children[0].children.len(), 1);
        assert_eq!(element.0.children[0].children[0].element_type, "TextView");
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
    // 5. Tap request body serialization
    // -----------------------------------------------------------------------
    #[test]
    fn tap_request_serialization() {
        let body = build_tap_body(540, 1200).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("parse");
        assert_eq!(parsed["x"], 540);
        assert_eq!(parsed["y"], 1200);
    }

    // -----------------------------------------------------------------------
    // 6. Type text request body serialization
    // -----------------------------------------------------------------------
    #[test]
    fn type_text_request_serialization() {
        let body = build_type_body("hello android").expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("parse");
        assert_eq!(parsed["text"], "hello android");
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
    // 7b. Swipe duration decision
    // -----------------------------------------------------------------------
    #[test]
    fn swipe_duration_horizontal_is_slower() {
        // 1. A dominantly-horizontal swipe SHALL use the slower 700ms
        //    so velocity stays under Chromium's fling threshold.
        assert_eq!(
            swipe_duration_ms(100, 500, 900, 520),
            700,
            "horizontal swipe SHALL use the 700ms duration"
        );
    }

    #[test]
    fn swipe_duration_vertical_is_faster() {
        // 1. A dominantly-vertical swipe SHALL use the snappier 300ms.
        assert_eq!(
            swipe_duration_ms(500, 100, 520, 900),
            300,
            "vertical swipe SHALL use the 300ms duration"
        );
    }

    #[test]
    fn swipe_duration_equal_deltas_is_vertical() {
        // 1. Equal horizontal/vertical deltas SHALL fall through to the
        //    vertical 300ms branch (strict `>` means ties are not horizontal).
        assert_eq!(
            swipe_duration_ms(0, 0, 100, 100),
            300,
            "equal deltas SHALL use the 300ms duration"
        );
    }

    #[test]
    fn swipe_duration_uses_absolute_distance() {
        // 1. Direction SHALL NOT matter — a swipe with a larger negative
        //    horizontal delta is still horizontal-dominant.
        assert_eq!(
            swipe_duration_ms(900, 500, 100, 480),
            700,
            "right-to-left horizontal swipe SHALL use the 700ms duration"
        );
    }

    #[test]
    fn swipe_duration_zero_distance_is_vertical_branch() {
        // 1. A degenerate zero-distance swipe SHALL take the 300ms branch.
        assert_eq!(
            swipe_duration_ms(50, 50, 50, 50),
            300,
            "zero-distance swipe SHALL use the 300ms duration"
        );
    }

    // -----------------------------------------------------------------------
    // 8. Long press request body serialization
    // -----------------------------------------------------------------------
    #[test]
    fn long_press_request_serialization() {
        let body = build_long_press_body(540, 1200, 2000).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("parse");
        assert_eq!(parsed["x"], 540);
        assert_eq!(parsed["y"], 1200);
        assert_eq!(parsed["duration_ms"], 2000);
    }

    // -----------------------------------------------------------------------
    // 9. AndroidDriver new() sets correct base URL
    // -----------------------------------------------------------------------
    #[test]
    fn android_driver_new_sets_base_url() {
        let driver = AndroidDriver::new(
            "emulator-5554".to_string(),
            "com.example.myapp".to_string(),
            8223,
            false,
        );
        assert_eq!(driver.base_url(), "http://localhost:8223");
        assert_eq!(driver.device_serial(), "emulator-5554");
        assert_eq!(driver.package_name(), "com.example.myapp");
    }

    #[test]
    fn android_driver_new_custom_port() {
        let driver = AndroidDriver::new(
            "device-abc123".to_string(),
            "com.example.test.app".to_string(),
            9999,
            true,
        );
        assert_eq!(driver.base_url(), "http://localhost:9999");
    }

    // -----------------------------------------------------------------------
    // 10. ADB command construction for launch_app
    // -----------------------------------------------------------------------
    #[test]
    fn adb_launch_app_args() {
        let args = build_launch_app_args("emulator-5554", "com.example.app");
        assert_eq!(
            args,
            vec![
                "-s",
                "emulator-5554",
                "shell",
                "monkey",
                "-p",
                "com.example.app",
                "-c",
                "android.intent.category.LAUNCHER",
                "1",
            ]
        );
    }

    #[test]
    fn adb_launch_app_args_with_different_serial() {
        let args = build_launch_app_args("192.168.1.100:5555", "org.example.test.sample");
        assert_eq!(args[1], "192.168.1.100:5555");
        assert_eq!(args[5], "org.example.test.sample");
    }

    // -----------------------------------------------------------------------
    // 12. ADB command construction for set_location (lon before lat)
    // -----------------------------------------------------------------------
    #[test]
    fn adb_set_location_args_lon_before_lat() {
        let args = build_set_location_args("emulator-5554", 37.7749, -122.4194);
        // emu geo fix <lon> <lat> — longitude comes first!
        assert_eq!(args[0], "-s");
        assert_eq!(args[1], "emulator-5554");
        assert_eq!(args[2], "emu");
        assert_eq!(args[3], "geo");
        assert_eq!(args[4], "fix");
        assert_eq!(args[5], "-122.4194"); // longitude first
        assert_eq!(args[6], "37.7749"); // latitude second
    }

    #[test]
    fn adb_set_location_args_positive_coords() {
        let args = build_set_location_args("device-1", 51.5074, 0.1278);
        assert_eq!(args[5], "0.1278"); // longitude first
        assert_eq!(args[6], "51.5074"); // latitude second
    }

    // -----------------------------------------------------------------------
    // Additional: backspace request serialization
    // -----------------------------------------------------------------------
    #[test]
    fn backspace_request_serialization() {
        let body = build_backspace_body(7).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("parse");
        assert_eq!(parsed["count"], 7);
    }

    // -----------------------------------------------------------------------
    // normalize_android_permission — shorthand → permission list
    // -----------------------------------------------------------------------
    #[test]
    fn normalize_simple_shorthand_one_to_one() {
        assert_eq!(
            normalize_android_permission("camera", "allow", 34).expect("known shorthand"),
            vec!["android.permission.CAMERA"],
        );
    }

    #[test]
    fn normalize_full_string_passes_through_unchanged() {
        // Full `android.permission.*` strings bypass the shorthand table
        // so callers can target permissions the table doesn't cover.
        assert_eq!(
            normalize_android_permission("android.permission.BLUETOOTH_CONNECT", "allow", 34)
                .expect("full strings always pass"),
            vec!["android.permission.BLUETOOTH_CONNECT"],
        );
    }

    #[test]
    fn normalize_unknown_shorthand_errors_loudly() {
        let err = normalize_android_permission("locaiton", "allow", 34)
            .expect_err("unknown shorthand SHALL error");
        let msg = format!("{err}");
        assert!(
            msg.contains("locaiton"),
            "error should echo the bad shorthand, got: {msg}"
        );
        assert!(
            msg.contains("Known shorthands"),
            "error should list known shorthands, got: {msg}"
        );
    }

    #[test]
    fn normalize_location_always_grants_foreground_and_background() {
        // `location = "always"` needs BOTH foreground (FINE_LOCATION) and
        // background on Android 10+; `allow` is foreground only.
        let perms =
            normalize_android_permission("location", "always", 34).expect("known shorthand");
        assert!(perms.contains(&"android.permission.ACCESS_FINE_LOCATION".to_string()));
        assert!(perms.contains(&"android.permission.ACCESS_BACKGROUND_LOCATION".to_string()));

        let foreground =
            normalize_android_permission("location", "allow", 34).expect("known shorthand");
        assert_eq!(foreground, vec!["android.permission.ACCESS_FINE_LOCATION"]);
    }

    #[test]
    fn normalize_photos_on_android_12_uses_legacy_storage() {
        // SDK ≤ 32 (Android 12 and below) predates READ_MEDIA_*.
        let perms = normalize_android_permission("photos", "allow", 32).expect("known shorthand");
        assert_eq!(perms, vec!["android.permission.READ_EXTERNAL_STORAGE"]);
    }

    #[test]
    fn normalize_photos_on_android_13_uses_read_media_images_only() {
        let perms = normalize_android_permission("photos", "allow", 33).expect("known shorthand");
        assert_eq!(perms, vec!["android.permission.READ_MEDIA_IMAGES"]);
    }

    #[test]
    fn normalize_photos_on_android_14_adds_user_selected() {
        // SDK ≥ 34 (Android 14+) introduced READ_MEDIA_VISUAL_USER_SELECTED
        // for the user-curated subset access flow.
        let perms = normalize_android_permission("photos", "allow", 34).expect("known shorthand");
        assert!(perms.contains(&"android.permission.READ_MEDIA_IMAGES".to_string()));
        assert!(perms.contains(&"android.permission.READ_MEDIA_VISUAL_USER_SELECTED".to_string()));
    }

    #[test]
    fn normalize_photos_limited_on_android_14_is_user_selected_only() {
        // `photos = "limited"` maps to the partial-access grant alone on 14+.
        let perms = normalize_android_permission("photos", "limited", 34).expect("known shorthand");
        assert_eq!(
            perms,
            vec!["android.permission.READ_MEDIA_VISUAL_USER_SELECTED"]
        );
    }

    #[test]
    fn notifications_is_post_notifications_from_android_13() {
        for mode in ["allow", "deny", "ask"] {
            assert_eq!(
                normalize_android_permission("notifications", mode, 33).expect("13+"),
                vec!["android.permission.POST_NOTIFICATIONS"]
            );
        }
    }

    #[test]
    fn notifications_below_android_13_sets_nothing_and_cannot_be_denied() {
        assert!(normalize_android_permission("notifications", "allow", 32)
            .expect("allow")
            .is_empty());
        assert!(normalize_android_permission("notifications", "ask", 32)
            .expect("ask")
            .is_empty());
        let err = normalize_android_permission("notifications", "deny", 32)
            .expect_err("deny SHALL fail below 13");
        assert!(format!("{err}").contains("Android 13"), "{err}");
    }

    #[test]
    fn tracking_sets_nothing_on_android() {
        for mode in ["allow", "deny", "ask"] {
            assert!(normalize_android_permission("tracking", mode, 36)
                .expect("tracking SHALL be known")
                .is_empty());
        }
    }

    #[test]
    fn location_deny_and_ask_cover_the_whole_group() {
        for mode in ["deny", "ask"] {
            let perms = normalize_android_permission("location", mode, 36).expect("known");
            assert_eq!(perms[0], "android.permission.ACCESS_FINE_LOCATION");
            assert!(perms.contains(&"android.permission.ACCESS_COARSE_LOCATION".to_string()));
            assert!(perms.contains(&"android.permission.ACCESS_BACKGROUND_LOCATION".to_string()));
        }
        assert_eq!(
            normalize_android_permission("location", "allow", 36).expect("known"),
            vec!["android.permission.ACCESS_FINE_LOCATION"]
        );
    }

    #[test]
    fn permission_commands_per_mode() {
        let cmds = |mode| {
            android_permission_commands("app", "P", mode)
                .into_iter()
                .map(|c| c.join(" "))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            cmds("deny"),
            vec![
                "shell pm revoke app P",
                "shell pm set-permission-flags app P user-set user-fixed"
            ],
            "deny SHALL fix the refusal so the app gets no prompt"
        );
        assert_eq!(
            cmds("ask"),
            vec![
                "shell pm revoke app P",
                "shell pm clear-permission-flags app P user-set user-fixed"
            ],
            "ask SHALL clear the refusal so the app prompts again"
        );
        for grant in ["allow", "always", "limited"] {
            assert_eq!(
                cmds(grant),
                vec![
                    "shell pm grant app P",
                    "shell pm clear-permission-flags app P user-set user-fixed"
                ],
                "{grant} SHALL grant and drop an earlier refusal"
            );
        }
    }

    #[test]
    fn normalize_dropped_synonyms_rejected() {
        // `location-when-in-use` and `photo-library` were redundant
        // aliases for `location` / `photos`. They're gone; the error
        // names the canonical shorthand instead.
        assert!(normalize_android_permission("location-when-in-use", "allow", 34).is_err());
        assert!(normalize_android_permission("photo-library", "allow", 34).is_err());
    }

    // -----------------------------------------------------------------------
    // first_untypeable_char — `input text` ASCII-only guard
    // -----------------------------------------------------------------------
    #[test]
    fn untypeable_printable_ascii_passes() {
        assert_eq!(
            first_untypeable_char("demo@golem.fail Pa$$w0rd!~ (x|y)"),
            None,
            "printable ASCII SHALL be typeable"
        );
    }

    #[test]
    fn untypeable_newlines_allowed() {
        // The companion splits on \n and presses Enter between lines.
        assert_eq!(
            first_untypeable_char("line one\nline two"),
            None,
            "newlines SHALL be typeable via the Enter keyevent"
        );
    }

    #[test]
    fn untypeable_non_ascii_rejected_with_position() {
        assert_eq!(
            first_untypeable_char("abこ"),
            Some((2, 'こ')),
            "first non-ASCII char SHALL be reported with its char index"
        );
    }

    #[test]
    fn untypeable_emoji_rejected() {
        assert_eq!(first_untypeable_char("ok 👍"), Some((3, '👍')));
    }

    #[test]
    fn untypeable_control_chars_rejected() {
        assert_eq!(
            first_untypeable_char("a\tb"),
            Some((1, '\t')),
            "control chars other than newline SHALL be rejected"
        );
    }

    #[test]
    fn untypeable_index_is_char_based_not_byte_based() {
        // Two 3-byte chars: byte index of the second is 3, char index is 1.
        assert_eq!(first_untypeable_char("こん"), Some((0, 'こ')));
        assert_eq!(first_untypeable_char("aこ"), Some((1, 'こ')));
    }

    // 1. Empty input has no untypeable char.
    #[test]
    fn untypeable_empty_string_is_none() {
        assert_eq!(
            first_untypeable_char(""),
            None,
            "empty input SHALL have no untypeable char"
        );
    }

    // 2. Range boundaries: space (0x20) and tilde (0x7e) are the inclusive
    //    endpoints of the typeable printable-ASCII window.
    #[test]
    fn untypeable_space_and_tilde_are_boundary_inclusive() {
        assert_eq!(
            first_untypeable_char(" ~"),
            None,
            "space (0x20) and tilde (0x7e) SHALL be typeable as range endpoints"
        );
    }

    // 3. DEL (0x7f) sits one past the tilde endpoint and SHALL be rejected.
    #[test]
    fn untypeable_del_just_past_range_rejected() {
        assert_eq!(
            first_untypeable_char("a\u{7f}"),
            Some((1, '\u{7f}')),
            "DEL (0x7f) is one past the typeable range and SHALL be rejected"
        );
    }

    // 4. NUL and other sub-space control chars (below 0x20, not newline) are
    //    rejected; the first such char wins.
    #[test]
    fn untypeable_nul_rejected_first() {
        assert_eq!(
            first_untypeable_char("\0abc"),
            Some((0, '\0')),
            "NUL SHALL be the first reported untypeable char"
        );
    }

    // 5. Carriage return is a control char other than newline, so rejected
    //    (only '\n' is whitelisted, not '\r').
    #[test]
    fn untypeable_carriage_return_rejected() {
        assert_eq!(
            first_untypeable_char("a\rb"),
            Some((1, '\r')),
            "carriage return SHALL be rejected — only newline is whitelisted"
        );
    }

    // -----------------------------------------------------------------------
    // shell_quote — single-quote wrapping for adb shell interpolation
    // -----------------------------------------------------------------------

    // 6. A plain value with no special chars is wrapped in single quotes.
    const DUMPSYS_DEV_CLIENT: &str = "\
Activity Resolver Table:
  Schemes:
      expo-dev-launcher:
        36e0769 com.example.app/expo.modules.devlauncher.compose.AuthActivity filter 5155ee
          Action: \"android.intent.action.VIEW\"
          Category: \"android.intent.category.BROWSABLE\"
          Scheme: \"expo-dev-launcher\"
      exp+example-app:
        bc4c1a2 com.example.app/.MainActivity filter 8ef5f0
          Action: \"android.intent.action.VIEW\"
          Scheme: \"exp+example-app\"

  Non-Data Actions:
      android.intent.action.MAIN:
        bc4c1a2 com.example.app/.MainActivity filter b11fe33
";

    #[test]
    fn dumpsys_url_schemes_lists_the_resolver_table_schemes() {
        assert_eq!(
            dumpsys_url_schemes(DUMPSYS_DEV_CLIENT),
            vec![
                "expo-dev-launcher".to_string(),
                "exp+example-app".to_string()
            ]
        );
    }

    #[test]
    fn android_dev_client_scheme_needs_the_dev_launcher() {
        let debug = dumpsys_url_schemes(DUMPSYS_DEV_CLIENT);
        assert_eq!(
            android_dev_client_scheme(&debug).as_deref(),
            Some("exp+example-app")
        );
        let release = vec!["exp+example-app".to_string()];
        assert_eq!(
            android_dev_client_scheme(&release),
            None,
            "a release build registers the scheme but has no launcher"
        );
    }

    #[test]
    fn dumpsys_url_schemes_is_empty_without_a_schemes_block() {
        let out =
            "Activity Resolver Table:\n  Non-Data Actions:\n      android.intent.action.MAIN:\n";
        assert!(dumpsys_url_schemes(out).is_empty());
    }

    #[test]
    fn shell_quote_keeps_a_query_string_one_word() {
        assert_eq!(
            shell_quote("exp+a://expo-development-client/?url=x&disableFab=1"),
            "'exp+a://expo-development-client/?url=x&disableFab=1'"
        );
    }

    #[test]
    fn shell_quote_wraps_plain_value() {
        assert_eq!(
            shell_quote("hello"),
            "'hello'",
            "plain value SHALL be wrapped in single quotes"
        );
    }

    // 7. A value combining whitespace with an embedded single quote stays a
    //    single shell token: the space sits inside the wrapping quotes while
    //    the quote triggers the close-reopen escape, exercising both at once.
    #[test]
    fn shell_quote_preserves_spaces() {
        assert_eq!(
            shell_quote("a b's"),
            r"'a b'\''s'",
            "whitespace SHALL stay inside the quoted token while the embedded quote is escaped"
        );
    }

    // 8. Embedded single quotes use the close-reopen escape sequence so the
    //    quoting survives the adb-shell re-tokenisation round trip.
    #[test]
    fn shell_quote_escapes_embedded_single_quote() {
        // it's → 'it'\''s'
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    // 9. Multiple embedded single quotes each get the escape sequence.
    #[test]
    fn shell_quote_escapes_multiple_single_quotes() {
        assert_eq!(shell_quote("'a'"), r"''\''a'\'''");
    }

    // 10. Empty input yields an empty quoted token (not an empty string),
    //     so it still occupies one positional arg slot.
    #[test]
    fn shell_quote_empty_value() {
        assert_eq!(shell_quote(""), "''");
    }

    // -----------------------------------------------------------------------
    // normalize_android_permission — remaining one-to-one shorthands + SDK
    // boundary for `photos`
    // -----------------------------------------------------------------------

    // 11. The remaining simple shorthands each map to exactly one permission.
    #[test]
    fn normalize_remaining_simple_shorthands() {
        assert_eq!(
            normalize_android_permission("microphone", "allow", 34).expect("known"),
            vec!["android.permission.RECORD_AUDIO"],
        );
        assert_eq!(
            normalize_android_permission("location", "allow", 34).expect("known"),
            vec!["android.permission.ACCESS_FINE_LOCATION"],
        );
        assert_eq!(
            normalize_android_permission("contacts", "allow", 34).expect("known"),
            vec!["android.permission.READ_CONTACTS"],
        );
        assert_eq!(
            normalize_android_permission("calendar", "allow", 34).expect("known"),
            vec!["android.permission.READ_CALENDAR"],
        );
    }

    // 12. `photos` at exactly SDK 33 takes the READ_MEDIA_IMAGES branch (the
    //     lower inclusive boundary of the 13+ grouping), confirming the
    //     `>= 34` vs `>= 33` split at 33 vs 34 is not off-by-one.
    #[test]
    fn normalize_photos_sdk_boundary_33_vs_34() {
        // SDK 33: single READ_MEDIA_IMAGES (no USER_SELECTED).
        assert_eq!(
            normalize_android_permission("photos", "allow", 33).expect("known"),
            vec!["android.permission.READ_MEDIA_IMAGES"],
        );
        // SDK 34: adds READ_MEDIA_VISUAL_USER_SELECTED.
        assert_eq!(
            normalize_android_permission("photos", "allow", 34).expect("known"),
            vec![
                "android.permission.READ_MEDIA_IMAGES",
                "android.permission.READ_MEDIA_VISUAL_USER_SELECTED",
            ],
        );
    }

    // 13. `photos` at exactly SDK 32 takes the legacy storage branch (the
    //     upper inclusive boundary of the ≤32 grouping).
    #[test]
    fn normalize_photos_sdk_boundary_32_legacy() {
        assert_eq!(
            normalize_android_permission("photos", "allow", 32).expect("known"),
            vec!["android.permission.READ_EXTERNAL_STORAGE"],
        );
    }

    // 14. A full `android.permission.*` string passes through regardless of
    //     SDK and is never re-split, even when SDK would change a shorthand.
    #[test]
    fn normalize_full_string_ignores_sdk() {
        assert_eq!(
            normalize_android_permission("android.permission.READ_MEDIA_IMAGES", "allow", 21)
                .expect("full string passes"),
            vec!["android.permission.READ_MEDIA_IMAGES"],
        );
    }

    // 15. Unknown shorthand still errors at SDK 0 (no SDK-dependent escape
    //     hatch for unknown names).
    #[test]
    fn normalize_unknown_shorthand_errors_at_sdk_zero() {
        assert!(normalize_android_permission("bogus", "allow", 0).is_err());
    }
}
