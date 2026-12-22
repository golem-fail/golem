//! Mock [`PlatformDriver`] implementation for testing.

use crate::{common, GestureFinger, PlatformDriver, ScreenshotResult};
use async_trait::async_trait;
use golem_element::Element;
use golem_events::FailureCode;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

/// A per-method injected error. `code` optionally tags it with a
/// [`FailureCode`] (so the recovery state machine can classify companion
/// deaths); `on_calls`, when set, restricts the error to specific 1-based
/// invocation counts of that method (e.g. `[1]` fails only the first call,
/// `[1, 3]` fails the 1st and 3rd) so a test can script "fail then succeed"
/// without a bespoke driver. `None` fails every call.
#[derive(Clone)]
struct InjectedError {
    code: Option<FailureCode>,
    message: String,
    on_calls: Option<Vec<u32>>,
}

impl InjectedError {
    /// Build the error for the `count`-th (1-based) invocation, or `None` if
    /// this invocation should succeed.
    fn build(&self, count: u32) -> Option<anyhow::Error> {
        let fires = match &self.on_calls {
            None => true,
            Some(calls) => calls.contains(&count),
        };
        if !fires {
            return None;
        }
        let base = anyhow::anyhow!(self.message.clone());
        Some(match self.code {
            Some(c) => golem_events::coded(c, base),
            None => base,
        })
    }
}

/// Mock driver for testing — records calls and returns configured responses
pub struct MockPlatformDriver {
    /// The hierarchy to return from get_hierarchy()
    pub hierarchy: Mutex<Element>,
    /// Record of all method calls (method_name, args)
    pub calls: Mutex<Vec<(String, Vec<String>)>>,
    /// Simulated soft-keyboard height — non-zero means "keyboard up".
    /// Cleared when `hide_keyboard()` is called, mirroring real driver
    /// behaviour. Mutate via `set_keyboard_height` only.
    keyboard_height: Mutex<i32>,
    /// Per-method injected errors. Keyed by the canonical trait method
    /// name; when present, that method returns an `Err` (optionally coded, and
    /// optionally only on specific invocation counts) before doing anything
    /// else. Empty by default (no errors).
    errors: Mutex<HashMap<String, InjectedError>>,
    /// Last port passed to `reconnect`, for assertions. `None` until a
    /// reconnect happens.
    reconnect_port: Mutex<Option<u16>>,
    /// Queue of hierarchies for `get_hierarchy` to pop FIFO. When empty,
    /// `get_hierarchy` falls back to the steady `hierarchy` field, so
    /// single-hierarchy tests are unaffected. Empty by default.
    hierarchy_queue: Mutex<VecDeque<Element>>,
    /// Warning string `launch_app` returns as its `Some(_)` warning.
    /// `None` by default (launch returns `Ok(None)`).
    launch_warning: Mutex<Option<String>>,
    /// Path `stop_recording` returns. Defaults to the historical
    /// `"mock_recording.mp4"` so existing tests are unchanged.
    recording_path: Mutex<String>,
    /// Value `type_text`/`backspace` return as their post-mutation check.
    /// `None` by default (no verify signal, matching a driver that didn't
    /// run the check); set to `Some(true)` to simulate an un-verified
    /// mutation (slow IME) or `Some(false)` a verified one.
    type_verify: Mutex<Option<bool>>,
    /// What `accept_system_alert` and `dismiss_system_alert` answer.
    /// `NoAlert` by default (matches the trait default: no system-alert
    /// layer). Set via `set_system_alert`.
    system_alert: Mutex<crate::SystemAlertAnswer>,
    /// Permissions whose setting `permission_restarts_companion` reports
    /// as killing the companion. Empty by default.
    companion_killing_permissions: Mutex<Vec<String>>,
    /// How long `get_hierarchy` sleeps before it answers, to model a busy
    /// device. Zero by default.
    hierarchy_delay: Mutex<std::time::Duration>,
    request_timeout: Mutex<Option<std::time::Duration>>,
    tap_delay: Mutex<std::time::Duration>,
    /// What `app_running` and `foreground_app` return. `None` (cannot
    /// tell) by default.
    app_running: Mutex<Option<bool>>,
    /// What `companion_alive` returns. `None` (cannot tell) by default.
    companion_alive: Mutex<Option<bool>>,
    /// What `wait_until_free` answers.
    frees_up: Mutex<Option<bool>>,
    foreground: Mutex<Option<String>>,
    /// What `anr_packages_since` returns. Empty by default.
    anr_packages: Mutex<Vec<String>>,
    /// What `dev_client_scheme` returns.
    dev_client_scheme: Mutex<Option<String>>,
}

