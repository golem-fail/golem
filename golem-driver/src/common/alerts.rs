use golem_element::Element;

/// Heuristic detection of an Android ANR ("isn't responding") system
/// dialog occluding the test app. Looks for the dialog's title text
/// — case-insensitive substring match on "isn't responding". Combines
/// well with a `Close app` / `Wait` button check but title alone is
/// sufficient (those button labels localise; the title pattern is
/// the most stable cross-locale signal we can rely on without
/// shipping a translation matrix).
///
/// Not exact — false negatives are acceptable (we just don't auto-
/// recover in that case). False positives would auto-reboot a healthy
/// device unnecessarily, which is more expensive than missing a real
/// ANR, so the matcher is conservative.
///
/// Android-only by design. iOS has no equivalent "isn't responding"
/// system dialog — the watchdog kills a hung app silently — so there is
/// nothing analogous to match, and iOS device recovery instead rides the
/// platform-agnostic wedge paths (companion unresponsive at recovery time
/// / `DeviceCompanionWedged`). We deliberately do NOT treat iOS system
/// prompts (Touch ID, Face ID, location, notifications) as ANRs: those
/// are dismissable interrupts, not device wedges, so rebooting on them
/// would be wrong (spurious reboot + lost state). This matcher only keys
/// on the Android title text, so those prompts never trip it.
pub fn detect_anr(el: &Element) -> bool {
    anr_dialog_title(el).is_some()
}

/// The ANR dialog's title, as in "Test App isn't responding", when the
/// tree holds one. Same match as [`detect_anr`].
pub fn anr_dialog_title(el: &Element) -> Option<String> {
    if let Some(t) = &el.text {
        let lower = t.to_lowercase();
        if lower.contains("isn't responding") || lower.contains("isn’t responding") {
            return Some(t.clone());
        }
    }
    el.children.iter().find_map(anr_dialog_title)
}

/// Put system `alerts` (iOS SpringBoard: permission prompts, "Open in …?")
/// over the app's tree. The user can only answer such an alert, so every
/// element of the app gets empty visible bounds: it leaves the visible
/// tree, which a step judges against, and stays in the full tree as a
/// hint. The alerts go under one [`SYSTEM_ALERTS`] node, the root's last
/// child, drawn on top.
pub fn cover_with_alerts(root: &mut Element, alerts: Vec<Element>) {
    if alerts.is_empty() {
        return;
    }
    cover(root, SYSTEM_ALERTS, alerts);
}

/// Put a browser sheet (iOS: an `ASWebAuthenticationSession` sign-in or an
/// `SFSafariViewController`, shown by another process) over the app's tree.
/// The sheet is part of the app's journey, so steps target it like the app,
/// and the app under it leaves the visible tree as [`cover_with_alerts`]
/// does. The sheet goes under one [`BROWSER_SHEET`] node; an alert over the
/// sheet covers it in turn.
pub fn cover_with_sheet(root: &mut Element, sheet: Element) {
    cover(root, BROWSER_SHEET, sheet.children);
}

fn cover(root: &mut Element, element_type: &str, children: Vec<Element>) {
    fn hide(e: &mut Element) {
        e.visible_bounds = Some(golem_element::Bounds::new(0, 0, 0, 0));
        e.hit_points.clear();
        e.children.iter_mut().for_each(hide);
    }
    root.children.iter_mut().for_each(hide);
    root.children.push(Element {
        element_type: element_type.to_string(),
        text: None,
        accessibility_label: None,
        accessibility_id: None,
        placeholder: None,
        enabled: true,
        checked: false,
        clickable: false,
        focused: false,
        bounds: root.bounds,
        visible_bounds: None,
        hit_points: Vec::new(),
        drawing_order: None,
        children,
    });
}

/// The element type of the node [`cover_with_alerts`] holds the OS's alerts
/// under, which tells them from an alert the app draws.
pub const SYSTEM_ALERTS: &str = "system_alerts";

