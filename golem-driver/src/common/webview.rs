// ---------------------------------------------------------------------------
// WebView detection helpers shared by Android and iOS drivers
// ---------------------------------------------------------------------------

/// Find the first WebView element in a JSON hierarchy and return its bounds (x, y).
///
/// Recognizes both Android (`class == "android.webkit.WebView"`) and iOS
/// (`element_type == "web_view"`) formats. Handles array roots (iOS companion
/// sends `[window, window]`).
pub(crate) fn find_webview_bounds(val: &serde_json::Value) -> Option<(i32, i32)> {
    // Handle array root
    if let Some(arr) = val.as_array() {
        for item in arr {
            if let Some(bounds) = find_webview_bounds(item) {
                return Some(bounds);
            }
        }
        return None;
    }
    // Android: class field
    let is_webview = val
        .get("class")
        .and_then(|v| v.as_str())
        .is_some_and(|c| c == "android.webkit.WebView")
        || val
            .get("element_type")
            .and_then(|v| v.as_str())
            .is_some_and(|e| e == "web_view");
    if is_webview {
        let bounds = val.get("bounds")?;
        // Support both {left,top} (Android) and {x,y} (iOS) formats
        let x = bounds
            .get("left")
            .or_else(|| bounds.get("x"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0) as i32;
        let y = bounds
            .get("top")
            .or_else(|| bounds.get("y"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0) as i32;
        return Some((x, y));
    }
    if let Some(children) = val.get("children").and_then(|c| c.as_array()) {
        for child in children {
            if let Some(bounds) = find_webview_bounds(child) {
                return Some(bounds);
            }
        }
    }
    None
}

/// Size `(width, height)` of the first WebView element, in the hierarchy's
/// units. Reads iOS `{width,height}` or Android `{left,top,right,bottom}`.
pub(crate) fn find_webview_size(val: &serde_json::Value) -> Option<(i32, i32)> {
    if let Some(arr) = val.as_array() {
        return arr.iter().find_map(find_webview_size);
    }
    let is_webview = val
        .get("class")
        .and_then(|v| v.as_str())
        .is_some_and(|c| c == "android.webkit.WebView")
        || val
            .get("element_type")
            .and_then(|v| v.as_str())
            .is_some_and(|e| e == "web_view");
    if is_webview {
        let b = val.get("bounds")?;
        let n = |k: &str| b.get(k).and_then(|v| v.as_i64()).map(|v| v as i32);
        let w = n("width").or_else(|| Some(n("right")? - n("left")?))?;
        let h = n("height").or_else(|| Some(n("bottom")? - n("top")?))?;
        return Some((w, h));
    }
    val.get("children")
        .and_then(|c| c.as_array())
        .and_then(|children| children.iter().find_map(find_webview_size))
}

/// Replace the first WebView element's children with DOM data from CDP/WebKit Inspector.
///
/// Recognizes both Android and iOS WebView element types. Handles array roots.
pub(crate) fn replace_webview_children(
    val: &mut serde_json::Value,
    dom: serde_json::Value,
) -> bool {
    if let Some(arr) = val.as_array_mut() {
        for item in arr {
            if replace_webview_children(item, dom.clone()) {
                return true;
            }
        }
        return false;
    }
    let is_webview = val
        .get("class")
        .and_then(|v| v.as_str())
        .is_some_and(|c| c == "android.webkit.WebView")
        || val
            .get("element_type")
            .and_then(|v| v.as_str())
            .is_some_and(|e| e == "web_view");
    if is_webview {
        if let Some(children) = val.get_mut("children").and_then(|c| c.as_array_mut()) {
            children.clear();
            children.push(dom);
        }
        return true;
    }
    if let Some(children) = val.get_mut("children").and_then(|c| c.as_array_mut()) {
        for child in children {
            if replace_webview_children(child, dom.clone()) {
                return true;
            }
        }
    }
    false
}

/// A raw hierarchy node's bounds as `(left, top, right, bottom)`. Reads iOS
/// `{x,y,width,height}` or Android `{left,top,right,bottom}`.
fn raw_rect(val: &serde_json::Value) -> Option<(i64, i64, i64, i64)> {
    let b = val.get("bounds")?;
    let n = |k: &str| b.get(k).and_then(|v| v.as_i64());
    if let (Some(x), Some(y), Some(w), Some(h)) = (n("x"), n("y"), n("width"), n("height")) {
        return Some((x, y, x + w, y + h));
    }
    Some((n("left")?, n("top")?, n("right")?, n("bottom")?))
}

fn is_raw_webview(val: &serde_json::Value) -> bool {
    val.get("class")
        .and_then(|v| v.as_str())
        .is_some_and(|c| c == "android.webkit.WebView")
        || val
            .get("element_type")
            .and_then(|v| v.as_str())
            .is_some_and(|e| e == "web_view")
}

/// How many WebViews are on screen: outermost WebView nodes (a WKWebView's
/// own scroll and content views are WebView nodes too) whose bounds overlap
/// the screen, taken as the first top-level node's bounds.
pub(crate) fn count_webviews_on_screen(val: &serde_json::Value) -> usize {
    fn walk(val: &serde_json::Value, screen: (i64, i64, i64, i64)) -> usize {
        if let Some(arr) = val.as_array() {
            return arr.iter().map(|v| walk(v, screen)).sum();
        }
        if is_raw_webview(val) {
            let on_screen = raw_rect(val).is_some_and(|(l, t, r, b)| {
                l.max(screen.0) < r.min(screen.2) && t.max(screen.1) < b.min(screen.3)
            });
            return usize::from(on_screen);
        }
        val.get("children")
            .map_or(0, |children| walk(children, screen))
    }
    let first = val.as_array().and_then(|a| a.first()).unwrap_or(val);
    let Some(screen) = raw_rect(first) else {
        return 0;
    };
    walk(val, screen)
}

/// Says each new WebView reading problem once, as a run warning, instead of
/// on every hierarchy read.
#[derive(Default)]
pub(crate) struct WebviewNote(std::sync::Mutex<Option<String>>);

impl WebviewNote {
    /// Record this read's problem (`None` when there was none), and warn
    /// when it differs from the last one said.
    pub(crate) fn set(&self, note: Option<String>) {
        let mut last = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if *last == note {
            return;
        }
        if let Some(n) = &note {
            golem_common::diag::warn(n);
        }
        *last = note;
    }
}

/// The run warning for several WebViews on one screen.
pub(crate) fn several_webviews_note(n: usize) -> String {
    format!(
        "{n} WebViews are on screen: golem merges a page's DOM only when one WebView is on \
         screen, so it reads these through accessibility"
    )
}

/// The run warning for an app with several pages on screen and one WebView.
pub(crate) fn ambiguous_pages_note(n: usize) -> String {
    format!(
        "{n} of the app's WebView pages report being on screen, and nothing says which one the \
         WebView shows: golem reads the WebView through accessibility"
    )
}
