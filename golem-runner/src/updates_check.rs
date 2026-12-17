//! The hook that checks an app with `updates` set took the update golem
//! served (see the orchestrator's `updates` module). The runner only marks
//! where a launch starts and ends; what counts as taking the update is the
//! orchestrator's.

use anyhow::Result;
use golem_driver::PlatformDriver;

/// Watches the launches of the apps a run serves updates to.
#[async_trait::async_trait]
pub trait UpdatesCheck: Send + Sync {
    /// Called just before `bundle` launches from a stopped state. `None`
    /// when golem serves `bundle` no update.
    async fn begin(&self, bundle: &str) -> Option<Box<dyn LaunchWatch>>;
}

/// One launch being watched.
#[async_trait::async_trait]
pub trait LaunchWatch: Send {
    /// Wait until the app has taken the update, or fail (A505) saying why.
    async fn verify(self: Box<Self>) -> Result<()>;
}

/// Start watching `bundle`'s launch, unless the app already runs: a launch
/// then only brings it to the front, and it asks for no update.
pub async fn begin(
    check: Option<&dyn UpdatesCheck>,
    driver: &dyn PlatformDriver,
    bundle: &str,
) -> Option<Box<dyn LaunchWatch>> {
    let check = check?;
    if matches!(driver.app_running(bundle).await, Ok(Some(true))) {
        return None;
    }
    check.begin(bundle).await
}

/// Verify the launch `watch` covers, if any.
pub async fn verify(watch: Option<Box<dyn LaunchWatch>>) -> Result<()> {
    match watch {
        Some(watch) => watch.verify().await,
        None => Ok(()),
    }
}
