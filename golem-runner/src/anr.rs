//! A hint on a failed Android step when the system reported an app as not
//! responding (ANR) during it. The dialog that follows an ANR covers the
//! app, so the step usually fails on a selector or a timeout that says
//! nothing about the cause.
//!
//! Only the failure's message changes: its code, and whether it failed,
//! stay as the visible tree decided.

use std::time::{Duration, SystemTime};

use golem_driver::PlatformDriver;
use golem_element::Element;

/// The longest the log read may add to a failure that already happened.
const LOG_READ_BUDGET: Duration = Duration::from_secs(3);

/// `error` with ANR hint lines added, when the device reported one since
/// `since` or the failure tree shows the dialog. `own_bundle` is the app
/// the step drives, so its ANR is told apart from another app's.
pub(crate) async fn with_anr_hint(
    error: anyhow::Error,
    driver: &dyn PlatformDriver,
    tree: Option<&Element>,
    since: SystemTime,
    own_bundle: Option<&str>,
) -> anyhow::Error {
    // Kept for every failure, a companion death included: an app that
    // isn't responding can stall the tree read too, and commit-aware
    // recovery reads only the code, which stays.
    let code = golem_events::extract_code(&error);
    let packages = tokio::time::timeout(LOG_READ_BUDGET, driver.anr_packages_since(since))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let dialog = tree.and_then(golem_driver::common::anr_dialog_title);
    let Some(hint) = anr_hint(&packages, dialog.as_deref(), own_bundle) else {
        return error;
    };
    let message = anyhow::anyhow!("{error:#}{hint}");
    match code {
        Some(code) => golem_events::coded(code, message),
        None => message,
    }
}

/// The `\nhint: …` lines for `packages` the log reported as not responding
/// and the ANR `dialog` title on screen, or `None` when there is neither.
fn anr_hint(packages: &[String], dialog: Option<&str>, own_bundle: Option<&str>) -> Option<String> {
    let mut out = String::new();
    let (own, others): (Vec<&String>, Vec<&String>) = packages
        .iter()
        .partition(|p| Some(p.as_str()) == own_bundle);
    if let Some(own) = own.first() {
        out.push_str(&format!(
            "\nhint: Android reported that {own} wasn't responding (ANR) during this step"
        ));
    }
    for other in others {
        out.push_str(&format!(
            "\nhint: Android reported that another app, {other}, wasn't responding (ANR) during this step"
        ));
    }
    if let Some(title) = dialog {
        out.push_str(&format!(
            "\nhint: the screen shows Android's \"{title}\" dialog, which covers the app"
        ));
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_driver::mock::MockPlatformDriver;
    use golem_events::FailureCode;

    fn element(text: Option<&str>, children: Vec<Element>) -> Element {
        Element {
            element_type: "View".to_string(),
            text: text.map(str::to_string),
            accessibility_label: None,
            accessibility_id: None,
            placeholder: None,
            enabled: true,
            checked: false,
            clickable: false,
            focused: false,
            bounds: golem_element::Bounds::new(0, 0, 100, 100),
            visible_bounds: None,
            hit_points: vec![],
            drawing_order: None,
            children,
        }
    }

    fn text(t: &str) -> Element {
        element(Some(t), Vec::new())
    }

    fn empty() -> Element {
        element(None, Vec::new())
    }

    fn dialog_tree() -> Element {
        element(
            None,
            vec![
                text("Test App isn't responding"),
                text("Close app"),
                text("Wait"),
            ],
        )
    }

    fn timeout() -> anyhow::Error {
        golem_events::coded(
            FailureCode::FlowStepTimeout,
            anyhow::anyhow!("Step timed out after 10000ms"),
        )
    }

    async fn hinted(driver: &MockPlatformDriver, tree: Option<&Element>) -> anyhow::Error {
        with_anr_hint(
            timeout(),
            driver,
            tree,
            SystemTime::now(),
            Some("com.example.app"),
        )
        .await
    }

    #[tokio::test]
    async fn the_app_s_own_anr_is_named_and_the_code_is_kept() {
        let driver = MockPlatformDriver::new(empty());
        driver.set_anr_packages(&["com.example.app"]);
        let e = hinted(&driver, None).await;
        assert_eq!(
            format!("{e:#}"),
            "Step timed out after 10000ms\n\
             hint: Android reported that com.example.app wasn't responding (ANR) during this step"
        );
        assert_eq!(
            golem_events::extract_code(&e),
            Some(FailureCode::FlowStepTimeout)
        );
    }

    #[tokio::test]
    async fn another_app_s_anr_is_named_as_that_app_s() {
        let driver = MockPlatformDriver::new(empty());
        driver.set_anr_packages(&["com.android.systemui"]);
        let e = hinted(&driver, None).await;
        assert!(
            format!("{e:#}").ends_with(
                "hint: Android reported that another app, com.android.systemui, \
                 wasn't responding (ANR) during this step"
            ),
            "{e:#}"
        );
    }

    #[tokio::test]
    async fn the_dialog_alone_is_enough_for_a_hint() {
        let driver = MockPlatformDriver::new(empty());
        let tree = dialog_tree();
        let e = hinted(&driver, Some(&tree)).await;
        assert!(
            format!("{e:#}").ends_with(
                "hint: the screen shows Android's \"Test App isn't responding\" dialog, \
                 which covers the app"
            ),
            "{e:#}"
        );
    }

    #[tokio::test]
    async fn no_anr_leaves_the_failure_as_it_was() {
        let driver = MockPlatformDriver::new(empty());
        let tree = text("Counter");
        let e = hinted(&driver, Some(&tree)).await;
        assert_eq!(format!("{e:#}"), "Step timed out after 10000ms");
    }

    #[tokio::test]
    async fn a_companion_death_keeps_its_code_for_recovery() {
        let driver = MockPlatformDriver::new(empty());
        driver.set_anr_packages(&["com.example.app"]);
        let death = golem_events::coded(
            FailureCode::DeviceCompanionUnreachable,
            anyhow::anyhow!("companion gone"),
        );
        let e = with_anr_hint(
            death,
            &driver,
            None,
            SystemTime::now(),
            Some("com.example.app"),
        )
        .await;
        assert_eq!(
            golem_events::extract_code(&e),
            Some(FailureCode::DeviceCompanionUnreachable)
        );
        assert!(format!("{e:#}").contains("(ANR)"), "{e:#}");
    }

    #[test]
    fn own_anr_comes_before_another_app_s() {
        let hint = anr_hint(
            &["com.android.systemui".into(), "com.example.app".into()],
            None,
            Some("com.example.app"),
        )
        .expect("a hint");
        let own = hint.find("that com.example.app").expect("own line");
        let other = hint.find("another app").expect("other line");
        assert!(own < other, "{hint}");
    }
}
