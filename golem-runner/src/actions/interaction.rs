use std::time::Duration;

use anyhow::Result;
use golem_driver::{Direction, PlatformDriver};
use golem_element::Element;
use golem_parser::Step;
use tokio::time::{sleep, Instant};

use crate::context::ExecutionContext;
use crate::resolution::{
    build_selector, resolve_element, resolve_element_from, resolve_element_with_keyboard,
    selector_label, TreeRead,
};

mod gesture;
pub(crate) use gesture::*;

/// Minimum delay after a tap to prevent the OS interpreting sequential taps
/// as a double-tap. The step loop waits it out after the step's timeout,
/// overlapping the post-action settle.
pub(crate) const TAP_COOLDOWN: Duration = Duration::from_millis(300);
const DOUBLE_TAP_INTERVAL: Duration = Duration::from_millis(40);

/// If an element is partially off-screen, do a small swipe to bring more of
/// it into view. Useful for `within` containers that are just peeking in.
///
/// Callers should pass effective_bounds (visible_bounds when available).
pub(crate) async fn nudge_into_view(
    driver: &dyn PlatformDriver,
    bounds: &golem_element::Bounds,
    viewport: &golem_element::Viewport,
) {
    let bottom_overflow = (bounds.y + bounds.height) - viewport.height;
    let top_overflow = -(bounds.y);

    // If the container extends significantly below the viewport, swipe up
    // to bring more of it into view
    if bottom_overflow > 50 && bounds.y > 50 {
        let swipe_distance = bottom_overflow.min(viewport.height / 3);
        let cx = viewport.width / 2;
        let cy = viewport.height / 2;
        let _ = driver
            .swipe_coords(cx, cy + swipe_distance / 2, cx, cy - swipe_distance / 2)
            .await;
        let _ = crate::resolution::wait_for_settle(driver).await;
    }
    // If the container extends above the viewport, swipe down
    else if top_overflow > 50 && bounds.y + bounds.height < viewport.height - 50 {
        let swipe_distance = top_overflow.min(viewport.height / 3);
        let cx = viewport.width / 2;
        let cy = viewport.height / 2;
        let _ = driver
            .swipe_coords(cx, cy - swipe_distance / 2, cx, cy + swipe_distance / 2)
            .await;
        let _ = crate::resolution::wait_for_settle(driver).await;
    }
}

async fn tap_at(driver: &dyn PlatformDriver, x: i32, y: i32) -> Result<()> {
    driver.tap(x, y).await
}

/// Deadline for the keyboard to finish retracting after a pre-tap dismissal.
const KEYBOARD_RETRACT_TIMEOUT: Duration = Duration::from_millis(2000);

/// Dismiss an open soft keyboard before a tap, so a focused text input can't
/// absorb the synthesized touch and so the target isn't grazing the keyboard's
/// top edge. Applied on both platforms for consistent semantics: most acute on
/// iOS, where a tap on a web element while an input is focused is dropped
/// outright — the companion reports ok but no DOM click fires and focus isn't
/// even lost (#83), independent of gesture type or dwell — but a near-keyboard
/// tap can also mis-land on Android. Dismissing first restores a clean click.
///
/// `enabled` carries the `keep_keyboard` opt-out so the no-op path stays cheap.
/// No-op when the keyboard is already down: the tree that showed so is
/// returned, for the caller to look for its target in. `None` means the caller
/// MUST read a fresh one: retracting the keyboard reflows the page, so a
/// pre-dismissal tap point is stale.
async fn dismiss_keyboard_before_tap(
    driver: &dyn PlatformDriver,
    enabled: bool,
) -> Result<Option<TreeRead>> {
    if !enabled {
        return Ok(None);
    }
    let (root, meta) = crate::resolution::get_hierarchy_bounded(driver).await?;
    if meta.keyboard_height <= 0 {
        return Ok(Some((root, meta)));
    }
    retract_keyboard(driver).await?;
    Ok(None)
}