/// The element type of the node [`cover_with_sheet`] holds a browser sheet
/// under.
pub const BROWSER_SHEET: &str = "browser_sheet";

/// An alert the OS draws over the app (iOS SpringBoard). It is answered only
/// through the system-alert endpoint: a tap through the app fires XCTest's
/// interruption monitor, which accepts it, whatever the step asked.
pub fn find_system_alert(root: &Element) -> Option<Element> {
    root.children
        .iter()
        .filter(|c| c.element_type == SYSTEM_ALERTS)
        .find_map(find_typed_alert)
}

/// An alert the app draws, which a tap answers. Not one of the OS's.
pub fn find_app_alert(root: &Element) -> Option<Element> {
    if !root
        .children
        .iter()
        .any(|c| c.element_type == SYSTEM_ALERTS)
    {
        return find_alert(root);
    }
    let mut app = root.clone();
    app.children.retain(|c| c.element_type != SYSTEM_ALERTS);
    find_alert(&app)
}

/// Find an alert dialog in the hierarchy.
/// iOS: an element of type `alert`. Android: the tree is the active
/// window's, so the root is the dialog when that window does not start at
/// the screen's origin and holds a button. An activity's window fills the
/// screen; a dialog's (an `AlertDialog`, a Compose dialog, the permission
/// prompt) is inset. Inner layouts are not checked: any screen has inset
/// frames that hold buttons. Assumes a full-screen activity window: an app
/// in split screen or a freeform window would read as a dialog.
pub fn find_alert(root: &Element) -> Option<Element> {
    if let Some(alert) = find_typed_alert(root) {
        return Some(alert);
    }
    if is_inset_window(&root.bounds) && has_button_descendant(root) {
        let mut alert = root.clone();
        alert.text = extract_alert_message(&alert);
        return Some(alert);
    }
    None
}

/// A window inset from the screen's origin. An activity that isn't drawn
/// edge to edge, such as a Chrome Custom Tab, starts below the status bar:
/// at the left edge and near its own top, so it is not inset. A bottom
/// sheet also starts at the left edge, but low on the screen.
fn is_inset_window(b: &golem_element::Bounds) -> bool {
    b.x > 0 || b.y * 10 > b.height
}

fn find_typed_alert(el: &Element) -> Option<Element> {
    if el.element_type.eq_ignore_ascii_case("alert") {
        let mut alert = el.clone();
        // Always extract the message body — the alert's own text is the title
        alert.text = extract_alert_message(&alert).or(alert.text);
        return Some(alert);
    }
    el.children.iter().find_map(find_typed_alert)
}

/// Extract the message text from an alert's descendants.
/// The first non-button text is the title, the second is the message.
fn extract_alert_message(el: &Element) -> Option<String> {
    let mut texts = Vec::new();
    collect_non_button_text(el, &mut texts);
    // Skip the title (first text), return the message (second text)
    if texts.len() >= 2 {
        Some(texts[1].clone())
    } else {
        texts.into_iter().next()
    }
}

fn collect_non_button_text(el: &Element, texts: &mut Vec<String>) {
    // Skip buttons and the alert root — collect leaf text elements
    let et = el.element_type.to_lowercase();
    if et == "button" || is_compose_answer(el) {
        return;
    }
    if let Some(ref text) = el.text {
        if !text.is_empty() && et != "alert" {
            texts.push(text.clone());
        }
    }
    for child in &el.children {
        collect_non_button_text(child, texts);
    }
}

/// An alert's title and message: its first two texts other than buttons.
/// The alert's own text when it has no other.
///
/// Not every text: an iOS alert also holds its scroll views' labels,
/// "Vertical scroll bar, 1 page".
pub fn alert_texts(alert: &Element) -> Vec<String> {
    let mut texts = Vec::new();
    collect_non_button_text(alert, &mut texts);
    texts.truncate(2);
    if texts.is_empty() {
        texts.extend(alert.text.clone().filter(|t| !t.is_empty()));
    }
    texts
}

