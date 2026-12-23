use std::time::Duration;

use anyhow::Result;
use golem_driver::PlatformDriver;
use golem_element::Element;
use tokio::time::Instant;

use super::bounded::get_hierarchy_bounded;

/// Maximum time to wait for the UI hierarchy to stabilize (1.5 seconds).
const SETTLE_TIMEOUT: Duration = Duration::from_millis(1500);

/// Interval between settle comparison checks (250ms).
const SETTLE_INTERVAL: Duration = Duration::from_millis(250);

/// Extended settle budget, used for the one settle immediately after a
/// `/type`/`/backspace` whose mutation the companion couldn't confirm
/// (slow IME). Gives the field up to 3s to update without burning extra
/// a11y calls on the happy path. See `ExecutionContext::extend_next_settle`.
const SETTLE_TIMEOUT_EXTENDED: Duration = Duration::from_millis(3000);

/// Poll interval paired with [`SETTLE_TIMEOUT_EXTENDED`] (500ms).
const SETTLE_INTERVAL_EXTENDED: Duration = Duration::from_millis(500);

/// Build a bounds-only fingerprint of the hierarchy for settle detection.
///
/// Ignores text and accessibility_label so that cursor blinks, live counters,
/// and other content changes don't prevent settling. Only structural and
/// spatial changes (animations, scroll momentum, layout shifts) count.
pub(crate) fn bounds_fingerprint(element: &Element) -> String {
    let mut buf = String::with_capacity(256);
    build_bounds_fingerprint(element, &mut buf);
    buf
}

fn build_bounds_fingerprint(element: &Element, buf: &mut String) {
    buf.push_str(&element.element_type);
    let b = &element.bounds;
    buf.push_str(&format!("@{},{},{}x{}", b.x, b.y, b.width, b.height));
    buf.push('[');
    for child in &element.children {
        build_bounds_fingerprint(child, buf);
        buf.push(',');
    }
    buf.push(']');
}

/// Wait for the UI hierarchy to stabilize before acting on it.
///
/// Compares consecutive hierarchy snapshots using a bounds-only fingerprint.
/// Returns the settled hierarchy when two consecutive snapshots match, or
/// the latest snapshot if the settle timeout is exceeded (never fails).
///
/// When the UI is already stable, this completes in a single extra hierarchy
/// fetch (~250ms). During animations it waits up to `SETTLE_TIMEOUT` (1.5s).
/// Maximum time to wait for WebView enrichment after settle.
/// Only applies when the tree contains a web_view with no children,
/// indicating WebKit Inspector hasn't connected yet.
///
/// Tighter than the inspector handshake budget (15s+30s) on purpose:
/// if enrichment hasn't arrived in 2.5s of post-action settle, the
/// previous action's effects are already observable in the
/// XCUITest accessibility tree — waiting longer just burns the
/// step's budget without adding information. The wedge case (handshake
/// genuinely never completes) shouldn't hold up every step's settle
/// for 10s.
const ENRICHMENT_TIMEOUT: Duration = Duration::from_millis(2500);

/// Check if the tree contains a web_view element with no children
/// (unenriched — WebKit Inspector hasn't connected yet).
pub(crate) fn has_empty_webview(element: &Element) -> bool {
    if element.element_type == "web_view" && element.children.is_empty() {
        return true;
    }
    element.children.iter().any(has_empty_webview)
}

/// What a settle ended with.
pub(crate) struct Settled {
    pub root: Element,
    pub meta: golem_driver::common::HierarchyMeta,
    pub stats: golem_events::TreeStats,
    /// Whether the last two trees matched. False when the budget ran out
    /// while the UI still moved, or before a second tree was read.
    pub stable: bool,
}

/// Wait for the UI hierarchy to stabilize using the normal budget.
pub(crate) async fn wait_for_settle(driver: &dyn PlatformDriver) -> Result<Settled> {
    wait_for_settle_with(driver, SETTLE_TIMEOUT, SETTLE_INTERVAL).await
}

/// Extended-budget settle for the one step following an un-verified
/// `/type`/`/backspace` mutation (see `ExecutionContext::extend_next_settle`).
pub(crate) async fn wait_for_settle_extended(driver: &dyn PlatformDriver) -> Result<Settled> {
    wait_for_settle_with(driver, SETTLE_TIMEOUT_EXTENDED, SETTLE_INTERVAL_EXTENDED).await
}

