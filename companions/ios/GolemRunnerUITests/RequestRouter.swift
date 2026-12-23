import XCTest

/// Routes HTTP requests to XCUITest actions.
final class RequestRouter {

    /// Device model identifier (e.g. "iPhone17,3").
    /// On physical devices, reads from uname(). On simulators, reads from
    /// SIMULATOR_MODEL_IDENTIFIER environment variable.
    private static let deviceModel: String = {
        if let simModel = ProcessInfo.processInfo.environment["SIMULATOR_MODEL_IDENTIFIER"] {
            return simModel
        }
        var systemInfo = utsname()
        uname(&systemInfo)
        return withUnsafePointer(to: &systemInfo.machine) {
            $0.withMemoryRebound(to: CChar.self, capacity: 1) {
                String(validatingUTF8: $0) ?? "unknown"
            }
        }
    }()

    /// Handle an incoming HTTP request and return an HTTPResponse.
    ///
    /// Wraps dispatch in an Obj-C `@try/@catch`. XCUITest internals
    /// raise NSException on a few rare paths (XCTWaiter timeouts inside
    /// `XCUIApplication.init`, missing bundle id, snapshot races). Swift
    /// `try` can't catch those; without this guard, one bad request
    /// terminates the harness via `_XCTTerminateHandler`.
    func handle(method: String, path: String, body: Data?) -> HTTPResponse {
        var response: HTTPResponse?
        var caught: NSException?
        let ok = SnapshotHelper.catchNSException({
            response = self.dispatch(method: method, path: path, body: body)
        }, exception: &caught)
        if !ok {
            let name = caught?.name.rawValue ?? "unknown"
            let reason = caught?.reason ?? ""
            return .error("handler raised NSException \(name): \(reason)", status: 500)
        }
        return response ?? .error("handler returned no response", status: 500)
    }

    private func dispatch(method: String, path: String, body: Data?) -> HTTPResponse {
        // Parse path and query string.
        let components = path.split(separator: "?", maxSplits: 1)
        let route = String(components[0])
        let query = components.count > 1 ? parseQuery(String(components[1])) : [:]

        switch (method, route) {
        case ("GET", "/health"):
            return handleHealth()
        case ("GET", "/main-free"):
            return handleMainFree()
        case ("GET", "/hierarchy"):
            return handleHierarchy(query: query)
        case ("POST", "/poke-interruption-monitor"):
            return handlePokeInterruptionMonitor(query: query)
        case ("POST", "/accept-system-alert"):
            return handleAcceptSystemAlert(body: body)
        case ("POST", "/dismiss-system-alert"):
            return handleDismissSystemAlert(body: body)
        case ("GET", "/debug/probe"):
            return handleDebugProbe(query: query)
        case ("POST", "/tap"):
            return handleTap(body: body, query: query)
        case ("POST", "/longpress"):
            return handleLongPress(body: body, query: query)
        case ("POST", "/type"):
            return handleType(body: body, query: query)
        case ("POST", "/backspace"):
            return handleBackspace(body: body, query: query)
        case ("POST", "/swipe"):
            return handleSwipe(body: body, query: query)
        case ("POST", "/pinch"):
            return handlePinch(body: body, query: query)
        case ("POST", "/gesture"):
            return handleGesture(body: body)
        case ("GET", "/screenshot"):
            return handleScreenshot()
        case ("POST", "/hide-keyboard"):
            return handleHideKeyboard(query: query)
        case ("POST", "/press"):
            return handlePress(body: body)
        case ("POST", "/launch"):
            return handleLaunch(body: body, query: query)
        case ("POST", "/open-url"):
            return handleOpenURL(body: body)
        case ("POST", "/stop"):
            return handleStop(body: body, query: query)
        default:
            return .error("Not found: \(method) \(route)", status: 404)
        }
    }

    // MARK: - Main-thread watchdog
    //
    // Every XCUITest call must run on the main thread. Today's HTTP server
    // serves requests from background threads, so handlers `DispatchQueue.main
    // .sync` to hop. The hazard: when one main-thread call wedges (a
    // `typeText` racing the soft keyboard, a `windows.firstMatch` waiting on
    // a snapshot that never comes, an unexpected modal stealing focus), the
    // bare `.sync` form blocks the calling thread for the lifetime of the
    // wedge. The HTTP server's own thread is fine, but the runner sees the
    // request hang past its own deadline — and if the runner reissues, the
    // new connection's handler also hops to main and queues behind the
    // wedge.
    //
    // `runOnMain(timeout:)` switches every hop to `.async` plus a deadline-
    // semaphore wait. When the deadline fires, the handler returns 504 and
    // the connection closes. The work itself stays queued on main (we have
    // no way to cancel it from outside), so when main eventually frees the
    // late-completing call still runs — but the runner has already moved on.
    // That's a deliberately degraded but recovering state: better than the
    // current behaviour where every later request also pays the wedge time.

