use std::time::Duration;

use anyhow::Result;
use golem_driver::{Direction, PlatformDriver};
use golem_element::selector::{find_elements, Selector};
#[cfg(test)]
use golem_element::Element;
use golem_element::{filter_viewport, Bounds, FindResult, Viewport};
use tokio::time::Instant;

use crate::resolution::{wait_for_settle, Settled};

mod geometry;
use geometry::{
    container_swipe_coords, container_swipe_start, find_absorbing_bounds, hierarchy_fingerprint,
    horizon_fingerprint, pick_outside_absorber, reverse_direction, stall_retries_for,
    swipe_strategies,
};
pub use geometry::{default_swipe_start, make_safe_viewport, swipe_from};

// ── Main scroll algorithm ───────────────────────────────────────────

/// Map a step's `visibility_percentage` to a `target_fraction`, given
/// whether the scroll is bounded to a container.
///
/// An explicit value always wins. Unset, the default splits by scroll kind:
/// - **page** scroll → `1.0` (reveal fully into the safe area — the smart
///   out-of-the-box default).
/// - **container** (`within`) scroll → `0.0` (first stable sighting). Inner
///   lists/carousels have their own snap + momentum dynamics; chasing full
///   visibility over-scrolls past snap points, so the historical
///   first-sighting stop is the right default there. Opt in per step with
///   `visibility_percentage` when a container target needs full reveal.
pub(crate) fn target_fraction_from(pct: Option<u8>, in_container: bool) -> f64 {
    match pct {
        Some(p) => f64::from(p.min(100)) / 100.0,
        None if in_container => 0.0,
        None => 1.0,
    }
}

/// Fraction (`0.0..=1.0`) of `bounds`'s own area that lies inside `vp`.
/// An element larger than the viewport can never reach `1.0` — the cap is
/// `vp_area / element_area` — which is exactly why `target_fraction` is a
/// best-effort goal, not a gate.
pub(crate) fn visible_fraction(bounds: &Bounds, vp: &Viewport) -> f64 {
    let area = f64::from(bounds.width) * f64::from(bounds.height);
    if area <= 0.0 {
        return 0.0;
    }
    let ix = bounds.x.max(vp.x);
    let iy = bounds.y.max(vp.y);
    let ir = (bounds.x + bounds.width).min(vp.x + vp.width);
    let ib = (bounds.y + bounds.height).min(vp.y + vp.height);
    let iw = (ir - ix).max(0);
    let ih = (ib - iy).max(0);
    (f64::from(iw) * f64::from(ih)) / area
}

/// Decide what a fresh sighting means. `Some(found)` = the target meets
/// `target` visibility, stop and return it. `None` = below goal; recorded
/// as the running best (by fraction) so a later terminal can fall back to
/// it. A `target` of `0.0` accepts every sighting (historical behaviour).
fn consider(
    found: FindResult,
    safe_vp: &Viewport,
    target: f64,
    best: &mut Option<FindResult>,
    best_frac: &mut f64,
) -> Option<FindResult> {
    let frac = visible_fraction(&found.element.bounds, safe_vp);
    // `>=` with a tolerance so exact-fit (`frac == target`) accepts, and
    // float noise near 1.0 doesn't force one wasted extra swipe.
    if frac + 1e-9 >= target {
        return Some(found);
    }
    if frac > *best_frac {
        *best_frac = frac;
        *best = Some(found);
    }
    None
}

/// Emit `ScrollFound` for a best-effort acceptance (the target was located
/// but could not reach the visibility goal). Same event a clean find emits —
/// downstream just sees "found here", which is true.
fn emit_best_effort(
    emitter: Option<&golem_events::emitter::DeviceEmitter>,
    sel_label: &str,
    found: &FindResult,
    total_attempts: u32,
) {
    if let Some(e) = emitter {
        e.substep(golem_events::SubstepEvent::ScrollFound {
            selector: sel_label.to_string(),
            position: golem_events::Point {
                x: found.tap_x,
                y: found.tap_y,
            },
            total_attempts,
        });
    }
}

/// When the target is located in the full tree but sits wholly outside the
/// safe viewport, return the scroll `Direction` that brings it in, the pixel
/// distance its near edge must travel to clear the safe-area edge by `margin`,
/// and that near edge's current position (for calibrating swipe→scroll ratio).
/// `None` when the target isn't located or already overlaps the safe band
/// (there the visibility check, not a nudge, decides).
fn located_correction(
    root: &golem_element::Element,
    selector: &Selector,
    safe_vp: &Viewport,
    vertical: bool,
    margin: i32,
) -> Option<(Direction, i32, i32)> {
    let b = find_elements(root, selector)
        .into_iter()
        .next()?
        .element
        .bounds;
    if vertical {
        let (top, bottom) = (b.y, b.y + b.height);
        let (band_top, band_bottom) = (safe_vp.y, safe_vp.y + safe_vp.height);
        if bottom <= band_top {
            // Wholly above → scroll Up (content moves down) to lower it in.
            Some((Direction::Up, (band_top + margin) - top, top))
        } else if top >= band_bottom {
            // Wholly below → scroll Down (content moves up) to raise it in.
            Some((Direction::Down, bottom - (band_bottom - margin), top))
        } else {
            None
        }
    } else {
        let (left, right) = (b.x, b.x + b.width);
        let (band_left, band_right) = (safe_vp.x, safe_vp.x + safe_vp.width);
        if right <= band_left {
            Some((Direction::Right, (band_left + margin) - left, left))
        } else if left >= band_right {
            Some((Direction::Left, right - (band_right - margin), left))
        } else {
            None
        }
    }
}

/// Start lanes a precise nudge tries in turn, see [`nudge_swipe_start`].
const NUDGE_LANES: usize = 3;

/// Start point for a precise nudge in `lane`: lane 0 is the centre-column
/// default, lanes 1 and 2 move to the 85% and 15% columns on the cross axis
/// (rows for a horizontal nudge). A widget that takes pointer input (a
/// drawing pad, a carousel) often fills the centre column right where a
/// near-miss target sits, and absorbs every nudge that starts there; the
/// blind presets get past it the same way.
fn nudge_swipe_start(safe_vp: &Viewport, direction: Direction, lane: usize) -> (i32, i32) {
    let (x, y) = default_swipe_start(safe_vp, direction);
    let cross = |len: i32| match lane {
        1 => len * 85 / 100,
        2 => len * 15 / 100,
        _ => len / 2,
    };
    match direction {
        Direction::Down | Direction::Up => (cross(safe_vp.width), y),
        Direction::Left | Direction::Right => (x, cross(safe_vp.height)),
    }
}