/// Find all buttons in an alert element.
pub fn find_alert_buttons(alert: &Element) -> Vec<Element> {
    let mut buttons = Vec::new();
    collect_buttons(alert, &mut buttons);
    buttons
}

fn collect_buttons(el: &Element, buttons: &mut Vec<Element>) {
    if let Some(answer) = compose_answer(el) {
        buttons.push(answer);
        return;
    }
    if el.element_type.eq_ignore_ascii_case("button") {
        buttons.push(el.clone());
    }
    for child in &el.children {
        collect_buttons(child, buttons);
    }
}

fn is_compose_answer(el: &Element) -> bool {
    let unlabelled_button = |c: &Element| {
        c.element_type.eq_ignore_ascii_case("button")
            && [&c.text, &c.accessibility_label]
                .into_iter()
                .flatten()
                .all(|t| t.trim().is_empty())
    };
    el.clickable && el.children.iter().any(unlabelled_button)
}

/// A dialog button made of a clickable node holding its label as a text
/// node and an unlabelled `Button` node that only carries the role, as
/// Jetpack Compose reports one; any toolkit with that shape reads the same. It is
/// one button, labelled with its text and tapped on the clickable node.
fn compose_answer(el: &Element) -> Option<Element> {
    if !is_compose_answer(el) {
        return None;
    }
    let mut texts = Vec::new();
    for child in &el.children {
        collect_non_button_text(child, &mut texts);
    }
    let mut answer = el.clone();
    answer.element_type = "Button".to_string();
    answer.text = Some(texts.join(" "));
    answer.children.clear();
    Some(answer)
}