    private func runOnMain<T>(timeout: TimeInterval, _ work: @escaping () -> T) -> T? {
        let semaphore = DispatchSemaphore(value: 0)
        // Box the result so the @escaping closure can write through after
        // the outer function may have already returned (timeout path).
        let resultBox = ResultBox<T>()
        DispatchQueue.main.async {
            // Wrap in Obj-C @try/@catch: XCUITest internals (XCTWaiter
            // stack asserts, cross-app snapshot failures, missing
            // bundle errors, etc.) raise NSException on the main
            // queue. Those bypass the outer NSException bridge in
            // `handle()` because they're raised asynchronously, after
            // `handle()` has already entered the main-thread hop.
            // Without this catch, one bad main-thread call aborts the
            // whole harness via `_XCTTerminateHandler`. With it, the
            // request just returns nil and the caller surfaces a 504.
            _ = SnapshotHelper.catchNSException({
                resultBox.value = work()
            }, exception: nil)
            semaphore.signal()
        }
        if semaphore.wait(timeout: .now() + timeout) == .timedOut {
            return nil
        }
        return resultBox.value
    }

    /// Void-returning overload — Swift infers `T = Void.Type` for void
    /// closures via the generic version, which doesn't compile. Returns
    /// `true` on completion within the deadline, `false` on timeout.
    @discardableResult
    private func runOnMainVoid(timeout: TimeInterval, _ work: @escaping () -> Void) -> Bool {
        let semaphore = DispatchSemaphore(value: 0)
        var threw = false
        DispatchQueue.main.async {
            // See runOnMain<T> for why this catch is necessary.
            var ex: NSException?
            let ok = SnapshotHelper.catchNSException({ work() }, exception: &ex)
            if !ok { threw = true }
            _ = ex
            semaphore.signal()
        }
        if semaphore.wait(timeout: .now() + timeout) == .timedOut {
            return false
        }
        return !threw
    }

    /// Reference holder for the result of an async main-thread block, so
    /// the value survives across the @escaping closure / outer function
    /// boundary (the closure may write after the function has timed out
    /// and returned).
    private final class ResultBox<T> {
        var value: T?
    }

    // Per-handler timeouts. Generous enough to not cut off legitimate
    // slow paths (long type strings, post-launch settle), tight enough
    // that a true wedge fails-fast at one handler instead of stacking.
    private static let kTimeoutFast: TimeInterval = 5.0
    private static let kTimeoutLaunch: TimeInterval = 20.0
    private static let kTimeoutType: TimeInterval = 30.0
    /// Warm-up probe budget. Kept under the host's 5s `/health` GET timeout so
    /// a slow first probe surfaces as `warming_up` (host retries) rather than a
    /// host-side connection timeout.
    private static let kTimeoutHealthWarmup: TimeInterval = 4.0

    /// XCUITest readiness, gated behind a one-time warm-up. The HTTP socket
    /// binds and answers `/health` well before XCUITest's first framework
    /// engagement completes; replying `ok` immediately makes the host declare
    /// readiness and fire `/launch`/`/hierarchy` into a cold harness, which
    /// drops the connection (EX000) or times out the first snapshot (EF408).
    /// Mirrors Android's UiAutomation warm-up probe.
    private let readyLock = NSLock()
    private var xcuiReady = false

    private func gatewayTimeout(_ what: String) -> HTTPResponse {
        .error("\(what) timed out on main thread", status: 504)
    }

    // MARK: - Query parsing

    private func parseQuery(_ query: String) -> [String: String] {
        var result: [String: String] = [:]
        for pair in query.split(separator: "&") {
            let kv = pair.split(separator: "=", maxSplits: 1)
            if kv.count == 2 {
                let key = String(kv[0]).removingPercentEncoding ?? String(kv[0])
                let value = String(kv[1]).removingPercentEncoding ?? String(kv[1])
                result[key] = value
            }
        }
        return result
    }

    /// Parse JSON body into a dictionary.
    private func parseBody(_ body: Data?) -> [String: Any]? {
        guard let data = body else { return nil }
        return try? JSONSerialization.jsonObject(with: data) as? [String: Any]
    }

    /// Last launched bundle ID — used as default for hierarchy/tap/etc.
    private var lastLaunchedBundle: String?

    /// Get an XCUIApplication, targeting a specific bundle ID if provided,
    /// otherwise falling back to the last launched bundle.
    ///
    /// Construction stays off-main: callers reference an already-running
    /// app, so the constructor's XCTWaiter wait resolves immediately
    /// without raising. The only constructor that can raise NSException
    /// is in `handleLaunch`, which targets a possibly-not-running bundle
    /// — that one is wrapped in `runOnMain` so the XCTest runloop's
    /// handler catches the exception instead of SIGABRT.
    private func app(query: [String: String]) -> XCUIApplication {
        if let bundleId = query["bundle_id"], !bundleId.isEmpty {
            return XCUIApplication(bundleIdentifier: bundleId)
        }
        if let bundleId = lastLaunchedBundle {
            return XCUIApplication(bundleIdentifier: bundleId)
        }
        return XCUIApplication()
    }