/// Map a caller-supplied method name to the canonical trait method name
/// used as the error-map key. Accepts both the real trait method names
/// and the conventional shorthands (`clear_data`, `swipe`).
fn canonical_method_name(method: &str) -> &str {
    match method {
        "clear_data" => "clear_app_data",
        "swipe" => "swipe_coords",
        other => other,
    }
}

impl MockPlatformDriver {
    /// Create a mock driver that starts with `hierarchy` as its steady-state
    /// tree (returned by `get_hierarchy` once the `hierarchy_queue` is
    /// empty) and no injected errors, keyboard height, or call history.
    pub fn new(hierarchy: Element) -> Self {
        Self {
            hierarchy: Mutex::new(hierarchy),
            calls: Mutex::new(Vec::new()),
            keyboard_height: Mutex::new(0),
            errors: Mutex::new(HashMap::new()),
            reconnect_port: Mutex::new(None),
            hierarchy_queue: Mutex::new(VecDeque::new()),
            launch_warning: Mutex::new(None),
            app_running: Mutex::new(None),
            companion_alive: Mutex::new(None),
            frees_up: Mutex::new(None),
            foreground: Mutex::new(None),
            recording_path: Mutex::new("mock_recording.mp4".to_string()),
            type_verify: Mutex::new(None),
            system_alert: Mutex::new(crate::SystemAlertAnswer::NoAlert),
            hierarchy_delay: Mutex::new(std::time::Duration::ZERO),
            request_timeout: Mutex::new(None),
            tap_delay: Mutex::new(std::time::Duration::ZERO),
            companion_killing_permissions: Mutex::new(Vec::new()),
            anr_packages: Mutex::new(Vec::new()),
            dev_client_scheme: Mutex::new(None),
        }
    }

    /// Set the packages `anr_packages_since` reports as not responding.
    pub fn set_anr_packages(&self, packages: &[&str]) {
        *self.anr_packages.lock().expect("lock poisoned") =
            packages.iter().map(|p| p.to_string()).collect();
    }

    /// Set what `companion_alive` returns.
    pub fn set_companion_alive(&self, alive: Option<bool>) {
        *self.companion_alive.lock().expect("lock poisoned") = alive;
    }

    /// Set what `wait_until_free` answers after a timed-out request.
    pub fn set_frees_up(&self, frees: Option<bool>) {
        *self.frees_up.lock().expect("lock poisoned") = frees;
    }

    /// Make setting `permission` report that it kills the companion.
    pub fn set_permission_restarts_companion(&self, permission: &str) {
        self.companion_killing_permissions
            .lock()
            .expect("lock poisoned")
            .push(permission.to_string());
    }

    /// Make `get_hierarchy` sleep for `delay` before it answers.
    pub fn set_hierarchy_delay(&self, delay: std::time::Duration) {
        *self.hierarchy_delay.lock().expect("lock poisoned") = delay;
    }

    /// Make `tap` sleep for `delay` before it answers.
    pub fn set_tap_delay(&self, delay: std::time::Duration) {
        *self.tap_delay.lock().expect("lock poisoned") = delay;
    }

    pub fn set_hierarchy(&self, hierarchy: Element) {
        *self.hierarchy.lock().expect("lock poisoned") = hierarchy;
    }

    /// Set the simulated keyboard height. Zero = hidden.
    pub fn set_keyboard_height(&self, height: i32) {
        *self.keyboard_height.lock().expect("lock poisoned") = height;
    }

    /// Get all recorded calls
    pub fn get_calls(&self) -> Vec<(String, Vec<String>)> {
        self.calls.lock().expect("lock poisoned").clone()
    }

    /// Clear recorded calls
    pub fn clear_calls(&self) {
        self.calls.lock().expect("lock poisoned").clear();
    }

    fn record_call(&self, method: &str, args: Vec<String>) {
        self.calls
            .lock()
            .expect("lock poisoned")
            .push((method.to_string(), args));
    }

    /// Inject an uncoded error: the named trait method returns
    /// `Err(anyhow!(message))` on every call. Accepts the real trait method
    /// names plus the shorthands `clear_data` (→ `clear_app_data`) and
    /// `swipe` (→ `swipe_coords`).
    pub fn set_error(&self, method: &str, message: &str) {
        self.insert_error(
            method,
            InjectedError {
                code: None,
                message: message.to_string(),
                on_calls: None,
            },
        );
    }