/// Hide the keyboard, known to be up, and wait for it to go down.
async fn retract_keyboard(driver: &dyn PlatformDriver) -> Result<()> {
    driver.hide_keyboard().await?;
    // Block on keyboard_height == 0 before returning so the caller's re-resolve
    // sees the reflowed layout (mirrors the keyboard-occlusion recovery in
    // resolve_element). Bounded so a keyboard that never retracts can't hang
    // the step past its own timeout.
    let deadline = Instant::now() + KEYBOARD_RETRACT_TIMEOUT;
    while Instant::now() < deadline {
        match driver.get_hierarchy().await {
            Ok((_, m)) => {
                if m.keyboard_height == 0 {
                    break;
                }
            }
            // A dead companion won't retract the keyboard — propagate the death
            // instead of spinning to the deadline (which would hide as EF408).
            Err(e) if crate::recovery::is_companion_death_err(&e) => return Err(e),
            Err(_) => {}
        }
        sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// Find a smaller switch/toggle control inside a larger switch/toggle row.
///
/// Spatial matching: looks for a switch/toggle element whose bounds fit entirely
/// inside the outer element AND is positioned on the right half. This handles
/// the iOS SwiftUI Toggle pattern where the label spans the full row but the
/// tappable control is on the right.
async fn find_inner_toggle(
    driver: &dyn PlatformDriver,
    outer: &golem_element::Element,
) -> Option<golem_element::Bounds> {
    let (root, _meta) = crate::resolution::get_hierarchy_bounded(driver)
        .await
        .ok()?;
    let mut candidates = Vec::new();
    collect_toggles(&root, &mut candidates);

    // iOS occasionally reports a child element's frame a few points larger
    // than its parent (SwiftUI hit-target rounding). Without a tolerance,
    // strict containment rejects the very pair this workaround targets.
    const TOL: i32 = 4;
    let ob = &outer.bounds;
    candidates.into_iter().find(|b| {
        let fits_inside = b.x + TOL >= ob.x
            && b.y + TOL >= ob.y
            && b.x + b.width <= ob.x + ob.width + TOL
            && b.y + b.height <= ob.y + ob.height + TOL;
        let is_smaller = b.width < ob.width || b.height < ob.height;
        let on_right = b.center_x() > ob.center_x();
        fits_inside && is_smaller && on_right
    })
}

fn collect_toggles(element: &golem_element::Element, out: &mut Vec<golem_element::Bounds>) {
    let et = element.element_type.to_lowercase();
    if et == "switch" || et == "toggle" {
        out.push(element.bounds);
    }
    for child in &element.children {
        collect_toggles(child, out);
    }
}

/// The element as the tap warning names it: its text or label, quoted.
fn tap_target_desc(elem: &golem_element::Element) -> String {
    [&elem.text, &elem.accessibility_label]
        .into_iter()
        .flatten()
        .find(|t| !t.is_empty())
        .map_or_else(|| elem.element_type.clone(), |t| format!("{t:?}"))
}

/// Find the target element and tap at its center coordinates.
///
/// When `auto_scroll = true`, if the element is not in the viewport but
/// exists in the full hierarchy, scrolls it into view first.
///
/// After tapping, waits for the UI to settle so the next step sees
/// a stable hierarchy.
pub(crate) async fn handle_tap(
    step: &Step,
    driver: &dyn PlatformDriver,
    ctx: &ExecutionContext<'_>,
) -> Result<()> {
    let seen = dismiss_keyboard_before_tap(driver, !step.keep_keyboard.unwrap_or(false)).await?;
    let (elem, coords) = resolve_element_from(step, driver, Some(ctx), seen).await?;
    if !elem.enabled && build_selector(step).enabled.is_none() {
        ctx.substep(golem_events::SubstepEvent::DriverWarning {
            message: format!(
                "tapped {} while it is disabled: add enabled = true to the selector to wait \
                 until it is enabled, or assert nothing changed if that is the point",
                tap_target_desc(&elem)
            ),
        });
    }

    // Workaround: iOS SwiftUI Toggles render as a full-width row with the
    // tappable switch control on the right. Tapping the row center hits the
    // label (no effect). We detect this by finding a smaller switch/toggle
    // element that fits inside the matched element's bounds, positioned on
    // the right side. This uses spatial matching (not parent-child) since
    // the visible tree is flat.
    let (x, y) = {
        let et = elem.element_type.to_lowercase();
        if et == "switch" || et == "toggle" {
            if let Some(inner) = find_inner_toggle(driver, &elem).await {
                (inner.center_x(), inner.center_y())
            } else {
                coords
            }
        } else {
            coords
        }
    };

    ctx.substep(golem_events::SubstepEvent::Tap {
        point: golem_events::Point { x, y },
        element_bounds: Some(golem_events::Rect {
            x: elem.bounds.x,
            y: elem.bounds.y,
            width: elem.bounds.width,
            height: elem.bounds.height,
        }),
    });
    tap_at(driver, x, y).await?;
    Ok(())
}

/// Find the target element and double-tap at its center coordinates.
/// Two taps are fired with 40ms between the start of each.
pub(crate) async fn handle_double_tap(
    step: &Step,
    driver: &dyn PlatformDriver,
    ctx: &ExecutionContext<'_>,
) -> Result<()> {
    let (_elem, (x, y)) = resolve_element(step, driver, Some(ctx)).await?;
    ctx.substep(golem_events::SubstepEvent::DoubleTap {
        point: golem_events::Point { x, y },
        element_bounds: None,
    });
    let start = Instant::now();
    tap_at(driver, x, y).await?;
    let elapsed = start.elapsed();
    if elapsed < DOUBLE_TAP_INTERVAL {
        sleep(DOUBLE_TAP_INTERVAL - elapsed).await;
    }
    tap_at(driver, x, y).await?;
    Ok(())
}

/// Find the target element (input field), tap it to focus, then type text.
///
/// The `input` field holds the string to type. The `text` field (and other
/// selectors) identify which element to type into.
pub(crate) async fn handle_type(
    step: &Step,
    driver: &dyn PlatformDriver,
    ctx: &ExecutionContext<'_>,
) -> Result<()> {
    let value = step.input.as_deref().ok_or_else(|| {
        golem_events::coded(
            golem_events::FailureCode::ParseMissingParam,
            anyhow::anyhow!("type action requires 'input' param"),
        )
    })?;

    // Prepare the input method BEFORE focusing the field — Android switches
    // to golem's IME, which must be active when the field's input
    // connection binds (i.e. before the tap below).
    driver.prepare_type(value).await?;

    // With a selector, tap to focus that field first; then verify focus
    // before typing. Under heavy load or mid-animation (keyboard opening
    // from a prior step), or with the field only grazing the keyboard's top
    // edge, the tap can miss and focus stays where it was, so the keystrokes
    // would land in the previous field. On a miss, dismiss the keyboard,
    // re-resolve and tap once more; if another field still holds focus, fail
    // rather than type into it.
    //
    // With NO selector, type into whatever is currently focused (append to
    // the field the previous step left focused, or send keystrokes the app
    // handles globally) — no tap, so the caret stays where it was (e.g. at
    // the end after a prior `type`).
    if step.has_element_selector() {
        let selector = build_selector(step);
        let may_hide_keyboard = !step.keep_keyboard.unwrap_or(false);
        let mut attempts = 0;
        loop {
            let mut target = resolve_element_with_keyboard(step, driver, Some(ctx)).await?;
            // A field whose middle is under the keyboard shows only a strip
            // above it, and a tap on that strip can miss. Bring it clear
            // first, as a user would.
            if may_hide_keyboard
                && target
                    .keyboard_top
                    .is_some_and(|top| target.element.effective_bounds().center_y() >= top)
            {
                retract_keyboard(driver).await?;
                target = resolve_element_with_keyboard(step, driver, Some(ctx)).await?;
            }
            let (x, y) = target.coords;
            driver.tap(x, y).await?;

            // Give the keyboard a moment to finish opening before checking
            // focus. Keyboard animations on Android are typically 200-400ms.
            sleep(Duration::from_millis(400)).await;

            let (root, meta) = crate::resolution::get_hierarchy_bounded(driver).await?;
            let mut vp = golem_element::Viewport::from_root(&root);
            if meta.keyboard_height > 0 {
                vp.height -= meta.keyboard_height;
            }
            let visible = golem_element::filter_viewport(&root, &vp);
            let targets: Vec<golem_element::Bounds> =
                golem_element::selector::find_elements(&visible, &selector)
                    .iter()
                    .map(|r| r.element.bounds)
                    .collect();
            let focused = find_focused(&visible);
            match focus_after_tap(&targets, focused) {
                FocusAfterTap::Taken => break,
                FocusAfterTap::Unknown if attempts >= 1 => break,
                FocusAfterTap::Elsewhere if attempts >= 1 => {
                    crate::fail_code!(
                        golem_events::FailureCode::FlowFocusMissed,
                        "type: tapping {} left {} focused, so the text would go into the \
                         wrong field",
                        selector_label(&selector),
                        focused.map_or_else(|| "another field".to_string(), tap_target_desc),
                    );
                }
                FocusAfterTap::Unknown | FocusAfterTap::Elsewhere => {}
            }
            attempts += 1;
            dismiss_keyboard_before_tap(driver, may_hide_keyboard).await?;
        }
    }

    let typing = tokio::time::Instant::now();
    let unconfirmed = driver.type_text(value).await?;
    ctx.substep(golem_events::SubstepEvent::TextInput {
        text: value.to_string(),
        field_bounds: None,
        duration_ms: typing.elapsed().as_millis() as u64,
    });
    // Some(true) = the companion's post-type check saw no change yet
    // (slow IME). Stretch the next settle so the follow-up assert doesn't
    // race the not-yet-updated field.
    if unconfirmed == Some(true) {
        ctx.extend_next_settle
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(())
}

/// Delete `count` characters from the currently focused text field
/// (`count` defaults to 1).
///
/// Focus-only by design — it does NOT take a selector. A selector-driven
/// tap-to-focus re-places the caret at the tap point, which lands
/// mid-text on a filled field (deleting the wrong char), and there is no
/// reliable cross-platform "move caret to end" to correct it (iOS has no
/// such primitive). The field is instead expected to be focused by the
/// preceding step (`type` leaves the caret at the end); a stray selector
/// is rejected rather than silently mis-targeted.
pub(crate) async fn handle_backspace(
    step: &Step,
    driver: &dyn PlatformDriver,
    ctx: &ExecutionContext<'_>,
) -> Result<()> {
    if step.has_element_selector() {
        anyhow::bail!(
            "backspace operates on the currently focused field and does not take \
             a selector — `type` or `tap` the field first, then `backspace`"
        );
    }

    let count = step
        .params
        .get("count")
        .and_then(|v| v.as_integer())
        .map(|n| n as u32)
        .unwrap_or(1);

    if driver.backspace(count).await? == Some(true) {
        ctx.extend_next_settle
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(())
}

/// Number of characters the focused field actually holds.
///
/// `text` is what the *user sees*, which for an empty input is the
/// placeholder: the webview traversal emits `placeholder` only while an
/// empty input is showing it, and the native normaliser resolves an input's
/// `text` through value → placeholder → label. Both make
/// `text == placeholder` the signal for "nothing typed". Without this a
/// clear on an empty iOS field would backspace once per placeholder
/// character. A field whose real contents happen to equal its placeholder
/// reads as empty — unavoidable without a wire-format change, and harmless
/// (the clear no-ops on an already-matching field).
fn focused_content_len(elem: &Element) -> usize {
    let text = elem.text.as_deref().unwrap_or("");
    if let Some(placeholder) = elem.placeholder.as_deref() {
        if !placeholder.is_empty() && text == placeholder {
            return 0;
        }
    }
    text.chars().count()
}

/// Where focus is after `type` taps its field.
#[derive(Debug, PartialEq)]
enum FocusAfterTap {
    /// The field, or a node inside or around it, has focus.
    Taken,
    /// A field elsewhere on screen has focus.
    Elsewhere,
    /// Nothing reports focus: some apps never expose it, so this can't fail.
    Unknown,
}

fn focus_after_tap(
    targets: &[golem_element::Bounds],
    focused: Option<&golem_element::Element>,
) -> FocusAfterTap {
    let Some(focused) = focused else {
        return FocusAfterTap::Unknown;
    };
    let overlaps = |t: &golem_element::Bounds| {
        let i = t.intersect(&focused.bounds);
        i.width > 0 && i.height > 0
    };
    if targets.iter().any(overlaps) {
        FocusAfterTap::Taken
    } else {
        FocusAfterTap::Elsewhere
    }
}

/// Depth-first search for the input-focused node.
fn find_focused(root: &Element) -> Option<&Element> {
    if root.focused {
        return Some(root);
    }
    root.children.iter().find_map(find_focused)
}

/// Passes of (measure → delete) before giving up. One suffices whenever the
/// caret sits at the end; a second covers a field that re-formats what it
/// holds as characters are removed (a phone/currency mask re-inserting
/// separators). A caret left mid-field can never finish, and is caught by
/// the no-progress check rather than by burning all the passes.
const CLEAR_TEXT_MAX_PASSES: usize = 3;

/// Empty the currently focused text field.
///
/// Focus-only for the same reason as [`handle_backspace`] — a selector-driven
/// tap would re-place the caret at the tap point.
///
/// Composed host-side from the hierarchy plus `backspace` rather than given a
/// companion endpoint: both platforms already report the focused node and its
/// contents, so the length is knowable without new wire surface. The
/// alternatives each cost more and work less well — iOS has no XCUITest
/// "clear", its select-all needs a long-press and a tap on localised edit-menu
/// text, and `typeKey(.command)` depends on a hardware keyboard the simulator
/// only sometimes has and a device never does. Android's `ACTION_SET_TEXT`
/// would work but writes the field directly, bypassing the IME that a real
/// user's deletes go through.
pub(crate) async fn handle_clear_text(
    step: &Step,
    driver: &dyn PlatformDriver,
    ctx: &ExecutionContext<'_>,
) -> Result<()> {
    if step.has_element_selector() {
        anyhow::bail!(
            "clear_text operates on the currently focused field and does not take \
             a selector — `type` or `tap` the field first, then `clear_text`"
        );
    }

    let mut previous_len: Option<usize> = None;
    for _ in 0..CLEAR_TEXT_MAX_PASSES {
        let (root, meta) = crate::resolution::get_hierarchy_bounded(driver).await?;
        crate::record_tree_fetch(meta.node_count);
        let mut vp = golem_element::Viewport::from_root(&root);
        if meta.keyboard_height > 0 {
            vp.height -= meta.keyboard_height;
        }
        // The visible tree decides, as everywhere else: a field the user
        // can't see is not one a step may act on.
        let visible = golem_element::filter_viewport(&root, &vp);

        let Some(focused) = find_focused(&visible) else {
            anyhow::bail!(
                "clear_text found no focused field — `type` or `tap` the field first, \
                 then `clear_text`"
            );
        };

        let len = focused_content_len(focused);
        if len == 0 {
            return Ok(());
        }
        // Deleting from a caret the user left mid-field only ever removes the
        // prefix, so the tail survives every pass. Stalling is reported, not
        // retried — there is no cross-platform way to move the caret to the
        // end (see `handle_backspace`).
        if previous_len.is_some_and(|prev| len >= prev) {
            anyhow::bail!(
                "clear_text stalled with {len} character(s) left in the field — the \
                 caret is not at the end of the text, so deletes can't reach the rest. \
                 Re-focus the field with `type` before clearing."
            );
        }
        previous_len = Some(len);

        if driver.backspace(len as u32).await? == Some(true) {
            ctx.extend_next_settle
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    anyhow::bail!(
        "clear_text could not empty the field in {CLEAR_TEXT_MAX_PASSES} passes — it \
         keeps refilling as characters are deleted"
    )
}

/// Find the target element and long press at its center coordinates.
/// `duration` in ms, defaults to 1000 if not specified in `step.params`.
pub(crate) async fn handle_long_press(
    step: &Step,
    driver: &dyn PlatformDriver,
    ctx: &ExecutionContext<'_>,
) -> Result<()> {
    let seen = dismiss_keyboard_before_tap(driver, !step.keep_keyboard.unwrap_or(false)).await?;
    let (_elem, (x, y)) = resolve_element_from(step, driver, Some(ctx), seen).await?;

    let duration = step.duration.unwrap_or(1000);

    driver.long_press(x, y, duration).await?;
    Ok(())
}

/// Swipe in a direction. May optionally target a specific element (ignored for
/// the swipe call itself, but element resolution validates the element exists).
pub(crate) async fn handle_swipe(
    step: &Step,
    driver: &dyn PlatformDriver,
    ctx: &ExecutionContext<'_>,
) -> Result<()> {
    let (root, meta) = crate::resolution::get_hierarchy_bounded(driver).await?;
    let mut vp = golem_element::Viewport::from_root(&root);
    if meta.keyboard_height > 0 {
        vp.height -= meta.keyboard_height;
    }

    // Build the path: start (prepend) + path + end (append)
    let mut path_groups: Vec<&golem_parser::SelectorGroup> = Vec::new();
    if let Some(ref s) = step.start {
        path_groups.push(s);
    }
    for p in &step.points {
        path_groups.push(p);
    }
    if let Some(ref e) = step.end {
        path_groups.push(e);
    }

    // Resolve each path point to (x, y) coordinates
    let resolve_point = |group: &golem_parser::SelectorGroup| -> Option<(i32, i32)> {
        use crate::resolution::build_selector_from_group;
        use golem_element::selector::find_elements;

        let has_element = group.text.is_some()
            || group.accessibility_label.is_some()
            || group.below.is_some()
            || group.above.is_some();

        if has_element {
            let sel = build_selector_from_group(group);
            let visible = golem_element::filter_viewport(&root, &vp);
            let results = find_elements(&visible, &sel);
            if let Some(first) = results.first() {
                let base_x = first.element.bounds.center_x();
                let base_y = first.element.bounds.center_y();
                let x = group
                    .x
                    .as_ref()
                    .map(|xv| {
                        crate::resolution::resolve_coord_public(
                            xv,
                            vp.width,
                            Some(base_x),
                            Some(first.element.bounds.width),
                            Some(first.element.bounds.x),
                        )
                    })
                    .unwrap_or(base_x);
                let y = group
                    .y
                    .as_ref()
                    .map(|yv| {
                        crate::resolution::resolve_coord_public(
                            yv,
                            vp.height,
                            Some(base_y),
                            Some(first.element.bounds.height),
                            Some(first.element.bounds.y),
                        )
                    })
                    .unwrap_or(base_y);
                return Some((x, y));
            }
        }

        if group.x.is_some() || group.y.is_some() {
            let x = group
                .x
                .as_ref()
                .map(|xv| crate::resolution::resolve_coord_public(xv, vp.width, None, None, None))
                .unwrap_or(vp.width / 2);
            let y = group
                .y
                .as_ref()
                .map(|yv| crate::resolution::resolve_coord_public(yv, vp.height, None, None, None))
                .unwrap_or(vp.height / 2);
            return Some((x, y));
        }

        None
    };

    let mut points: Vec<(i32, i32)> = path_groups
        .iter()
        .filter_map(|g| resolve_point(g))
        .collect();

    // If no path points resolved, use direction to create a 2-point path
    if points.is_empty() {
        let direction_str = step
            .params
            .get("direction")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let direction = match direction_str {
            "up" => Direction::Up,
            "down" => Direction::Down,
            "left" => Direction::Left,
            "right" => Direction::Right,
            other => crate::fail_code!(
                golem_events::FailureCode::ParseMissingParam,
                "Invalid swipe direction: \"{}\"",
                other
            ),
        };
        // Raw viewport: make_safe_viewport subtracts the keyboard itself, so
        // passing the already-trimmed `vp` would double-subtract and collapse
        // the safe area to a sliver (zero-displacement swipe). `vp` stays
        // keyboard-trimmed for the visible-filter / coord resolution above.
        let raw_vp = golem_element::Viewport::from_root(&root);
        let safe_vp = crate::scroll::make_safe_viewport(&raw_vp, &meta);
        let (sx, sy) = crate::scroll::default_swipe_start(&safe_vp, direction);
        let (fx, fy, tx, ty) = crate::scroll::swipe_from(&safe_vp, direction, sx, sy, 40);
        points = vec![(fx, fy), (tx, ty)];
    }

    // If only one point + direction, compute the second point
    if points.len() == 1 {
        let direction_str = step
            .params
            .get("direction")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let dist = vp.height * 2 / 5;
        let (sx, sy) = points[0];
        let end = match direction_str {
            "up" => (sx, sy - dist),
            "down" => (sx, sy + dist),
            "left" => (sx - dist, sy),
            "right" => (sx + dist, sy),
            _ => crate::fail_code!(
                golem_events::FailureCode::ParseMissingParam,
                "swipe with one point requires direction"
            ),
        };
        points.push(end);
    }

    if points.len() < 2 {
        crate::fail_code!(
            golem_events::FailureCode::ParseMissingParam,
            "swipe requires at least 2 points (start + end, or direction)"
        );
    }

    // Execute the swipe
    ctx.substep(golem_events::SubstepEvent::Swipe {
        from: golem_events::Point {
            x: points[0].0,
            y: points[0].1,
        },
        to: golem_events::Point {
            x: points.last().map_or(0, |p| p.0),
            y: points.last().map_or(0, |p| p.1),
        },
        duration_ms: None,
        path: if points.len() > 2 {
            points
                .iter()
                .map(|&(x, y)| golem_events::Point { x, y })
                .collect()
        } else {
            Vec::new()
        },
    });
    if points.len() == 2 {
        driver
            .swipe_coords(points[0].0, points[0].1, points[1].0, points[1].1)
            .await?;
    } else {
        // 3+ points: continuous gesture (single finger, no lift between segments)
        let duration = step.duration.unwrap_or(300);
        driver
            .gesture(vec![golem_driver::GestureFinger {
                points,
                duration_ms: duration,
            }])
            .await?;
    }

    Ok(())
}

/// Scroll in a direction until an element matching the step's selectors is found.
///
/// Params:
/// - `direction`: up/down/left/right (default "down")
///
/// Termination: action timeout bounds wall-clock; stall detection bails
/// when consecutive swipes have no effect on the tree. Number of swipes
/// is unbounded by design.
pub(crate) async fn handle_scroll(
    step: &Step,
    driver: &dyn PlatformDriver,
    ctx: &ExecutionContext<'_>,
) -> Result<()> {
    let direction_str = step
        .params
        .get("direction")
        .and_then(|v| v.as_str())
        .unwrap_or("down");

    let direction = match direction_str {
        "up" => Direction::Up,
        "down" => Direction::Down,
        "left" => Direction::Left,
        "right" => Direction::Right,
        other => crate::fail_code!(
            golem_events::FailureCode::ParseMissingParam,
            "Invalid scroll direction: \"{}\"",
            other
        ),
    };

    let selector = build_selector(step);

    // Resolve `within` container — scroll to it first if off-screen.
    let container_bounds = if let Some(ref within_group) = step.within {
        use crate::resolution::build_selector_from_group;
        use golem_element::selector::find_elements;
        let (root, meta) = crate::resolution::get_hierarchy_bounded(driver).await?;
        let mut vp = golem_element::Viewport::from_root(&root);
        if meta.keyboard_height > 0 {
            vp.height -= meta.keyboard_height;
        }
        let visible = golem_element::filter_viewport(&root, &vp);
        let within_sel = build_selector_from_group(within_group);

        let in_viewport = find_elements(&visible, &within_sel)
            .first()
            .map(|r| r.element.bounds);

        if let Some(b) = in_viewport {
            // Container is visible — but try to get more of it on screen
            nudge_into_view(driver, &b, &vp).await;
            // Re-fetch bounds after nudge
            let (r, m) = crate::resolution::get_hierarchy_bounded(driver).await?;
            let mut v = golem_element::Viewport::from_root(&r);
            if m.keyboard_height > 0 {
                v.height -= m.keyboard_height;
            }
            let vis = golem_element::filter_viewport(&r, &v);
            find_elements(&vis, &within_sel)
                .first()
                .map(|r| r.element.bounds)
                .or(in_viewport)
        } else {
            // Container not visible — scroll to bring it into view
            let _ = crate::scroll::scroll_to_element(
                &within_sel,
                driver,
                golem_driver::Direction::Down,
                None,
                None,
                ctx.emitter,
                // Bringing a container into view — first sighting is enough;
                // the target's visibility goal applies to the final scroll.
                0.0,
            )
            .await;
            // Nudge to get more of the container visible
            let (fresh, fresh_meta) = crate::resolution::get_hierarchy_bounded(driver).await?;
            let mut fresh_vp = golem_element::Viewport::from_root(&fresh);
            if fresh_meta.keyboard_height > 0 {
                fresh_vp.height -= fresh_meta.keyboard_height;
            }
            let fresh_visible = golem_element::filter_viewport(&fresh, &fresh_vp);
            let bounds = find_elements(&fresh_visible, &within_sel)
                .first()
                .map(|r| r.element.bounds);
            if let Some(ref b) = bounds {
                nudge_into_view(driver, b, &fresh_vp).await;
                // Re-fetch after nudge
                let (r2, m2) = crate::resolution::get_hierarchy_bounded(driver).await?;
                let mut v2 = golem_element::Viewport::from_root(&r2);
                if m2.keyboard_height > 0 {
                    v2.height -= m2.keyboard_height;
                }
                let vis2 = golem_element::filter_viewport(&r2, &v2);
                find_elements(&vis2, &within_sel)
                    .first()
                    .map(|r| r.element.bounds)
                    .or(bounds)
            } else {
                bounds
            }
        }
    } else {
        None
    };

    crate::scroll::scroll_to_element(
        &selector,
        driver,
        direction,
        step.scroll_timeout,
        container_bounds,
        ctx.emitter,
        crate::scroll::target_fraction_from(step.visibility_percentage, container_bounds.is_some()),
    )
    .await?;
    Ok(())
}

/// Dismiss the on-screen keyboard. No element resolution needed.
pub(crate) async fn handle_hide_keyboard(driver: &dyn PlatformDriver) -> Result<()> {
    driver.hide_keyboard().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::test_helpers::*;
    use crate::context::test_ctx;
    use golem_driver::MockPlatformDriver;
    use golem_element::Bounds;
    use std::path::Path;

    fn disabled_submit() -> golem_element::Element {
        let mut root = root_with_button("Submit");
        root.children[0].enabled = false;
        root
    }

    async fn tap_warnings(step: &Step, driver: &MockPlatformDriver) -> Vec<String> {
        let ctx = test_ctx(Path::new("."));
        *ctx.substep_log.lock().expect("lock") = Some(Vec::new());
        handle_tap(step, driver, &ctx)
            .await
            .expect("the tap SHALL pass");
        let log = ctx
            .substep_log
            .lock()
            .expect("lock")
            .take()
            .unwrap_or_default();
        log.into_iter()
            .filter_map(|e| match e {
                golem_events::SubstepEvent::DriverWarning { message } => Some(message),
                _ => None,
            })
            .collect()
    }

    // A tap on a disabled element is not an error (a flow may check that
    // nothing happens), but it is usually too early, so it says so.
    #[tokio::test]
    async fn a_tap_on_a_disabled_element_taps_and_warns() {
        let driver = MockPlatformDriver::new(disabled_submit());
        let mut step = make_step("tap");
        step.on_text = Some("Submit".into());
        let warnings = tap_warnings(&step, &driver).await;
        assert_eq!(
            driver
                .get_calls()
                .iter()
                .filter(|(m, _)| m == "tap")
                .count(),
            1
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.starts_with(r#"tapped "Submit" while it is disabled"#)
                    && w.contains("enabled = true")),
            "{warnings:?}"
        );
    }

    #[tokio::test]
    async fn a_tap_that_asks_for_the_disabled_state_does_not_warn() {
        let driver = MockPlatformDriver::new(disabled_submit());
        let mut step = make_step("tap");
        step.on_text = Some("Submit".into());
        step.on_enabled = Some(false);
        assert!(tap_warnings(&step, &driver).await.is_empty());
    }

    // ── 1. tap action finds element and taps at correct coordinates ──

    #[tokio::test]
    async fn tap_action_finds_element_and_taps_at_correct_coordinates() {
        let root = root_with_button("Submit");
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("tap");
        step.on_text = Some("Submit".to_string());

        let ctx = test_ctx(Path::new("."));
        handle_tap(&step, &driver, &ctx)
            .await
            .expect("tap should succeed");

        let calls = driver.get_calls();
        // get_hierarchy + tap
        let tap_calls: Vec<_> = calls.iter().filter(|c| c.0 == "tap").collect();
        assert_eq!(tap_calls.len(), 1);
        // Button bounds: x=100, y=200, w=100, h=44 => center = (150, 222)
        assert_eq!(tap_calls[0].1, vec!["150", "222"]);
    }

    // ── 2. double_tap sends two taps at correct coordinates ───────────

    #[tokio::test]
    async fn double_tap_sends_two_taps_at_correct_coordinates() {
        let root = root_with_button("Submit");
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("double_tap");
        step.on_text = Some("Submit".to_string());

        let ctx = test_ctx(Path::new("."));
        handle_double_tap(&step, &driver, &ctx)
            .await
            .expect("double_tap SHALL succeed");

        let calls = driver.get_calls();
        let tap_calls: Vec<_> = calls.iter().filter(|c| c.0 == "tap").collect();
        assert_eq!(
            tap_calls.len(),
            2,
            "double_tap SHALL produce exactly two tap calls"
        );
        // Both taps hit the same center: x=100+100/2=150, y=200+44/2=222
        assert_eq!(tap_calls[0].1, vec!["150", "222"]);
        assert_eq!(tap_calls[1].1, vec!["150", "222"]);
    }

    // ── 2b. pre-tap keyboard dismissal (#83) ────────────────────────

    fn hide_calls(driver: &MockPlatformDriver) -> usize {
        driver
            .get_calls()
            .iter()
            .filter(|c| c.0 == "hide_keyboard")
            .count()
    }

    #[tokio::test]
    async fn dismiss_keyboard_disabled_is_noop() {
        let driver = MockPlatformDriver::new(root_with_button("Submit"));
        driver.set_keyboard_height(300);
        dismiss_keyboard_before_tap(&driver, false)
            .await
            .expect("disabled dismissal SHALL be a no-op");
        assert_eq!(hide_calls(&driver), 0, "disabled SHALL NOT hide keyboard");
    }

    #[tokio::test]
    async fn dismiss_keyboard_noop_when_keyboard_down() {
        let driver = MockPlatformDriver::new(root_with_button("Submit"));
        // keyboard_height defaults to 0 (down).
        dismiss_keyboard_before_tap(&driver, true)
            .await
            .expect("keyboard-down dismissal SHALL be a no-op");
        assert_eq!(
            hide_calls(&driver),
            0,
            "no hide when the keyboard is already down"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dismiss_keyboard_hides_when_open() {
        let driver = MockPlatformDriver::new(root_with_button("Submit"));
        driver.set_keyboard_height(300);
        dismiss_keyboard_before_tap(&driver, true)
            .await
            .expect("open-keyboard dismissal SHALL hide it");
        assert_eq!(
            hide_calls(&driver),
            1,
            "an open keyboard SHALL be dismissed once before the tap"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn handle_tap_dismisses_open_keyboard_before_tapping() {
        let driver = MockPlatformDriver::new(root_with_button("Submit"));
        driver.set_keyboard_height(300);
        let mut step = make_step("tap");
        step.on_text = Some("Submit".to_string());

        let ctx = test_ctx(Path::new("."));
        handle_tap(&step, &driver, &ctx)
            .await
            .expect("tap succeeds");

        assert_eq!(
            hide_calls(&driver),
            1,
            "tap SHALL dismiss the open keyboard before tapping"
        );
        assert_eq!(
            driver.get_calls().iter().filter(|c| c.0 == "tap").count(),
            1,
            "tap SHALL still fire after the dismissal"
        );
    }

    fn read_calls(driver: &MockPlatformDriver) -> usize {
        driver
            .get_calls()
            .iter()
            .filter(|c| c.0 == "get_hierarchy")
            .count()
    }

    #[tokio::test(start_paused = true)]
    async fn handle_tap_reads_the_screen_once_when_the_keyboard_is_down() {
        let driver = MockPlatformDriver::new(root_with_button("Submit"));
        let mut step = make_step("tap");
        step.on_text = Some("Submit".to_string());

        let ctx = test_ctx(Path::new("."));
        handle_tap(&step, &driver, &ctx)
            .await
            .expect("tap succeeds");

        assert_eq!(
            read_calls(&driver),
            1,
            "the target SHALL be found in the tree the keyboard check read"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn handle_tap_reads_again_for_a_target_missing_from_the_first_tree() {
        let driver = MockPlatformDriver::new(root_with_button("Submit"));
        driver.push_hierarchy(root_with_button("Loading"));
        let mut step = make_step("tap");
        step.on_text = Some("Submit".to_string());

        let ctx = test_ctx(Path::new("."));
        handle_tap(&step, &driver, &ctx)
            .await
            .expect("a target that shows up later SHALL still be tapped");

        assert_eq!(
            read_calls(&driver),
            2,
            "the second look SHALL be a new read"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn handle_tap_keep_keyboard_skips_dismissal() {
        let driver = MockPlatformDriver::new(root_with_button("Submit"));
        driver.set_keyboard_height(300);
        let mut step = make_step("tap");
        step.on_text = Some("Submit".to_string());
        step.keep_keyboard = Some(true);

        let ctx = test_ctx(Path::new("."));
        handle_tap(&step, &driver, &ctx)
            .await
            .expect("tap succeeds");

        assert_eq!(
            hide_calls(&driver),
            0,
            "keep_keyboard SHALL suppress the pre-tap dismissal"
        );
    }

    // ── 3. type action types text to element ─────────────────────────

    #[tokio::test]
    async fn type_action_types_text_to_element() {
        let root = root_with_input("email");
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("type");
        step.on_accessibility_label = Some("email".to_string());
        step.input = Some("user@example.com".to_string());

        let ctx = test_ctx(Path::new("."));
        handle_type(&step, &driver, &ctx)
            .await
            .expect("type should succeed");

        let calls = driver.get_calls();
        // Should have: get_hierarchy, tap (to focus), type_text
        let tap_calls: Vec<_> = calls.iter().filter(|c| c.0 == "tap").collect();
        assert_eq!(tap_calls.len(), 1);
        // TextField bounds: x=20, y=100, w=300, h=44 => center = (170, 122)
        assert_eq!(tap_calls[0].1, vec!["170", "122"]);

        let type_calls: Vec<_> = calls.iter().filter(|c| c.0 == "type_text").collect();
        assert_eq!(type_calls.len(), 1);
        assert_eq!(type_calls[0].1, vec!["user@example.com"]);
    }

    // ── 3b. type sets extend_next_settle iff the companion couldn't
    //        verify the mutation (Some(true)); a verified or absent
    //        signal leaves the one-shot flag clear ────────────────────
    #[tokio::test]
    async fn type_sets_extend_next_settle_on_unverified_mutation() {
        use std::sync::atomic::Ordering;

        // Some(true) = field text unchanged after typing → extend.
        let driver = MockPlatformDriver::new(root_with_input("email"));
        driver.set_type_verify(Some(true));
        let mut step = make_step("type");
        step.on_accessibility_label = Some("email".to_string());
        step.input = Some("hello".to_string());
        let ctx = test_ctx(Path::new("."));
        handle_type(&step, &driver, &ctx)
            .await
            .expect("type SHALL succeed");
        assert!(
            ctx.extend_next_settle
                .load(std::sync::atomic::Ordering::Relaxed),
            "un-verified mutation (Some(true)) SHALL arm the extended settle"
        );

        // None (no signal, e.g. iOS / old companion) → do NOT extend.
        let driver2 = MockPlatformDriver::new(root_with_input("email"));
        driver2.set_type_verify(None);
        let ctx2 = test_ctx(Path::new("."));
        handle_type(&step, &driver2, &ctx2)
            .await
            .expect("type SHALL succeed");
        assert!(
            !ctx2.extend_next_settle.load(Ordering::Relaxed),
            "absent verify signal (None) SHALL NOT arm the extended settle"
        );
    }

    // ── 3c. type with no selector sends keystrokes to the focused field
    //        without tapping (append / global keypresses) ───────────────
    #[tokio::test]
    async fn type_without_selector_types_into_focus_without_tapping() {
        let driver = MockPlatformDriver::new(root_with_input("email"));
        let mut step = make_step("type");
        step.input = Some(" more".to_string());
        // No selector — should not resolve/tap, just type into current focus.

        let ctx = test_ctx(Path::new("."));
        handle_type(&step, &driver, &ctx)
            .await
            .expect("no-selector type SHALL succeed");

        let calls = driver.get_calls();
        assert!(
            calls.iter().all(|c| c.0 != "tap"),
            "no-selector type SHALL NOT tap"
        );
        let type_calls: Vec<_> = calls.iter().filter(|c| c.0 == "type_text").collect();
        assert_eq!(type_calls.len(), 1);
        assert_eq!(type_calls[0].1, vec![" more"]);
    }

    // ── 3d. clear_text ───────────────────────────────────────────────

    /// Root holding one focused input carrying `text`, plus an unfocused
    /// input ahead of it — so a test that measures the wrong node measures
    /// the decoy.
    fn root_with_focused_field(text: &str, placeholder: Option<&str>) -> Element {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let mut decoy = make_element_with_id("TextField", "decoy", Bounds::new(20, 40, 300, 44));
        decoy.text = Some("decoy contents that are much longer".to_string());
        root.children.push(decoy);

        let mut field = make_element_with_id("TextField", "field", Bounds::new(20, 100, 300, 44));
        field.text = Some(text.to_string());
        field.placeholder = placeholder.map(str::to_string);
        field.focused = true;
        root.children.push(field);
        root
    }

    fn backspace_counts(driver: &MockPlatformDriver) -> Vec<String> {
        driver
            .get_calls()
            .iter()
            .filter(|c| c.0 == "backspace")
            .map(|c| c.1[0].clone())
            .collect()
    }

    #[test]
    fn a_field_showing_its_placeholder_holds_nothing() {
        let empty = root_with_focused_field("Enter email", Some("Enter email"));
        assert_eq!(
            focused_content_len(find_focused(&empty).expect("focused")),
            0
        );

        let filled = root_with_focused_field("a@b.c", Some("Enter email"));
        assert_eq!(
            focused_content_len(find_focused(&filled).expect("focused")),
            5
        );
    }

    #[test]
    fn content_length_counts_characters_not_bytes() {
        let root = root_with_focused_field("日本語", None);
        assert_eq!(
            focused_content_len(find_focused(&root).expect("focused")),
            3
        );
    }

    #[test]
    fn find_focused_skips_unfocused_fields() {
        let root = root_with_focused_field("abc", None);
        let found = find_focused(&root).expect("focused node");
        assert_eq!(found.accessibility_label.as_deref(), Some("field"));
    }

    #[tokio::test]
    async fn clear_text_deletes_exactly_the_focused_fields_length() {
        let driver = MockPlatformDriver::new(root_with_focused_field("golem test", None));
        // Second measure sees the field emptied by the deletes.
        driver.push_hierarchy(root_with_focused_field("golem test", None));
        driver.push_hierarchy(root_with_focused_field("", None));

        let ctx = test_ctx(Path::new("."));
        handle_clear_text(&make_step("clear_text"), &driver, &ctx)
            .await
            .expect("clear_text SHALL succeed");

        // 10 chars, one pass — not the 35-char decoy.
        assert_eq!(backspace_counts(&driver), vec!["10"]);
    }

    #[tokio::test]
    async fn clear_text_on_a_field_showing_its_placeholder_deletes_nothing() {
        let driver =
            MockPlatformDriver::new(root_with_focused_field("Enter email", Some("Enter email")));

        let ctx = test_ctx(Path::new("."));
        handle_clear_text(&make_step("clear_text"), &driver, &ctx)
            .await
            .expect("clear_text on an empty field SHALL succeed");

        assert!(
            backspace_counts(&driver).is_empty(),
            "an empty field SHALL NOT be backspaced over its placeholder"
        );
    }

    #[tokio::test]
    async fn clear_text_reports_a_caret_that_deletes_cannot_reach() {
        // A caret left mid-field: each pass removes the prefix and the tail
        // survives, so the measured length stops falling.
        let driver = MockPlatformDriver::new(root_with_focused_field("tail", None));

        let ctx = test_ctx(Path::new("."));
        let err = handle_clear_text(&make_step("clear_text"), &driver, &ctx)
            .await
            .expect_err("a stalled clear SHALL fail");

        let msg = err.to_string();
        assert!(msg.contains("stalled"), "unexpected error: {msg}");
        assert!(msg.contains("caret"), "unexpected error: {msg}");
        assert_eq!(
            backspace_counts(&driver).len(),
            1,
            "a stall SHALL be reported after the first fruitless pass, not retried"
        );
    }

    #[tokio::test]
    async fn clear_text_reports_when_no_field_is_focused() {
        let driver = MockPlatformDriver::new(root_with_button("Submit"));

        let ctx = test_ctx(Path::new("."));
        let err = handle_clear_text(&make_step("clear_text"), &driver, &ctx)
            .await
            .expect_err("clear_text with nothing focused SHALL fail");

        assert!(
            err.to_string().contains("no focused field"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn clear_text_ignores_a_focused_field_the_user_cannot_see() {
        // The visible tree decides. A field scrolled off-screen is not one a
        // step may act on, even though the OS still reports it focused.
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let mut offscreen =
            make_element_with_id("TextField", "field", Bounds::new(20, 1200, 300, 44));
        offscreen.text = Some("golem test".to_string());
        offscreen.focused = true;
        root.children.push(offscreen);
        let driver = MockPlatformDriver::new(root);

        let ctx = test_ctx(Path::new("."));
        let err = handle_clear_text(&make_step("clear_text"), &driver, &ctx)
            .await
            .expect_err("an off-screen field SHALL NOT be cleared");

        assert!(
            err.to_string().contains("no focused field"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn clear_text_rejects_a_selector() {
        let driver = MockPlatformDriver::new(root_with_focused_field("abc", None));
        let mut step = make_step("clear_text");
        step.on_text = Some("Search".to_string());

        let ctx = test_ctx(Path::new("."));
        let err = handle_clear_text(&step, &driver, &ctx)
            .await
            .expect_err("a selector SHALL be rejected");

        assert!(
            err.to_string().contains("does not take"),
            "unexpected error: {err}"
        );
        assert!(
            backspace_counts(&driver).is_empty(),
            "a rejected step SHALL NOT touch the field"
        );
    }

    #[tokio::test]
    async fn clear_text_arms_the_extended_settle_when_the_companion_could_not_verify() {
        let driver = MockPlatformDriver::new(root_with_focused_field("abc", None));
        driver.push_hierarchy(root_with_focused_field("abc", None));
        driver.push_hierarchy(root_with_focused_field("", None));
        driver.set_type_verify(Some(true));

        let ctx = test_ctx(Path::new("."));
        handle_clear_text(&make_step("clear_text"), &driver, &ctx)
            .await
            .expect("clear_text SHALL succeed");

        assert!(
            ctx.extend_next_settle
                .load(std::sync::atomic::Ordering::Relaxed),
            "an unverified mutation SHALL arm the extended settle"
        );
    }

    // ── 4. backspace action with count ───────────────────────────────

    #[tokio::test]
    async fn backspace_action_with_count() {
        let root = root_with_input("search");
        let driver = MockPlatformDriver::new(root);

        // Focus-only: no selector. count comes from params.
        let mut step = make_step("backspace");
        step.params
            .insert("count".to_string(), toml::Value::Integer(5));

        let ctx = test_ctx(Path::new("."));
        handle_backspace(&step, &driver, &ctx)
            .await
            .expect("backspace should succeed");

        let calls = driver.get_calls();
        // No tap — backspace acts on the already-focused field.
        assert!(
            calls.iter().all(|c| c.0 != "tap"),
            "focus-only backspace SHALL NOT tap"
        );
        let bs_calls: Vec<_> = calls.iter().filter(|c| c.0 == "backspace").collect();
        assert_eq!(bs_calls.len(), 1);
        assert_eq!(bs_calls[0].1, vec!["5"]);
    }

    // ── 4b. backspace rejects a selector (focus-only) ──
    #[tokio::test]
    async fn backspace_with_selector_is_rejected() {
        let driver = MockPlatformDriver::new(root_with_input("search"));
        let mut step = make_step("backspace");
        step.on_text = Some("golem testt".to_string());
        let ctx = test_ctx(Path::new("."));
        let err = handle_backspace(&step, &driver, &ctx)
            .await
            .expect_err("backspace with a selector SHALL be rejected");
        assert!(
            err.to_string().contains("does not take a selector"),
            "error SHALL explain backspace is focus-only, got: {err}"
        );
        assert!(
            driver.get_calls().iter().all(|c| c.0 != "backspace"),
            "rejected backspace SHALL NOT reach the driver"
        );
    }

    // ── 5. long_press action at element coordinates ──────────────────

    #[tokio::test]
    async fn long_press_action_at_element_coordinates() {
        let root = root_with_button("Item to select");
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("long_press");
        step.on_text = Some("Item to select".to_string());
        step.duration = Some(2000);

        let ctx = test_ctx(Path::new("."));
        handle_long_press(&step, &driver, &ctx)
            .await
            .expect("long_press should succeed");

        let calls = driver.get_calls();
        let lp_calls: Vec<_> = calls.iter().filter(|c| c.0 == "long_press").collect();
        assert_eq!(lp_calls.len(), 1);
        // Button center = (150, 222), duration = 2000
        assert_eq!(lp_calls[0].1, vec!["150", "222", "2000"]);
    }

    // ── 6. swipe action with direction ───────────────────────────────

    #[tokio::test]
    async fn swipe_action_with_direction() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("swipe");
        step.params.insert(
            "direction".to_string(),
            toml::Value::String("up".to_string()),
        );

        let ctx = test_ctx(Path::new("."));
        handle_swipe(&step, &driver, &ctx)
            .await
            .expect("swipe should succeed");

        let calls = driver.get_calls();
        // Now uses swipe_coords instead of swipe(direction)
        let swipe_calls: Vec<_> = calls.iter().filter(|c| c.0 == "swipe_coords").collect();
        assert_eq!(swipe_calls.len(), 1);
    }

    // ── 7. hide_keyboard action ──────────────────────────────────────

    #[tokio::test]
    async fn hide_keyboard_action() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let step = make_step("hide_keyboard");

        handle_hide_keyboard(&driver)
            .await
            .expect("hide_keyboard should succeed");

        let calls = driver.get_calls();
        let hk_calls: Vec<_> = calls.iter().filter(|c| c.0 == "hide_keyboard").collect();
        assert_eq!(hk_calls.len(), 1);
        let _ = step; // suppress unused warning
    }

    // ── Extra: backspace defaults count to 1 ─────────────────────────

    #[tokio::test]
    async fn backspace_defaults_count_to_one() {
        let root = root_with_input("field");
        let driver = MockPlatformDriver::new(root);

        let step = make_step("backspace");
        // No selector, no count param — defaults to 1 on the focused field.

        let ctx = test_ctx(Path::new("."));
        handle_backspace(&step, &driver, &ctx)
            .await
            .expect("backspace should succeed");

        let calls = driver.get_calls();
        let bs_calls: Vec<_> = calls.iter().filter(|c| c.0 == "backspace").collect();
        assert_eq!(bs_calls.len(), 1);
        assert_eq!(bs_calls[0].1, vec!["1"]);
    }

    // ── Extra: long_press defaults duration to 1000 ──────────────────

    #[tokio::test]
    async fn long_press_defaults_duration_to_1000() {
        let root = root_with_button("Hold me");
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("long_press");
        step.on_text = Some("Hold me".to_string());
        // No duration param set

        let ctx = test_ctx(Path::new("."));
        handle_long_press(&step, &driver, &ctx)
            .await
            .expect("long_press should succeed");

        let calls = driver.get_calls();
        let lp_calls: Vec<_> = calls.iter().filter(|c| c.0 == "long_press").collect();
        assert_eq!(lp_calls.len(), 1);
        assert_eq!(lp_calls[0].1[2], "1000");
    }

    // ── Extra: swipe with all four directions ────────────────────────

    #[tokio::test]
    async fn swipe_all_directions() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        for dir_str in ["up", "down", "left", "right"] {
            driver.clear_calls();
            let mut step = make_step("swipe");
            step.params.insert(
                "direction".to_string(),
                toml::Value::String(dir_str.to_string()),
            );

            let ctx = test_ctx(Path::new("."));
            handle_swipe(&step, &driver, &ctx)
                .await
                .unwrap_or_else(|_| panic!("swipe {dir_str} should succeed"));

            let calls = driver.get_calls();
            let swipe_calls: Vec<_> = calls.iter().filter(|c| c.0 == "swipe_coords").collect();
            assert_eq!(
                swipe_calls.len(),
                1,
                "swipe {dir_str} should produce one swipe_coords call"
            );
        }
    }

    // ── Extra: swipe with invalid direction returns error ────────────

    #[tokio::test]
    async fn swipe_invalid_direction_returns_error() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("swipe");
        step.params.insert(
            "direction".to_string(),
            toml::Value::String("diagonal".to_string()),
        );

        let ctx = test_ctx(Path::new("."));
        let result = handle_swipe(&step, &driver, &ctx).await;
        assert!(result.is_err());
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("Invalid swipe direction"),
            "error should mention invalid direction, got: {err_msg}"
        );
    }

    // ── tap on non-existent element returns error ────────────────

    #[tokio::test]
    async fn tap_on_nonexistent_element_returns_error() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("tap");
        step.on_text = Some("Does Not Exist".to_string());
        // Tight test-only timeout: tap polls for the element until the
        // deadline; we just want fast failure.
        step.timeout = Some(50);

        let ctx = test_ctx(Path::new("."));
        let result = handle_tap(&step, &driver, &ctx).await;
        assert!(result.is_err());
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("No element found"),
            "error should mention no element found, got: {err_msg}"
        );
    }

    // ── scroll action dispatches to scroll_to_element ─────────────────

    #[tokio::test]
    async fn scroll_action_dispatches_with_direction() {
        // Hierarchy that already contains the target, so scroll returns immediately.
        let root = root_with_button("Target");
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("scroll");
        step.on_text = Some("Target".to_string());
        step.params.insert(
            "direction".to_string(),
            toml::Value::String("up".to_string()),
        );

        let ctx = test_ctx(Path::new("."));
        handle_scroll(&step, &driver, &ctx)
            .await
            .expect("scroll SHALL succeed when element is already visible");

        // Element found immediately -- no swipe calls expected
        let calls = driver.get_calls();
        let swipe_calls: Vec<_> = calls.iter().filter(|c| c.0 == "swipe").collect();
        assert!(
            swipe_calls.is_empty(),
            "no swipes SHALL occur when element is found immediately"
        );
    }

    #[tokio::test]
    async fn scroll_action_uses_default_direction_down() {
        let root = root_with_button("Target");
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("scroll");
        step.on_text = Some("Target".to_string());
        // No direction param -- should default to "down"

        let ctx = test_ctx(Path::new("."));
        handle_scroll(&step, &driver, &ctx)
            .await
            .expect("scroll SHALL succeed with default direction");
    }

    // ── 8. multiple actions in sequence ──────────────────────────────

    #[tokio::test]
    async fn multiple_actions_in_sequence() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let mut input =
            make_element_with_id("TextField", "username", Bounds::new(20, 100, 300, 44));
        input.focused = true;
        root.children.push(input);
        root.children.push(make_element_with_text(
            "Button",
            "Login",
            Bounds::new(100, 200, 100, 44),
        ));
        let driver = MockPlatformDriver::new(root);
        let mut vars = make_vars();
        let ctx = test_ctx(Path::new("."));

        // Type into username field
        let mut type_step = make_step("type");
        type_step.on_accessibility_label = Some("username".to_string());
        type_step.input = Some("admin".to_string());
        crate::actions::execute_action(&type_step, &driver, &mut vars, &ctx, &[])
            .await
            .expect("type should succeed");

        // Hide keyboard
        let hk_step = make_step("hide_keyboard");
        crate::actions::execute_action(&hk_step, &driver, &mut vars, &ctx, &[])
            .await
            .expect("hide_keyboard should succeed");

        // Tap login button
        let mut tap_step = make_step("tap");
        tap_step.on_text = Some("Login".to_string());
        crate::actions::execute_action(&tap_step, &driver, &mut vars, &ctx, &[])
            .await
            .expect("tap should succeed");

        let calls = driver.get_calls();
        let method_names: Vec<&str> = calls.iter().map(|c| c.0.as_str()).collect();
        // execute_action bypasses execute_step_with_policy, so the
        // out-of-band post-settle (added in policy.rs) doesn't run here.
        // type: get_hierarchy (resolve), tap (focus), get_hierarchy
        //   (post-tap focus check), type_text
        // hide_keyboard: hide_keyboard
        // tap: get_hierarchy (pre-tap keyboard check, #83 — no hide since the
        //   keyboard is already down), get_hierarchy (resolve), tap
        assert_eq!(
            method_names,
            vec![
                "get_hierarchy",
                "tap",
                "get_hierarchy",
                "type_text",
                "hide_keyboard",
                "get_hierarchy",
                "tap",
            ]
        );
    }

    // ── 9. resolve_param_coord: integer pixels passed through ─────────

    #[test]
    fn resolve_param_coord_integer_is_passed_through() {
        let val = toml::Value::Integer(123);
        assert_eq!(
            resolve_param_coord(Some(&val), 1000),
            123,
            "integer param SHALL be returned verbatim as pixels"
        );
    }

    // ── 10. resolve_param_coord: valid percentage of viewport ─────────

    #[test]
    fn resolve_param_coord_percentage_is_fraction_of_viewport() {
        let val = toml::Value::String("25%".to_string());
        assert_eq!(
            resolve_param_coord(Some(&val), 800),
            200,
            "'25%' SHALL resolve to a quarter of the viewport size"
        );
    }

    // ── 11. resolve_param_coord: malformed percentage falls back to center ──

    #[test]
    fn resolve_param_coord_bad_percentage_falls_back_to_center() {
        let val = toml::Value::String("abc%".to_string());
        assert_eq!(
            resolve_param_coord(Some(&val), 600),
            300,
            "unparsable percentage SHALL fall back to viewport center"
        );
    }

    // ── 12. resolve_param_coord: None / non-coord types → center ──────

    #[test]
    fn resolve_param_coord_none_and_other_types_fall_back_to_center() {
        assert_eq!(
            resolve_param_coord(None, 400),
            200,
            "missing param SHALL fall back to viewport center"
        );
        // A non-percent string (no trailing '%') hits the catch-all arm.
        let plain = toml::Value::String("nope".to_string());
        assert_eq!(
            resolve_param_coord(Some(&plain), 400),
            200,
            "non-percent string SHALL fall back to viewport center"
        );
        // A boolean (neither Integer nor String) hits the catch-all arm.
        let b = toml::Value::Boolean(true);
        assert_eq!(
            resolve_param_coord(Some(&b), 400),
            200,
            "non-coordinate type SHALL fall back to viewport center"
        );
    }

    // ── 13. collect_toggles gathers switch/toggle bounds recursively ──

    #[test]
    fn collect_toggles_gathers_switches_and_toggles_recursively() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let switch = make_element("Switch", Bounds::new(300, 100, 40, 24));
        let mut group = make_element("View", Bounds::new(0, 200, 375, 60));
        let toggle = make_element("Toggle", Bounds::new(320, 210, 40, 24));
        group.children.push(toggle);
        let plain = make_element("Button", Bounds::new(10, 400, 100, 44));
        root.children.push(switch);
        root.children.push(group);
        root.children.push(plain);

        let mut out = Vec::new();
        collect_toggles(&root, &mut out);
        assert_eq!(
            out.len(),
            2,
            "collect_toggles SHALL find both the top-level switch and the nested toggle"
        );
        assert!(
            out.iter().any(|b| b.x == 300),
            "the top-level switch bounds SHALL be collected"
        );
        assert!(
            out.iter().any(|b| b.x == 320),
            "the nested toggle bounds SHALL be collected"
        );
    }

    // ── 14. tap on a Switch row retargets to the inner toggle control ──

    #[tokio::test]
    async fn tap_on_switch_row_retargets_to_inner_toggle() {
        // Outer Switch row spans full width; a smaller inner Switch sits on
        // the right half. find_inner_toggle SHALL pick the inner control.
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let mut outer = make_element_with_text("Switch", "Wifi", Bounds::new(0, 200, 375, 60));
        let inner = make_element("Switch", Bounds::new(320, 218, 40, 24));
        outer.children.push(inner);
        root.children.push(outer);
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("tap");
        step.on_text = Some("Wifi".to_string());

        let ctx = test_ctx(Path::new("."));
        handle_tap(&step, &driver, &ctx)
            .await
            .expect("tap on switch SHALL succeed");

        let calls = driver.get_calls();
        let tap_calls: Vec<_> = calls.iter().filter(|c| c.0 == "tap").collect();
        assert_eq!(tap_calls.len(), 1);
        // Inner toggle center = (320 + 40/2, 218 + 24/2) = (340, 230)
        assert_eq!(
            tap_calls[0].1,
            vec!["340", "230"],
            "tap SHALL retarget to the inner toggle's center, not the row center"
        );
    }

    // ── 15. tap on a Switch with no inner control taps the matched center ──

    #[tokio::test]
    async fn tap_on_switch_without_inner_toggle_uses_matched_center() {
        // A lone Switch with no smaller inner control: find_inner_toggle
        // returns None, so the tap falls back to the matched coords.
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let outer = make_element_with_text("Switch", "Alone", Bounds::new(100, 200, 100, 44));
        root.children.push(outer);
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("tap");
        step.on_text = Some("Alone".to_string());

        let ctx = test_ctx(Path::new("."));
        handle_tap(&step, &driver, &ctx)
            .await
            .expect("tap on lone switch SHALL succeed");

        let calls = driver.get_calls();
        let tap_calls: Vec<_> = calls.iter().filter(|c| c.0 == "tap").collect();
        assert_eq!(tap_calls.len(), 1);
        // Matched center = (100 + 100/2, 200 + 44/2) = (150, 222)
        assert_eq!(
            tap_calls[0].1,
            vec!["150", "222"],
            "with no inner toggle the tap SHALL hit the matched element center"
        );
    }

    // ── 16. pinch without scale returns ParseMissingParam error ───────

    #[tokio::test]
    async fn pinch_without_scale_returns_error() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let step = make_step("pinch"); // no scale set

        let result = handle_pinch(&step, &driver, &test_ctx(Path::new("."))).await;
        assert!(result.is_err(), "pinch without scale SHALL error");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("scale"),
            "error SHALL mention the missing scale param, got: {err_msg}"
        );
    }

    // ── 17. pinch at x/y params uses those coords and default velocity ──

    #[tokio::test]
    async fn pinch_with_coords_uses_params_and_default_velocity() {
        let root = make_element("View", Bounds::new(0, 0, 800, 600));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("pinch");
        step.scale = Some(2.0);
        step.params
            .insert("x".to_string(), toml::Value::Integer(123));
        step.params
            .insert("y".to_string(), toml::Value::Integer(456));
        // No velocity -> default 5.0

        handle_pinch(&step, &driver, &test_ctx(Path::new(".")))
            .await
            .expect("pinch SHALL succeed");

        let calls = driver.get_calls();
        let pinch_calls: Vec<_> = calls.iter().filter(|c| c.0 == "pinch").collect();
        assert_eq!(pinch_calls.len(), 1);
        // mock records [x, y, scale, velocity]
        assert_eq!(pinch_calls[0].1[0], "123");
        assert_eq!(pinch_calls[0].1[1], "456");
        assert_eq!(pinch_calls[0].1[2], "2");
        assert_eq!(
            pinch_calls[0].1[3], "5",
            "velocity SHALL default to 5.0 when unset"
        );
    }

    // ── 18. pinch centered on a resolved element ──────────────────────

    #[tokio::test]
    async fn pinch_on_element_uses_element_center() {
        let root = root_with_button("Map");
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("pinch");
        step.scale = Some(0.5);
        step.velocity = Some(3.0);
        step.on_text = Some("Map".to_string());

        handle_pinch(&step, &driver, &test_ctx(Path::new(".")))
            .await
            .expect("pinch on element SHALL succeed");

        let calls = driver.get_calls();
        let pinch_calls: Vec<_> = calls.iter().filter(|c| c.0 == "pinch").collect();
        assert_eq!(pinch_calls.len(), 1);
        // Button center = (150, 222)
        assert_eq!(pinch_calls[0].1[0], "150");
        assert_eq!(pinch_calls[0].1[1], "222");
        assert_eq!(pinch_calls[0].1[3], "3");
    }

    // ── 19. pinch on a missing element selector errors ────────────────

    #[tokio::test]
    async fn pinch_on_missing_element_returns_error() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("pinch");
        step.scale = Some(2.0);
        step.on_text = Some("Nope".to_string());

        let result = handle_pinch(&step, &driver, &test_ctx(Path::new("."))).await;
        assert!(result.is_err(), "pinch on missing element SHALL error");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("No element found"),
            "error SHALL mention no element found, got: {err_msg}"
        );
    }

    // ── 20. rotate without rotation param returns error ───────────────

    #[tokio::test]
    async fn rotate_without_rotation_returns_error() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let step = make_step("rotate"); // no rotation set

        let result = handle_rotate_gesture(&step, &driver, &test_ctx(Path::new("."))).await;
        assert!(result.is_err(), "rotate without rotation SHALL error");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("rotation"),
            "error SHALL mention the missing rotation param, got: {err_msg}"
        );
    }

    // ── 21. rotate emits a two-finger gesture ─────────────────────────

    #[tokio::test]
    async fn rotate_emits_two_finger_gesture() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("rotate");
        step.rotation = Some(90.0);
        step.params
            .insert("x".to_string(), toml::Value::Integer(100));
        step.params
            .insert("y".to_string(), toml::Value::Integer(100));

        handle_rotate_gesture(&step, &driver, &test_ctx(Path::new(".")))
            .await
            .expect("rotate SHALL succeed");

        let calls = driver.get_calls();
        let g_calls: Vec<_> = calls.iter().filter(|c| c.0 == "gesture").collect();
        assert_eq!(g_calls.len(), 1);
        assert_eq!(
            g_calls[0].1.len(),
            2,
            "rotate SHALL drive exactly two fingers"
        );
    }

    // ── 22. rotate point count scales with the angle ──────────────────

    #[tokio::test]
    async fn rotate_point_count_floor_for_small_angle() {
        // For a small angle (<30deg), the per-finger step count floors at 3,
        // yielding steps+1 = 4 points per finger.
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("rotate");
        step.rotation = Some(5.0);

        handle_rotate_gesture(&step, &driver, &test_ctx(Path::new(".")))
            .await
            .expect("rotate SHALL succeed");

        let calls = driver.get_calls();
        let g_calls: Vec<_> = calls.iter().filter(|c| c.0 == "gesture").collect();
        assert_eq!(g_calls.len(), 1);
        // mock formats each finger as "<n>pts@<dur>ms"; steps floors at 3 -> 4 pts.
        assert!(
            g_calls[0].1[0].starts_with("4pts@"),
            "small angle SHALL floor at 4 points per finger, got: {}",
            g_calls[0].1[0]
        );
    }

    // ── 23. gesture with empty fingers returns error ──────────────────

    #[tokio::test]
    async fn gesture_with_no_fingers_returns_error() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let step = make_step("gesture"); // fingers empty by default

        let result = handle_gesture(&step, &driver, &test_ctx(Path::new("."))).await;
        assert!(result.is_err(), "gesture with no fingers SHALL error");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("at least one finger"),
            "error SHALL mention the finger requirement, got: {err_msg}"
        );
    }

    // ── 24. gesture with a finger of <2 points returns error ──────────

    #[tokio::test]
    async fn gesture_with_short_finger_returns_error() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("gesture");
        step.fingers = vec![golem_parser::Finger {
            points: vec![golem_parser::SelectorGroup {
                x: Some(golem_parser::CoordValue::Pixels(10)),
                y: Some(golem_parser::CoordValue::Pixels(10)),
                ..Default::default()
            }],
        }];

        let result = handle_gesture(&step, &driver, &test_ctx(Path::new("."))).await;
        assert!(result.is_err(), "single-point finger SHALL error");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("at least 2 points"),
            "error SHALL mention the 2-point minimum, got: {err_msg}"
        );
    }

    // ── 25. gesture resolves coordinate points and drives the driver ──

    #[tokio::test]
    async fn gesture_with_coordinate_points_drives_driver() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("gesture");
        step.duration = Some(500);
        step.fingers = vec![golem_parser::Finger {
            points: vec![
                golem_parser::SelectorGroup {
                    x: Some(golem_parser::CoordValue::Pixels(10)),
                    y: Some(golem_parser::CoordValue::Pixels(20)),
                    ..Default::default()
                },
                golem_parser::SelectorGroup {
                    x: Some(golem_parser::CoordValue::Pixels(30)),
                    y: Some(golem_parser::CoordValue::Pixels(40)),
                    ..Default::default()
                },
            ],
        }];

        handle_gesture(&step, &driver, &test_ctx(Path::new(".")))
            .await
            .expect("gesture SHALL succeed");

        let calls = driver.get_calls();
        let g_calls: Vec<_> = calls.iter().filter(|c| c.0 == "gesture").collect();
        assert_eq!(g_calls.len(), 1);
        assert_eq!(
            g_calls[0].1,
            vec!["2pts@500ms"],
            "gesture SHALL forward the 2 points with the requested duration"
        );
    }

    fn px(x: i32, y: i32) -> golem_parser::SelectorGroup {
        golem_parser::SelectorGroup {
            x: Some(golem_parser::CoordValue::Pixels(x)),
            y: Some(golem_parser::CoordValue::Pixels(y)),
            ..Default::default()
        }
    }

    fn geometry(harness: &mut crate::context::TestHarness) -> Vec<golem_events::SubstepEvent> {
        let mut out = Vec::new();
        while let Some(event) = harness.try_recv() {
            if let golem_events::EventKind::Substep(s) = event.kind {
                out.push(s);
            }
        }
        out
    }

    #[tokio::test]
    async fn each_gesture_records_where_its_fingers_went() {
        use golem_events::{Point, SubstepEvent};
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut harness = crate::context::TestHarness::new(tmp.path(), &[]);
        let driver = MockPlatformDriver::new(root_with_button("Map"));

        let mut pinch = make_step("pinch");
        pinch.scale = Some(2.0);
        pinch.on_text = Some("Map".into());
        let mut rotate = make_step("rotate");
        rotate.rotation = Some(90.0);
        rotate.params.insert("x".into(), toml::Value::Integer(100));
        rotate.params.insert("y".into(), toml::Value::Integer(200));
        let mut gesture = make_step("gesture");
        gesture.fingers = vec![golem_parser::Finger {
            points: vec![px(10, 20), px(30, 40), px(50, 60)],
        }];
        let mut swipe = make_step("swipe");
        swipe.points = vec![px(10, 500), px(10, 300), px(200, 300)];
        {
            let ctx = harness.ctx();
            handle_pinch(&pinch, &driver, &ctx).await.expect("pinch");
            handle_rotate_gesture(&rotate, &driver, &ctx)
                .await
                .expect("rotate");
            handle_gesture(&gesture, &driver, &ctx)
                .await
                .expect("gesture");
            handle_swipe(&swipe, &driver, &ctx).await.expect("swipe");
        }
        let events = geometry(&mut harness);
        let p = |x, y| Point { x, y };

        let Some(SubstepEvent::Pinch {
            center,
            scale,
            element_bounds,
        }) = events
            .iter()
            .find(|e| matches!(e, SubstepEvent::Pinch { .. }))
        else {
            panic!("pinch SHALL record a Pinch: {events:?}");
        };
        assert_eq!((*center, *scale), (p(150, 222), 2.0));
        assert!(
            element_bounds.is_some(),
            "a pinch on an element SHALL record its bounds"
        );

        let fingers: Vec<&Vec<Vec<Point>>> = events
            .iter()
            .filter_map(|e| match e {
                SubstepEvent::Gesture { fingers, .. } => Some(fingers),
                _ => None,
            })
            .collect();
        assert_eq!(
            fingers.len(),
            2,
            "rotate and gesture SHALL each record a Gesture"
        );
        let rotate = fingers[0];
        assert_eq!(rotate.len(), 2, "rotate SHALL record two fingers");
        assert_eq!(
            rotate[0][0],
            p(100, 150),
            "finger 1 SHALL start above the centre"
        );
        assert_eq!(rotate[1][0], p(100, 250), "finger 2 SHALL start below it");
        assert_eq!(fingers[1], &vec![vec![p(10, 20), p(30, 40), p(50, 60)]]);

        let Some(SubstepEvent::Swipe { from, to, path, .. }) = events
            .iter()
            .find(|e| matches!(e, SubstepEvent::Swipe { .. }))
        else {
            panic!("swipe SHALL record a Swipe: {events:?}");
        };
        assert_eq!((*from, *to), (p(10, 500), p(200, 300)));
        assert_eq!(path, &vec![p(10, 500), p(10, 300), p(200, 300)]);
    }

    // ── 26. gesture point with no element or coords falls back to center ──

    #[tokio::test]
    async fn gesture_point_without_element_or_coords_uses_viewport_center() {
        // A point with no selector and no x/y resolves to viewport center;
        // the resolution still succeeds (no error).
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("gesture");
        step.fingers = vec![golem_parser::Finger {
            points: vec![
                golem_parser::SelectorGroup::default(),
                golem_parser::SelectorGroup {
                    x: Some(golem_parser::CoordValue::Pixels(5)),
                    y: Some(golem_parser::CoordValue::Pixels(5)),
                    ..Default::default()
                },
            ],
        }];

        handle_gesture(&step, &driver, &test_ctx(Path::new(".")))
            .await
            .expect("gesture with center-fallback point SHALL succeed");

        let calls = driver.get_calls();
        let g_calls: Vec<_> = calls.iter().filter(|c| c.0 == "gesture").collect();
        assert_eq!(g_calls.len(), 1);
        // default duration is 300ms
        assert_eq!(g_calls[0].1, vec!["2pts@300ms"]);
    }

    #[tokio::test]
    async fn gesture_point_whose_selector_matches_nothing_fails_f404() {
        // Any selector key counts, not only text: a right_of-only point
        // that matches nothing must not become a screen coordinate.
        for point in [
            golem_parser::SelectorGroup {
                text: Some("Nope".to_string()),
                ..Default::default()
            },
            golem_parser::SelectorGroup {
                right_of: Some(golem_parser::Anchor::Text("Nope".to_string())),
                x: Some(golem_parser::CoordValue::Pixels(5)),
                ..Default::default()
            },
        ] {
            let driver = MockPlatformDriver::new(root_with_button("Map"));
            let mut step = make_step("gesture");
            step.fingers = vec![golem_parser::Finger {
                points: vec![
                    golem_parser::SelectorGroup {
                        text: Some("Map".to_string()),
                        ..Default::default()
                    },
                    point,
                ],
            }];
            let err = handle_gesture(&step, &driver, &test_ctx(Path::new(".")))
                .await
                .expect_err("a point that matches nothing SHALL fail");
            assert_eq!(
                golem_events::extract_code(&err),
                Some(golem_events::FailureCode::FlowElementNotFound),
                "{err:#}"
            );
            assert!(format!("{err:#}").contains("gesture point 2"), "{err:#}");
            assert!(
                !driver.get_calls().iter().any(|c| c.0 == "gesture"),
                "no gesture SHALL run"
            );
        }
    }

    // ── 27. swipe with a 3+ point coordinate path uses a continuous gesture ──

    #[tokio::test]
    async fn swipe_with_three_points_uses_gesture_not_swipe_coords() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("swipe");
        step.duration = Some(250);
        step.start = Some(golem_parser::SelectorGroup {
            x: Some(golem_parser::CoordValue::Pixels(10)),
            y: Some(golem_parser::CoordValue::Pixels(10)),
            ..Default::default()
        });
        step.points = vec![golem_parser::SelectorGroup {
            x: Some(golem_parser::CoordValue::Pixels(100)),
            y: Some(golem_parser::CoordValue::Pixels(100)),
            ..Default::default()
        }];
        step.end = Some(golem_parser::SelectorGroup {
            x: Some(golem_parser::CoordValue::Pixels(200)),
            y: Some(golem_parser::CoordValue::Pixels(200)),
            ..Default::default()
        });

        let ctx = test_ctx(Path::new("."));
        handle_swipe(&step, &driver, &ctx)
            .await
            .expect("3-point swipe SHALL succeed");

        let calls = driver.get_calls();
        let swipe_calls: Vec<_> = calls.iter().filter(|c| c.0 == "swipe_coords").collect();
        let g_calls: Vec<_> = calls.iter().filter(|c| c.0 == "gesture").collect();
        assert!(
            swipe_calls.is_empty(),
            "3+ point swipe SHALL NOT use the 2-point swipe_coords path"
        );
        assert_eq!(
            g_calls.len(),
            1,
            "3+ point swipe SHALL emit a continuous gesture"
        );
        assert_eq!(g_calls[0].1, vec!["3pts@250ms"]);
    }

    // ── 28. swipe with two coordinate points uses swipe_coords ────────

    #[tokio::test]
    async fn swipe_with_two_coord_points_uses_swipe_coords() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("swipe");
        step.start = Some(golem_parser::SelectorGroup {
            x: Some(golem_parser::CoordValue::Pixels(10)),
            y: Some(golem_parser::CoordValue::Pixels(20)),
            ..Default::default()
        });
        step.end = Some(golem_parser::SelectorGroup {
            x: Some(golem_parser::CoordValue::Pixels(30)),
            y: Some(golem_parser::CoordValue::Pixels(40)),
            ..Default::default()
        });

        let ctx = test_ctx(Path::new("."));
        handle_swipe(&step, &driver, &ctx)
            .await
            .expect("2-point swipe SHALL succeed");

        let calls = driver.get_calls();
        let swipe_calls: Vec<_> = calls.iter().filter(|c| c.0 == "swipe_coords").collect();
        assert_eq!(swipe_calls.len(), 1);
        assert_eq!(
            swipe_calls[0].1,
            vec!["10", "20", "30", "40"],
            "the two explicit points SHALL be forwarded verbatim"
        );
    }

    // ── 29. swipe with one point + direction computes the second point ──

    #[tokio::test]
    async fn swipe_with_one_point_plus_direction_computes_end() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("swipe");
        step.start = Some(golem_parser::SelectorGroup {
            x: Some(golem_parser::CoordValue::Pixels(100)),
            y: Some(golem_parser::CoordValue::Pixels(400)),
            ..Default::default()
        });
        step.params.insert(
            "direction".to_string(),
            toml::Value::String("up".to_string()),
        );

        let ctx = test_ctx(Path::new("."));
        handle_swipe(&step, &driver, &ctx)
            .await
            .expect("one-point + direction swipe SHALL succeed");

        let calls = driver.get_calls();
        let swipe_calls: Vec<_> = calls.iter().filter(|c| c.0 == "swipe_coords").collect();
        assert_eq!(swipe_calls.len(), 1);
        // dist = vp.height * 2 / 5 = 812 * 2 / 5 = 324; up => y - dist
        assert_eq!(
            swipe_calls[0].1,
            vec!["100", "400", "100", "76"],
            "up direction SHALL move the end point upward by 2/5 of the viewport"
        );
    }

    // ── 30. swipe with one point but no direction returns error ───────

    #[tokio::test]
    async fn swipe_with_one_point_no_direction_returns_error() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("swipe");
        step.start = Some(golem_parser::SelectorGroup {
            x: Some(golem_parser::CoordValue::Pixels(100)),
            y: Some(golem_parser::CoordValue::Pixels(400)),
            ..Default::default()
        });

        let ctx = test_ctx(Path::new("."));
        let result = handle_swipe(&step, &driver, &ctx).await;
        assert!(result.is_err(), "one point without direction SHALL error");
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("one point requires direction"),
            "error SHALL mention the direction requirement, got: {err_msg}"
        );
    }

    // ── 31. swipe with an element start point uses its center ─────────

    #[tokio::test]
    async fn swipe_from_element_uses_element_center() {
        let root = root_with_button("Card");
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("swipe");
        step.start = Some(golem_parser::SelectorGroup {
            text: Some("Card".to_string()),
            ..Default::default()
        });
        step.end = Some(golem_parser::SelectorGroup {
            x: Some(golem_parser::CoordValue::Pixels(0)),
            y: Some(golem_parser::CoordValue::Pixels(0)),
            ..Default::default()
        });

        let ctx = test_ctx(Path::new("."));
        handle_swipe(&step, &driver, &ctx)
            .await
            .expect("element-anchored swipe SHALL succeed");

        let calls = driver.get_calls();
        let swipe_calls: Vec<_> = calls.iter().filter(|c| c.0 == "swipe_coords").collect();
        assert_eq!(swipe_calls.len(), 1);
        // Button center = (150, 222); end = (0, 0)
        assert_eq!(swipe_calls[0].1, vec!["150", "222", "0", "0"]);
    }

    // ── 32. nudge_into_view swipes up when container overflows the bottom ──

    #[tokio::test]
    async fn nudge_into_view_swipes_up_on_bottom_overflow() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        let vp = golem_element::Viewport::new(375, 812);
        // Container starts well below the top and extends past the bottom.
        let bounds = Bounds::new(0, 400, 375, 600);

        nudge_into_view(&driver, &bounds, &vp).await;

        let calls = driver.get_calls();
        let swipe_calls: Vec<_> = calls.iter().filter(|c| c.0 == "swipe_coords").collect();
        assert_eq!(
            swipe_calls.len(),
            1,
            "bottom overflow SHALL trigger exactly one swipe to reveal more"
        );
        // Swipe is upward: from_y > to_y
        let from_y: i32 = swipe_calls[0].1[1].parse().expect("from_y int");
        let to_y: i32 = swipe_calls[0].1[3].parse().expect("to_y int");
        assert!(
            from_y > to_y,
            "bottom overflow SHALL swipe upward (from_y > to_y)"
        );
    }

    // ── 33. nudge_into_view does nothing for a fully-visible container ──

    #[tokio::test]
    async fn nudge_into_view_noop_when_fully_visible() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        let vp = golem_element::Viewport::new(375, 812);
        // Fully on-screen, small container — neither overflow branch fires.
        let bounds = Bounds::new(20, 100, 300, 200);

        nudge_into_view(&driver, &bounds, &vp).await;

        let calls = driver.get_calls();
        assert!(
            calls.is_empty(),
            "a fully-visible container SHALL trigger no driver calls, got: {calls:?}"
        );
    }

    // ── 34. type retries when the post-tap hierarchy reports no focus ──

    // Builds a root holding a single TextField whose `focused` flag is set
    // as requested. Used to drive `handle_type`'s focus-retry loop via
    // `push_hierarchy`, where successive `get_hierarchy()` snapshots differ.
    fn root_with_input_focus(id: &str, focused: bool) -> golem_element::Element {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let mut input = make_element_with_id("TextField", id, Bounds::new(20, 100, 300, 44));
        input.focused = focused;
        root.children.push(input);
        root
    }

    #[tokio::test]
    async fn type_retries_once_when_first_focus_check_reports_unfocused() {
        // handle_type taps to focus, then re-fetches the hierarchy to verify
        // focus. If the field is NOT focused after the first tap, it
        // re-resolves and taps once more (single retry). This depends on the
        // hierarchy CHANGING between get_hierarchy() calls: the post-tap
        // snapshot reports unfocused, but the next attempt's snapshot reports
        // focused. We stage that transition with push_hierarchy.
        //
        // get_hierarchy() call order inside handle_type:
        //   1. resolve_element  (attempt 0)      -> field present
        //   2. post-tap focus check (attempt 0)  -> UNFOCUSED -> forces retry
        //   3. resolve_element  (attempt 1)      -> field present
        //   4. post-tap focus check (attempt 1)  -> FOCUSED (loop exits)
        let driver = MockPlatformDriver::new(root_with_input_focus("email", true));
        // Queue snapshots 1-2 as unfocused; snapshots 3+ fall through to the
        // steady focused tree set above.
        driver.push_hierarchy(root_with_input_focus("email", false));
        driver.push_hierarchy(root_with_input_focus("email", false));

        let mut step = make_step("type");
        step.on_accessibility_label = Some("email".to_string());
        step.input = Some("hello".to_string());

        let ctx = test_ctx(Path::new("."));
        handle_type(&step, &driver, &ctx)
            .await
            .expect("type SHALL succeed after one focus retry");

        let calls = driver.get_calls();
        let tap_calls: Vec<_> = calls.iter().filter(|c| c.0 == "tap").collect();
        assert_eq!(
            tap_calls.len(),
            2,
            "an unfocused post-tap snapshot SHALL trigger exactly one tap retry (two taps total)"
        );
        let type_calls: Vec<_> = calls.iter().filter(|c| c.0 == "type_text").collect();
        assert_eq!(
            type_calls.len(),
            1,
            "text SHALL be typed exactly once after focus is confirmed"
        );
        assert_eq!(type_calls[0].1, vec!["hello"]);
    }

    #[tokio::test]
    async fn type_does_not_retry_when_first_focus_check_reports_focused() {
        // Contrast to #34: when the very first post-tap snapshot already
        // reports the field focused, the loop exits immediately — no retry,
        // a single tap. The steady hierarchy is focused and the queue is
        // empty, so every get_hierarchy() returns the same focused tree.
        let driver = MockPlatformDriver::new(root_with_input_focus("email", true));

        let mut step = make_step("type");
        step.on_accessibility_label = Some("email".to_string());
        step.input = Some("hello".to_string());

        let ctx = test_ctx(Path::new("."));
        handle_type(&step, &driver, &ctx)
            .await
            .expect("type SHALL succeed on the first focus check");

        let calls = driver.get_calls();
        let tap_calls: Vec<_> = calls.iter().filter(|c| c.0 == "tap").collect();
        assert_eq!(
            tap_calls.len(),
            1,
            "a focused post-tap snapshot SHALL NOT trigger a retry (one tap total)"
        );
    }

    // ── 35. type never sends its text to a field that kept focus (#576) ──

    // Email above Search, with `focused` on the one named.
    fn two_fields(focused: &str) -> golem_element::Element {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        for (id, y) in [("email", 100), ("search", 200)] {
            let mut input = make_element_with_id("TextField", id, Bounds::new(20, y, 300, 44));
            input.focused = id == focused;
            root.children.push(input);
        }
        root
    }

    #[test]
    fn focus_on_the_field_or_inside_it_is_taken() {
        let field = Bounds::new(20, 200, 300, 44);
        let mut input = make_element("TextField", field);
        assert_eq!(
            focus_after_tap(&[field], Some(&input)),
            FocusAfterTap::Taken
        );
        // A label matched by its text, with the focused input inside it.
        input.bounds = Bounds::new(120, 205, 190, 34);
        assert_eq!(
            focus_after_tap(&[field], Some(&input)),
            FocusAfterTap::Taken
        );
    }

    #[test]
    fn focus_on_another_field_is_elsewhere() {
        let target = Bounds::new(20, 200, 300, 44);
        let other = make_element("TextField", Bounds::new(20, 100, 300, 44));
        assert_eq!(
            focus_after_tap(&[target], Some(&other)),
            FocusAfterTap::Elsewhere
        );
        // A field that only touches the target's edge is another field.
        let touching = make_element("TextField", Bounds::new(20, 156, 300, 44));
        assert_eq!(
            focus_after_tap(&[target], Some(&touching)),
            FocusAfterTap::Elsewhere
        );
        // The target out of the visible tree, another field focused.
        assert_eq!(focus_after_tap(&[], Some(&other)), FocusAfterTap::Elsewhere);
    }

    #[test]
    fn no_focused_node_is_unknown() {
        let target = Bounds::new(20, 200, 300, 44);
        assert_eq!(focus_after_tap(&[target], None), FocusAfterTap::Unknown);
    }

    #[tokio::test]
    async fn type_fails_when_another_field_keeps_focus() {
        let driver = MockPlatformDriver::new(two_fields("email"));
        driver.set_keyboard_height(300);
        let mut step = make_step("type");
        step.on_accessibility_label = Some("search".to_string());
        step.input = Some("second".to_string());

        let ctx = test_ctx(Path::new("."));
        let err = handle_type(&step, &driver, &ctx)
            .await
            .expect_err("the text SHALL NOT go into the email field");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(golem_events::FailureCode::FlowFocusMissed)
        );
        let calls = driver.get_calls();
        let count = |name: &str| calls.iter().filter(|c| c.0 == name).count();
        assert_eq!(count("type_text"), 0, "{calls:?}");
        assert_eq!(count("tap"), 2, "one retry: {calls:?}");
        assert_eq!(
            count("hide_keyboard"),
            1,
            "the retry dismisses the keyboard: {calls:?}"
        );
    }

    #[tokio::test]
    async fn type_dismisses_the_keyboard_and_retries_when_its_tap_misses() {
        // get_hierarchy() order: resolve, post-tap check (email still
        // focused), the pre-retry keyboard check, then the steady tree, in
        // which the retried tap has focused Search.
        let driver = MockPlatformDriver::new(two_fields("search"));
        driver.set_keyboard_height(300);
        for _ in 0..3 {
            driver.push_hierarchy(two_fields("email"));
        }
        let mut step = make_step("type");
        step.on_accessibility_label = Some("search".to_string());
        step.input = Some("second".to_string());

        let ctx = test_ctx(Path::new("."));
        handle_type(&step, &driver, &ctx)
            .await
            .expect("the retried tap focuses the field");
        let calls = driver.get_calls();
        let count = |name: &str| calls.iter().filter(|c| c.0 == name).count();
        assert_eq!(count("hide_keyboard"), 1, "{calls:?}");
        assert_eq!(count("tap"), 2, "{calls:?}");
        assert_eq!(count("type_text"), 1, "{calls:?}");
    }

    #[tokio::test]
    async fn type_with_keep_keyboard_retries_without_dismissing() {
        let driver = MockPlatformDriver::new(two_fields("email"));
        driver.set_keyboard_height(300);
        let mut step = make_step("type");
        step.on_accessibility_label = Some("search".to_string());
        step.input = Some("second".to_string());
        step.keep_keyboard = Some(true);

        let ctx = test_ctx(Path::new("."));
        let err = handle_type(&step, &driver, &ctx)
            .await
            .expect_err("another field kept focus");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(golem_events::FailureCode::FlowFocusMissed)
        );
        let calls = driver.get_calls();
        assert!(!calls.iter().any(|c| c.0 == "hide_keyboard"), "{calls:?}");
    }

    #[tokio::test]
    async fn type_dismisses_the_keyboard_first_when_it_covers_the_fields_middle() {
        // 812pt screen, keyboard 300pt: its top is at 512. The field spans
        // 500-544, so only a 12pt strip shows above the keyboard.
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let mut input = make_element_with_id("TextField", "search", Bounds::new(20, 500, 300, 44));
        input.focused = true;
        root.children.push(input);
        let driver = MockPlatformDriver::new(root);
        driver.set_keyboard_height(300);
        let mut step = make_step("type");
        step.on_accessibility_label = Some("search".to_string());
        step.input = Some("x".to_string());

        let ctx = test_ctx(Path::new("."));
        handle_type(&step, &driver, &ctx).await.expect("type");
        let calls: Vec<String> = driver.get_calls().into_iter().map(|c| c.0).collect();
        let hide = calls.iter().position(|c| c == "hide_keyboard");
        let tap = calls.iter().position(|c| c == "tap");
        assert!(
            hide.is_some() && hide < tap,
            "hide before the tap: {calls:?}"
        );
        assert_eq!(calls.iter().filter(|c| *c == "tap").count(), 1, "{calls:?}");
    }
}
