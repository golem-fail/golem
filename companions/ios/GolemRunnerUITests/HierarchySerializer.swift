import XCTest

/// Converts an XCUIApplication's element snapshot tree into a JSON-compatible dictionary
/// matching GOLEM's Element struct.
enum HierarchySerializer {

    /// Serialize the full element hierarchy for the given application.
    static func serialize(app: XCUIApplication) -> [[String: Any]] {
        guard let snapshot = try? app.snapshot() else { return [] }
        return serialize(snapshot)
    }

    /// Serialize an application's snapshot: its windows and all in them.
    static func serialize(_ app: any XCUIElementSnapshot) -> [[String: Any]] {
        return app.children.map { serializeNode($0) }
    }

    /// How far the soft keyboard reaches up from the bottom of the screen, 0
    /// when it is down. Counts the bar an app puts above the keys: a toolbar
    /// in the lower half of the screen.
    static func keyboardHeight(_ app: any XCUIElementSnapshot) -> Int {
        let screenHeight = app.frame.height
        var keyboardTop: CGFloat?
        var toolbarTop = screenHeight
        func visit(_ node: any XCUIElementSnapshot) {
            let top = node.frame.minY
            if node.elementType == .keyboard {
                keyboardTop = min(keyboardTop ?? screenHeight, top)
            } else if node.elementType == .toolbar && top > screenHeight / 2 {
                toolbarTop = min(toolbarTop, top)
            }
            node.children.forEach(visit)
        }
        visit(app)
        guard let keyboardTop else { return 0 }
        return Int(screenHeight - min(keyboardTop, toolbarTop))
    }

    /// The process that shows a browser sheet over an app: an
    /// `ASWebAuthenticationSession` sign-in or an `SFSafariViewController`.
    static let browserSheetBundle = "com.apple.SafariViewService"

    /// The browser sheet's process while a sheet shows, else nil. Its
    /// `state` costs nothing to read, so every /hierarchy can ask; it is
    /// `.runningForeground` only while a sheet is up. Never activate it: as
    /// an app of its own it comes up as a blank screen and the sheet goes.
    static func browserSheet() -> XCUIApplication? {
        let sheet = XCUIApplication(bundleIdentifier: browserSheetBundle)
        return sheet.state == .runningForeground ? sheet : nil
    }

    /// Serialize any system alerts presented by SpringBoard (deep-link
    /// "Open in <App>?" confirms, photo-library prompts, etc.). These
    /// are owned by `com.apple.springboard`, not the app under test, so
    /// they don't appear in `serialize(app:)`. `/hierarchy` returns them
    /// as `system_alerts`, and the host puts them over the app's tree.
    static func serializeSpringBoardAlerts(
        candidateBundles: [String] = ["com.apple.springboard", "com.apple.springboard.SystemApp"]
    ) -> [[String: Any]] {
        // System alert ownership varies on iOS — SpringBoard for most,
        // but iOS 26+ openURL confirmations show up under
        // `com.apple.springboard.SystemApp` or sometimes the calling
        // simulator's launchd path.
        var out: [[String: Any]] = []
        for bid in candidateBundles {
            let app = XCUIApplication(bundleIdentifier: bid)
            // /hierarchy calls this on every poll: one cheap existence
            // check per kind before any count or snapshot.
            if !app.alerts.firstMatch.exists && !app.sheets.firstMatch.exists {
                continue
            }
            // .alerts (UIAlertController .alert)
            let alerts = app.alerts
            for i in 0..<alerts.count {
                let el = alerts.element(boundBy: i)
                guard el.exists else { continue }
                if let snap = try? el.snapshot() {
                    out.append(serializeNode(snap))
                }
            }
            // .sheets (UIAlertController .actionSheet)
            let sheets = app.sheets
            for i in 0..<sheets.count {
                let el = sheets.element(boundBy: i)
                guard el.exists else { continue }
                if let snap = try? el.snapshot() {
                    var node = serializeNode(snap)
                    node["element_type"] = "alert"
                    out.append(node)
                }
            }
            // NOTE: a dialog-shape fallback via `try? app.snapshot()` was
            // removed here. SpringBoard's full snapshot is expensive
            // and, when polled repeatedly by accept_alert, has been
            // observed to wedge or terminate the XCTest harness. Stick
            // to the cheap `.alerts` / `.sheets` queries. If a system
            // confirmation doesn't classify as either, callers will get
            // an empty array and accept_alert can fall through to its
            // own timeout instead of taking the harness down with it.
            if !out.isEmpty { break }
        }
        return out
    }

