use anyhow::Result;
use golem_driver::PlatformDriver;
use golem_element::glob::glob_match;
use golem_parser::Step;

use crate::context::ExecutionContext;
use crate::resolution::{poll_for_absence, resolve_element};

/// Assert that an element matching the step's selectors exists in the hierarchy.
pub(crate) async fn handle_assert_visible(
    step: &Step,
    driver: &dyn PlatformDriver,
    ctx: &ExecutionContext<'_>,
) -> Result<()> {
    resolve_element(step, driver, Some(ctx)).await?;
    Ok(())
}

/// Assert that NO element matches the step's selectors.
///
/// Polls the hierarchy until the element disappears or timeout (default 10s).
/// Passes immediately if the element is already absent.
pub(crate) async fn handle_assert_not_visible(
    step: &Step,
    driver: &dyn PlatformDriver,
) -> Result<()> {
    poll_for_absence(step, driver).await
}

/// Whether an alert shows whose text matches `pattern` (any alert when
/// `None`), as `assert_alert` matches it.
pub(crate) fn alert_matches(root: &golem_element::Element, pattern: Option<&str>) -> bool {
    golem_driver::common::find_alert(root)
        .is_some_and(|alert| pattern.is_none_or(|p| text_matches(&alert, p)))
}

/// An `assert_no_alert` failure: `alert` still shows after `timeout_ms`.
pub(crate) fn alert_still_shows(timeout_ms: u64, alert: &golem_element::Element) -> anyhow::Error {
    golem_events::coded(
        golem_events::FailureCode::FlowUnexpectedlyPresent,
        anyhow::anyhow!(
            "an alert still shows after {:.1}s: {:?}",
            timeout_ms as f64 / 1000.0,
            golem_driver::common::alert_texts(alert)
        ),
    )
}

/// Whether the alert's title or message matches `pattern`, compared as
/// alert labels are: ignoring case and the typographic apostrophe, since an
/// OS prompt's wording and capitals vary by OS version.
fn text_matches(alert: &golem_element::Element, pattern: &str) -> bool {
    let pattern = super::alert_buttons::normalize(pattern);
    let texts = golem_driver::common::alert_texts(alert);
    if texts.is_empty() {
        return glob_match(&pattern, "");
    }
    texts
        .iter()
        .any(|t| glob_match(&pattern, &super::alert_buttons::normalize(t)))
}