    /// Type `text` where the user's keystrokes would go: a browser sheet's
    /// focused field while one shows, else the app, brought to the front
    /// first. A sheet belongs to another process, and XCUI's `typeText` on
    /// it (or on any of its elements) hangs, so its keystrokes are
    /// synthesized at the device instead.
    private static func typeText(_ text: String, into application: XCUIApplication) throws {
        if HierarchySerializer.browserSheet() != nil {
            try GestureSynthesizer.typeText(text)
            return
        }
        application.activate()
        application.typeText(text)
    }

    // MARK: - Route handlers

    /// 200 once the main thread runs a no-op; 504 while an earlier call
    /// still holds it. The host polls this after a timed-out request, to tell
    /// a busy companion from a dead one before it restarts it.
    private func handleMainFree() -> HTTPResponse {
        guard runOnMainVoid(timeout: 1.0, {}) else {
            return gatewayTimeout("main-free")
        }
        return .json(["free": true])
    }

    private func handleHealth() -> HTTPResponse {
        // Gate readiness on a one-time XCUITest warm-up (see `xcuiReady`).
        // Until warm, report 503 `warming_up` so the host's `wait_for_health`
        // keeps polling instead of firing the first real request into a cold
        // harness. Once warm, this short-circuits to a pure-liveness `ok` that
        // never touches the main thread again — so `/health` stays responsive
        // even if XCUITest later wedges (the runner can still tell "alive but
        // stuck" from "dead").
        let ready = ensureXcuiReady()

        let device = UIDevice.current
        // Prefer the simulator's UDID (set by CoreSimulator in
        // `SIMULATOR_UDID`) over `identifierForVendor`. The latter is
        // a per-app identifier that has no relationship to the device
        // the runner booted, so the runner can't use it to verify
        // it's talking to the right simulator.
        let simulatorUdid = ProcessInfo.processInfo.environment["SIMULATOR_UDID"]
        let deviceId = simulatorUdid
            ?? device.identifierForVendor?.uuidString
            ?? "unknown"
        return .json([
            "status": ready ? "ok" : "warming_up",
            "platform": "ios",
            "version": "0.24.0",
            "device_name": device.name,
            "device_model": device.model,
            "os_version": device.systemVersion,
            "device_id": deviceId,
        ], status: ready ? 200 : 503)
    }

    /// Returns true once XCUITest has completed a warm-up; caches the result.
    /// The warm-up takes a screenshot on the main thread — that forces the
    /// XCUITest framework to attach (the cost that otherwise races the host's
    /// first request) WITHOUT any cross-app SpringBoard query, which
    /// terminates the harness on iOS 26. If the probe times out or raises
    /// (NSException caught inside `runOnMain`), readiness stays false and the
    /// next `/health` retries it.
    private func ensureXcuiReady() -> Bool {
        readyLock.lock()
        let already = xcuiReady
        readyLock.unlock()
        if already { return true }

        let warmed = runOnMain(timeout: Self.kTimeoutHealthWarmup) { () -> Bool in
            _ = XCUIScreen.main.screenshot()
            return true
        } ?? false

        if warmed {
            readyLock.lock()
            xcuiReady = true
            readyLock.unlock()
        }
        return warmed
    }