/// Scroll through a view to find an element matching the given selector.
///
/// The algorithm uses a strategy-based approach:
/// 1. Check if the element already exists in the current viewport.
/// 2. Try the primary swipe strategy (long swipe from trailing edge).
/// 3. Use two-tier fingerprinting to detect what happened:
///    - Horizon changed → page scrolled, continue with same strategy.
///    - Horizon unchanged + full changed → inner scrollable consumed gesture,
///      try next strategy.
///    - Both unchanged → possible boundary. Allow stall retries (3 for Down,
///      1 for Up) to handle dynamic content loading, then reverse direction.
/// 4. When a strategy succeeds (page scrolls), promote it to primary.
/// 5. Repeat until element found, timeout, or stall (no-progress).
///
/// The action's timeout is the only wall-clock bound. The number of
/// swipe attempts is unbounded by design — long lists complete; broken
/// trees are caught by stall detection.
///
/// `target_fraction` is how much of the matched element must be visible
/// within the safe area before the scroll stops, in `0.0..=1.0`:
/// - `0.0` — accept the first sighting (any overlap), the historical
///   behaviour; used for internal "bring a container into view" scrolls.
/// - `1.0` — the caller-facing default: keep revealing until the target is
///   fully inside the safe area.
///
/// It is a *goal*, not a gate. Once the target has been seen, an
/// unreachable goal (element larger than the safe area, a last list item,
/// an absorber the gesture can't get past) is **not** a failure: when
/// visibility stops improving, or a boundary/deadline is hit, the best
/// sighting so far is returned. Only a target that was *never* seen fails.
pub async fn scroll_to_element(
    selector: &Selector,
    driver: &dyn PlatformDriver,
    initial_direction: Direction,
    timeout_ms: Option<u64>,
    container: Option<golem_element::Bounds>,
    emitter: Option<&golem_events::emitter::DeviceEmitter>,
    target_fraction: f64,
) -> Result<FindResult> {
    let target_frac = target_fraction.clamp(0.0, 1.0);
    // Best-effort fallback: the highest-visibility sighting seen so far, and
    // its fraction. Returned at a terminal (deadline / boundary / no more
    // progress) when the target never reaches `target_frac`.
    let mut best: Option<FindResult> = None;
    let mut best_frac: f64 = -1.0;
    // Swipes that moved the page without improving `best_frac`. Once the
    // target has been seen and this hits the cap, further scrolling is
    // judged futile and the best sighting is accepted.
    let mut no_improve: u32 = 0;
    const NO_IMPROVE_LIMIT: u32 = 3;

    // Step 1: Check current viewport before any scrolling.
    let Settled { mut root, meta, .. } = wait_for_settle(driver).await?;
    let mut viewport = Viewport::from_root(&root);
    // Compute the safe viewport from the RAW viewport: make_safe_viewport
    // already subtracts the keyboard (bottom_inset = max(safe_bottom, kb)).
    // Trimming the keyboard off `viewport` first would subtract it twice —
    // collapsing the safe area to a sliver so swipe_from clamps both
    // endpoints to the same y (a zero-displacement swipe that never
    // scrolls). The trimmed `viewport` below still feeds swipe_strategies +
    // horizon fingerprinting, which must exclude the keyboard region.
    let safe_vp = make_safe_viewport(&viewport, &meta);
    if meta.keyboard_height > 0 {
        viewport.height -= meta.keyboard_height;
    }
    let visible = filter_viewport(&root, &safe_vp);
    if let Some(found) = find_elements(&visible, selector).into_iter().next() {
        if let Some(accepted) = consider(found, &safe_vp, target_frac, &mut best, &mut best_frac) {
            return Ok(accepted);
        }
    }

    let sel_label = selector
        .text
        .as_deref()
        .or(selector.accessibility_label.as_deref())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            if let Some(ref a) = selector.right_of {
                return format!("right_of:{a:?}");
            }
            if let Some(ref a) = selector.below {
                return format!("below:{a:?}");
            }
            if let Some(ref a) = selector.above {
                return format!("above:{a:?}");
            }
            if let Some(ref a) = selector.left_of {
                return format!("left_of:{a:?}");
            }
            "?".to_string()
        });
    if let Some(e) = emitter {
        e.substep(golem_events::SubstepEvent::ScrollStarted {
            selector: sel_label.clone(),
            direction: format!("{initial_direction:?}"),
        });
    }
    let mut scroll_attempt: u32 = 0;

    let mut direction = initial_direction;
    let mut reversed = false;
    let mut prev_full_fingerprint = hierarchy_fingerprint(&root);
    let mut prev_horizon_fingerprint = horizon_fingerprint(&root, &viewport);
    let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));

    // Strategy state (page-level scrolling only; containers use fixed geometry)
    let mut strategies = swipe_strategies(&viewport, direction);
    let mut strategy_idx: usize = 0;
    let mut stall_count: u32 = 0;
    // Dynamic-start: when a strategy's preset position lands inside an
    // absorbing widget, try one swipe from an inferred safe spot before
    // falling through to the next preset. Resets on strategy switch /
    // direction reversal.
    let mut dynamic_start_tried: bool = false;
    let mut dynamic_start_override: Option<(i32, i32)> = None;

    // Precise-nudge state (#19): once the target is located just outside the
    // safe band, correct by the measured distance toward it instead of a blind
    // full-stride swipe / direction reversal that over-corrects a small miss
    // and oscillates. Self-calibrating — `nudge_ratio` (scroll px per swipe px,
    // measured from the previous nudge's actual travel) sizes the next one, so
    // it converges whatever the platform's swipe:scroll ratio.
    const NUDGE_STRIDE_PCT: i32 = 55; // near-miss threshold = one long swipe
    const NUDGE_MARGIN_PX: i32 = 24; // land clear of the safe-area edge
    const NUDGE_MIN_PX: i32 = 40; // floor so a nudge actually moves the page
    const NUDGE_MIN_MOVE_PX: i32 = 8; // travel below this ⇒ don't trust ratio
    let mut nudge_ratio: f64 = 1.0;
    let mut last_nudge_edge: Option<i32> = None;
    let mut last_nudge_px: i32 = 0;
    // Which start lane the next nudge uses (see `nudge_swipe_start`).
    let mut nudge_lane: usize = 0;
    let mut nudge_prev_remaining: i32 = i32::MAX;
    // Where the last nudge started, and a start chosen outside the absorber
    // found there when that nudge made no progress.
    let mut last_nudge_start: Option<(i32, i32)> = None;
    let mut nudge_start_override: Option<(i32, i32)> = None;
    let mut nudge_disabled: bool = false;

    // Container swipe start position
    let mut container_start = container
        .as_ref()
        .map(|cb| container_swipe_start(cb, &safe_vp, direction));

    loop {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            // Best-effort: the target was seen but never fully placed —
            // return the best sighting rather than failing the step.
            if let Some(found) = best.take() {
                emit_best_effort(emitter, &sel_label, &found, scroll_attempt);
                return Ok(found);
            }
            crate::fail_code!(
                golem_events::FailureCode::FlowElementOffscreen,
                "Scroll timed out after {}ms ({scroll_attempt} swipes attempted): \
                 text={:?}, id={:?}",
                timeout_ms.unwrap_or(0),
                selector.text,
                selector.accessibility_label,
            );
        }

        // Precise nudge (#19): if the target is located just outside the safe
        // band, correct by the measured distance toward it rather than a blind
        // swipe / full reversal. Only within one stride — a far overshoot still
        // falls through to the blind path + overshoot guard.
        let vertical = matches!(direction, Direction::Down | Direction::Up);
        let stride_px = if vertical {
            safe_vp.height * NUDGE_STRIDE_PCT / 100
        } else {
            safe_vp.width * NUDGE_STRIDE_PCT / 100
        };
        let mut nudge = if container.is_none() && !nudge_disabled {
            located_correction(&root, selector, &safe_vp, vertical, NUDGE_MARGIN_PX)
                .filter(|&(_, remaining, _)| remaining > 0 && remaining <= stride_px)
        } else {
            None
        };
        // No-progress guard: a miss that isn't shrinking means the last nudge
        // was absorbed where it started (or over-corrected). Move to the next
        // lane; once every lane has failed, hand over to the blind path rather
        // than nudging to the deadline.
        if let Some((corr_dir, remaining, _)) = nudge {
            if remaining >= nudge_prev_remaining {
                nudge_lane += 1;
                if nudge_lane >= NUDGE_LANES {
                    nudge_disabled = true;
                    nudge = None;
                } else {
                    // A widget that fills the width (a drawing pad) absorbs
                    // every side lane too; starting above or below it is the
                    // only way past. The side lanes remain the fallback when
                    // no absorber is found at the failed start.
                    nudge_start_override = last_nudge_start
                        .and_then(|(x, y)| find_absorbing_bounds(&root, x, y, &safe_vp))
                        .and_then(|absorber| pick_outside_absorber(absorber, corr_dir, &safe_vp));
                }
            }
            nudge_prev_remaining = remaining;
        }
        let nudging = nudge.is_some();

        // Compute swipe coordinates
        let (fx, fy, tx, ty) = if let Some((corr_dir, remaining, edge)) = nudge {
            // Calibrate from the previous nudge's actual travel, then size this
            // one as remaining ÷ observed ratio.
            if let (Some(prev_edge), true) = (last_nudge_edge, last_nudge_px > 0) {
                let moved = (edge - prev_edge).abs();
                if moved >= NUDGE_MIN_MOVE_PX {
                    nudge_ratio = (moved as f64 / last_nudge_px as f64).clamp(0.1, 4.0);
                }
            }
            let dim = if vertical {
                safe_vp.height
            } else {
                safe_vp.width
            };
            let commanded =
                ((remaining as f64 / nudge_ratio).round() as i32).clamp(NUDGE_MIN_PX, stride_px);
            let pct = (commanded * 100 / dim.max(1)).clamp(3, 90) as u32;
            let (sx, sy) = nudge_start_override
                .take()
                .unwrap_or_else(|| nudge_swipe_start(&safe_vp, corr_dir, nudge_lane));
            last_nudge_start = Some((sx, sy));
            last_nudge_edge = Some(edge);
            last_nudge_px = commanded;
            if let Some(e) = emitter {
                e.substep(golem_events::SubstepEvent::ScrollStrategySwitch {
                    to_index: strategy_idx,
                    reason: format!(
                        "precise nudge {corr_dir:?} {commanded}px (remaining {remaining}px, ratio {nudge_ratio:.2})"
                    ),
                });
            }
            swipe_from(&safe_vp, corr_dir, sx, sy, pct)
        } else if let Some(ref cb) = container {
            // Inner-scrollable swipe distance — kept moderate on the
            // horizontal axis because `scroll-snap-type: x mandatory`
            // carousels with finite snap stops will glide past the
            // target on a long, momentum-rich swipe (each 80%-of-
            // container swipe was carrying Card 0 directly to Card 9
            // on Pixel 8 Pro). 50% advances ~1 snap point per swipe
            // on common card widths (~200 CSS px in a ~400 CSS px
            // viewport) so the engine can re-check between gestures.
            let start = *container_start.as_ref().expect("container_start set");
            container_swipe_coords(cb, &safe_vp, direction, start)
        } else {
            let strat = &strategies[strategy_idx];
            let (sx, sy) = dynamic_start_override.unwrap_or(strat.start);
            swipe_from(&safe_vp, direction, sx, sy, strat.pct)
        };

        scroll_attempt += 1;
        crate::resolution::scroll_swipe_bounded(driver, fx, fy, tx, ty).await?;

        // Check result
        let settled = wait_for_settle(driver).await?;
        root = settled.root;
        let (settle_meta, iter_stats) = (settled.meta, settled.stats);
        let mut vp = Viewport::from_root(&root);
        // Safe viewport from the raw vp — see the initial computation above
        // for why the keyboard must not be pre-subtracted here.
        let safe_vp = make_safe_viewport(&vp, &settle_meta);
        if settle_meta.keyboard_height > 0 {
            vp.height -= settle_meta.keyboard_height;
        }
        let visible = filter_viewport(&root, &safe_vp);
        let prev_best_frac = best_frac;
        if let Some(found) = find_elements(&visible, selector).into_iter().next() {
            if let Some(accepted) =
                consider(found, &safe_vp, target_frac, &mut best, &mut best_frac)
            {
                if let Some(e) = emitter {
                    e.substep(golem_events::SubstepEvent::ScrollFound {
                        selector: sel_label.clone(),
                        position: golem_events::Point {
                            x: accepted.tap_x,
                            y: accepted.tap_y,
                        },
                        total_attempts: scroll_attempt,
                    });
                }
                return Ok(accepted);
            }
        }

        // A nudge is self-directed correction toward a located target — skip
        // the blind no-improve / overshoot / strategy machinery and re-measure
        // on the next iteration (the deadline and no-progress guard bound it).
        if nudging {
            continue;
        }

        // No-improvement guard: once the target has been seen, if this swipe
        // moved the page (it did — we swiped) but the best visibility didn't
        // improve, count it. After a few futile swipes, accept the best
        // sighting rather than thrash a partially-placed / absorber-trapped
        // target to the deadline.
        if best.is_some() {
            if best_frac > prev_best_frac {
                no_improve = 0;
            } else {
                no_improve += 1;
                if no_improve >= NO_IMPROVE_LIMIT {
                    let found = best.take().expect("best is Some");
                    emit_best_effort(emitter, &sel_label, &found, scroll_attempt);
                    return Ok(found);
                }
            }
        }

        // Overshoot guard: the target may have passed through the viewport
        // between this iteration and the previous one. Even with the
        // dwell-before-lift scroll swipe suppressing fling, a large stride
        // can step past a small target that briefly occupied only a few
        // pixels of the viewport mid-frame. The unfiltered `root` carries
        // the target's document-absolute bounds — if those sit beyond the
        // viewport in the current scroll direction, we've overshot, and
        // continuing in the same direction wastes the remaining budget on
        // ground we already covered. Reverse once and let the next iter
        // catch the target on the way back.
        //
        // Container scrolls (`within`) are excluded — the bounds frame of
        // reference for an inner scrollable carousel doesn't map to the
        // outer viewport the same way, and an explicit `within` already
        // narrows the search to a single container.
        if scroll_attempt > 0 && container.is_none() && !reversed {
            let full_results = find_elements(&root, selector);
            if let Some(found) = full_results.into_iter().next() {
                let b = found.element.bounds;
                let passed = match direction {
                    Direction::Down => b.y + b.height < safe_vp.y,
                    Direction::Up => b.y > safe_vp.y + safe_vp.height,
                    Direction::Left => b.x > safe_vp.x + safe_vp.width,
                    Direction::Right => b.x + b.width < safe_vp.x,
                };
                if passed {
                    if let Some(e) = emitter {
                        e.substep(golem_events::SubstepEvent::ScrollDirectionReversed {
                            to_direction: format!("{:?}", reverse_direction(direction)),
                            reason: format!(
                                "overshoot: target at bounds=({},{},{},{}) past viewport in {direction:?}",
                                b.x, b.y, b.width, b.height,
                            ),
                        });
                    }
                    direction = reverse_direction(direction);
                    strategies = swipe_strategies(&viewport, direction);
                    strategy_idx = 0;
                    stall_count = 0;
                    dynamic_start_tried = false;
                    dynamic_start_override = None;
                    reversed = true;
                    // An overshoot reversal means the target is about to swing
                    // back into view — give it a fresh no-improve budget so we
                    // don't accept the partial pre-reversal sighting.
                    no_improve = 0;
                    // The miss is small again, so a measured nudge is the
                    // right correction. Left off, the reversal corrects with
                    // full-stride swipes, which carry momentum past a target
                    // that sits just outside the band.
                    nudge_disabled = false;
                    nudge_lane = 0;
                    nudge_prev_remaining = i32::MAX;
                    nudge_start_override = None;
                    continue;
                }
            }
        }

        // Two-tier fingerprint analysis
        let new_full_fingerprint = hierarchy_fingerprint(&root);
        let new_horizon_fingerprint = horizon_fingerprint(&root, &vp);

        if new_horizon_fingerprint != prev_horizon_fingerprint {
            if let Some(e) = emitter {
                e.substep(golem_events::SubstepEvent::ScrollAttempt {
                    attempt: scroll_attempt,
                    direction: format!("{direction:?}"),
                    strategy_index: strategy_idx,
                    container: container.is_some(),
                    from: golem_events::Point { x: fx, y: fy },
                    to: golem_events::Point { x: tx, y: ty },
                    // For a `within` scroll we don't distinguish page vs inner
                    // movement — any horizon change means the container content
                    // advanced.
                    result: if container.is_some() {
                        golem_events::ScrollAttemptResult::ContainerAdvanced
                    } else {
                        golem_events::ScrollAttemptResult::PageScrolled
                    },
                    tree_stats: iter_stats,
                });
            }
            prev_full_fingerprint = new_full_fingerprint;
            prev_horizon_fingerprint = new_horizon_fingerprint;
            stall_count = 0;
            // A swipe that worked invalidates any pinned dynamic-start —
            // the page has moved, so the absorber-at-(fx,fy) inference
            // we made on a previous stall may no longer hold.
            dynamic_start_tried = false;
            dynamic_start_override = None;
            continue;
        }

        if new_full_fingerprint != prev_full_fingerprint {
            prev_full_fingerprint = new_full_fingerprint;
            if container.is_none() && strategy_idx + 1 < strategies.len() {
                strategy_idx += 1;
                if let Some(e) = emitter {
                    e.substep(golem_events::SubstepEvent::ScrollStrategySwitch {
                        to_index: strategy_idx,
                        reason: "inner scrollable consumed gesture".to_string(),
                    });
                }
                continue;
            }
            if let Some(e) = emitter {
                // For a `within` container, the full-tree change means the
                // inner list/carousel advanced — real progress, not a wasted
                // swipe. For a page scroll with no presets left, it's an inner
                // scrollable eating the gesture.
                let result = if container.is_some() {
                    golem_events::ScrollAttemptResult::ContainerAdvanced
                } else {
                    golem_events::ScrollAttemptResult::InnerScrollableDetected
                };
                e.substep(golem_events::SubstepEvent::ScrollAttempt {
                    attempt: scroll_attempt,
                    direction: format!("{direction:?}"),
                    strategy_index: strategy_idx,
                    container: container.is_some(),
                    from: golem_events::Point { x: fx, y: fy },
                    to: golem_events::Point { x: tx, y: ty },
                    result,
                    tree_stats: iter_stats,
                });
            }
            // When a `within` container is set, scrolling INSIDE the
            // inner scrollable is the explicit intent — full_fingerprint
            // changing means the carousel / list advanced, which is
            // real progress. Reset stall_count and try the same
            // strategy again on the next iteration. Without this
            // reset, the engine falls into stall_count++ and within
            // a few iterations decides the container is stuck,
            // reverses direction, and cycles indefinitely.
            if container.is_some() {
                stall_count = 0;
                continue;
            }
        }

        stall_count += 1;
        let max_stalls = stall_retries_for(direction);
        if stall_count <= max_stalls {
            if let Some(e) = emitter {
                e.substep(golem_events::SubstepEvent::ScrollAttempt {
                    attempt: scroll_attempt,
                    direction: format!("{direction:?}"),
                    strategy_index: strategy_idx,
                    container: container.is_some(),
                    from: golem_events::Point { x: fx, y: fy },
                    to: golem_events::Point { x: tx, y: ty },
                    result: golem_events::ScrollAttemptResult::Stall {
                        count: stall_count,
                        max: max_stalls,
                    },
                    tree_stats: iter_stats,
                });
            }
            continue;
        }

        // Before falling through to the next preset strategy, try one
        // dynamic-start swipe at a point inferred to avoid whatever
        // absorbed the previous swipe. Cheap (re-uses the just-fetched
        // tree) and frequently sufficient on pages with a large
        // gesture-trapping widget where the preset strategy positions
        // all happen to land inside the same absorber.
        if container.is_none() && !dynamic_start_tried {
            dynamic_start_tried = true;
            if let Some(absorber) = find_absorbing_bounds(&root, fx, fy, &safe_vp) {
                if let Some(new_start) = pick_outside_absorber(absorber, direction, &safe_vp) {
                    dynamic_start_override = Some(new_start);
                    if let Some(e) = emitter {
                        e.substep(golem_events::SubstepEvent::ScrollStrategySwitch {
                            to_index: strategy_idx,
                            reason: format!(
                                "dynamic start ({},{}) — preset landed inside absorber bounds=({},{},{},{})",
                                new_start.0, new_start.1,
                                absorber.x, absorber.y, absorber.width, absorber.height,
                            ),
                        });
                    }
                    // Reset stall count so the dynamic-start gets its
                    // own retry budget; if it also stalls we fall
                    // through to the preset strategy switch below.
                    stall_count = 0;
                    continue;
                }
            }
        }

        // Stall limit reached on this strategy. Try the next strategy
        // before declaring a boundary — strategies 4/5 swipe off the
        // center column, which is what unsticks pages where an
        // interactive element (e.g. a `pointerdown` handler with
        // `touch-action: none`) sits in the centre and swallows every
        // center-column swipe. Only reverse direction once all
        // strategies have failed.
        //
        // Stall budget carries over (`stall_count` not reset) so the
        // remaining strategies each get exactly one last-chance swipe
        // before reversal, instead of a fresh 3-stall budget per
        // strategy. Worst-case: 3 stalls in strategy 1 + 1 in each of
        // strategies 2–5 = 7 swipes before reversing.
        if container.is_none() && strategy_idx + 1 < strategies.len() {
            strategy_idx += 1;
            dynamic_start_tried = false;
            dynamic_start_override = None;
            if let Some(e) = emitter {
                e.substep(golem_events::SubstepEvent::ScrollStrategySwitch {
                    to_index: strategy_idx,
                    reason: "stall budget exhausted on previous strategy".to_string(),
                });
            }
            continue;
        }

        // All strategies exhausted. Reverse direction.
        if reversed {
            // Both directions have now hit a boundary — the whole scroll
            // range has been searched. If the target was seen along the
            // way, accept the best sighting rather than cycle to the
            // deadline.
            if let Some(found) = best.take() {
                emit_best_effort(emitter, &sel_label, &found, scroll_attempt);
                return Ok(found);
            }
            if let Some(e) = emitter {
                e.substep(golem_events::SubstepEvent::ScrollDirectionReversed {
                    to_direction: format!("{:?}", reverse_direction(direction)),
                    reason: "boundary hit again, cycling".to_string(),
                });
            }
            strategy_idx = 0;
            stall_count = 0;
            reversed = false;
            direction = reverse_direction(direction);
            strategies = swipe_strategies(&viewport, direction);
            if let Some(ref cb) = container {
                container_start = Some(container_swipe_start(cb, &safe_vp, direction));
            }
            continue;
        }

        direction = reverse_direction(direction);
        reversed = true;
        stall_count = 0;
        strategy_idx = 0;
        // Reversing to sweep the other way — the target may become more
        // visible on the return leg, so restart the no-improve budget.
        no_improve = 0;
        if let Some(e) = emitter {
            e.substep(golem_events::SubstepEvent::ScrollDirectionReversed {
                to_direction: format!("{direction:?}"),
                reason: "boundary reached".to_string(),
            });
        }
        strategies = swipe_strategies(&viewport, direction);
        if let Some(ref cb) = container {
            container_start = Some(container_swipe_start(cb, &safe_vp, direction));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_driver::MockPlatformDriver;
    use golem_element::Bounds;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Mutex;

    // ── Test helpers ──────────────────────────────────────────────────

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

    fn make_element_with_text(element_type: &str, text: &str, bounds: Bounds) -> Element {
        let mut e = make_element(element_type, bounds);
        e.text = Some(text.to_string());
        e
    }

    fn default_bounds() -> Bounds {
        Bounds::new(0, 0, 375, 812)
    }

    /// Determine scroll intent from recorded swipe_coords call args.
    fn scroll_intent(args: &[String]) -> &'static str {
        let from_y: i32 = args[1].parse().expect("parse() SHALL succeed");
        let to_y: i32 = args[3].parse().expect("parse() SHALL succeed");
        let from_x: i32 = args[0].parse().expect("parse() SHALL succeed");
        let to_x: i32 = args[2].parse().expect("parse() SHALL succeed");
        let dy = to_y - from_y;
        let dx = to_x - from_x;
        if dy.abs() > dx.abs() {
            if dy < 0 {
                "Down"
            } else {
                "Up"
            }
        } else if dx < 0 {
            "Right"
        } else {
            "Left"
        }
    }

    fn sel_with_text(text: &str) -> Selector {
        Selector {
            text: Some(text.to_string()),
            ..Selector::default()
        }
    }

    // ── located_correction (#19 precise nudge) ──────────────────────

    fn root_with_target_at(bounds: Bounds) -> Element {
        let mut root = make_element("View", Bounds::new(0, 0, 402, 874));
        root.children
            .push(make_element_with_text("span", "Dark Mode", bounds));
        root
    }

    #[test]
    fn located_correction_above_band_scrolls_up() {
        // Safe band y∈[59, 800]. Target wholly above (bottom=36 < 59) — the
        // #19 case: correct by scrolling Up (content down) to lower it in.
        let safe = Viewport {
            x: 0,
            y: 59,
            width: 402,
            height: 741,
        };
        let root = root_with_target_at(Bounds::new(32, 15, 71, 21));
        let (dir, remaining, edge) =
            located_correction(&root, &sel_with_text("Dark Mode"), &safe, true, 24)
                .expect("above-band target SHALL yield a correction");
        assert!(matches!(dir, Direction::Up), "above band SHALL scroll Up");
        // (band_top 59 + margin 24) - top 15 = 68.
        assert_eq!(remaining, 68);
        assert_eq!(edge, 15, "near edge is the target top");
    }

    #[test]
    fn located_correction_below_band_scrolls_down() {
        let safe = Viewport {
            x: 0,
            y: 59,
            width: 402,
            height: 741,
        };
        // band_bottom = 800. Target wholly below (top=900 >= 800).
        let root = root_with_target_at(Bounds::new(32, 900, 71, 21));
        let (dir, remaining, _edge) =
            located_correction(&root, &sel_with_text("Dark Mode"), &safe, true, 24)
                .expect("below-band target SHALL yield a correction");
        assert!(
            matches!(dir, Direction::Down),
            "below band SHALL scroll Down"
        );
        // bottom 921 - (band_bottom 800 - margin 24) = 145.
        assert_eq!(remaining, 145);
    }

    #[test]
    fn located_correction_within_band_is_none() {
        let safe = Viewport {
            x: 0,
            y: 59,
            width: 402,
            height: 741,
        };
        // Target overlaps the band → visibility check decides, not a nudge.
        let root = root_with_target_at(Bounds::new(32, 400, 71, 21));
        assert!(
            located_correction(&root, &sel_with_text("Dark Mode"), &safe, true, 24).is_none(),
            "in-band target SHALL NOT be nudged"
        );
    }

    #[test]
    fn located_correction_absent_target_is_none() {
        let safe = Viewport {
            x: 0,
            y: 59,
            width: 402,
            height: 741,
        };
        let root = make_element("View", Bounds::new(0, 0, 402, 874));
        assert!(
            located_correction(&root, &sel_with_text("Nope"), &safe, true, 24).is_none(),
            "unlocated target SHALL NOT yield a correction"
        );
    }

    #[test]
    fn nudge_lanes_move_off_the_centre_column() {
        let safe = Viewport {
            x: 0,
            y: 59,
            width: 402,
            height: 741,
        };
        let (_, y) = default_swipe_start(&safe, Direction::Down);
        assert_eq!(nudge_swipe_start(&safe, Direction::Down, 0), (201, y));
        assert_eq!(nudge_swipe_start(&safe, Direction::Down, 1), (341, y));
        assert_eq!(nudge_swipe_start(&safe, Direction::Down, 2), (60, y));
        let (x, _) = default_swipe_start(&safe, Direction::Left);
        assert_eq!(
            nudge_swipe_start(&safe, Direction::Left, 1),
            (x, 741 * 85 / 100),
            "a horizontal nudge SHALL move across rows"
        );
    }

    struct SequenceMockDriver {
        hierarchies: Mutex<Vec<Element>>,
        call_index: AtomicU32,
        calls: Mutex<Vec<(String, Vec<String>)>>,
        meta: golem_driver::common::HierarchyMeta,
    }

    impl SequenceMockDriver {
        /// Create a mock that returns each hierarchy twice (for settle compatibility).
        fn new(hierarchies: Vec<Element>) -> Self {
            let doubled: Vec<Element> = hierarchies
                .into_iter()
                .flat_map(|h| [h.clone(), h])
                .collect();
            Self {
                hierarchies: Mutex::new(doubled),
                call_index: AtomicU32::new(0),
                calls: Mutex::new(Vec::new()),
                meta: golem_driver::common::HierarchyMeta::default(),
            }
        }

        /// Report a soft keyboard + safe-area insets in the hierarchy meta,
        /// so a scroll runs against a keyboard-compressed viewport.
        fn with_meta(mut self, keyboard_height: i32, safe_top: i32, safe_bottom: i32) -> Self {
            self.meta.keyboard_height = keyboard_height;
            self.meta.safe_area_top = safe_top;
            self.meta.safe_area_bottom = safe_bottom;
            self
        }

        fn get_calls(&self) -> Vec<(String, Vec<String>)> {
            self.calls.lock().expect("lock poisoned").clone()
        }

        fn record_call(&self, method: &str, args: Vec<String>) {
            self.calls
                .lock()
                .expect("lock poisoned")
                .push((method.to_string(), args));
        }
    }

    #[async_trait::async_trait]
    impl PlatformDriver for SequenceMockDriver {
        async fn get_hierarchy(
            &self,
        ) -> anyhow::Result<(Element, golem_driver::common::HierarchyMeta)> {
            self.record_call("get_hierarchy", vec![]);
            let hierarchies = self.hierarchies.lock().expect("lock poisoned");
            let idx = self.call_index.fetch_add(1, Ordering::SeqCst) as usize;
            let clamped = idx.min(hierarchies.len().saturating_sub(1));
            Ok((hierarchies[clamped].clone(), self.meta.clone()))
        }

        async fn tap(&self, x: i32, y: i32) -> anyhow::Result<()> {
            self.record_call("tap", vec![x.to_string(), y.to_string()]);
            Ok(())
        }

        async fn long_press(&self, x: i32, y: i32, duration_ms: u64) -> anyhow::Result<()> {
            self.record_call(
                "long_press",
                vec![x.to_string(), y.to_string(), duration_ms.to_string()],
            );
            Ok(())
        }

        async fn type_text(&self, text: &str) -> anyhow::Result<Option<bool>> {
            self.record_call("type_text", vec![text.to_string()]);
            Ok(None)
        }

        async fn backspace(&self, count: u32) -> anyhow::Result<Option<bool>> {
            self.record_call("backspace", vec![count.to_string()]);
            Ok(None)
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
            Ok(())
        }

        async fn screenshot(&self) -> anyhow::Result<golem_driver::ScreenshotResult> {
            self.record_call("screenshot", vec![]);
            Ok(golem_driver::ScreenshotResult {
                path: "mock.png".to_string(),
                data: vec![],
            })
        }

        async fn hide_keyboard(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn launch_app(&self, bundle_id: &str) -> anyhow::Result<Option<String>> {
            self.record_call("launch_app", vec![bundle_id.to_string()]);
            Ok(None)
        }
        async fn stop_app(&self, bundle_id: &str) -> anyhow::Result<()> {
            self.record_call("stop_app", vec![bundle_id.to_string()]);
            Ok(())
        }
        async fn clear_app_data(&self, bundle_id: &str) -> anyhow::Result<()> {
            self.record_call("clear_app_data", vec![bundle_id.to_string()]);
            Ok(())
        }
        async fn press_button(&self, button: &str) -> anyhow::Result<()> {
            self.record_call("press_button", vec![button.to_string()]);
            Ok(())
        }
        async fn set_dark_mode(&self, enabled: bool) -> anyhow::Result<()> {
            self.record_call("set_dark_mode", vec![enabled.to_string()]);
            Ok(())
        }
        async fn set_location(&self, lat: f64, lon: f64) -> anyhow::Result<()> {
            self.record_call("set_location", vec![lat.to_string(), lon.to_string()]);
            Ok(())
        }
        async fn open_url(&self, url: &str) -> anyhow::Result<()> {
            self.record_call("open_url", vec![url.to_string()]);
            Ok(())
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
            Ok(None)
        }
        async fn start_recording(&self, name: &str) -> anyhow::Result<()> {
            self.record_call("start_recording", vec![name.to_string()]);
            Ok(())
        }
        async fn stop_recording(&self) -> anyhow::Result<String> {
            self.record_call("stop_recording", vec![]);
            Ok("mock.mp4".to_string())
        }
        async fn remove_port_forwards(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn pinch(&self, _x: i32, _y: i32, _scale: f64, _velocity: f64) -> anyhow::Result<()> {
            Ok(())
        }
        async fn gesture(&self, fingers: Vec<golem_driver::GestureFinger>) -> anyhow::Result<()> {
            // Scroll swipes route through gesture() with a single finger
            // and a (from, to, to) point sequence — record from + to as
            // the canonical swipe so test helpers can reason about
            // direction without caring about the dwell duplicate.
            if fingers.len() == 1 && fingers[0].points.len() >= 2 {
                let pts = &fingers[0].points;
                self.record_call(
                    "gesture_swipe",
                    vec![
                        pts[0].0.to_string(),
                        pts[0].1.to_string(),
                        pts[1].0.to_string(),
                        pts[1].1.to_string(),
                    ],
                );
            } else {
                self.record_call("gesture", vec![format!("{} fingers", fingers.len())]);
            }
            Ok(())
        }
    }

    // ── 1. Element found in initial hierarchy (no scroll needed) ─────

    #[tokio::test]
    async fn element_found_in_initial_hierarchy() {
        let mut root = make_element("View", default_bounds());
        root.children.push(make_element_with_text(
            "Button",
            "Target",
            Bounds::new(10, 10, 100, 44),
        ));

        let driver = MockPlatformDriver::new(root);
        let selector = sel_with_text("Target");

        let result = scroll_to_element(&selector, &driver, Direction::Down, None, None, None, 0.0)
            .await
            .expect("should find element without scrolling");

        assert_eq!(result.element.text.as_deref(), Some("Target"));
        let swipe_calls: Vec<_> = driver
            .get_calls()
            .into_iter()
            .filter(|(m, _)| m == "gesture_swipe")
            .collect();
        assert!(swipe_calls.is_empty(), "no swipes SHALL occur");
    }

    // ── 2. Element found after one scroll ───────────────────────────

    #[tokio::test]
    async fn element_found_after_one_scroll() {
        let hierarchy_1 = {
            let mut root = make_element("View", default_bounds());
            root.children.push(make_element_with_text(
                "Label",
                "Page 1",
                Bounds::new(0, 0, 200, 40),
            ));
            root
        };
        let hierarchy_2 = {
            let mut root = make_element("View", default_bounds());
            root.children.push(make_element_with_text(
                "Button",
                "Target",
                Bounds::new(10, 100, 100, 44),
            ));
            root
        };

        let driver = SequenceMockDriver::new(vec![hierarchy_1, hierarchy_2]);
        let selector = sel_with_text("Target");

        let result = scroll_to_element(&selector, &driver, Direction::Down, None, None, None, 0.0)
            .await
            .expect("should find element after one scroll");

        assert_eq!(result.element.text.as_deref(), Some("Target"));
        let swipe_calls: Vec<_> = driver
            .get_calls()
            .into_iter()
            .filter(|(m, _)| m == "gesture_swipe")
            .collect();
        assert_eq!(swipe_calls.len(), 1);
        assert_eq!(scroll_intent(&swipe_calls[0].1), "Down");
    }

    // ── 3. Timeout error reports the swipe attempt count ────────────

    #[tokio::test]
    async fn timeout_error_reports_swipe_count() {
        let hierarchies: Vec<Element> = (0..25)
            .map(|i| {
                let mut root = make_element("View", default_bounds());
                root.children.push(make_element_with_text(
                    "Label",
                    &format!("Page {i}"),
                    Bounds::new(0, 0, 200, 40),
                ));
                root
            })
            .collect();

        let driver = SequenceMockDriver::new(hierarchies);
        let selector = sel_with_text("Nonexistent");

        // Tight timeout — driver returns ever-changing trees so stall
        // detection won't trigger; only timeout will.
        let result = scroll_to_element(
            &selector,
            &driver,
            Direction::Down,
            Some(50),
            None,
            None,
            0.0,
        )
        .await;
        assert!(result.is_err());
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(err_msg.contains("Scroll timed out"), "got: {err_msg}");
        assert!(
            err_msg.contains("swipes attempted"),
            "timeout error SHALL include the swipe count for diagnostic context: {err_msg}"
        );
    }

    // ── 3b. Keyboard-up swipes keep a non-zero displacement ─────────

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn keyboard_up_swipe_has_nonzero_displacement() {
        // Regression: the scroll loop pre-subtracted the keyboard from the
        // viewport, then make_safe_viewport subtracted it a second time,
        // collapsing the safe area so swipe_from clamped both endpoints to the
        // same y — a zero-displacement swipe that never scrolls (iOS
        // auto_scroll hung to a 40s EF408). With one subtraction the swipe
        // must actually move the finger.
        //
        // Ever-changing trees so the loop keeps swiping (no stall-reversal
        // noise); the collapse is pure viewport-vs-keyboard geometry, so any
        // swipe surfaces it.
        let hierarchies: Vec<Element> = (0..25)
            .map(|i| {
                let mut root = make_element("View", default_bounds());
                root.children.push(make_element_with_text(
                    "Label",
                    &format!("Page {i}"),
                    Bounds::new(0, 0, 200, 40),
                ));
                root
            })
            .collect();

        // 400px keyboard (taller than the 34px safe-bottom) on an 812px
        // viewport — the exact shape that collapsed the safe area.
        let driver = SequenceMockDriver::new(hierarchies).with_meta(400, 47, 34);
        let selector = sel_with_text("Nonexistent");

        let _ = scroll_to_element(
            &selector,
            &driver,
            Direction::Down,
            Some(2000),
            None,
            None,
            0.0,
        )
        .await;

        let swipe_calls: Vec<_> = driver
            .get_calls()
            .into_iter()
            .filter(|(m, _)| m == "gesture_swipe")
            .collect();
        assert!(
            !swipe_calls.is_empty(),
            "keyboard-up scroll SHALL still attempt swipes"
        );
        for (_, args) in &swipe_calls {
            let fx: i32 = args[0].parse().expect("parse() SHALL succeed");
            let fy: i32 = args[1].parse().expect("parse() SHALL succeed");
            let tx: i32 = args[2].parse().expect("parse() SHALL succeed");
            let ty: i32 = args[3].parse().expect("parse() SHALL succeed");
            assert_ne!(
                (fx, fy),
                (tx, ty),
                "keyboard-up swipe SHALL have non-zero displacement, got ({fx},{fy})→({tx},{ty})"
            );
        }
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn an_absorbed_nudge_retries_from_another_lane_then_hands_over() {
        // The #19 "Dark Mode" shape: the target sits just below the safe band,
        // and every nudge is absorbed, so the tree never changes.
        let page = {
            let mut root = make_element("View", default_bounds());
            root.children.push(make_element_with_text(
                "Label",
                "Counter",
                Bounds::new(0, 100, 200, 40),
            ));
            root.children.push(make_element_with_text(
                "Label",
                "Dark Mode",
                Bounds::new(32, 830, 71, 21),
            ));
            root
        };
        let driver = SequenceMockDriver::new(std::iter::repeat_n(page, 30).collect());

        let _ = scroll_to_element(
            &sel_with_text("Dark Mode"),
            &driver,
            Direction::Down,
            Some(2000),
            None,
            None,
            1.0,
        )
        .await;

        let starts: Vec<i32> = driver
            .get_calls()
            .into_iter()
            .filter(|(m, _)| m == "gesture_swipe")
            .map(|(_, a)| a[0].parse().expect("x"))
            .collect();
        assert!(starts.len() >= 4, "got swipes from x={starts:?}");
        assert_eq!(
            &starts[..3],
            &[187, 318, 56],
            "each absorbed nudge SHALL start from the next lane"
        );
        assert_eq!(
            starts[3], 187,
            "with every lane absorbed, the blind preset SHALL take over, not a 4th nudge"
        );
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn an_absorbed_nudge_restarts_below_a_full_width_absorber() {
        // A drawing pad spans the width around the default nudge start
        // (y = 65% of 812 = 527), so every side lane is inside it too.
        let page = {
            let mut root = make_element("View", default_bounds());
            root.children
                .push(make_element("Pad", Bounds::new(10, 300, 355, 400)));
            root.children.push(make_element_with_text(
                "Label",
                "Dark Mode",
                Bounds::new(32, 830, 71, 21),
            ));
            root
        };
        let driver = SequenceMockDriver::new(std::iter::repeat_n(page, 30).collect());

        let _ = scroll_to_element(
            &sel_with_text("Dark Mode"),
            &driver,
            Direction::Down,
            Some(2000),
            None,
            None,
            1.0,
        )
        .await;

        let starts: Vec<(i32, i32)> = driver
            .get_calls()
            .into_iter()
            .filter(|(m, _)| m == "gesture_swipe")
            .map(|(_, a)| (a[0].parse().expect("x"), a[1].parse().expect("y")))
            .collect();
        assert!(starts.len() >= 2, "got swipes from {starts:?}");
        assert!(
            (300..700).contains(&starts[0].1),
            "the first nudge starts on the pad: {starts:?}"
        );
        // A Down nudge drags the finger up, so below the pad (y >= 700) is
        // where it has room to travel.
        assert!(
            starts[1].1 >= 700,
            "after an absorbed nudge, the next SHALL start below the pad, got {starts:?}"
        );
    }

    // ── 4. Bounce detection triggers direction reversal ─────────────

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn bounce_detection_triggers_direction_reversal() {
        let base = {
            let mut root = make_element("View", default_bounds());
            root.children.push(make_element_with_text(
                "Label",
                "Static Page",
                Bounds::new(0, 0, 200, 40),
            ));
            root
        };
        let different = {
            let mut root = make_element("View", default_bounds());
            root.children.push(make_element_with_text(
                "Label",
                "Different Page",
                Bounds::new(0, 0, 200, 40),
            ));
            root
        };

        // Sequence: many identical entries (stall detection), then different
        // after reversal. Need enough for: initial settle(2) + strategies(5) × settle(2)
        // + stall retries(3) × settle(2) = 2 + 10 + 6 = 18, then different after reverse
        let mut seq: Vec<Element> = std::iter::repeat_n(base.clone(), 20).collect();
        seq.extend(std::iter::repeat_n(different.clone(), 4));

        let driver = SequenceMockDriver::new(seq);
        let selector = sel_with_text("Nonexistent");

        // Test-only timeout: with no element and no cap, scroll would
        // cycle directions forever. 3s is enough for the test to reach
        // the first reversal across all 5 swipe strategies + stall
        // retries before bailing.
        let _ = scroll_to_element(
            &selector,
            &driver,
            Direction::Down,
            Some(3000),
            None,
            None,
            0.0,
        )
        .await;

        let swipe_calls: Vec<_> = driver
            .get_calls()
            .into_iter()
            .filter(|(m, _)| m == "gesture_swipe")
            .collect();
        let directions: Vec<&str> = swipe_calls.iter().map(|c| scroll_intent(&c.1)).collect();
        assert!(
            directions.contains(&"Up"),
            "direction should reverse after stall, got: {directions:?}"
        );
        let first_up = directions
            .iter()
            .position(|&d| d == "Up")
            .expect("position() SHALL succeed");
        assert!(
            directions[..first_up].iter().all(|&d| d == "Down"),
            "all swipes before reversal should be Down"
        );
    }

    // ── 5. Element found after direction reversal ───────────────────

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn element_found_after_direction_reversal() {
        let base = {
            let mut root = make_element("View", default_bounds());
            root.children.push(make_element_with_text(
                "Label",
                "Bottom Page",
                Bounds::new(0, 0, 200, 40),
            ));
            root
        };
        let with_target = {
            let mut root = make_element("View", default_bounds());
            root.children.push(make_element_with_text(
                "Button",
                "Target",
                Bounds::new(10, 100, 100, 44),
            ));
            root
        };

        // Need enough identical for stall + strategies, then target after reversal
        let mut seq: Vec<Element> = std::iter::repeat_n(base.clone(), 20).collect();
        seq.push(with_target.clone());

        let driver = SequenceMockDriver::new(seq);
        let selector = sel_with_text("Target");

        // Test-only timeout — scroll loop without it would cycle
        // forever. ~20 swipes needed to exhaust the stall-cycle and
        // reach the target on the post-reversal pass; 6s leaves headroom.
        let result = scroll_to_element(
            &selector,
            &driver,
            Direction::Down,
            Some(6000),
            None,
            None,
            0.0,
        )
        .await
        .expect("should find element after direction reversal");

        assert_eq!(result.element.text.as_deref(), Some("Target"));

        let swipe_calls: Vec<_> = driver
            .get_calls()
            .into_iter()
            .filter(|(m, _)| m == "gesture_swipe")
            .collect();
        let directions: Vec<&str> = swipe_calls.iter().map(|c| scroll_intent(&c.1)).collect();
        assert!(
            directions.contains(&"Up"),
            "should reverse and find target, got: {directions:?}"
        );
    }

    // ── 7. Empty hierarchy returns error ────────────────────────────

    #[tokio::test]
    async fn empty_hierarchy_returns_error() {
        let root = make_element("View", default_bounds());
        let driver = MockPlatformDriver::new(root);
        let selector = sel_with_text("Anything");

        // Tight test-only timeout: with no element ever appearing, scroll
        // would stall-cycle directions until the timeout. 50ms is enough
        // to verify it errors without slowing the test suite.
        let result = scroll_to_element(
            &selector,
            &driver,
            Direction::Down,
            Some(50),
            None,
            None,
            0.0,
        )
        .await;
        assert!(result.is_err());
    }

    // ── 8-11. Direction tests ───────────────────────────────────────

    async fn direction_test(direction: Direction, expected: &str) {
        let hierarchy_1 = {
            let mut root = make_element("View", default_bounds());
            root.children.push(make_element_with_text(
                "Label",
                "Page A",
                Bounds::new(0, 0, 200, 40),
            ));
            root
        };
        let hierarchy_2 = {
            let mut root = make_element("View", default_bounds());
            root.children.push(make_element_with_text(
                "Button",
                "Found",
                Bounds::new(10, 10, 100, 44),
            ));
            root
        };

        let driver = SequenceMockDriver::new(vec![hierarchy_1, hierarchy_2]);
        let selector = sel_with_text("Found");

        scroll_to_element(&selector, &driver, direction, None, None, None, 0.0)
            .await
            .expect("should find element");

        let swipe_calls: Vec<_> = driver
            .get_calls()
            .into_iter()
            .filter(|(m, _)| m == "gesture_swipe")
            .collect();
        assert_eq!(swipe_calls.len(), 1);
        assert_eq!(scroll_intent(&swipe_calls[0].1), expected);
    }

    #[tokio::test]
    async fn scroll_down_direction_correct() {
        direction_test(Direction::Down, "Down").await;
    }

    #[tokio::test]
    async fn scroll_up_direction_correct() {
        direction_test(Direction::Up, "Up").await;
    }

    #[tokio::test]
    async fn scroll_left_direction_works() {
        direction_test(Direction::Left, "Left").await;
    }

    #[tokio::test]
    async fn scroll_right_direction_works() {
        direction_test(Direction::Right, "Right").await;
    }

    // ── 14. Horizon fingerprint detects inner scrollable ────────────

    #[tokio::test]
    async fn horizon_fingerprint_detects_inner_scrollable() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 375,
            height: 812,
        };

        // Page with header at top and footer at bottom (horizon elements)
        // plus a list in the middle (inner scrollable)
        let mut page1 = make_element("View", default_bounds());
        page1.children.push(make_element_with_text(
            "Header",
            "Title",
            Bounds::new(0, 0, 375, 50),
        ));
        page1.children.push(make_element_with_text(
            "List",
            "Item A",
            Bounds::new(0, 200, 375, 400),
        ));
        page1.children.push(make_element_with_text(
            "Footer",
            "Bottom",
            Bounds::new(0, 770, 375, 42),
        ));

        // Same page but inner list scrolled (different middle content, same edges)
        let mut page2 = make_element("View", default_bounds());
        page2.children.push(make_element_with_text(
            "Header",
            "Title",
            Bounds::new(0, 0, 375, 50),
        ));
        page2.children.push(make_element_with_text(
            "List",
            "Item Z",
            Bounds::new(0, 200, 375, 400),
        ));
        page2.children.push(make_element_with_text(
            "Footer",
            "Bottom",
            Bounds::new(0, 770, 375, 42),
        ));

        // Full fingerprints differ (inner content changed)
        assert_ne!(hierarchy_fingerprint(&page1), hierarchy_fingerprint(&page2));
        // Horizon fingerprints match (top/bottom edges unchanged)
        assert_eq!(
            horizon_fingerprint(&page1, &vp),
            horizon_fingerprint(&page2, &vp)
        );
    }

    // ── 15. Horizon fingerprint changes when page scrolls ───────────

    #[tokio::test]
    async fn horizon_fingerprint_changes_when_page_scrolls() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 375,
            height: 812,
        };

        let mut page1 = make_element("View", default_bounds());
        page1.children.push(make_element_with_text(
            "Header",
            "Title",
            Bounds::new(0, 0, 375, 50),
        ));

        // After page scroll, header moved up
        let mut page2 = make_element("View", default_bounds());
        page2.children.push(make_element_with_text(
            "Header",
            "Title",
            Bounds::new(0, -200, 375, 50),
        ));
        page2.children.push(make_element_with_text(
            "Section",
            "New Content",
            Bounds::new(0, 0, 375, 50),
        ));

        assert_ne!(
            horizon_fingerprint(&page1, &vp),
            horizon_fingerprint(&page2, &vp)
        );
    }

    // ── 15b. Horizon fingerprint vs an inner scrollable's clipped rows ──

    /// Webview-shaped page: header + footer in the edge strips, and a
    /// mid-screen inner list (y 300..500) whose overflow rows are clipped
    /// (zero `visible_bounds`) yet carry raw bounds that span the whole
    /// screen, including both edge strips. `inner_offset` is how far the
    /// inner list has been scrolled.
    fn page_with_inner_list(inner_offset: i32) -> Element {
        let list = Bounds::new(0, 300, 375, 200);
        let mut root = make_element("View", default_bounds());
        root.visible_bounds = Some(default_bounds());
        let mut header = make_element_with_text("Header", "Title", Bounds::new(0, 0, 375, 50));
        header.visible_bounds = Some(header.bounds);
        root.children.push(header);
        let mut container = make_element("div", list);
        container.visible_bounds = Some(list);
        for i in 0..30 {
            let raw = Bounds::new(0, list.y - 600 + i * 50 - inner_offset, 375, 50);
            let clipped = raw.intersect(&list);
            let mut row = make_element_with_text("div", &format!("Item {i}"), raw);
            row.visible_bounds = Some(if clipped.area() > 0 {
                clipped
            } else {
                Bounds::new(0, 0, 0, 0)
            });
            container.children.push(row);
        }
        root.children.push(container);
        let mut footer = make_element_with_text("Footer", "Bottom", Bounds::new(0, 770, 375, 42));
        footer.visible_bounds = Some(footer.bounds);
        root.children.push(footer);
        root
    }

    #[test]
    fn horizon_fingerprint_ignores_clipped_inner_overflow_in_edge_strips() {
        let vp = Viewport::new(375, 812);
        let before = page_with_inner_list(0);
        let after = page_with_inner_list(300);
        assert_ne!(
            hierarchy_fingerprint(&before),
            hierarchy_fingerprint(&after),
            "the inner list moved, so the full fingerprint SHALL change"
        );
        assert_eq!(
            horizon_fingerprint(&before, &vp),
            horizon_fingerprint(&after, &vp),
            "clipped rows passing through the edge strips SHALL NOT read as a page scroll"
        );
    }

    #[test]
    fn horizon_fingerprint_records_raw_position_of_edge_clamped_element() {
        // A header straddling the top edge: its visible rect is clamped to
        // y=0 in both trees, but the page did move.
        let vp = Viewport::new(375, 812);
        let page = |raw_y: i32| {
            let mut root = make_element("View", default_bounds());
            let mut header =
                make_element_with_text("Header", "Title", Bounds::new(0, raw_y, 375, 100));
            header.visible_bounds = Some(Bounds::new(0, 0, 375, 100 + raw_y));
            root.children.push(header);
            root
        };
        assert_ne!(
            horizon_fingerprint(&page(-20), &vp),
            horizon_fingerprint(&page(-60), &vp)
        );
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn inner_list_absorbing_first_swipe_switches_start_point() {
        let mut found = page_with_inner_list(300);
        found.children.push(make_element_with_text(
            "Button",
            "Target",
            Bounds::new(10, 600, 100, 44),
        ));
        let driver = SequenceMockDriver::new(vec![
            page_with_inner_list(0),
            page_with_inner_list(300),
            found,
        ]);
        let selector = sel_with_text("Target");

        scroll_to_element(&selector, &driver, Direction::Down, None, None, None, 0.0)
            .await
            .expect("should find element on the second swipe");

        let starts: Vec<(String, String)> = driver
            .get_calls()
            .into_iter()
            .filter(|(m, _)| m == "gesture_swipe")
            .map(|(_, a)| (a[0].clone(), a[1].clone()))
            .collect();
        assert_eq!(starts.len(), 2);
        assert_ne!(
            starts[0], starts[1],
            "a swipe the inner list absorbed SHALL NOT be repeated from the same start"
        );
    }

    // ── make_safe_viewport ─────────────────────────────────────────

    fn meta_with(
        safe_top: i32,
        safe_bottom: i32,
        keyboard: i32,
        cutouts: Vec<golem_driver::common::CutoutRect>,
    ) -> golem_driver::common::HierarchyMeta {
        golem_driver::common::HierarchyMeta {
            safe_area_top: safe_top,
            safe_area_bottom: safe_bottom,
            keyboard_height: keyboard,
            cutouts,
            ..Default::default()
        }
    }

    fn cutout(x: i32, y: i32, w: i32, h: i32) -> golem_driver::common::CutoutRect {
        golem_driver::common::CutoutRect {
            x,
            y,
            width: w,
            height: h,
        }
    }

    #[test]
    fn safe_viewport_subtracts_safe_area_insets() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        let meta = meta_with(120, 80, 0, vec![]);
        let s = make_safe_viewport(&vp, &meta);
        assert_eq!(s.y, 120);
        assert_eq!(s.height, 2400 - 120 - 80);
    }

    #[test]
    fn safe_viewport_keyboard_overrides_safe_bottom() {
        // Keyboard taller than safe-bottom inset wins.
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        let meta = meta_with(120, 80, 900, vec![]);
        let s = make_safe_viewport(&vp, &meta);
        assert_eq!(s.height, 2400 - 120 - 900);
    }

    #[test]
    fn safe_viewport_subtracts_top_edge_cutout() {
        // Punch-hole camera at top: x=480, y=0, 100x100.
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        let meta = meta_with(40, 0, 0, vec![cutout(480, 0, 100, 100)]);
        let s = make_safe_viewport(&vp, &meta);
        // Cutout extends to y=100; safe_top was 40. Max wins.
        assert_eq!(
            s.y, 100,
            "top edge should be max of safe_top and cutout bottom"
        );
    }

    #[test]
    fn safe_viewport_ignores_mid_screen_cutout() {
        // Hypothetical mid-screen cutout (not realistic but tests the
        // edge-tolerance logic — middle cutouts shouldn't shrink vp).
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        let meta = meta_with(40, 0, 0, vec![cutout(500, 1000, 80, 80)]);
        let s = make_safe_viewport(&vp, &meta);
        // No edge match — only safe_top applies.
        assert_eq!(s.y, 40);
        assert_eq!(s.height, 2360);
    }

    // ── find_absorbing_bounds ──────────────────────────────────────

    #[test]
    fn absorber_excludes_full_viewport_wrapper() {
        // A FrameLayout matching the viewport exactly should be
        // excluded — it's a wrapper, not an absorber.
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        let mut root = make_element("View", Bounds::new(0, 0, 1080, 2400));
        root.children
            .push(make_element("FrameLayout", Bounds::new(0, 0, 1080, 2400)));
        assert!(find_absorbing_bounds(&root, 500, 1000, &vp).is_none());
    }

    #[test]
    fn absorber_excludes_taller_than_viewport_body() {
        // HTML body taller than viewport (scrollable content) should
        // not be picked as the absorber.
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        let mut root = make_element("View", Bounds::new(0, 0, 1080, 2400));
        root.children
            .push(make_element("body", Bounds::new(0, 0, 1080, 9000)));
        assert!(find_absorbing_bounds(&root, 500, 1000, &vp).is_none());
    }

    #[test]
    fn absorber_excludes_overflowing_body_with_horizontal_margin() {
        // Real case from sweep recover4: HTML body at (42,-3397,998,8734)
        // on Pixel 7a (1080x2400 viewport). Doesn't reach left/right
        // edges but overflows top + bottom dramatically. Area cap
        // should exclude it (8.7M area vs 2.6M viewport area).
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        let mut root = make_element("View", Bounds::new(0, 0, 1080, 2400));
        root.children
            .push(make_element("body", Bounds::new(42, -3397, 998, 8734)));
        assert!(
            find_absorbing_bounds(&root, 540, 2115, &vp).is_none(),
            "overflowing body should not be picked as absorber"
        );
    }

    #[test]
    fn safe_viewport_subtracts_left_right_insets() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 1344,
            height: 2992,
        };
        let meta = meta_with(187, 96, 0, vec![]);
        // Build a meta with all four sides populated. meta_with only
        // covers top/bottom/kb/cutouts, so construct directly here.
        let mut meta = meta;
        meta.safe_area_left = 90;
        meta.safe_area_right = 90;
        let s = make_safe_viewport(&vp, &meta);
        assert_eq!(s.x, 90);
        assert_eq!(s.width, 1344 - 90 - 90);
        assert_eq!(s.y, 187);
        assert_eq!(s.height, 2992 - 187 - 96);
    }

    #[test]
    fn absorber_picks_largest_sub_viewport_element() {
        // A widget covering 1000×1000 at (40, 800) is the plausible
        // absorber when the point lands inside it.
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        let mut root = make_element("View", Bounds::new(0, 0, 1080, 2400));
        let mut wrapper = make_element("FrameLayout", Bounds::new(0, 0, 1080, 2400));
        let widget = make_element("div", Bounds::new(40, 800, 1000, 1000));
        wrapper.children.push(widget);
        root.children.push(wrapper);
        let absorber =
            find_absorbing_bounds(&root, 500, 1200, &vp).expect("widget should be picked");
        assert_eq!(absorber.x, 40);
        assert_eq!(absorber.y, 800);
        assert_eq!(absorber.width, 1000);
        assert_eq!(absorber.height, 1000);
    }

    // ── pick_outside_absorber ──────────────────────────────────────

    #[test]
    fn pick_outside_absorber_returns_side_when_room() {
        // Absorber spans middle 60% of width — prefer side strips
        // for vertical scrolls.
        let safe_vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        let absorber = golem_element::Bounds::new(216, 600, 648, 1200);
        let p =
            pick_outside_absorber(absorber, Direction::Down, &safe_vp).expect("side strip exists");
        // Should be either left strip (x < 216) or right strip (x > 864).
        assert!(p.0 < 216 || p.0 > 864, "expected side strip, got x={}", p.0);
    }

    #[test]
    fn pick_outside_absorber_falls_back_to_above_when_no_sides() {
        // Absorber spans full width but only bottom half.
        let safe_vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        let absorber = golem_element::Bounds::new(0, 1200, 1080, 1200);
        let p =
            pick_outside_absorber(absorber, Direction::Down, &safe_vp).expect("above strip exists");
        assert!(p.1 < 1200, "expected above strip, got y={}", p.1);
    }

    #[test]
    fn pick_outside_absorber_starts_where_the_drag_has_room() {
        // The test app's full-width drawing pad, mid-screen. A Down scroll
        // drags the finger up, so it SHALL start below the pad, with the
        // whole screen above to travel; an Up scroll, above it.
        let safe_vp = Viewport {
            x: 0,
            y: 62,
            width: 402,
            height: 778,
        };
        let pad = golem_element::Bounds::new(16, 296, 370, 328);
        let down = pick_outside_absorber(pad, Direction::Down, &safe_vp).expect("room below");
        assert!(
            down.1 > 296 + 328,
            "Down SHALL start below the pad, got {down:?}"
        );
        let up = pick_outside_absorber(pad, Direction::Up, &safe_vp).expect("room above");
        assert!(up.1 < 296, "Up SHALL start above the pad, got {up:?}");
    }

    #[test]
    fn pick_outside_absorber_none_when_full_cover() {
        let safe_vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        let absorber = golem_element::Bounds::new(0, 0, 1080, 2400);
        assert!(pick_outside_absorber(absorber, Direction::Down, &safe_vp).is_none());
    }

    // ── reverse_direction ──────────────────────────────────────────

    // 1. Each direction reverses to its opposite and round-trips back.
    #[test]
    fn reverse_direction_maps_each_axis_pair() {
        assert!(
            matches!(reverse_direction(Direction::Up), Direction::Down),
            "Up SHALL reverse to Down"
        );
        assert!(
            matches!(reverse_direction(Direction::Down), Direction::Up),
            "Down SHALL reverse to Up"
        );
        assert!(
            matches!(reverse_direction(Direction::Left), Direction::Right),
            "Left SHALL reverse to Right"
        );
        assert!(
            matches!(reverse_direction(Direction::Right), Direction::Left),
            "Right SHALL reverse to Left"
        );
        // Round-trip: reversing twice yields the original.
        for d in [
            Direction::Up,
            Direction::Down,
            Direction::Left,
            Direction::Right,
        ] {
            assert!(
                std::mem::discriminant(&reverse_direction(reverse_direction(d)))
                    == std::mem::discriminant(&d),
                "double reverse SHALL return the original direction"
            );
        }
    }

    // ── stall_retries_for ──────────────────────────────────────────

    // 2. Down gets the most retries (dynamic content loads at bottom),
    //    Up the least, and the cross-axis directions get the default.
    #[test]
    fn stall_retries_per_direction() {
        // 1. Pin the concrete intended budgets as hand-written literals so a
        //    change to the constant VALUE is caught, not just a swapped arm.
        assert_eq!(
            stall_retries_for(Direction::Down),
            3,
            "Down SHALL get 3 retries (dynamic content loads at bottom)"
        );
        assert_eq!(stall_retries_for(Direction::Up), 1, "Up SHALL get 1 retry");
        assert_eq!(
            stall_retries_for(Direction::Left),
            2,
            "Left SHALL get the default 2 retries"
        );
        assert_eq!(
            stall_retries_for(Direction::Right),
            2,
            "Right SHALL get the default 2 retries"
        );
        // 2. Down SHALL have strictly more retries than Up by design.
        assert!(
            stall_retries_for(Direction::Down) > stall_retries_for(Direction::Up),
            "Down budget SHALL exceed Up budget"
        );
    }

    // ── swipe_strategies ───────────────────────────────────────────

    // 3. Every direction yields exactly five ordered strategies, each
    //    with a positive swipe percentage and a start inside the viewport.
    #[test]
    fn swipe_strategies_count_and_bounds() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        for d in [
            Direction::Down,
            Direction::Up,
            Direction::Left,
            Direction::Right,
        ] {
            let strats = swipe_strategies(&vp, d);
            assert_eq!(strats.len(), 5, "each direction SHALL produce 5 strategies");
            for s in &strats {
                assert!(
                    s.pct > 0 && s.pct <= 100,
                    "pct SHALL be in (0,100], got {}",
                    s.pct
                );
                assert!(
                    s.start.0 >= 0 && s.start.0 <= vp.width,
                    "start x SHALL be within viewport width"
                );
                assert!(
                    s.start.1 >= 0 && s.start.1 <= vp.height,
                    "start y SHALL be within viewport height"
                );
            }
        }
    }

    // 4. The first Down strategy starts in the lower-middle (65%) of the
    //    viewport at the horizontal center — the long primary swipe.
    #[test]
    fn swipe_strategies_down_primary_geometry() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        let strats = swipe_strategies(&vp, Direction::Down);
        assert_eq!(
            strats[0].start,
            (540, 2400 * 65 / 100),
            "Down primary SHALL start at center, 65% down"
        );
        assert_eq!(
            strats[0].pct, 55,
            "Down primary SHALL be a long (55%) swipe"
        );
    }

    // ── swipe_from ─────────────────────────────────────────────────

    // 5. A Down swipe (finger moves up) keeps x fixed and decreases y by
    //    pct% of the safe-viewport height, both points clamped to the
    //    10%..90% inner margin.
    #[test]
    fn swipe_from_down_moves_finger_up() {
        let safe_vp = Viewport {
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
        };
        let (fx, fy, tx, ty) = swipe_from(&safe_vp, Direction::Down, 500, 700, 50);
        assert_eq!(fx, 500, "x SHALL be unchanged on a vertical swipe");
        assert_eq!(tx, 500, "x SHALL be unchanged on a vertical swipe");
        assert!(ty < fy, "Down (finger up) SHALL produce a smaller end y");
        // dy = 50% of 1000 = 500; raw end = 700 - 500 = 200, within margin.
        assert_eq!(fy, 700);
        assert_eq!(ty, 200);
    }

    // 6. Up/Left/Right move the finger the opposite way to their scroll
    //    intent on the correct axis.
    #[test]
    fn swipe_from_other_directions_axis_and_sign() {
        let safe_vp = Viewport {
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
        };
        // Up: finger moves down (end y larger).
        let (_, fy, _, ty) = swipe_from(&safe_vp, Direction::Up, 500, 300, 40);
        assert!(ty > fy, "Up (finger down) SHALL produce a larger end y");
        // Left: finger moves right (end x larger), y fixed.
        let (fx, fyl, tx, tyl) = swipe_from(&safe_vp, Direction::Left, 300, 500, 40);
        assert!(tx > fx, "Left (finger right) SHALL produce a larger end x");
        assert_eq!(fyl, tyl, "Left SHALL keep y fixed");
        // Right: finger moves left (end x smaller).
        let (fxr, _, txr, _) = swipe_from(&safe_vp, Direction::Right, 700, 500, 40);
        assert!(
            txr < fxr,
            "Right (finger left) SHALL produce a smaller end x"
        );
    }

    // 7. Start/end points are clamped to the 10%..90% inner margin so the
    //    finger never grazes the safe-area edge.
    #[test]
    fn swipe_from_clamps_to_inner_margin() {
        let safe_vp = Viewport {
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
        };
        // Start far above the top margin and a large swipe; both points
        // must clamp into [100, 900].
        let (fx, fy, tx, ty) = swipe_from(&safe_vp, Direction::Down, 5, 50, 100);
        for (label, v) in [("fx", fx), ("fy", fy), ("tx", tx), ("ty", ty)] {
            assert!(
                (100..=900).contains(&v),
                "{label}={v} SHALL clamp into 10%..90% margin"
            );
        }
    }

    // 8. Clamp respects a non-zero viewport origin (x/y offset).
    #[test]
    fn swipe_from_clamp_respects_origin_offset() {
        let safe_vp = Viewport {
            x: 200,
            y: 100,
            width: 1000,
            height: 1000,
        };
        // min_x = 200 + 100 = 300, max_x = 200 + 900 = 1100.
        let (fx, _, _, _) = swipe_from(&safe_vp, Direction::Down, 0, 500, 20);
        assert_eq!(fx, 300, "x SHALL clamp to the offset min, not 0");
    }

    // ── default_swipe_start ────────────────────────────────────────

    // 9. Default start sits 65% down for Down, 35% down for Up, both at
    //    horizontal center; Left/Right mirror that on the x axis at center y.
    #[test]
    fn default_swipe_start_per_direction() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
        };
        assert_eq!(default_swipe_start(&vp, Direction::Down), (500, 650));
        assert_eq!(default_swipe_start(&vp, Direction::Up), (500, 350));
        assert_eq!(default_swipe_start(&vp, Direction::Left), (350, 500));
        assert_eq!(default_swipe_start(&vp, Direction::Right), (650, 500));
    }

    // ── make_safe_viewport — left/right edge cutouts & clamp ───────

    // 10. A cutout abutting the left edge pushes the left bound to its
    //     right edge; one abutting the right edge pulls the right bound in.
    #[test]
    fn safe_viewport_subtracts_side_edge_cutouts() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        // Left cutout 0..60, right cutout 1000..1080.
        let meta = meta_with(
            0,
            0,
            0,
            vec![cutout(0, 1000, 60, 100), cutout(1000, 1000, 80, 100)],
        );
        let s = make_safe_viewport(&vp, &meta);
        assert_eq!(s.x, 60, "left edge SHALL move to left-cutout's right edge");
        // right bound becomes 1000, width = 1000 - 60.
        assert_eq!(
            s.width,
            1000 - 60,
            "right edge SHALL pull in to right-cutout's left edge"
        );
    }

    // 11. A bottom-edge cutout pulls the bottom bound up to the cutout top.
    #[test]
    fn safe_viewport_subtracts_bottom_edge_cutout() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        // Cutout at very bottom: y=2350..2400.
        let meta = meta_with(0, 0, 0, vec![cutout(490, 2350, 100, 50)]);
        let s = make_safe_viewport(&vp, &meta);
        assert_eq!(s.height, 2350, "bottom SHALL clamp to bottom-cutout's top");
    }

    // 12. When insets exceed the viewport, width/height never go below 1.
    #[test]
    fn safe_viewport_clamps_to_minimum_one() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        // Top + bottom insets sum to more than the height.
        let meta = meta_with(80, 80, 0, vec![]);
        let s = make_safe_viewport(&vp, &meta);
        assert_eq!(s.height, 1, "height SHALL clamp to a minimum of 1");
        assert!(s.width >= 1, "width SHALL never be below 1");
    }

    // ── find_absorbing_bounds — area floor ─────────────────────────

    // 13. An element smaller than 20% of the safe viewport is below the
    //     absorber floor and is not picked (likely a button/label).
    #[test]
    fn absorber_ignores_too_small_element() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        let mut root = make_element("View", Bounds::new(0, 0, 1080, 2400));
        // 100x100 = 10k area, far below 20% of 2.59M.
        root.children
            .push(make_element("button", Bounds::new(450, 1150, 100, 100)));
        assert!(
            find_absorbing_bounds(&root, 500, 1200, &vp).is_none(),
            "sub-threshold element SHALL NOT be picked as absorber"
        );
    }

    // 14. No element under the point yields None.
    #[test]
    fn absorber_none_when_point_outside_all() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        let mut root = make_element("View", Bounds::new(0, 0, 1080, 2400));
        root.children
            .push(make_element("div", Bounds::new(40, 800, 1000, 1000)));
        // Point (10, 10) is in the root wrapper only (excluded), not the div.
        assert!(find_absorbing_bounds(&root, 10, 10, &vp).is_none());
    }

    // ── pick_outside_absorber — Up / Left / Right ──────────────────

    // 15. Up scroll with a full-width absorber in the top half falls back
    //     to the strip BELOW the absorber (finger needs room below).
    #[test]
    fn pick_outside_absorber_up_falls_back_below() {
        let safe_vp = Viewport {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        };
        // Full width, top half — no side room.
        let absorber = golem_element::Bounds::new(0, 0, 1080, 1200);
        let p =
            pick_outside_absorber(absorber, Direction::Up, &safe_vp).expect("below strip exists");
        assert!(
            p.1 > 1200,
            "Up SHALL fall back to a start below the absorber, got y={}",
            p.1
        );
    }

    // 16. Left/Right scrolls prefer an above/below strip when the absorber
    //     leaves no vertical room for a same-axis side start.
    #[test]
    fn pick_outside_absorber_horizontal_prefers_above() {
        let safe_vp = Viewport {
            x: 0,
            y: 0,
            width: 2400,
            height: 1080,
        };
        // Tall absorber spanning the full height's middle band but leaving
        // an above strip: y=300..1080 leaves 300px above.
        let absorber = golem_element::Bounds::new(600, 300, 1200, 780);
        let p =
            pick_outside_absorber(absorber, Direction::Left, &safe_vp).expect("above strip exists");
        assert!(
            p.1 < 300,
            "horizontal scroll SHALL prefer the above strip, got y={}",
            p.1
        );
    }

    // 17. Right scroll with a full-height absorber on the right side falls
    //     back to the strip to its LEFT.
    #[test]
    fn pick_outside_absorber_right_falls_back_left() {
        let safe_vp = Viewport {
            x: 0,
            y: 0,
            width: 2400,
            height: 1080,
        };
        // Full height so no above/below room; occupies right portion,
        // leaving a left strip.
        let absorber = golem_element::Bounds::new(1200, 0, 1200, 1080);
        let p =
            pick_outside_absorber(absorber, Direction::Right, &safe_vp).expect("left strip exists");
        assert!(
            p.0 < 1200,
            "Right SHALL fall back to a left-side start, got x={}",
            p.0
        );
    }

    // ── horizon_fingerprint — empty edges ──────────────────────────

    // 18. A page with content only in the dead-center (outside both the
    //     top and bottom strips) yields an empty horizon fingerprint, so
    //     two such pages with differing center content compare equal.
    #[test]
    fn horizon_fingerprint_ignores_center_only_content() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 375,
            height: 812,
        };
        let mut p1 = make_element("View", default_bounds());
        // Center band only: strip height = 812/8 ~= 101; center at ~400.
        p1.children.push(make_element_with_text(
            "Mid",
            "Alpha",
            Bounds::new(0, 350, 375, 50),
        ));
        let mut p2 = make_element("View", default_bounds());
        p2.children.push(make_element_with_text(
            "Mid",
            "Omega",
            Bounds::new(0, 350, 375, 50),
        ));
        // The root itself spans the full viewport, so it appears in both;
        // center children differ but sit outside both strips.
        assert_eq!(
            horizon_fingerprint(&p1, &vp),
            horizon_fingerprint(&p2, &vp),
            "center-only differences SHALL NOT affect the horizon fingerprint"
        );
    }

    // ── container_swipe_start ──────────────────────────────────────

    // 19. A fully-visible container starts the finger near the trailing
    //     edge on the swipe axis (70% for Down, 30% for Up) at the
    //     container's horizontal center.
    #[test]
    fn container_swipe_start_vertical_geometry() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 400,
            height: 1000,
        };
        // Container occupies y=200..600 (visible height 400), x=50..350.
        let cb = Bounds::new(50, 200, 300, 400);
        // 1. Down starts at 70% of the visible height from its top edge.
        let down = container_swipe_start(&cb, &vp, Direction::Down);
        assert_eq!(
            down,
            (200, 200 + 400 * 70 / 100),
            "Down SHALL start at center x, 70% down the container"
        );
        // 2. Up starts at 30% from the top so the finger has room to move down.
        let up = container_swipe_start(&cb, &vp, Direction::Up);
        assert_eq!(
            up,
            (200, 200 + 400 * 30 / 100),
            "Up SHALL start at center x, 30% down the container"
        );
    }

    // 20. Horizontal scrolls start near the trailing horizontal edge
    //     (30% for Left, 70% for Right) at the container's vertical center.
    #[test]
    fn container_swipe_start_horizontal_geometry() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 400,
            height: 1000,
        };
        let cb = Bounds::new(50, 200, 300, 400);
        let cy = (200 + 600) / 2;
        let left = container_swipe_start(&cb, &vp, Direction::Left);
        assert_eq!(
            left,
            (50 + 300 * 30 / 100, cy),
            "Left SHALL start at 30% across, center y"
        );
        let right = container_swipe_start(&cb, &vp, Direction::Right);
        assert_eq!(
            right,
            (50 + 300 * 70 / 100, cy),
            "Right SHALL start at 70% across, center y"
        );
    }

    // 21. A container extending beyond the viewport is clipped to the
    //     visible intersection before the geometry is computed.
    #[test]
    fn container_swipe_start_clips_to_visible() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 400,
            height: 1000,
        };
        // Container starts above the top edge (y=-300) and runs past the
        // bottom — visible band is y=0..1000.
        let cb = Bounds::new(0, -300, 400, 2000);
        let down = container_swipe_start(&cb, &vp, Direction::Down);
        // vis_top=0, vis_bot=1000 → 70% of 1000 = 700.
        assert_eq!(
            down.1, 700,
            "start SHALL use the clipped visible band, not raw bounds"
        );
        assert!(down.1 < vp.height, "start y SHALL stay within the viewport");
    }

    #[test]
    fn container_swipe_stays_out_of_bottom_gesture_inset() {
        // Pixel 8 Pro shape: 2992px screen, 72px gesture-nav inset, so the
        // safe band ends at y=2920. A carousel peeks in at y=2859..3042.
        let screen = Viewport::new(1344, 2992);
        let safe_vp = make_safe_viewport(&screen, &meta_with(151, 72, 0, vec![]));
        let cb = Bounds::new(135, 2859, 1074, 183);
        for direction in [Direction::Left, Direction::Right] {
            let start = container_swipe_start(&cb, &safe_vp, direction);
            let (fx, fy, tx, ty) = container_swipe_coords(&cb, &safe_vp, direction, start);
            for y in [fy, ty] {
                assert!(
                    (cb.y..safe_vp.y + safe_vp.height).contains(&y),
                    "{direction:?} swipe y={y} SHALL be on the container and above the inset"
                );
            }
            assert_ne!(fx, tx, "{direction:?} swipe SHALL move horizontally");
        }
    }

    // ── container_swipe_coords ─────────────────────────────────────

    // 22. A Down container swipe keeps x fixed and moves the finger up by
    //     80% of the visible container height; both points clamp 5px
    //     inside the visible band.
    #[test]
    fn container_swipe_coords_down_moves_up_and_clamps() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 400,
            height: 1000,
        };
        let cb = Bounds::new(0, 100, 400, 400); // visible y=100..500
        let start = container_swipe_start(&cb, &vp, Direction::Down);
        let (fx, fy, tx, ty) = container_swipe_coords(&cb, &vp, Direction::Down, start);
        assert_eq!(fx, tx, "x SHALL stay fixed on a vertical container swipe");
        assert!(ty < fy, "Down (finger up) SHALL produce a smaller end y");
        // Every coordinate SHALL be clamped 5px inside the visible band.
        for (label, v) in [("fy", fy), ("ty", ty)] {
            assert!(
                (105..=495).contains(&v),
                "{label}={v} SHALL clamp 5px inside the visible container"
            );
        }
    }

    // 23. Left/Right container swipes move along x by 50% of the visible
    //     width (the moderate snap-carousel stride) with y fixed.
    #[test]
    fn container_swipe_coords_horizontal_half_stride() {
        let vp = Viewport {
            x: 0,
            y: 0,
            width: 1000,
            height: 600,
        };
        let cb = Bounds::new(0, 0, 1000, 600);
        // Left: finger moves right (end x larger), y fixed.
        let lstart = container_swipe_start(&cb, &vp, Direction::Left);
        let (lfx, lfy, ltx, lty) = container_swipe_coords(&cb, &vp, Direction::Left, lstart);
        assert!(
            ltx > lfx,
            "Left (finger right) SHALL produce a larger end x"
        );
        assert_eq!(lfy, lty, "Left SHALL keep y fixed");
        // Right: finger moves left (end x smaller).
        let rstart = container_swipe_start(&cb, &vp, Direction::Right);
        let (rfx, _, rtx, _) = container_swipe_coords(&cb, &vp, Direction::Right, rstart);
        assert!(
            rtx < rfx,
            "Right (finger left) SHALL produce a smaller end x"
        );
    }

    // ── visibility_percentage / best-effort ─────────────────────────

    #[test]
    fn visible_fraction_full_partial_none() {
        let vp = Viewport::new(375, 812);
        assert_eq!(
            visible_fraction(&Bounds::new(50, 100, 200, 40), &vp),
            1.0,
            "wholly-inside SHALL be 1.0"
        );
        // Half below the fold: y=792..832, viewport bottom 812 → 20 of 40 rows.
        assert!(
            (visible_fraction(&Bounds::new(50, 792, 200, 40), &vp) - 0.5).abs() < 1e-9,
            "half-clipped SHALL be 0.5"
        );
        assert_eq!(
            visible_fraction(&Bounds::new(0, 900, 100, 40), &vp),
            0.0,
            "wholly-offscreen SHALL be 0.0"
        );
    }

    #[test]
    fn visible_fraction_caps_below_one_for_oversized_element() {
        let vp = Viewport::new(375, 812);
        // Element twice the viewport height can never exceed ~0.5 visible.
        let f = visible_fraction(&Bounds::new(0, 0, 375, 1624), &vp);
        assert!(
            f <= 0.5 + 1e-9 && f > 0.4,
            "oversized element caps below 1.0; got {f}"
        );
    }

    #[test]
    fn target_fraction_from_maps_and_clamps() {
        // Page scroll (not in a container): unset → full-visibility default.
        assert_eq!(
            target_fraction_from(None, false),
            1.0,
            "page default SHALL be full visibility"
        );
        // Container scroll: unset → first-sighting (historical) default.
        assert_eq!(
            target_fraction_from(None, true),
            0.0,
            "container default SHALL be first-sighting"
        );
        // An explicit value wins regardless of scroll kind.
        assert!((target_fraction_from(Some(40), true) - 0.4).abs() < 1e-9);
        assert!((target_fraction_from(Some(40), false) - 0.4).abs() < 1e-9);
        assert_eq!(
            target_fraction_from(Some(0), false),
            0.0,
            "0 SHALL accept any sighting"
        );
        assert_eq!(
            target_fraction_from(Some(200), false),
            1.0,
            ">100 SHALL clamp to 1.0"
        );
    }

    /// A root holding one text element at `bounds`, sized like a phone.
    fn root_with_target(text: &str, bounds: Bounds) -> Element {
        let mut root = make_element("root", default_bounds());
        root.children = vec![make_element_with_text("StaticText", text, bounds)];
        root
    }

    // Fully-visible-on-arrival target returns immediately under the smart
    // default (1.0) — no swipe. This is the "common case unchanged" guarantee.
    #[tokio::test]
    async fn default_returns_immediately_when_fully_visible() {
        let driver = SequenceMockDriver::new(vec![root_with_target(
            "Dark Mode",
            Bounds::new(40, 100, 200, 40),
        )]);
        let result = scroll_to_element(
            &sel_with_text("Dark Mode"),
            &driver,
            Direction::Down,
            None,
            None,
            None,
            1.0,
        )
        .await
        .expect("fully-visible target SHALL be found");
        assert_eq!(result.element.text.as_deref(), Some("Dark Mode"));
        assert!(
            !driver.get_calls().iter().any(|(m, _)| m == "swipe_coords"),
            "a fully-visible target SHALL NOT trigger any swipe"
        );
    }

    // A target that stays only partially visible however much we scroll is a
    // best-effort success, NOT an EF408 — the crux of #18/#19: unreachable
    // full-visibility is not a failure once the target has been seen.
    #[tokio::test]
    async fn best_effort_returns_partial_sighting_instead_of_failing() {
        // Target permanently clipped at the bottom edge (frac ~0.3), same tree
        // every fetch → no scroll can improve it.
        let tree = root_with_target("Dark Mode", Bounds::new(40, 784, 200, 100));
        let driver = SequenceMockDriver::new(vec![tree.clone(), tree.clone(), tree.clone(), tree]);
        let result = scroll_to_element(
            &sel_with_text("Dark Mode"),
            &driver,
            Direction::Down,
            None,
            None,
            None,
            1.0,
        )
        .await
        .expect("partial target SHALL be returned best-effort, not error");
        assert_eq!(result.element.text.as_deref(), Some("Dark Mode"));
    }

    // target_fraction 0.0 preserves the historical "first sighting wins"
    // behaviour used for internal container scrolls.
    #[tokio::test]
    async fn zero_target_accepts_first_partial_sighting() {
        let tree = root_with_target("Row", Bounds::new(40, 784, 200, 100));
        let driver = SequenceMockDriver::new(vec![tree]);
        let result = scroll_to_element(
            &sel_with_text("Row"),
            &driver,
            Direction::Down,
            None,
            None,
            None,
            0.0,
        )
        .await
        .expect("target 0.0 SHALL accept the first sighting");
        assert_eq!(result.element.text.as_deref(), Some("Row"));
        assert!(
            !driver.get_calls().iter().any(|(m, _)| m == "swipe_coords"),
            "target 0.0 SHALL return without swiping"
        );
    }
}