    /// Heuristic: a window-or-other that owns >=2 visible buttons and
    /// at least one non-button text child, rendered in the middle of
    /// the screen. Catches deep-link / "share with" confirms that
    /// aren't formal UIAlertController instances.
    private static func findDialogLikeWindow(_ snap: any XCUIElementSnapshot) -> (any XCUIElementSnapshot)? {
        if countButtons(snap) >= 2 && hasNonButtonText(snap) {
            // Reject root windows that contain the whole UI; require
            // a moderately small bounding box.
            let f = snap.frame
            if f.width > 0 && f.height > 0 && f.width < 600 && f.height < 600 {
                return snap
            }
        }
        for child in snap.children {
            if let hit = findDialogLikeWindow(child) {
                return hit
            }
        }
        return nil
    }

    private static func countButtons(_ snap: any XCUIElementSnapshot) -> Int {
        var n = snap.elementType == .button ? 1 : 0
        for c in snap.children { n += countButtons(c) }
        return n
    }

    private static func hasNonButtonText(_ snap: any XCUIElementSnapshot) -> Bool {
        if snap.elementType != .button && !snap.label.isEmpty {
            return true
        }
        for c in snap.children {
            if hasNonButtonText(c) { return true }
        }
        return false
    }

    /// Public wrapper around `serializeNode` for the debug probe.
    static func serializeNodePublic(_ snap: any XCUIElementSnapshot) -> [String: Any] {
        return serializeNode(snap)
    }

    /// Recursively serialize a single element snapshot node. `clip` is the
    /// visible part of its parent, null when none of it shows, and nil for
    /// the node the walk starts at.
    private static func serializeNode(
        _ snapshot: any XCUIElementSnapshot, clip: CGRect? = nil
    ) -> [String: Any] {
        let frame = snapshot.frame
        // For HTML elements rendered inside a WKWebView, `snapshot.label`
        // is the computed accessibility name (i.e. `aria-label` when set,
        // otherwise the visible text). `snapshot.title` is XCUITest's view
        // of the element's title attribute, which for HTML buttons with
        // an explicit `aria-label` resolves to the visible textContent.
        // So `<button aria-label="Increment">+</button>` exposes
        // `label = "Increment"` and `title = "+"`.
        //
        // Using `title || label` for `text` matches what the user sees on
        // screen — `tap on_text="+"` hits the rendered "+" without
        // having to wait for WebKit Inspector DOM enrichment to overlay
        // a separate text. `accessibility_label` still gets the aria-label
        // via the `id` / `label` fields downstream so identity-based
        // selectors keep working.
        let visibleText: String
        if !snapshot.title.isEmpty {
            visibleText = snapshot.title
        } else {
            visibleText = snapshot.label
        }
        var node: [String: Any] = [
            "element_type": elementTypeName(snapshot.elementType),
            "text": visibleText,
            "label": snapshot.label,
            "title": snapshot.title,
            "value": (snapshot.value as? String) ?? "",
            "id": snapshot.identifier,
            "placeholder": snapshot.placeholderValue ?? "",
            "enabled": snapshot.isEnabled,
            "checked": snapshot.isSelected,
            "clickable": snapshot.isEnabled,
            "focused": snapshot.hasFocus,
            "bounds": [
                "x": Int(frame.origin.x),
                "y": Int(frame.origin.y),
                "width": Int(frame.size.width),
                "height": Int(frame.size.height)
            ]
        ]

        // XCUITest's own answer (private, and read through Objective-C: Swift
        // can't read a struct-returning property) is the node's frame clipped
        // by its ancestors. Asking for every node took a third of a whole
        // /hierarchy read, so it is asked only where the walk starts, and for
        // a node with an empty overlap: one that touches its parent's edge
        // gets a zero-height part in some trees and none in others.
        let visiblePart: CGRect
        if let part = clip.map(frame.intersection), part.isNull || !part.isEmpty {
            visiblePart = part
        } else {
            visiblePart = SnapshotHelper.visibleFrame(of: snapshot)
        }
        let visibleFrame = visiblePart.isNull ? frame : visiblePart
        node["visible_bounds"] = [
            "x": Int(visibleFrame.origin.x),
            "y": Int(visibleFrame.origin.y),
            "width": Int(visibleFrame.size.width),
            "height": Int(visibleFrame.size.height)
        ]

        let children = snapshot.children.map { serializeNode($0, clip: visiblePart) }
        if !children.isEmpty {
            node["children"] = children
        }

        return node
    }