    private func handleHierarchy(query: [String: String]) -> HTTPResponse {
        // Construct XCUIApplication on main: its initializer calls
        // XCTWaiter, which asserts ("waiter == _waiterStack.lastObject")
        // when invoked off the test thread. Same root cause as the
        // handleLaunch fix.
        let bundleId = query["bundle_id"].flatMap { $0.isEmpty ? nil : $0 } ?? lastLaunchedBundle
        guard let application = runOnMain(timeout: Self.kTimeoutFast, { () -> XCUIApplication in
            if let id = bundleId {
                return XCUIApplication(bundleIdentifier: id)
            }
            return XCUIApplication()
        }) else {
            return gatewayTimeout("hierarchy (app init)")
        }
        guard let result = runOnMain(timeout: Self.kTimeoutFast, { () -> ([[String: Any]], Int, Int, Int, [[String: Any]], [[String: Any]]?) in
            // Only foreground the app when it isn't already frontmost. golem
            // reads /hierarchy repeatedly (warm-up + every assert), so an
            // unconditional activate() here fired dozens of FrontBoard
            // activation requests per flow; the simulator host can answer a
            // burst of those by force-quitting the requesting XCUITest runner
            // ("Termination requested by simulator host") — observed ~30% on
            // React Native apps, whose activate() drives a full JS/UI
            // re-render. A frontmost app needs no re-activation to snapshot.
            if application.state != .runningForeground {
                application.activate()
            }
            let tree = HierarchySerializer.serialize(app: application)
            // SpringBoard-owned alerts (deep-link "Open in App?" confirms,
            // permission prompts, …) cover the app, so the host must see
            // them. Only SpringBoard's `.alerts` / `.sheets` are queried:
            // its full snapshot is what blocked /hierarchy for seconds.
            // SpringBoard only: querying `SpringBoard.SystemApp` on every
            // poll cost about 4 s per /hierarchy on iOS 26.
            let systemAlerts = HierarchySerializer.serializeSpringBoardAlerts(
                candidateBundles: ["com.apple.springboard"])
            // A browser sheet covers the app, and the app's own snapshot
            // can't see into it: it is another process's view.
            let browserSheet = HierarchySerializer.browserSheet()
                .map { HierarchySerializer.serialize(app: $0) }
            // Detect keyboard area: from the top of the toolbar (above keys)
            // to the bottom of the screen. Includes toolbar, predictions, and keys.
            let kbHeight: Int
            let keyboards = application.keyboards
            if keyboards.count > 0 {
                let screenHeight = application.frame.height
                // Find the topmost keyboard-related element (toolbar sits above keys)
                var topY = screenHeight
                // Check keyboard keys
                for i in 0..<keyboards.count {
                    topY = min(topY, keyboards.element(boundBy: i).frame.minY)
                }
                // Check toolbars (the input accessory toolbar sits above the keyboard)
                let toolbars = application.toolbars
                for i in 0..<toolbars.count {
                    let tb = toolbars.element(boundBy: i)
                    // Only count toolbars in the lower half of the screen
                    if tb.frame.minY > screenHeight / 2 {
                        topY = min(topY, tb.frame.minY)
                    }
                }
                kbHeight = Int(screenHeight - topY)
            } else {
                kbHeight = 0
            }
            // Detect safe area from SpringBoard's status bar (not the app's —
            // the status bar belongs to SpringBoard, same approach as Appium/WDA)
            let springboard = XCUIApplication(bundleIdentifier: "com.apple.springboard")
            let statusBar = springboard.statusBars.firstMatch
            let safeTop = statusBar.exists ? Int(statusBar.frame.height) : 0
            // Bottom safe area: 34pt on home indicator devices (status bar > 20pt), 0 otherwise
            let safeBottom = safeTop > 20 ? 34 : 0

            return (tree, kbHeight, safeTop, safeBottom, systemAlerts, browserSheet)
        }) else {
            return gatewayTimeout("hierarchy")
        }
        let (hierarchy, keyboardHeight, safeAreaTop, safeAreaBottom, systemAlerts, browserSheet) = result
        // Wrap hierarchy with metadata
        var response: [String: Any] = [
            "tree": hierarchy,
            "keyboard_height": keyboardHeight,
            "safe_area_top": safeAreaTop,
            "safe_area_bottom": safeAreaBottom,
            "device_model": Self.deviceModel
        ]
        if !systemAlerts.isEmpty {
            response["system_alerts"] = systemAlerts
        }
        if let sheet = browserSheet {
            response["browser_sheet"] = sheet
        }
        return .json(response)
    }