    /// Inject a *coded* error on every call — used to simulate a companion
    /// death (e.g. `DeviceCompanionUnreachable`) the recovery machine can
    /// classify.
    pub fn set_error_coded(&self, method: &str, code: FailureCode, message: &str) {
        self.insert_error(
            method,
            InjectedError {
                code: Some(code),
                message: message.to_string(),
                on_calls: None,
            },
        );
    }

    /// Inject a coded error that fires only on the given 1-based invocation
    /// counts of `method` (e.g. `&[1]` = first call only, `&[1, 3]` = 1st and
    /// 3rd). Lets a test script "die, then succeed on retry" deterministically.
    pub fn set_error_on_calls(
        &self,
        method: &str,
        code: FailureCode,
        message: &str,
        on_calls: &[u32],
    ) {
        self.insert_error(
            method,
            InjectedError {
                code: Some(code),
                message: message.to_string(),
                on_calls: Some(on_calls.to_vec()),
            },
        );
    }

    fn insert_error(&self, method: &str, err: InjectedError) {
        self.errors
            .lock()
            .expect("lock poisoned")
            .insert(canonical_method_name(method).to_string(), err);
    }

    /// Clear a previously-injected error for the named method.
    pub fn clear_error(&self, method: &str) {
        self.errors
            .lock()
            .expect("lock poisoned")
            .remove(canonical_method_name(method));
    }

    /// Return the injected error for `method` as an `Err`, if one is set and
    /// fires on this invocation. `method` here is always the canonical trait
    /// method name. The invocation count is derived from how many times the
    /// method already appears in the call log (`record_call` runs first), so
    /// the current call is 1-based.
    fn check_error(&self, method: &str) -> anyhow::Result<()> {
        let inj = self
            .errors
            .lock()
            .expect("lock poisoned")
            .get(method)
            .cloned();
        let Some(inj) = inj else {
            return Ok(());
        };
        let count = self
            .calls
            .lock()
            .expect("lock poisoned")
            .iter()
            .filter(|(name, _)| name == method)
            .count() as u32;
        match inj.build(count) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Last port a `reconnect` call targeted, or `None` if never reconnected.
    pub fn reconnect_port(&self) -> Option<u16> {
        *self.reconnect_port.lock().expect("lock poisoned")
    }

    /// Enqueue a hierarchy. Successive `get_hierarchy()` calls pop the
    /// queue FIFO; once it empties, `get_hierarchy()` falls back to the
    /// steady `hierarchy` set via `new`/`set_hierarchy`.
    pub fn push_hierarchy(&self, hierarchy: Element) {
        self.hierarchy_queue
            .lock()
            .expect("lock poisoned")
            .push_back(hierarchy);
    }

    /// Set the warning string `launch_app` surfaces (as `Ok(Some(_))`).
    /// Set what `app_running` returns.
    pub fn set_app_running(&self, running: Option<bool>) {
        *self.app_running.lock().expect("lock poisoned") = running;
    }

    /// Set what `dev_client_scheme` returns.
    pub fn set_dev_client_scheme(&self, scheme: Option<&str>) {
        *self.dev_client_scheme.lock().expect("lock poisoned") = scheme.map(str::to_string);
    }

    /// Set what `foreground_app` returns.
    pub fn set_foreground_app(&self, bundle: Option<&str>) {
        *self.foreground.lock().expect("lock poisoned") = bundle.map(str::to_string);
    }

    pub fn set_launch_warning(&self, warning: &str) {
        *self.launch_warning.lock().expect("lock poisoned") = Some(warning.to_string());
    }

    /// Set the path `stop_recording` returns.
    pub fn set_recording_path(&self, path: &str) {
        *self.recording_path.lock().expect("lock poisoned") = path.to_string();
    }

    /// Set the post-mutation check `type_text`/`backspace` return.
    pub fn set_type_verify(&self, verify: Option<bool>) {
        *self.type_verify.lock().expect("lock poisoned") = verify;
    }

    /// Set what `accept_system_alert` and `dismiss_system_alert` answer.
    pub fn set_system_alert(&self, answer: crate::SystemAlertAnswer) {
        *self.system_alert.lock().expect("lock poisoned") = answer;
    }
}

#[async_trait]
impl PlatformDriver for MockPlatformDriver {
    fn set_request_timeout(&self, timeout: std::time::Duration) {
        *self.request_timeout.lock().expect("lock poisoned") = Some(timeout);
    }

    async fn anr_packages_since(
        &self,
        _since: std::time::SystemTime,
    ) -> anyhow::Result<Vec<String>> {
        Ok(self.anr_packages.lock().expect("lock poisoned").clone())
    }

