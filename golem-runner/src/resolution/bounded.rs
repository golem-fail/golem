use std::time::Duration;

use golem_driver::PlatformDriver;
use golem_element::Element;

/// Per-call deadline for `driver.get_hierarchy()`. Normal fetches
/// return in 100-300ms; under sweep load with large hierarchies a
/// slow-tail fetch can reach 2-4s. A true wedge (e.g. UiAutomation
/// lost its accessibility handle after a focus-changing action)
/// hangs the .await indefinitely. The ceiling separates "slow but
/// recovering" from "wedged forever" — high enough to absorb slow
/// tails, low enough to fail fast on real wedges.
const HIERARCHY_FETCH_TIMEOUT: Duration = Duration::from_millis(6000);

/// How a tree read that ran past [`HIERARCHY_FETCH_TIMEOUT`] fails.
pub(crate) const READ_LIMIT: &str = "golem's tree read ran past its own limit";

/// How a read fails when the companion stayed busy after it: recovery need
/// not wait for the companion again.
pub(crate) const STAYED_BUSY: &str = "golem's companion stayed busy after a stalled read";

/// Whether `e` is a stall at a fixed limit, which no step timeout changes:
/// the companion's own watchdog, or golem's ceiling on one tree read.
pub(crate) fn is_fixed_limit_stall(e: &anyhow::Error) -> bool {
    golem_driver::common::is_companion_watchdog(e)
        || (golem_events::extract_code(e) == Some(golem_events::FailureCode::DeviceCompanionWedged)
            && format!("{e:#}").contains(READ_LIMIT))
}

/// How many times one tree read waits out a stall before
/// it fails: enough for a slow screen now and then, few enough that a screen
/// that always reads slowly still fails.
const READ_STALLS: u32 = 2;

/// Wrap `driver.get_hierarchy()` with a hard per-call timeout.
/// Returns the same shape as the underlying call; treats a timeout
/// as an error so callers fall through their `Err(_)` arms (which
/// already exist for transient network/companion failures).
///
/// A read stopped at a fixed limit is read again once the companion is
/// free: a read changes nothing, so it needs no step rerun. `READ_STALLS`
/// bounds the retries, and inside a step its timeout does too. A screen
/// slow to read is the usual cause.
pub async fn get_hierarchy_bounded(
    driver: &dyn PlatformDriver,
) -> anyhow::Result<(Element, golem_driver::common::HierarchyMeta)> {
    let mut stalls = 0;
    loop {
        let e = match read_once(driver).await {
            Err(e) if stalls < READ_STALLS && is_fixed_limit_stall(&e) => e,
            r => return r,
        };
        match driver.wait_until_free(crate::recovery::BUSY_WAIT).await {
            Some(true) => stalls += 1,
            Some(false) => {
                return Err(golem_events::coded(
                    golem_events::FailureCode::DeviceCompanionWedged,
                    anyhow::anyhow!("{STAYED_BUSY}: {e:#}"),
                ))
            }
            None => return Err(e),
        }
    }
}

async fn read_once(
    driver: &dyn PlatformDriver,
) -> anyhow::Result<(Element, golem_driver::common::HierarchyMeta)> {
    match tokio::time::timeout(HIERARCHY_FETCH_TIMEOUT, driver.get_hierarchy()).await {
        Ok(r) => r,
        Err(_) => crate::fail_code!(
            golem_events::FailureCode::DeviceCompanionWedged,
            "{READ_LIMIT}: no tree after {}ms",
            HIERARCHY_FETCH_TIMEOUT.as_millis()
        ),
    }
}

const SCREENSHOT_FETCH_TIMEOUT: Duration = Duration::from_millis(6000);
const SWIPE_TIMEOUT: Duration = Duration::from_millis(6000);

/// Scroll/auto_scroll swipe with dwell-before-lift to suppress fling
/// momentum. A regular `swipe` (finger down → move → lift) leaves the
/// velocity tracker with a non-zero release velocity, and Android adds
/// momentum scroll on top of the gesture — frequently overshooting the
/// target by 2-3× the swipe distance, so the resolver scrolls past the
/// element before the next hierarchy sample can see it in the viewport.
///
/// Implemented via the multi-touch gesture endpoint with a single-finger
/// 3-point path `(from, to, to)`: the interpolator splits the duration
/// evenly across the two segments, so the finger holds still at the
/// end for ~half the duration. The velocity tracker reads near-zero
/// at UP → no fling → page scrolls exactly the swipe distance.
pub(crate) async fn scroll_swipe_bounded(
    driver: &dyn PlatformDriver,
    fx: i32,
    fy: i32,
    tx: i32,
    ty: i32,
) -> anyhow::Result<()> {
    let finger = golem_driver::GestureFinger {
        points: vec![(fx, fy), (tx, ty), (tx, ty)],
        duration_ms: 600,
    };
    match tokio::time::timeout(SWIPE_TIMEOUT, driver.gesture(vec![finger])).await {
        Ok(r) => r,
        Err(_) => crate::fail_code!(
            golem_events::FailureCode::DeviceCompanionWedged,
            "scroll swipe timed out after {}ms (companion likely wedged)",
            SWIPE_TIMEOUT.as_millis()
        ),
    }
}