    /// Map XCUIElement.ElementType to a human-readable string name.
    static func elementTypeName(_ type: XCUIElement.ElementType) -> String {
        switch type {
        case .any:                  return "any"
        case .other:                return "other"
        case .application:          return "application"
        case .group:                return "group"
        case .window:               return "window"
        case .sheet:                return "sheet"
        case .drawer:               return "drawer"
        case .alert:                return "alert"
        case .dialog:               return "dialog"
        case .button:               return "button"
        case .radioButton:          return "radio_button"
        case .radioGroup:           return "radio_group"
        case .checkBox:             return "checkbox"
        case .disclosureTriangle:   return "disclosure_triangle"
        case .popUpButton:          return "popup_button"
        case .comboBox:             return "combo_box"
        case .menuButton:           return "menu_button"
        case .toolbarButton:        return "toolbar_button"
        case .popover:              return "popover"
        case .keyboard:             return "keyboard"
        case .key:                  return "key"
        case .navigationBar:        return "navigation_bar"
        case .tabBar:               return "tab_bar"
        case .tabGroup:             return "tab_group"
        case .toolbar:              return "toolbar"
        case .statusBar:            return "status_bar"
        case .table:                return "table"
        case .tableRow:             return "table_row"
        case .tableColumn:          return "table_column"
        case .outline:              return "outline"
        case .outlineRow:           return "outline_row"
        case .browser:              return "browser"
        case .collectionView:       return "collection_view"
        case .slider:               return "slider"
        case .pageIndicator:        return "page_indicator"
        case .progressIndicator:    return "progress_indicator"
        case .activityIndicator:    return "activity_indicator"
        case .segmentedControl:     return "segmented_control"
        case .picker:               return "picker"
        case .pickerWheel:          return "picker_wheel"
        case .switch:               return "switch"
        case .toggle:               return "toggle"
        case .link:                 return "link"
        case .image:                return "image"
        case .icon:                 return "icon"
        case .searchField:          return "search_field"
        case .scrollView:           return "scroll_view"
        case .scrollBar:            return "scroll_bar"
        case .staticText:           return "text"
        case .textField:            return "text_field"
        case .secureTextField:      return "secure_text_field"
        case .datePicker:           return "date_picker"
        case .textView:             return "text_view"
        case .menu:                 return "menu"
        case .menuItem:             return "menu_item"
        case .menuBar:              return "menu_bar"
        case .menuBarItem:          return "menu_bar_item"
        case .map:                  return "map"
        case .webView:              return "web_view"
        case .incrementArrow:       return "increment_arrow"
        case .decrementArrow:       return "decrement_arrow"
        case .timeline:             return "timeline"
        case .ratingIndicator:      return "rating_indicator"
        case .valueIndicator:       return "value_indicator"
        case .splitGroup:           return "split_group"
        case .splitter:             return "splitter"
        case .relevanceIndicator:   return "relevance_indicator"
        case .colorWell:            return "color_well"
        case .helpTag:              return "help_tag"
        case .matte:                return "matte"
        case .dockItem:             return "dock_item"
        case .ruler:                return "ruler"
        case .rulerMarker:          return "ruler_marker"
        case .grid:                 return "grid"
        case .levelIndicator:       return "level_indicator"
        case .cell:                 return "cell"
        case .layoutArea:           return "layout_area"
        case .layoutItem:           return "layout_item"
        case .handle:               return "handle"
        case .stepper:              return "stepper"
        case .tab:                  return "tab"
        case .touchBar:             return "touch_bar"
        case .statusItem:           return "status_item"
        @unknown default:           return "unknown"
        }
    }
}