    async fn get_hierarchy(&self) -> anyhow::Result<(Element, common::HierarchyMeta)> {
        self.record_call("get_hierarchy", vec![]);
        let delay = *self.hierarchy_delay.lock().expect("lock poisoned");
        // A tree read slower than the request timeout fails, as the
        // companion client's does.
        let limit = *self.request_timeout.lock().expect("lock poisoned");
        if let Some(limit) = limit.filter(|l| delay > *l) {
            tokio::time::sleep(limit).await;
            anyhow::bail!("get_hierarchy: request timed out after {limit:?}");
        }
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        self.check_error("get_hierarchy")?;
        let meta = common::HierarchyMeta {
            keyboard_height: *self.keyboard_height.lock().expect("lock poisoned"),
            ..common::HierarchyMeta::default()
        };
        let tree = {
            let mut queue = self.hierarchy_queue.lock().expect("lock poisoned");
            match queue.pop_front() {
                Some(t) => t,
                None => self.hierarchy.lock().expect("lock poisoned").clone(),
            }
        };
        Ok((tree, meta))
    }

    async fn tap(&self, x: i32, y: i32) -> anyhow::Result<()> {
        self.record_call("tap", vec![x.to_string(), y.to_string()]);
        let delay = *self.tap_delay.lock().expect("lock poisoned");
        tokio::time::sleep(delay).await;
        self.check_error("tap")?;
        Ok(())
    }

    async fn long_press(&self, x: i32, y: i32, duration_ms: u64) -> anyhow::Result<()> {
        self.record_call(
            "long_press",
            vec![x.to_string(), y.to_string(), duration_ms.to_string()],
        );
        self.check_error("long_press")?;
        Ok(())
    }

    async fn type_text(&self, text: &str) -> anyhow::Result<Option<bool>> {
        self.record_call("type_text", vec![text.to_string()]);
        self.check_error("type_text")?;
        Ok(*self.type_verify.lock().expect("lock poisoned"))
    }

    async fn backspace(&self, count: u32) -> anyhow::Result<Option<bool>> {
        self.record_call("backspace", vec![count.to_string()]);
        self.check_error("backspace")?;
        Ok(*self.type_verify.lock().expect("lock poisoned"))
    }

    async fn swipe_coords(
        &self,
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
    ) -> anyhow::Result<()> {
        self.record_call(
            "swipe_coords",
            vec![
                from_x.to_string(),
                from_y.to_string(),
                to_x.to_string(),
                to_y.to_string(),
            ],
        );
        self.check_error("swipe_coords")?;
        Ok(())
    }

    async fn pinch(&self, x: i32, y: i32, scale: f64, velocity: f64) -> anyhow::Result<()> {
        self.record_call(
            "pinch",
            vec![
                x.to_string(),
                y.to_string(),
                format!("{scale}"),
                format!("{velocity}"),
            ],
        );
        self.check_error("pinch")?;
        Ok(())
    }

    async fn gesture(&self, fingers: Vec<GestureFinger>) -> anyhow::Result<()> {
        let args: Vec<String> = fingers
            .iter()
            .map(|f| format!("{}pts@{}ms", f.points.len(), f.duration_ms))
            .collect();
        self.record_call("gesture", args);
        self.check_error("gesture")?;
        Ok(())
    }

    async fn screenshot(&self) -> anyhow::Result<ScreenshotResult> {
        self.record_call("screenshot", vec![]);
        Ok(ScreenshotResult {
            path: "mock_screenshot.png".to_string(),
            data: vec![0x89, 0x50, 0x4E, 0x47], // PNG magic bytes
        })
    }

    async fn hide_keyboard(&self) -> anyhow::Result<()> {
        self.record_call("hide_keyboard", vec![]);
        // Mirror real driver behaviour: dismissing the keyboard zeroes
        // the height the next get_hierarchy() reports.
        *self.keyboard_height.lock().expect("lock poisoned") = 0;
        Ok(())
    }

    async fn launch_app(&self, bundle_id: &str) -> anyhow::Result<Option<String>> {
        self.record_call("launch_app", vec![bundle_id.to_string()]);
        self.check_error("launch_app")?;
        Ok(self.launch_warning.lock().expect("lock poisoned").clone())
    }

    async fn stop_app(&self, bundle_id: &str) -> anyhow::Result<()> {
        self.record_call("stop_app", vec![bundle_id.to_string()]);
        self.check_error("stop_app")?;
        Ok(())
    }

    async fn companion_alive(&self) -> Option<bool> {
        *self.companion_alive.lock().expect("lock poisoned")
    }