pub(crate) async fn screenshot_bounded(
    driver: &dyn PlatformDriver,
) -> anyhow::Result<golem_driver::ScreenshotResult> {
    match tokio::time::timeout(SCREENSHOT_FETCH_TIMEOUT, driver.screenshot()).await {
        Ok(r) => r,
        Err(_) => crate::fail_code!(
            golem_events::FailureCode::DeviceCompanionWedged,
            "screenshot timed out after {}ms (companion likely wedged)",
            SCREENSHOT_FETCH_TIMEOUT.as_millis()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_driver::MockPlatformDriver;
    use golem_element::Bounds;
    use golem_events::FailureCode;

    fn driver() -> MockPlatformDriver {
        MockPlatformDriver::new(crate::actions::test_helpers::make_element(
            "View",
            Bounds::new(0, 0, 375, 812),
        ))
    }

    fn reads(d: &MockPlatformDriver) -> usize {
        d.get_calls()
            .iter()
            .filter(|c| c.0 == "get_hierarchy")
            .count()
    }

    fn watchdog() -> String {
        format!(
            "{}: hierarchy timed out on main thread",
            golem_driver::common::COMPANION_WATCHDOG
        )
    }

    #[tokio::test]
    async fn a_read_the_companion_gave_up_on_is_read_again_once_it_is_free() {
        let d = driver();
        d.set_frees_up(Some(true));
        d.set_error_on_calls(
            "get_hierarchy",
            FailureCode::DeviceCompanionWedged,
            &watchdog(),
            &[1, 2],
        );
        get_hierarchy_bounded(&d)
            .await
            .expect("the third read SHALL pass");
        assert_eq!(reads(&d), 3);
    }

    #[tokio::test]
    async fn a_screen_that_always_reads_slowly_still_fails() {
        let d = driver();
        d.set_frees_up(Some(true));
        d.set_error_coded(
            "get_hierarchy",
            FailureCode::DeviceCompanionWedged,
            &watchdog(),
        );
        let err = get_hierarchy_bounded(&d).await.expect_err("SHALL fail");
        assert!(golem_driver::common::is_companion_watchdog(&err));
        assert_eq!(reads(&d), 1 + READ_STALLS as usize);
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_past_golems_own_limit_is_a_fixed_limit_stall() {
        let d = driver();
        d.set_hierarchy_delay(HIERARCHY_FETCH_TIMEOUT * 2);
        d.set_frees_up(Some(true));
        let err = get_hierarchy_bounded(&d).await.expect_err("always slow");
        assert!(is_fixed_limit_stall(&err), "{err:#}");
        assert_eq!(reads(&d), 1 + READ_STALLS as usize, "SHALL read again");
    }

    #[tokio::test]
    async fn a_companion_that_stays_busy_after_a_stall_says_so() {
        let d = driver();
        d.set_frees_up(Some(false));
        d.set_error_coded(
            "get_hierarchy",
            FailureCode::DeviceCompanionWedged,
            &watchdog(),
        );
        let err = get_hierarchy_bounded(&d).await.expect_err("busy");
        assert!(format!("{err:#}").contains(STAYED_BUSY), "{err:#}");
    }

    // A host-side timeout, or a companion that stays busy, goes to recovery
    // as before: only the companion can say it gave up on the call.
    #[tokio::test]
    async fn other_stalls_are_not_read_again() {
        let d = driver();
        d.set_frees_up(Some(true));
        d.set_error_on_calls(
            "get_hierarchy",
            FailureCode::DeviceCompanionWedged,
            "request timed out",
            &[1],
        );
        get_hierarchy_bounded(&d)
            .await
            .expect_err("host-side timeout");
        assert_eq!(reads(&d), 1);

        let d = driver();
        d.set_frees_up(Some(false));
        d.set_error_on_calls(
            "get_hierarchy",
            FailureCode::DeviceCompanionWedged,
            &watchdog(),
            &[1],
        );
        get_hierarchy_bounded(&d).await.expect_err("still busy");
        assert_eq!(reads(&d), 1);
    }
}
