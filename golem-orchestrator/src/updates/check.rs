//! Did a launch take the update golem served? Read from what the device
//! fetched after the launch began.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use golem_events::FailureCode;
use golem_runner::updates_check::{LaunchWatch, UpdatesCheck};

use super::server::{Answer, Fetched, Served, Source};

/// How long a launch may take to ask for, and then to download, the update.
#[derive(Debug, Clone, Copy)]
pub struct Waits {
    pub manifest: Duration,
    pub bundle: Duration,
}

impl Default for Waits {
    fn default() -> Self {
        Self {
            manifest: Duration::from_secs(20),
            bundle: Duration::from_secs(60),
        }
    }
}

/// Wait until `source`, after its first `since` requests, has taken the
/// update: it asked for the manifest and then downloaded the bundle, or it
/// reported the export's id as the update it runs.
pub async fn await_taken(
    served: &Served,
    source: &Source,
    since: usize,
    waits: Waits,
) -> Result<()> {
    let start = tokio::time::Instant::now();
    let mut offered: Option<(String, tokio::time::Instant)> = None;
    loop {
        let changed = served.changed();
        tokio::pin!(changed);
        changed.as_mut().enable();
        for fetch in served.fetches().into_iter().skip(since) {
            if fetch.source != *source {
                continue;
            }
            match fetch.what {
                Fetched::Manifest {
                    answer,
                    runtime_version,
                    ..
                } => match answer {
                    Answer::NoUpdate { .. } => return Ok(()),
                    Answer::Update { id } => {
                        if offered.as_ref().is_none_or(|(o, _)| *o != id) {
                            offered = Some((id, tokio::time::Instant::now()));
                        }
                    }
                    Answer::RuntimeMismatch { export } => {
                        return Err(not_applied(format!(
                            "the app's runtime version is {runtime_version}, but the update in {} \
                             was exported for {export}. Export with the environment the build \
                             had (its build profile and its env), or rebuild the app",
                            served.root().display()
                        )));
                    }
                    Answer::NotOnLaunch { problem } => return Err(not_applied(problem)),
                    Answer::NoExport { error } => {
                        return Err(not_applied(format!(
                            "the app asked for its update, but there is none to serve: {error}. \
                             The install script writes it to $GOLEM_UPDATES_DIR"
                        )));
                    }
                },
                Fetched::LaunchAsset { update_id } => {
                    if offered.as_ref().is_some_and(|(o, _)| *o == update_id) {
                        return Ok(());
                    }
                }
                Fetched::Asset => {}
            }
        }
        let deadline = match &offered {
            Some((_, at)) => *at + waits.bundle,
            None => start + waits.manifest,
        };
        if tokio::time::timeout_at(deadline, changed).await.is_err() {
            return Err(not_applied(match offered {
                Some(_) => format!(
                    "the app asked for its update but did not download the bundle within {}s",
                    waits.bundle.as_secs()
                ),
                None => format!(
                    "the app did not ask for its update on port {} within {}s. Check that the \
                     build's updates.url names this port, that it allows plain HTTP to localhost \
                     (on Android, golem's cleartext plugin), and that it checks for updates on load",
                    served.port(),
                    waits.manifest.as_secs()
                ),
            }));
        }
    }
}

fn not_applied(message: String) -> anyhow::Error {
    golem_events::coded(FailureCode::AppUpdateNotApplied, anyhow::anyhow!(message))
}

/// The launch check for one device: the updates it is served, by bundle id.
pub struct DeviceUpdates {
    source: Source,
    apps: HashMap<String, Arc<Served>>,
    waits: Waits,
}

impl DeviceUpdates {
    /// `source` is how this device reaches the server: [`Source::Host`] for
    /// an iOS simulator, its own listener for an Android device.
    pub fn new(source: Source, apps: HashMap<String, Arc<Served>>) -> Self {
        Self {
            source,
            apps,
            waits: Waits::default(),
        }
    }
}

#[async_trait::async_trait]
impl UpdatesCheck for DeviceUpdates {
    async fn begin(&self, bundle: &str) -> Option<Box<dyn LaunchWatch>> {
        let served = self.apps.get(bundle)?.clone();
        let lock = match self.source {
            Source::Host => Some(served.launch_lock().lock_owned().await),
            Source::Device(_) => None,
        };
        Some(Box::new(Watch {
            since: served.fetch_count(),
            served,
            source: self.source.clone(),
            waits: self.waits,
            _lock: lock,
        }))
    }
}

struct Watch {
    served: Arc<Served>,
    source: Source,
    since: usize,
    waits: Waits,
    _lock: Option<tokio::sync::OwnedMutexGuard<()>>,
}

