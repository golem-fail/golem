//! `--dev` launches of an Expo dev client.
//!
//! A dev client (`expo-dev-client`, and EAS development builds) opens its own
//! launcher screen at launch, not the app: it loads the app's bundle only
//! when a deep link names the dev server. So under `--dev`, every cold launch
//! of a dev client goes through that link instead of a plain launch.

use std::time::Duration;

use anyhow::{Context, Result};
use golem_driver::PlatformDriver;

/// How long the app may take to load its bundle from the dev server after the
/// link opens it. A cold Metro builds the whole module graph first.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

/// The least a `--dev` launch budget may be: the connect wait, plus room for
/// opening the link, so the wait fails with its own error, which names the
/// link, rather than the launch timing out around it.
pub(crate) const MIN_LAUNCH_BUDGET_MS: u64 = CONNECT_TIMEOUT.as_millis() as u64 + 30_000;

const CONNECT_POLL: Duration = Duration::from_millis(500);

/// The link that opens a dev client on the bundle of the dev server at
/// `localhost:port`.
///
/// The flags turn off the developer menu's onboarding screen, its floating
/// Tools button and its menu at launch: each covers the app's own screen, and
/// tapping them away would be steps a flow without `--dev` does not have.
/// They are the legacy names next to `url`, the only form SDK 57 and earlier
/// read and one later SDKs still accept. A stored setting would not survive
/// `clear_data`, which is why they ride on every link.
pub fn dev_client_link(scheme: &str, port: u16) -> String {
    let server = format!("http://localhost:{port}");
    format!(
        "{scheme}://expo-development-client/?url={}&disableOnboarding=1&disableFab=1&disableAutoLaunch=1",
        percent_encode(&server)
    )
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Launch `bundle`, pointing a dev client at the dev server on `dev` (the
/// `--dev` port).
///
/// Without `--dev`, or for an app that is not a dev client, this is a plain
/// launch. An app that already runs is only brought to the front: opening the
/// link again would reload its bundle and lose its state, which a plain
/// `launch` keeps.
pub async fn launch_app(
    driver: &dyn PlatformDriver,
    bundle: &str,
    dev: Option<u16>,
) -> Result<Option<String>> {
    let Some(port) = dev else {
        return driver.launch_app(bundle).await;
    };
    let Some(scheme) = installed_dev_client_scheme(driver, bundle).await else {
        return driver.launch_app(bundle).await;
    };
    if matches!(driver.app_running(bundle).await, Ok(Some(true))) {
        return driver.launch_app(bundle).await;
    }
    let link = dev_client_link(&scheme, port);
    driver
        .open_url_in(&link, bundle)
        .await
        .with_context(|| format!("opening the dev client {bundle} at {link}"))?;
    wait_for_bundle(port, bundle, CONNECT_TIMEOUT)
        .await
        .with_context(|| {
            format!(
                "the dev client {bundle} did not load its bundle from \
                 http://localhost:{port} after opening {link}: it still shows \
                 its launcher, or the bundle failed to load"
            )
        })?;
    Ok(None)
}

/// The dev-client scheme of the installed app. `None` when it is not a dev
/// client, or the driver cannot tell, in which case a plain launch is all
/// golem can do.
async fn installed_dev_client_scheme(driver: &dyn PlatformDriver, bundle: &str) -> Option<String> {
    driver.dev_client_scheme(bundle).await.ok().flatten()
}

/// Wait until the dev server lists a JS runtime of `bundle`: the app has
/// loaded its bundle. Asked of the server rather than the screen, because the
/// dev client's launcher and the app are the same process.
async fn wait_for_bundle(port: u16, bundle: &str, timeout: Duration) -> Result<()> {
    let url = format!("http://127.0.0.1:{port}/json/list");
    let client = golem_common::http::client_builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Ok(resp) = client.get(&url).send().await {
            if let Ok(body) = resp.text().await {
                if lists_runtime_of(&body, bundle) {
                    return Ok(());
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!(
                "no runtime of {bundle} in {url} after {}s",
                timeout.as_secs()
            );
        }
        tokio::time::sleep(CONNECT_POLL).await;
    }
}

/// Whether a dev server's `/json/list` answer has an entry for `bundle`.
fn lists_runtime_of(json_list: &str, bundle: &str) -> bool {
    serde_json::from_str::<Vec<serde_json::Value>>(json_list)
        .unwrap_or_default()
        .iter()
        .any(|e| e["appId"].as_str() == Some(bundle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_driver::mock::MockPlatformDriver;

    #[test]
    fn dev_client_link_names_the_dev_server_and_turns_off_the_dev_menu() {
        assert_eq!(
            dev_client_link("exp+example-app", 8081),
            "exp+example-app://expo-development-client/?url=http%3A%2F%2Flocalhost%3A8081\
             &disableOnboarding=1&disableFab=1&disableAutoLaunch=1"
        );
    }

    #[test]
    fn lists_runtime_of_matches_the_app_id() {
        let body =
            r#"[{"id":"1","title":"com.example.app (iPhone 17)","appId":"com.example.app"}]"#;
        assert!(lists_runtime_of(body, "com.example.app"));
        assert!(!lists_runtime_of(body, "com.example.other"));
        assert!(!lists_runtime_of("[]", "com.example.app"));
        assert!(!lists_runtime_of("not json", "com.example.app"));
    }

    fn calls(driver: &MockPlatformDriver) -> Vec<String> {
        driver
            .get_calls()
            .into_iter()
            .filter(|(m, _)| m == "launch_app" || m == "open_url_in")
            .map(|(m, args)| format!("{m} {}", args.join(" ")))
            .collect()
    }

    fn mock() -> MockPlatformDriver {
        MockPlatformDriver::new(golem_element::Element {
            element_type: "View".to_string(),
            text: None,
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
            children: vec![],
        })
    }

    /// A dev server whose `/json/list` answers `body` to every request.
    async fn fake_dev_server(body: &'static str) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        port
    }

    #[tokio::test]
    async fn without_dev_it_is_a_plain_launch() {
        let driver = mock();
        driver.set_dev_client_scheme(Some("exp+example-app"));
        launch_app(&driver, "com.example.app", None)
            .await
            .expect("launch");
        assert_eq!(calls(&driver), vec!["launch_app com.example.app"]);
    }

    #[tokio::test]
    async fn an_app_without_a_dev_client_scheme_is_a_plain_launch() {
        let driver = mock();
        driver.set_dev_client_scheme(None);
        launch_app(&driver, "com.example.app", Some(8081))
            .await
            .expect("launch");
        assert_eq!(calls(&driver), vec!["launch_app com.example.app"]);
    }

    #[tokio::test]
    async fn a_running_dev_client_is_only_brought_to_the_front() {
        let driver = mock();
        driver.set_dev_client_scheme(Some("exp+example-app"));
        driver.set_app_running(Some(true));
        launch_app(&driver, "com.example.app", Some(8081))
            .await
            .expect("launch");
        assert_eq!(calls(&driver), vec!["launch_app com.example.app"]);
    }

    #[tokio::test]
    async fn a_stopped_dev_client_opens_the_link_and_waits_for_its_bundle() {
        let port = fake_dev_server(r#"[{"id":"1","appId":"com.example.app"}]"#).await;
        let driver = mock();
        driver.set_dev_client_scheme(Some("exp+example-app"));
        driver.set_app_running(Some(false));
        launch_app(&driver, "com.example.app", Some(port))
            .await
            .expect("launch");
        assert_eq!(
            calls(&driver),
            vec![format!(
                "open_url_in {} com.example.app",
                dev_client_link("exp+example-app", port)
            )]
        );
    }

    #[tokio::test]
    async fn wait_for_bundle_fails_when_the_app_never_connects() {
        let port = fake_dev_server(r#"[{"id":"1","appId":"com.example.other"}]"#).await;
        let err = wait_for_bundle(port, "com.example.app", Duration::from_millis(600))
            .await
            .expect_err("SHALL time out");
        assert!(err.to_string().contains("com.example.app"), "{err}");
    }
}