fn has_button_descendant(el: &Element) -> bool {
    if el.element_type == "Button" {
        return true;
    }
    el.children.iter().any(has_button_descendant)
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_element::{filter_viewport, Bounds, Viewport};

    fn parse(json: serde_json::Value) -> Element {
        crate::common::parse_hierarchy(&json.to_string())
            .expect("tree")
            .0
    }

    #[test]
    fn alert_texts_are_the_title_and_the_message() {
        let t = |text: &str, ty: &str| {
            serde_json::json!({"element_type": ty, "text": text,
                "bounds": {"x": 60, "y": 400, "width": 200, "height": 20}})
        };
        let alert = parse(serde_json::json!({
            "element_type": "alert",
            "bounds": {"x": 50, "y": 300, "width": 300, "height": 200},
            "children": [
                t("Allow tracking?", "text"),
                t("We use data for ads", "text"),
                t("Vertical scroll bar, 1 page", "other"),
                t("Allow", "button"),
            ]
        }));
        assert_eq!(
            alert_texts(&alert),
            ["Allow tracking?", "We use data for ads"]
        );
    }

    #[test]
    fn a_system_alert_covers_the_app_in_the_visible_tree_only() {
        let mut root = parse(serde_json::json!({
            "element_type": "window", "bounds": {"x": 0, "y": 0, "width": 400, "height": 800},
            "children": [{"element_type": "button", "text": "Submit",
                          "bounds": {"x": 10, "y": 100, "width": 100, "height": 44}}]
        }));
        let alert = parse(serde_json::json!({
            "element_type": "alert", "text": "Open in “App”?",
            "bounds": {"x": 60, "y": 380, "width": 270, "height": 104},
            "children": [{"element_type": "button", "text": "Open",
                          "bounds": {"x": 200, "y": 440, "width": 130, "height": 44}}]
        }));
        cover_with_alerts(&mut root, vec![alert]);
        let visible = filter_viewport(&root, &Viewport::from_root(&root));
        let texts: Vec<&str> = visible
            .children
            .iter()
            .filter_map(|e| e.text.as_deref())
            .collect();
        assert_eq!(
            texts,
            vec!["Open in “App”?", "Open"],
            "the app's Submit SHALL be covered"
        );
        assert_eq!(
            root.children[0].bounds,
            Bounds::new(10, 100, 100, 44),
            "the full tree SHALL keep it, as a hint"
        );
        assert!(find_alert(&root).is_some());
        assert!(
            find_system_alert(&root).is_some(),
            "it SHALL be known as the OS's"
        );
        assert!(
            find_app_alert(&root).is_none(),
            "and not as one the app draws"
        );
    }

    fn visible_texts(root: &Element) -> Vec<String> {
        filter_viewport(root, &Viewport::from_root(root))
            .children
            .iter()
            .filter_map(|e| e.text.clone())
            .collect()
    }

    fn app_with_sheet() -> Element {
        let mut root = parse(serde_json::json!({
            "element_type": "window", "bounds": {"x": 0, "y": 0, "width": 400, "height": 800},
            "children": [{"element_type": "button", "text": "Sign in",
                          "bounds": {"x": 10, "y": 100, "width": 100, "height": 44}}]
        }));
        let sheet = parse(serde_json::json!({
            "element_type": "window", "bounds": {"x": 0, "y": 0, "width": 400, "height": 800},
            "children": [{"element_type": "button", "text": "Continue with email",
                          "bounds": {"x": 20, "y": 300, "width": 200, "height": 44}}]
        }));
        cover_with_sheet(&mut root, sheet);
        root
    }

    #[test]
    fn a_browser_sheet_covers_the_app_and_is_targeted_like_it() {
        let root = app_with_sheet();
        assert_eq!(visible_texts(&root), ["Continue with email"]);
        assert_eq!(
            root.children[0].bounds,
            Bounds::new(10, 100, 100, 44),
            "the app SHALL stay in the full tree, as a hint"
        );
        assert!(
            find_system_alert(&root).is_none() && find_alert(&root).is_none(),
            "a sheet SHALL NOT read as an alert"
        );
    }

    #[test]
    fn an_alert_over_a_browser_sheet_covers_the_sheet() {
        let mut root = app_with_sheet();
        let alert = parse(serde_json::json!({
            "element_type": "alert", "text": "“App” Wants to Use “example.com” to Sign In",
            "bounds": {"x": 40, "y": 350, "width": 320, "height": 190},
            "children": [{"element_type": "button", "text": "Continue",
                          "bounds": {"x": 200, "y": 480, "width": 140, "height": 48}}]
        }));
        cover_with_alerts(&mut root, vec![alert]);
        assert_eq!(
            visible_texts(&root),
            ["“App” Wants to Use “example.com” to Sign In", "Continue"]
        );
        assert!(find_system_alert(&root).is_some());
    }

    #[test]
    fn an_alert_the_app_draws_is_not_a_system_alert() {
        let root = parse(serde_json::json!({
            "element_type": "window", "bounds": {"x": 0, "y": 0, "width": 400, "height": 800},
            "children": [{"element_type": "alert", "text": "Delete?",
                          "bounds": {"x": 60, "y": 380, "width": 270, "height": 104},
                          "children": [{"element_type": "button", "text": "Cancel",
                                        "bounds": {"x": 60, "y": 440, "width": 130, "height": 44}}]}]
        }));
        assert!(find_app_alert(&root).is_some());
        assert!(find_system_alert(&root).is_none());
    }

    #[test]
    fn no_system_alert_leaves_the_tree_as_it_is() {
        let mut root = parse(serde_json::json!({
            "element_type": "window", "bounds": {"x": 0, "y": 0, "width": 400, "height": 800},
            "children": [{"element_type": "button", "text": "Submit",
                          "bounds": {"x": 10, "y": 100, "width": 100, "height": 44}}]
        }));
        let before = format!("{root:?}");
        cover_with_alerts(&mut root, Vec::new());
        assert_eq!(format!("{root:?}"), before);
    }
}