async fn wait_for_settle_with(
    driver: &dyn PlatformDriver,
    settle_timeout: Duration,
    settle_interval: Duration,
) -> Result<Settled> {
    let deadline = Instant::now() + settle_timeout;
    let mut stats = golem_events::TreeStats::default();

    let (root, meta) = get_hierarchy_bounded(driver).await?;
    stats.record(meta.node_count);
    crate::record_tree_fetch(meta.node_count);
    let mut prev_fp = bounds_fingerprint(&root);
    let mut prev_root = root;
    let mut prev_meta = meta;
    let mut stable = false;

    loop {
        if Instant::now() >= deadline {
            // Tree settled but check for unenriched WebView — keep polling
            // until enrichment arrives or enrichment timeout.
            if has_empty_webview(&prev_root) {
                let enrich_deadline = Instant::now() + ENRICHMENT_TIMEOUT;
                while Instant::now() < enrich_deadline {
                    tokio::time::sleep(settle_interval).await;
                    let (root, meta) = match get_hierarchy_bounded(driver).await {
                        Ok(r) => r,
                        // A dead companion won't answer a re-poll — surface the
                        // death so it can't hide as an EF408 timeout up the call
                        // stack (and so commit-aware recovery can fire).
                        Err(e) if crate::recovery::is_companion_death_err(&e) => return Err(e),
                        Err(_) => break,
                    };
                    stats.record(meta.node_count);
                    crate::record_tree_fetch(meta.node_count);
                    if !has_empty_webview(&root) {
                        // Enrichment arrived — re-settle with enriched tree
                        prev_fp = bounds_fingerprint(&root);
                        prev_root = root;
                        prev_meta = meta;
                        // Quick settle check on enriched tree
                        tokio::time::sleep(settle_interval).await;
                        if let Ok((r2, m2)) = get_hierarchy_bounded(driver).await {
                            stats.record(m2.node_count);
                            crate::record_tree_fetch(m2.node_count);
                            return Ok(Settled {
                                stable: bounds_fingerprint(&r2) == prev_fp,
                                root: r2,
                                meta: m2,
                                stats,
                            });
                        }
                        return Ok(Settled {
                            root: prev_root,
                            meta: prev_meta,
                            stats,
                            stable: false,
                        });
                    }
                }
            }
            return Ok(Settled {
                root: prev_root,
                meta: prev_meta,
                stats,
                stable,
            });
        }

        tokio::time::sleep(settle_interval).await;

        let (root, meta) = match get_hierarchy_bounded(driver).await {
            Ok(r) => r,
            // A dead companion won't answer a re-poll — surface the death rather
            // than returning the last (stale) tree as "settled", so it can't hide
            // as an EF408 timeout and recovery can fire.
            Err(e) if crate::recovery::is_companion_death_err(&e) => return Err(e),
            Err(_) => {
                return Ok(Settled {
                    root: prev_root,
                    meta: prev_meta,
                    stats,
                    stable: false,
                })
            }
        };
        stats.record(meta.node_count);
        crate::record_tree_fetch(meta.node_count);
        let fp = bounds_fingerprint(&root);

        stable = fp == prev_fp;
        if stable {
            // Settled — but if web_view is empty, keep polling for enrichment
            if has_empty_webview(&root) {
                prev_root = root;
                prev_meta = meta;
                prev_fp = fp;
                continue; // don't return yet, wait for enrichment
            }
            return Ok(Settled {
                root,
                meta,
                stats,
                stable,
            });
        }

        prev_fp = fp;
        prev_root = root;
        prev_meta = meta;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_driver::MockPlatformDriver;
    use golem_element::Bounds;

    fn button_at(y: i32) -> Element {
        serde_json::from_value(serde_json::json!({
            "element_type": "button",
            "text": "Submit",
            "enabled": true,
            "bounds": Bounds::new(10, y, 100, 40),
        }))
        .expect("element")
    }

    #[tokio::test(start_paused = true)]
    async fn a_still_screen_settles_as_stable() {
        let driver = MockPlatformDriver::new(button_at(100));
        let settled = wait_for_settle(&driver).await.expect("settle");
        assert!(settled.stable);
        assert_eq!(settled.stats.fetches, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_screen_that_keeps_moving_settles_as_not_stable() {
        let driver = MockPlatformDriver::new(button_at(0));
        for y in 1..50 {
            driver.push_hierarchy(button_at(y * 10));
        }
        let settled = wait_for_settle(&driver).await.expect("settle");
        assert!(!settled.stable, "no two trees matched");
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_matching_read_is_still_stable() {
        let driver = MockPlatformDriver::new(button_at(100));
        driver.set_hierarchy_delay(Duration::from_millis(1200));
        let settled = wait_for_settle(&driver).await.expect("settle");
        assert!(
            settled.stable,
            "two matching trees SHALL count as stable however long the reads took"
        );
    }
}