/// Assert that no alert shows (or none whose text matches `on_text`).
/// Polls until it goes, as `assert_not_visible` does, up to the step's
/// `timeout` (default 10s).
pub(crate) async fn handle_assert_no_alert(step: &Step, driver: &dyn PlatformDriver) -> Result<()> {
    let timeout_ms = step.timeout.unwrap_or(10_000);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    loop {
        let (root, _meta) = crate::resolution::get_hierarchy_bounded(driver).await?;
        let Some(alert) = golem_driver::common::find_alert(&root)
            .filter(|_| alert_matches(&root, step.on_text.as_deref()))
        else {
            return Ok(());
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(alert_still_shows(timeout_ms, &alert));
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

pub(crate) async fn handle_assert_alert(
    step: &Step,
    driver: &dyn PlatformDriver,
    ctx: Option<&ExecutionContext<'_>>,
) -> Result<()> {
    // Poll for the alert until the surrounding step timeout fires.
    // A one-shot `get_hierarchy()` raced the dialog open animation
    // on busy emulators — `tap "Show Alert"` returned but the
    // accessibility tree hadn't yet reflected the new alert window,
    // so this assertion failed despite the step having seconds of
    // budget left.
    loop {
        let (root, _meta) = driver.get_hierarchy().await?;
        if let Some(alert) = golem_driver::common::find_alert(&root) {
            if let Some(ref expected_pattern) = step.on_text {
                if !text_matches(&alert, expected_pattern) {
                    crate::fail_code!(
                        golem_events::FailureCode::FlowAssertionMismatch,
                        "assert_alert failed: no text of the alert matches {:?}; it shows {:?}",
                        expected_pattern,
                        golem_driver::common::alert_texts(&alert),
                    );
                }
            }
            if let Some(ctx) = ctx {
                let texts = golem_driver::common::alert_texts(&alert);
                ctx.substep(golem_events::SubstepEvent::AlertFound {
                    text: (!texts.is_empty()).then(|| texts.join(" / ")),
                });
            }
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::test_helpers::*;
    use crate::context::test_ctx;
    use golem_driver::MockPlatformDriver;
    use golem_element::Bounds;
    use std::path::Path;

    // ── assert_visible succeeds when element exists ─────────────────

    #[tokio::test]
    async fn assert_visible_succeeds_when_element_exists() {
        let root = root_with_button("Welcome");
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("assert_visible");
        step.on_text = Some("Welcome".to_string());

        let ctx = test_ctx(Path::new("."));
        handle_assert_visible(&step, &driver, &ctx)
            .await
            .expect("assert_visible should succeed when element exists");
    }

    // ── assert_visible fails when element not found ─────────────────

    #[tokio::test]
    async fn assert_visible_fails_when_element_not_found() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("assert_visible");
        step.on_text = Some("Nonexistent".to_string());
        // Tight test-only timeout: assert_visible polls until the
        // element appears or the deadline; we want fast failure.
        step.timeout = Some(50);

        let ctx = test_ctx(Path::new("."));
        let result = handle_assert_visible(&step, &driver, &ctx).await;
        assert!(result.is_err());
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("No element found"),
            "error should mention no element found, got: {err_msg}"
        );
    }

    // ── assert_not_visible succeeds when element not found ──────────

    #[tokio::test]
    async fn assert_not_visible_succeeds_when_element_not_found() {
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("assert_not_visible");
        step.on_text = Some("Error*".to_string());

        handle_assert_not_visible(&step, &driver)
            .await
            .expect("assert_not_visible should succeed when element absent");
    }

    // ── assert_not_visible fails when element exists ────────────────

    #[tokio::test]
    async fn assert_not_visible_fails_when_element_exists() {
        let root = root_with_button("Error occurred");
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("assert_not_visible");
        step.on_text = Some("Error*".to_string());
        // Tight test-only timeout: assert_not_visible polls until the
        // element disappears or the deadline; with the element fixed in
        // place we just want fast failure.
        step.timeout = Some(50);

        let result = handle_assert_not_visible(&step, &driver).await;
        assert!(result.is_err());
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("Expected no element"),
            "error should mention unexpected element, got: {err_msg}"
        );
    }

    // ── assert_visible with text selector matches element text ────────

    #[tokio::test]
    async fn assert_visible_with_text_matches_element() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        root.children.push(make_element_with_text(
            "Label",
            "$42.00",
            Bounds::new(50, 100, 200, 30),
        ));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("assert_visible");
        step.on_text = Some("$42.00".to_string());

        let ctx = test_ctx(Path::new("."));
        handle_assert_visible(&step, &driver, &ctx)
            .await
            .expect("assert_visible SHALL succeed when text matches");
    }

    // ── assert_visible with text selector fails on mismatch ─────────

    #[tokio::test]
    async fn assert_visible_with_text_fails_on_mismatch() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        root.children.push(make_element_with_text(
            "Label",
            "$99.99",
            Bounds::new(50, 100, 200, 30),
        ));
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("assert_visible");
        step.on_text = Some("$42.00".to_string());
        // Tight test-only timeout: assert polls until match or deadline.
        step.timeout = Some(50);

        let ctx = test_ctx(Path::new("."));
        let result = handle_assert_visible(&step, &driver, &ctx).await;
        assert!(
            result.is_err(),
            "assert_visible SHALL fail when text does not match"
        );
    }

    // ── assert_visible with enabled selector ─────────────────────────

    #[tokio::test]
    async fn assert_visible_with_enabled_succeeds() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let mut btn = make_element_with_text("Button", "Submit", Bounds::new(50, 200, 100, 44));
        btn.enabled = true;
        root.children.push(btn);
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("assert_visible");
        step.on_text = Some("Submit".to_string());
        step.on_enabled = Some(true);

        let ctx = test_ctx(Path::new("."));
        handle_assert_visible(&step, &driver, &ctx)
            .await
            .expect("assert_visible SHALL succeed when element is enabled");
    }

    // ── assert_visible with enabled selector fails when disabled ─────

    #[tokio::test]
    async fn assert_visible_with_enabled_fails_when_disabled() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let mut btn = make_element_with_text("Button", "Submit", Bounds::new(50, 200, 100, 44));
        btn.enabled = false;
        root.children.push(btn);
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("assert_visible");
        step.on_text = Some("Submit".to_string());
        step.on_enabled = Some(true);
        // Tight test-only timeout: assert polls for the enabled state
        // until the deadline; we want fast failure.
        step.timeout = Some(50);

        let ctx = test_ctx(Path::new("."));
        let result = handle_assert_visible(&step, &driver, &ctx).await;
        assert!(
            result.is_err(),
            "assert_visible SHALL fail when element is disabled"
        );
    }

    // ── assert_alert tests ────────────────────────────────────────────

    fn root_with_alert() -> golem_element::Element {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        root.children.push(make_element_with_text(
            "Alert",
            "Delete this item?",
            Bounds::new(50, 200, 275, 150),
        ));
        root
    }

    #[tokio::test(start_paused = true)]
    async fn assert_no_alert_passes_without_one_and_when_it_goes() {
        let driver = MockPlatformDriver::new(make_element("View", Bounds::new(0, 0, 375, 812)));
        handle_assert_no_alert(&make_step("assert_no_alert"), &driver)
            .await
            .expect("no alert");
        driver.push_hierarchy(root_with_alert());
        driver.push_hierarchy(root_with_alert());
        handle_assert_no_alert(&make_step("assert_no_alert"), &driver)
            .await
            .expect("SHALL wait for the alert to go");
    }

    #[tokio::test(start_paused = true)]
    async fn assert_no_alert_fails_while_one_shows_and_on_text_narrows_it() {
        let driver = MockPlatformDriver::new(root_with_alert());
        let mut step = make_step("assert_no_alert");
        step.timeout = Some(1_000);
        let err = handle_assert_no_alert(&step, &driver)
            .await
            .expect_err("the alert stays");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(golem_events::FailureCode::FlowUnexpectedlyPresent)
        );
        assert!(err.to_string().contains("Delete this item?"), "{err}");
        step.on_text = Some("Error*".into());
        handle_assert_no_alert(&step, &driver)
            .await
            .expect("an alert that does not match on_text SHALL not fail it");
    }

    #[tokio::test]
    async fn assert_alert_succeeds_when_alert_present() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let alert =
            make_element_with_text("Alert", "Delete this item?", Bounds::new(50, 200, 275, 150));
        root.children.push(alert);
        let driver = MockPlatformDriver::new(root);

        let step = make_step("assert_alert");

        handle_assert_alert(&step, &driver, None)
            .await
            .expect("assert_alert SHALL succeed when any alert is displayed");
    }

    #[tokio::test]
    async fn assert_alert_records_the_alert_it_found() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        root.children.push(make_element_with_text(
            "Alert",
            "Delete this item?",
            Bounds::new(50, 200, 275, 150),
        ));
        let driver = MockPlatformDriver::new(root);
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut harness = crate::context::TestHarness::new(tmp.path(), &[]);
        {
            let ctx = harness.ctx();
            handle_assert_alert(&make_step("assert_alert"), &driver, Some(&ctx))
                .await
                .expect("assert_alert SHALL succeed");
        }
        let found: Vec<_> = std::iter::from_fn(|| harness.try_recv())
            .filter_map(|e| match e.kind {
                golem_events::EventKind::Substep(golem_events::SubstepEvent::AlertFound {
                    text,
                }) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(found, [Some("Delete this item?".to_string())]);
    }

    #[tokio::test]
    async fn assert_alert_with_matching_text_pattern() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let alert =
            make_element_with_text("Alert", "Delete this item?", Bounds::new(50, 200, 275, 150));
        root.children.push(alert);
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("assert_alert");
        step.on_text = Some("Delete*".to_string());

        handle_assert_alert(&step, &driver, None)
            .await
            .expect("assert_alert SHALL succeed when alert text matches glob pattern");
    }

    // iOS shows a title and a message as two texts in the alert (#495).
    #[tokio::test]
    async fn assert_alert_matches_the_title_or_the_message() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let mut alert = make_element("Alert", Bounds::new(50, 200, 275, 150));
        alert.children = vec![
            make_element_with_text(
                "StaticText",
                "Allow tracking?",
                Bounds::new(60, 210, 255, 20),
            ),
            make_element_with_text(
                "StaticText",
                "We don’t sell data for ads",
                Bounds::new(60, 240, 255, 20),
            ),
            make_element_with_text("Button", "Allow", Bounds::new(60, 300, 255, 40)),
        ];
        root.children.push(alert);
        let driver = MockPlatformDriver::new(root);
        for pattern in ["Allow tracking*", "*data for ads"] {
            let mut step = make_step("assert_alert");
            step.on_text = Some(pattern.to_string());
            handle_assert_alert(&step, &driver, None)
                .await
                .unwrap_or_else(|e| panic!("{pattern}: {e}"));
        }
        let mut step = make_step("assert_alert");
        step.on_text = Some("*TRACKING*".to_string());
        handle_assert_alert(&step, &driver, None)
            .await
            .expect("case SHALL NOT matter");
        let mut step = make_step("assert_alert");
        step.on_text = Some("*don't sell*".to_string());
        handle_assert_alert(&step, &driver, None)
            .await
            .expect("a straight apostrophe SHALL match iOS's curly one");
        let mut step = make_step("assert_alert");
        step.on_text = Some("Allow".to_string());
        let err = handle_assert_alert(&step, &driver, None)
            .await
            .expect_err("a button label SHALL NOT match");
        assert!(
            err.to_string()
                .ends_with(r#"it shows ["Allow tracking?", "We don’t sell data for ads"]"#),
            "{err}"
        );
    }

    #[tokio::test]
    async fn assert_alert_fails_with_mismatched_text_pattern() {
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let alert =
            make_element_with_text("Alert", "Delete this item?", Bounds::new(50, 200, 275, 150));
        root.children.push(alert);
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("assert_alert");
        step.on_text = Some("Save*".to_string());

        let result = handle_assert_alert(&step, &driver, None).await;
        assert!(
            result.is_err(),
            "assert_alert SHALL fail when text does not match"
        );
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("no text of the alert matches"),
            "error SHALL mention pattern mismatch, got: {err_msg}"
        );
    }

    // ── assert_alert: textless alert matches wildcard pattern ─────────

    #[tokio::test]
    async fn assert_alert_textless_alert_matches_wildcard() {
        // 1. An alert element with no text of its own and no descendant
        //    text leaves `alert.text == None`; the handler treats that as
        //    the empty string, which a `*` pattern SHALL still match.
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let alert = make_element("Alert", Bounds::new(50, 200, 275, 150));
        root.children.push(alert);
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("assert_alert");
        step.on_text = Some("*".to_string());

        handle_assert_alert(&step, &driver, None)
            .await
            .expect("assert_alert SHALL succeed when wildcard matches empty alert text");
    }

    // ── assert_alert: textless alert fails a literal pattern ──────────

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn assert_alert_textless_alert_fails_literal_pattern() {
        // 2. With the alert text resolving to the empty string, a literal
        //    pattern SHALL NOT match, producing the mismatch failure.
        let mut root = make_element("View", Bounds::new(0, 0, 375, 812));
        let alert = make_element("Alert", Bounds::new(50, 200, 275, 150));
        root.children.push(alert);
        let driver = MockPlatformDriver::new(root);

        let mut step = make_step("assert_alert");
        step.on_text = Some("Delete*".to_string());

        let result = handle_assert_alert(&step, &driver, None).await;
        assert!(
            result.is_err(),
            "assert_alert SHALL fail when empty text does not match literal"
        );
        let err_msg = format!("{}", result.expect_err("should be error"));
        assert!(
            err_msg.contains("no text of the alert matches"),
            "error SHALL mention pattern mismatch, got: {err_msg}"
        );
    }

    // ── assert_visible: element appears on a later poll ───────────────

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn assert_visible_succeeds_when_element_appears_on_later_poll() {
        // 1. The element is absent from the first hierarchy snapshot but
        //    present in the steady fallback. resolve_element polls every
        //    250ms, so the SECOND get_hierarchy() call (after the first
        //    miss) SHALL observe the element and the assertion passes.
        //    With paused time the inter-poll sleep advances instantly.
        let absent = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root_with_button("Welcome"));
        // First poll sees a tree without the button; the queue then
        // empties and subsequent polls fall back to the steady tree.
        driver.push_hierarchy(absent);

        let mut step = make_step("assert_visible");
        step.on_text = Some("Welcome".to_string());

        let ctx = test_ctx(Path::new("."));
        handle_assert_visible(&step, &driver, &ctx)
            .await
            .expect("assert_visible SHALL succeed once the element appears on a later poll");

        // Two get_hierarchy calls: the initial miss plus the resolving poll.
        let polls = driver
            .get_calls()
            .iter()
            .filter(|(method, _)| method == "get_hierarchy")
            .count();
        assert!(
            polls >= 2,
            "resolve_element SHALL re-poll after the first miss, got {polls} get_hierarchy calls",
        );
    }

    // ── assert_not_visible: element disappears on a later poll ────────

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn assert_not_visible_succeeds_when_element_disappears_on_later_poll() {
        // 2. The element is present in the first hierarchy snapshot but
        //    gone from the steady fallback. poll_for_absence keeps polling
        //    every 250ms, so the SECOND get_hierarchy() call SHALL observe
        //    the element gone and the assertion passes (no timeout error).
        let driver = MockPlatformDriver::new(make_element("View", Bounds::new(0, 0, 375, 812)));
        // First poll still sees the element; the queue then empties and the
        // steady (empty) tree shows it has disappeared.
        driver.push_hierarchy(root_with_button("Loading"));

        let mut step = make_step("assert_not_visible");
        step.on_text = Some("Loading".to_string());

        handle_assert_not_visible(&step, &driver)
            .await
            .expect("assert_not_visible SHALL succeed once the element disappears on a later poll");

        let polls = driver
            .get_calls()
            .iter()
            .filter(|(method, _)| method == "get_hierarchy")
            .count();
        assert!(
            polls >= 2,
            "poll_for_absence SHALL re-poll after the first hit, got {polls} get_hierarchy calls",
        );
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn assert_alert_times_out_when_no_alert_displayed() {
        // The action now polls for an alert until the surrounding
        // step timeout fires (no internal deadline). With no outer
        // timeout in the test, wrap the call in a short one — when
        // it fires we know the action was correctly looping rather
        // than bailing on the first miss.
        let root = make_element("View", Bounds::new(0, 0, 375, 812));
        let driver = MockPlatformDriver::new(root);
        let step = make_step("assert_alert");

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            handle_assert_alert(&step, &driver, None),
        )
        .await;
        assert!(
            result.is_err(),
            "assert_alert SHALL keep polling until cancelled — got {result:?}",
        );
    }
}