    /// Trigger the XCTest UI-interruption-monitor. The monitor only
    /// fires when an XCUI *action* (tap/swipe) is attempted against
    /// the test app while a foreign element (system alert, permission
    /// prompt, deep-link "Open in <App>?" confirm) is on top. Pure
    /// queries don't invoke it — Apple documents this for "actions
    /// performed on elements". A swipe doesn't reliably fire it
    /// either, so we synthesise a real tap. Coordinate is the top
    /// edge of the app frame so it can't collide with the monitor's
    /// own "Open" tap (alert centre) as a WebKit double-tap-to-zoom
    /// on the same point. Callers should only invoke
    /// /poke-interruption-monitor when expecting a dialog (golem's
    /// `accept_alert` does this) and pair it with `if_fail = "ignore"`
    /// if a no-dialog run is also acceptable.
    private func handlePokeInterruptionMonitor(query: [String: String]) -> HTTPResponse {
        let application = app(query: query)
        guard runOnMainVoid(timeout: Self.kTimeoutFast, {
            application.activate()
            // Tap near the top edge of the app frame. The monitor's
            // own "Open" tap lands at the alert centre (mid-screen);
            // tapping the top edge here keeps our coordinate far
            // from the monitor's so the two events are never seen
            // by WebKit as a double-tap-to-zoom on the same point.
            // A swipe doesn't reliably fire the interruption
            // monitor, so we have to use a real tap.
            let coord = application.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.05))
            coord.tap()
        }) else {
            return gatewayTimeout("poke-interruption-monitor")
        }
        return .json(["status": "ok"])
    }

    /// Directly accept an OS-owned system alert (SpringBoard-hosted
    /// permission prompt, deep-link "Open in <App>?" confirm) by finding
    /// and tapping its affirmative button. Returns `{"accepted": bool}` —
    /// false when no system alert is on screen (a no-op, e.g. the prompt
    /// was pre-granted), which the runner treats as "keep polling" — plus
    /// `buttons` when an alert is up but has no button golem knows.
    ///
    /// Why this exists alongside the UIInterruptionMonitor: the monitor
    /// fires only at iOS's discretion (Apple: "when a UI action is
    /// performed while an interruption is present") and misses the photo
    /// prompt often enough (~40%) to make add_media flaky. This path is
    /// deterministic — it queries SpringBoard's alert and taps directly.
    ///
    /// Cross-app safety: querying SpringBoard (`/hierarchy`'s
    /// `statusBars.firstMatch`, `/debug/probe`'s `alerts`/`snapshot`) is
    /// already proven safe in this companion — it does NOT terminate the
    /// harness. The added risk here is the `.tap()` (an XCUI *action* on a
    /// cross-app element, not just a query). Scoped to the first alert or
    /// sheet so we never snapshot SpringBoard's full tree. Labels are matched by
    /// text (the photo prompt's affirmative is the MIDDLE button, so a
    /// positional "last button" tap would hit "Don't Allow").
    private func handleAcceptSystemAlert(body: Data?) -> HTTPResponse {
        return answerSystemAlert(body: body, key: "accepted", route: "accept-system-alert")
    }

    /// The negative of `handleAcceptSystemAlert`. A tap on the app cannot
    /// do it: an XCUI action on the app while a system alert is up fires
    /// the UI-interruption monitor, which answers with the affirmative.
    private func handleDismissSystemAlert(body: Data?) -> HTTPResponse {
        return answerSystemAlert(body: body, key: "dismissed", route: "dismiss-system-alert")
    }

    /// Tap the button with the first of the body's `labels` that the system
    /// alert has (else its only button, with `only_button`), and answer
    /// `{key: bool, button: label}`. While an alert is up and no tap
    /// happened, `buttons` lists its labels (empty while it animates), so the
    /// host never falls back to a tap through the app. The button is tapped
    /// by index: `alert.buttons[label]` is XCUI's exact match, and the host's
    /// labels match case-insensitively.
    private func answerSystemAlert(body: Data?, key: String, route: String) -> HTTPResponse {
        let params = parseBody(body) ?? [:]
        let labels = params["labels"] as? [String] ?? []
        let onlyButton = params["only_button"] as? Bool ?? false
        guard let outcome = runOnMain(timeout: Self.kTimeoutFast, { () -> SystemAlertButtons.Outcome in
            guard let alert = Self.systemAlert() else { return .noAlert }
            let buttons = alert.buttons.allElementsBoundByIndex
            let outcome = SystemAlertButtons.pick(labels, from: buttons.map { $0.label }, onlyButton: onlyButton)
            if case .tap(let index, _) = outcome {
                buttons[index].tap()
            }
            return outcome
        }) else {
            return gatewayTimeout(route)
        }
        switch outcome {
        case .noAlert: return .json([key: false])
        case .notReady: return .json([key: false, "buttons": [String]()])
        case .tap(_, let label): return .json([key: true, "button": label])
        case .unmatched(let buttons): return .json([key: false, "buttons": buttons])
        }
    }

    /// SpringBoard's first alert or action sheet. Not
    /// `com.apple.springboard.SystemApp` as well: a query on it blocks the
    /// main thread past the timeout while an in-app alert is up.
    private static func systemAlert() -> XCUIElement? {
        let springboard = XCUIApplication(bundleIdentifier: "com.apple.springboard")
        for candidate in [springboard.alerts.firstMatch, springboard.sheets.firstMatch]
        where candidate.exists {
            return candidate
        }
        return nil
    }

    /// Debug-only: dump the XCUI snapshot of an arbitrary bundle.
    /// Use `/debug/probe?bundle=com.apple.springboard` to inspect what
    /// XCUITest can actually see for a given system process. Returns a
    /// summary (alert/sheet/window counts + serialized children) so we
    /// can pinpoint where confirmation dialogs (deep-link "Open in
    /// <App>?", privacy prompts, etc.) live.
    private func handleDebugProbe(query: [String: String]) -> HTTPResponse {
        guard let bid = query["bundle"], !bid.isEmpty else {
            return .error("Missing bundle query param", status: 400)
        }
        guard let result = runOnMain(timeout: Self.kTimeoutFast, { () -> [String: Any] in
            let app = XCUIApplication(bundleIdentifier: bid)
            var info: [String: Any] = [
                "bundle": bid,
                "exists": app.exists,
                "state": app.state.rawValue,
                "alerts_count": app.alerts.count,
                "sheets_count": app.sheets.count,
                "windows_count": app.windows.count,
            ]
            if let snap = try? app.snapshot() {
                info["tree"] = snap.children.map { HierarchySerializer.serializeNodePublic($0) }
            } else {
                info["snapshot_error"] = "snapshot() threw"
            }
            return info
        }) else {
            return gatewayTimeout("debug/probe")
        }
        return .json(result)
    }

    private func handleTap(body: Data?, query: [String: String]) -> HTTPResponse {
        guard let params = parseBody(body),
              let x = params["x"] as? Double,
              let y = params["y"] as? Double else {
            return .error("Missing x/y coordinates", status: 400)
        }
        let application = app(query: query)
        guard runOnMainVoid(timeout: Self.kTimeoutFast, {
            application.activate()
            // Force XCUITest to materialise an accessibility snapshot of
            // the topmost window before synthesising the tap. Rooting
            // the coordinate on the window (vs the application) also
            // ensures the resulting HID event is dispatched on the
            // same OS path the WKWebView gesture recognizer is wired
            // to receive.
            let win = application.windows.firstMatch
            Self.waitForWindow(win)
            let normalized = win.coordinate(withNormalizedOffset: CGVector(dx: 0, dy: 0))
            let target = normalized.withOffset(CGVector(dx: x, dy: y))
            // `press(forDuration:)` gives explicit touch-down + hold +
            // touch-up timing; bare `tap()` synthesises an instant
            // up-after-down that the WebView can race-drop the up of,
            // leaving the click event unfired.
            target.press(forDuration: 0.05)
        }) else {
            return gatewayTimeout("tap")
        }
        return .json(["status": "ok"])
    }

    /// Wait up to 2 s for `win`. Asks `exists` first: `waitForExistence` takes
    /// about a second to answer even for a window that is already there.
    private static func waitForWindow(_ win: XCUIElement) {
        if !win.exists {
            _ = win.waitForExistence(timeout: 2.0)
        }
    }

    private func handleLongPress(body: Data?, query: [String: String]) -> HTTPResponse {
        guard let params = parseBody(body),
              let x = params["x"] as? Double,
              let y = params["y"] as? Double else {
            return .error("Missing x/y coordinates", status: 400)
        }
        let duration = (params["duration_ms"] as? Double ?? 1000.0) / 1000.0
        let application = app(query: query)
        // Long-press budget: gesture itself + 5s slack for window snapshot.
        let timeout = Self.kTimeoutFast + duration
        guard runOnMainVoid(timeout: timeout, {
            application.activate()
            let win = application.windows.firstMatch
            Self.waitForWindow(win)
            let normalized = win.coordinate(withNormalizedOffset: CGVector(dx: 0, dy: 0))
            let target = normalized.withOffset(CGVector(dx: x, dy: y))
            target.press(forDuration: duration)
        }) else {
            return gatewayTimeout("longpress")
        }
        return .json(["status": "ok"])
    }

    private func handleType(body: Data?, query: [String: String]) -> HTTPResponse {
        guard let params = parseBody(body),
              let text = params["text"] as? String else {
            return .error("Missing 'text' field", status: 400)
        }
        let application = app(query: query)
        var typeError: Error?
        guard runOnMainVoid(timeout: Self.kTimeoutType, {
            do {
                try Self.typeText(text, into: application)
            } catch {
                typeError = error
            }
        }) else {
            return gatewayTimeout("type")
        }
        if let typeError {
            return .error("type failed: \(typeError.localizedDescription)", status: 500)
        }
        return .json(["status": "ok"])
    }

    private func handleBackspace(body: Data?, query: [String: String]) -> HTTPResponse {
        guard let params = parseBody(body),
              let count = params["count"] as? Int else {
            return .error("Missing 'count' field", status: 400)
        }
        let application = app(query: query)
        let deleteString = String(repeating: XCUIKeyboardKey.delete.rawValue, count: count)
        var typeError: Error?
        guard runOnMainVoid(timeout: Self.kTimeoutType, {
            do {
                try Self.typeText(deleteString, into: application)
            } catch {
                typeError = error
            }
        }) else {
            return gatewayTimeout("backspace")
        }
        if let typeError {
            return .error("backspace failed: \(typeError.localizedDescription)", status: 500)
        }
        return .json(["status": "ok"])
    }

    private func handleSwipe(body: Data?, query: [String: String]) -> HTTPResponse {
        guard let params = parseBody(body),
              let startX = params["from_x"] as? Double,
              let startY = params["from_y"] as? Double,
              let endX = params["to_x"] as? Double,
              let endY = params["to_y"] as? Double else {
            return .error("Missing from_x/from_y/to_x/to_y coordinates", status: 400)
        }
        let duration = (params["duration_ms"] as? Double ?? 300.0) / 1000.0
        let application = app(query: query)
        let timeout = Self.kTimeoutFast + duration
        guard runOnMainVoid(timeout: timeout, {
            application.activate()
            let normalized = application.coordinate(withNormalizedOffset: CGVector(dx: 0, dy: 0))
            let start = normalized.withOffset(CGVector(dx: startX, dy: startY))
            let end = normalized.withOffset(CGVector(dx: endX, dy: endY))
            start.press(forDuration: 0.05, thenDragTo: end, withVelocity: .default, thenHoldForDuration: duration)
        }) else {
            return gatewayTimeout("swipe")
        }
        return .json(["status": "ok"])
    }

    /// Pinch gesture at specific coordinates via GestureSynthesizer.
    /// Request: { "x": N, "y": N, "scale": 2.0, "velocity": 5.0 }
    private func handlePinch(body: Data?, query: [String: String]) -> HTTPResponse {
        guard let params = parseBody(body),
              let cx = params["x"] as? Double,
              let cy = params["y"] as? Double,
              let scale = params["scale"] as? Double else {
            return .error("Missing x/y/scale", status: 400)
        }
        let velocity = params["velocity"] as? Double ?? 5.0
        let duration = max(0.1, abs(scale - 1.0) / velocity)
        // Fingers start close together and spread apart for zoom-in (scale > 1),
        // or start apart and come together for zoom-out (scale < 1).
        let startDist = 50.0
        let endDist = startDist * scale

        let fingers: [[String: Any]] = [
            ["points": [[cx, cy - startDist], [cx, cy - endDist]] as [[Double]], "duration": NSNumber(value: duration)],
            ["points": [[cx, cy + startDist], [cx, cy + endDist]] as [[Double]], "duration": NSNumber(value: duration)],
        ]

        do {
            try GestureSynthesizer.synthesizeFingers(fingers)
            return .json(["status": "ok"])
        } catch {
            return .error("Pinch failed: \(error.localizedDescription)", status: 500)
        }
    }

    /// Execute a multi-touch gesture via GestureSynthesizer.
    /// Request: { "fingers": [{ "points": [[x,y], ...], "duration_ms": N }, ...] }
    private func handleGesture(body: Data?) -> HTTPResponse {
        guard let params = parseBody(body),
              let rawFingers = params["fingers"] as? [[String: Any]] else {
            return .error("Missing 'fingers' array", status: 400)
        }

        var fingers: [[String: Any]] = []
        for raw in rawFingers {
            guard let points = raw["points"] as? [[Any]],
                  points.count >= 2 else {
                return .error("Each finger needs at least 2 points", status: 400)
            }
            let durationMs = raw["duration_ms"] as? Double ?? 300.0
            let duration = durationMs / 1000.0
            let pts: [[Double]] = points.map { pt in
                [(pt[0] as? Double) ?? 0.0, (pt[1] as? Double) ?? 0.0]
            }
            fingers.append(["points": pts, "duration": NSNumber(value: duration)])
        }

        do {
            try GestureSynthesizer.synthesizeFingers(fingers)
            return .json(["status": "ok"])
        } catch {
            return .error("Gesture failed: \(error.localizedDescription)", status: 500)
        }
    }

    private func handleScreenshot() -> HTTPResponse {
        let pngData: Data?? = runOnMain(timeout: Self.kTimeoutFast) {
            XCUIScreen.main.screenshot().pngRepresentation
        }
        guard let data = pngData?.flatMap({ $0 }) else {
            // Distinguish between a timed-out main and a screenshot that
            // ran but produced no PNG bytes.
            if pngData == nil {
                return gatewayTimeout("screenshot")
            }
            return .error("Failed to capture screenshot")
        }
        return .png(data)
    }

    private func handleHideKeyboard(query: [String: String]) -> HTTPResponse {
        let application = app(query: query)
        guard runOnMainVoid(timeout: Self.kTimeoutFast, {
            application.activate()
            let win = application.windows.firstMatch
            Self.waitForWindow(win)
            let normalized = win.coordinate(withNormalizedOffset: CGVector(dx: 0, dy: 0))
            let target = normalized.withOffset(CGVector(dx: 10, dy: 10))
            target.tap()
        }) else {
            return gatewayTimeout("hide-keyboard")
        }
        return .json(["status": "ok"])
    }

    /// Press a hardware/system button via `XCUIDevice`. XCUITest's
    /// `XCUIDevice.shared.press(.home)` is the version-stable path —
    /// `simctl ui <udid> home` was dropped in Xcode 26.
    private func handlePress(body: Data?) -> HTTPResponse {
        guard let params = parseBody(body),
              let button = params["button"] as? String else {
            return .error("Missing 'button' field", status: 400)
        }
        let mapped: XCUIDevice.Button
        switch button {
        case "home": mapped = .home
        default:
            return .error("Unsupported button on iOS: \(button)", status: 400)
        }
        guard runOnMainVoid(timeout: Self.kTimeoutFast, {
            XCUIDevice.shared.press(mapped)
        }) else {
            return gatewayTimeout("press")
        }
        return .json(["status": "ok"])
    }

    /// Open a URL in the app `bundle_id`, not whichever app iOS picks for
    /// it (an app that claims the link, say), and read that app from now on.
    private func handleOpenURL(body: Data?) -> HTTPResponse {
        guard let params = parseBody(body),
              let urlString = params["url"] as? String,
              let url = URL(string: urlString),
              let bundleId = params["bundle_id"] as? String, !bundleId.isEmpty else {
            return .error("Missing url or bundle_id", status: 400)
        }
        guard #available(iOS 16.4, *) else {
            return .error("opening a URL in a given app needs iOS 16.4 or later", status: 400)
        }
        // open() then waits for the app to go idle, and a browser page can
        // keep Safari busy past every deadline here, holding the main thread
        // and every request queued behind it. golem waits for the page itself.
        guard runOnMainVoid(timeout: Self.kTimeoutLaunch, {
            SnapshotHelper.withoutQuiescence {
                XCUIApplication(bundleIdentifier: bundleId).open(url)
            }
        }) else {
            return gatewayTimeout("open-url")
        }
        lastLaunchedBundle = bundleId
        return .json(["status": "ok"])
    }

    private func handleLaunch(body: Data?, query: [String: String]) -> HTTPResponse {
        guard let params = parseBody(body),
              let bundleId = params["bundle_id"] as? String, !bundleId.isEmpty else {
            return .error("Missing bundle_id", status: 400)
        }
        // Construct on main: XCUIApplication.init internally calls
        // XCTWaiter, which fails an internal assert
        // ("waiter == _waiterStack.lastObject") when invoked off the
        // XCTest test thread. Pre-NSException-bridge this would SIGABRT;
        // now it'd surface as a 500. Either way, init belongs on main.
        guard let application = runOnMain(timeout: Self.kTimeoutLaunch, {
            XCUIApplication(bundleIdentifier: bundleId)
        }) else {
            return gatewayTimeout("launch (init)")
        }
        // `staticTexts.firstMatch` is the cheapest probe that requires
        // a real DOM render: empty/loading WebViews have no static text
        // in their tree, but an `<h1>` or button label produces one as
        // soon as it's painted. Earlier versions also probed
        // `.runningForeground` and `windows.firstMatch` in series, each
        // with its own 5s clock — three independent waits stacked to
        // 15s worst-case. Both are subsumed by the staticTexts probe:
        // an app that isn't foregrounded or has no window can't produce
        // accessibility elements, so the static-text wait covers them
        // implicitly without burning their budgets.
        var settled = false
        guard runOnMainVoid(timeout: Self.kTimeoutLaunch, {
            // activate() brings to foreground without restarting.
            // If not running, it launches it fresh.
            application.activate()
            settled = application.staticTexts.firstMatch.waitForExistence(timeout: 5.0)
        }) else {
            return gatewayTimeout("launch")
        }
        lastLaunchedBundle = bundleId
        // Warm the /hierarchy path before returning. The screenshot-based
        // /health warm-up (`ensureXcuiReady`) attaches the XCUITest framework
        // but NOT the accessibility-tree snapshot subsystem — a distinct,
        // expensive first-time engagement. The `staticTexts` probe above only
        // resolves one element; the full `HierarchySerializer.serialize` walk
        // still fires cold on the flow's first /hierarchy, which is what drops
        // that request (EX000) or times out its first snapshot (EF408). Do one
        // throwaway serialize here, behind the launch gate (which tolerates a
        // slow response), so the flow's first real /hierarchy hits a warm path.
        // App-scoped only — NO SpringBoard query (that terminates the harness
        // on iOS 26). Best-effort: a timeout/failure here doesn't fail launch;
        // the real /hierarchy has its own retry budget.
        _ = runOnMain(timeout: Self.kTimeoutLaunch) { () -> Bool in
            _ = HierarchySerializer.serialize(app: application)
            return true
        }
        // Probe C is a hint, not a guarantee — a canvas-only app or one
        // whose first paint has no static-text accessibility node will
        // time out here legitimately. Return ok so flows can proceed,
        // but surface a warning so when the next step fails the test
        // author has the breadcrumb (`launch returned ok but DOM did
        // not settle`) instead of a mysterious "tap after launch did
        // nothing" downstream.
        var response: [String: Any] = ["status": "ok"]
        if !settled {
            response["warning"] = "DOM not settled within 5s; the next step may race the WebView's first paint"
        }
        return .json(response)
    }

    private func handleStop(body: Data?, query: [String: String]) -> HTTPResponse {
        guard let params = parseBody(body),
              let bundleId = params["bundle_id"] as? String, !bundleId.isEmpty else {
            return .error("Missing bundle_id", status: 400)
        }
        let application = XCUIApplication(bundleIdentifier: bundleId)
        guard runOnMainVoid(timeout: Self.kTimeoutFast, {
            application.terminate()
        }) else {
            return gatewayTimeout("stop")
        }
        return .json(["status": "ok"])
    }
}