#[async_trait::async_trait]
impl LaunchWatch for Watch {
    async fn verify(self: Box<Self>) -> Result<()> {
        await_taken(&self.served, &self.source, self.since, self.waits).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn served() -> Arc<Served> {
        Arc::new(Served::new(
            8090,
            std::path::PathBuf::from("/tmp/updates"),
            serde_json::Value::Null,
        ))
    }

    fn manifest(answer: Answer) -> Fetched {
        Fetched::Manifest {
            platform: "ios".into(),
            runtime_version: "rv-build".into(),
            current_update_id: None,
            answer,
        }
    }

    const QUICK: Waits = Waits {
        manifest: Duration::from_millis(200),
        bundle: Duration::from_millis(200),
    };

    fn code(r: &Result<()>) -> Option<FailureCode> {
        r.as_ref().err().and_then(golem_events::extract_code)
    }

    #[tokio::test]
    async fn manifest_then_bundle_is_taken() {
        let s = served();
        let check = {
            let s = s.clone();
            tokio::spawn(async move { await_taken(&s, &Source::Host, 0, QUICK).await })
        };
        tokio::task::yield_now().await;
        s.record(&Source::Host, manifest(Answer::Update { id: "u1".into() }));
        s.record(
            &Source::Host,
            Fetched::LaunchAsset {
                update_id: "u1".into(),
            },
        );
        check.await.expect("join").expect("taken");
    }

    #[tokio::test]
    async fn reporting_the_served_id_is_taken() {
        let s = served();
        s.record(
            &Source::Host,
            manifest(Answer::NoUpdate { id: "u1".into() }),
        );
        await_taken(&s, &Source::Host, 0, QUICK)
            .await
            .expect("taken");
    }

    #[tokio::test]
    async fn no_request_fails_naming_the_likely_causes() {
        let s = served();
        let r = await_taken(&s, &Source::Host, 0, QUICK).await;
        assert_eq!(code(&r), Some(FailureCode::AppUpdateNotApplied));
        let message = format!("{:#}", r.expect_err("fails"));
        assert!(message.contains("port 8090"), "{message}");
        assert!(message.contains("plain HTTP"), "{message}");
    }

    #[tokio::test]
    async fn a_manifest_without_the_bundle_download_fails() {
        let s = served();
        s.record(&Source::Host, manifest(Answer::Update { id: "u1".into() }));
        let r = await_taken(&s, &Source::Host, 0, QUICK).await;
        assert_eq!(code(&r), Some(FailureCode::AppUpdateNotApplied));
        assert!(format!("{:#}", r.expect_err("fails")).contains("did not download"));
    }

    #[tokio::test]
    async fn a_runtime_mismatch_fails_at_once_naming_both_versions() {
        let s = served();
        s.record(
            &Source::Host,
            manifest(Answer::RuntimeMismatch {
                export: "rv-export".into(),
            }),
        );
        let r = await_taken(&s, &Source::Host, 0, Waits::default()).await;
        assert_eq!(code(&r), Some(FailureCode::AppUpdateNotApplied));
        let message = format!("{:#}", r.expect_err("fails"));
        assert!(
            message.contains("rv-build") && message.contains("rv-export"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn an_app_that_would_not_wait_for_the_update_fails_at_once() {
        let s = served();
        s.record(
            &Source::Host,
            manifest(Answer::NotOnLaunch {
                problem: "fallbackToCacheTimeout is 0".into(),
            }),
        );
        let r = await_taken(&s, &Source::Host, 0, Waits::default()).await;
        assert_eq!(code(&r), Some(FailureCode::AppUpdateNotApplied));
        assert!(format!("{:#}", r.expect_err("fails")).contains("fallbackToCacheTimeout"));
    }

    #[tokio::test]
    async fn requests_before_the_launch_or_from_another_device_do_not_count() {
        let s = served();
        s.record(
            &Source::Host,
            manifest(Answer::NoUpdate { id: "u1".into() }),
        );
        let other = Source::Device("emulator-5556".into());
        s.record(&other, manifest(Answer::NoUpdate { id: "u1".into() }));
        let mine = Source::Device("emulator-5554".into());
        let r = await_taken(&s, &mine, 1, QUICK).await;
        assert_eq!(code(&r), Some(FailureCode::AppUpdateNotApplied));
    }

    #[tokio::test]
    async fn an_older_updates_bundle_does_not_count() {
        let s = served();
        s.record(&Source::Host, manifest(Answer::Update { id: "u2".into() }));
        s.record(
            &Source::Host,
            Fetched::LaunchAsset {
                update_id: "u1".into(),
            },
        );
        let r = await_taken(&s, &Source::Host, 0, QUICK).await;
        assert_eq!(code(&r), Some(FailureCode::AppUpdateNotApplied));
    }

    #[tokio::test]
    async fn an_app_golem_serves_nothing_is_not_watched() {
        let check = DeviceUpdates::new(
            Source::Host,
            HashMap::from([("com.example.app".to_string(), served())]),
        );
        assert!(check.begin("com.example.other").await.is_none());
        assert!(check.begin("com.example.app").await.is_some());
    }

    #[tokio::test]
    async fn ios_launches_on_one_port_take_turns() {
        let s = served();
        let check = DeviceUpdates::new(
            Source::Host,
            HashMap::from([("com.example.app".to_string(), s.clone())]),
        );
        let first = check.begin("com.example.app").await.expect("watched");
        let second =
            tokio::time::timeout(Duration::from_millis(100), check.begin("com.example.app")).await;
        assert!(
            second.is_err(),
            "the second launch waits for the first check"
        );
        drop(first);
        assert!(check.begin("com.example.app").await.is_some());
    }
}