    async fn wait_until_free(&self, _within: std::time::Duration) -> Option<bool> {
        self.record_call("wait_until_free", vec![]);
        *self.frees_up.lock().expect("lock poisoned")
    }

    async fn app_running(&self, _bundle_id: &str) -> anyhow::Result<Option<bool>> {
        Ok(*self.app_running.lock().expect("lock poisoned"))
    }

    async fn foreground_app(&self) -> anyhow::Result<Option<String>> {
        Ok(self.foreground.lock().expect("lock poisoned").clone())
    }

    async fn dev_client_scheme(&self, _bundle_id: &str) -> anyhow::Result<Option<String>> {
        Ok(self
            .dev_client_scheme
            .lock()
            .expect("lock poisoned")
            .clone())
    }

    async fn clear_app_data(&self, bundle_id: &str) -> anyhow::Result<()> {
        self.record_call("clear_app_data", vec![bundle_id.to_string()]);
        self.check_error("clear_app_data")?;
        Ok(())
    }

    async fn press_button(&self, button: &str) -> anyhow::Result<()> {
        self.record_call("press_button", vec![button.to_string()]);
        self.check_error("press_button")?;
        Ok(())
    }

    async fn set_dark_mode(&self, enabled: bool) -> anyhow::Result<()> {
        self.record_call("set_dark_mode", vec![enabled.to_string()]);
        self.check_error("set_dark_mode")?;
        Ok(())
    }

    async fn set_location(&self, lat: f64, lon: f64) -> anyhow::Result<()> {
        self.record_call("set_location", vec![lat.to_string(), lon.to_string()]);
        self.check_error("set_location")?;
        Ok(())
    }

    async fn open_url(&self, url: &str) -> anyhow::Result<()> {
        self.record_call("open_url", vec![url.to_string()]);
        Ok(())
    }

    async fn open_url_in(&self, url: &str, bundle_id: &str) -> anyhow::Result<()> {
        self.record_call("open_url_in", vec![url.to_string(), bundle_id.to_string()]);
        Ok(())
    }

    fn browser_bundle(&self) -> Option<&'static str> {
        Some("com.example.browser")
    }

    async fn push_notification(
        &self,
        title: &str,
        body: &str,
        payload: Option<&str>,
    ) -> anyhow::Result<()> {
        let mut args = vec![title.to_string(), body.to_string()];
        if let Some(p) = payload {
            args.push(p.to_string());
        }
        self.record_call("push_notification", args);
        Ok(())
    }

    async fn add_media(&self, path: &str) -> anyhow::Result<()> {
        self.record_call("add_media", vec![path.to_string()]);
        Ok(())
    }

    fn permission_restarts_companion(&self, permission: &str) -> bool {
        self.companion_killing_permissions
            .lock()
            .expect("lock poisoned")
            .iter()
            .any(|p| p == permission)
    }

    async fn set_permission(
        &self,
        bundle_id: &str,
        permission: &str,
        mode: &str,
    ) -> anyhow::Result<Option<String>> {
        self.record_call(
            "set_permission",
            vec![
                bundle_id.to_string(),
                permission.to_string(),
                mode.to_string(),
            ],
        );
        self.check_error("set_permission")?;
        Ok(None)
    }

    async fn start_recording(&self, name: &str) -> anyhow::Result<()> {
        self.record_call("start_recording", vec![name.to_string()]);
        self.check_error("start_recording")?;
        Ok(())
    }

    async fn stop_recording(&self) -> anyhow::Result<String> {
        self.record_call("stop_recording", vec![]);
        self.check_error("stop_recording")?;
        Ok(self.recording_path.lock().expect("lock poisoned").clone())
    }

    async fn remove_port_forwards(&self) -> anyhow::Result<()> {
        self.record_call("remove_port_forwards", vec![]);
        Ok(())
    }

    async fn accept_system_alert(
        &self,
        labels: &[String],
    ) -> anyhow::Result<crate::SystemAlertAnswer> {
        self.record_call("accept_system_alert", labels.to_vec());
        self.check_error("accept_system_alert")?;
        Ok(self.system_alert.lock().expect("lock poisoned").clone())
    }

    async fn dismiss_system_alert(
        &self,
        labels: &[String],
    ) -> anyhow::Result<crate::SystemAlertAnswer> {
        self.record_call("dismiss_system_alert", labels.to_vec());
        self.check_error("dismiss_system_alert")?;
        Ok(self.system_alert.lock().expect("lock poisoned").clone())
    }

    fn reconnect(&self, port: u16) {
        self.record_call("reconnect", vec![port.to_string()]);
        *self.reconnect_port.lock().expect("lock poisoned") = Some(port);
    }
}
