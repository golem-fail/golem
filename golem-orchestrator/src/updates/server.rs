//! The HTTP server that hands a run's update to the app: one listener per
//! updates port, shared by the runs that use it, plus one listener per Android
//! device, which `adb reverse` points the device's updates port at.
//!
//! Every request arrives from loopback, so the listener a request comes in on
//! is what tells golem which device sent it: an Android device's own
//! listener, or the port's listener, which only iOS simulators reach.

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result};
use axum::extract::{Path as UrlPath, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use golem_events::FailureCode;

use super::expo::{self, Export};

/// Where a request came from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Source {
    /// The updates port itself, which iOS simulators reach through the
    /// host's loopback.
    Host,
    /// An Android device, by serial, through its own listener.
    Device(String),
}

/// What the server answered a manifest request with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// The export's manifest.
    Update { id: String },
    /// The app already runs the export.
    NoUpdate { id: String },
    /// The app's runtime version is not the export's.
    RuntimeMismatch { export: String },
    /// There is no export to serve.
    NoExport { error: String },
    /// The app would launch its own JS before downloading the export.
    NotOnLaunch { problem: String },
}

/// A request the server answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetched {
    Manifest {
        platform: String,
        runtime_version: String,
        current_update_id: Option<String>,
        answer: Answer,
    },
    /// The export's bundle, which an app downloads only to run the update.
    LaunchAsset {
        update_id: String,
    },
    Asset,
}

#[derive(Debug, Clone)]
pub struct Fetch {
    pub at: Instant,
    pub source: Source,
    pub what: Fetched,
}

/// The state behind one updates port: where its exports are and what was
/// fetched from it.
#[derive(Debug)]
pub struct Served {
    port: u16,
    /// Holds a folder per platform, as the install script writes them.
    root: PathBuf,
    fetches: Mutex<Vec<Fetch>>,
    changed: tokio::sync::Notify,
    identity: serde_json::Value,
    /// When this port began serving: each export's update time and part of
    /// its id.
    since: chrono::DateTime<chrono::Utc>,
    /// Held by an iOS launch until its check ends: simulators reach the port
    /// alike, so a request in that window is that launch's.
    launch_lock: Arc<tokio::sync::Mutex<()>>,
    /// Each platform's export as last read, with the files it was read from
    /// as they were then.
    exports: Mutex<HashMap<String, (ExportStamp, Arc<Export>)>>,
}

/// The modification time and size of each file the install script writes
/// last: a new export, swapped into place, changes them.
type ExportStamp = Vec<Option<(std::time::SystemTime, u64)>>;

fn export_stamp(dir: &Path) -> ExportStamp {
    expo::STAMPED_FILES
        .iter()
        .map(|name| {
            let meta = std::fs::metadata(dir.join(name)).ok()?;
            Some((meta.modified().ok()?, meta.len()))
        })
        .collect()
}

impl Served {
    pub(crate) fn new(port: u16, root: PathBuf, identity: serde_json::Value) -> Self {
        Self {
            port,
            root,
            fetches: Mutex::new(Vec::new()),
            changed: tokio::sync::Notify::new(),
            identity,
            since: chrono::Utc::now(),
            launch_lock: Arc::default(),
            exports: Mutex::default(),
        }
    }

    /// The port the app's build asks for updates on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The folder the exports are in.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The requests answered so far.
    pub fn fetches(&self) -> Vec<Fetch> {
        self.fetches.lock().map(|f| f.clone()).unwrap_or_default()
    }

    /// How many requests were answered so far.
    pub fn fetch_count(&self) -> usize {
        self.fetches.lock().map(|f| f.len()).unwrap_or_default()
    }

    /// The lock an iOS launch holds while its check runs.
    pub fn launch_lock(&self) -> Arc<tokio::sync::Mutex<()>> {
        self.launch_lock.clone()
    }

    /// Resolves on the next request answered after this call.
    pub fn changed(&self) -> tokio::sync::futures::Notified<'_> {
        self.changed.notified()
    }

    pub(crate) fn record(&self, source: &Source, what: Fetched) {
        if let Ok(mut fetches) = self.fetches.lock() {
            fetches.push(Fetch {
                at: Instant::now(),
                source: source.clone(),
                what,
            });
        }
        self.changed.notify_waiters();
    }

    /// The export for `platform`, read again only when it changed: reading
    /// hashes every file, and an app asks for each asset in turn.
    pub(crate) async fn export(&self, platform: &str) -> Result<Arc<Export>> {
        let dir = self.root.join(platform);
        let stamp = export_stamp(&dir);
        if let Some((read, export)) = self
            .exports
            .lock()
            .ok()
            .and_then(|e| e.get(platform).cloned())
        {
            if read == stamp {
                return Ok(export);
            }
        }
        let (name, since) = (platform.to_string(), self.since);
        let export = tokio::task::spawn_blocking(move || Export::load(&dir, &name, since))
            .await
            .context("reading the export")??;
        let export = Arc::new(export);
        if let Ok(mut exports) = self.exports.lock() {
            exports.insert(platform.to_string(), (stamp, export.clone()));
        }
        Ok(export)
    }

    /// Whether `host` is this port on loopback, by name or address. A web
    /// page that points its own domain at 127.0.0.1 (DNS rebinding) sends
    /// its own name, so it cannot read the export.
    fn host_allowed(&self, headers: &HeaderMap) -> Option<String> {
        let host = headers.get(header::HOST)?.to_str().ok()?;
        let port = self.port;
        [format!("localhost:{port}"), format!("127.0.0.1:{port}")]
            .into_iter()
            .find(|allowed| allowed == host)
    }
}

type Shared = (Arc<Served>, Source);

fn router(served: Arc<Served>, source: Source) -> Router {
    // The manifest answers on any other path: the build's updates.url picks
    // it, and golem must not make the app config agree on one.
    Router::new()
        .route("/assets/{platform}/{*path}", get(asset))
        .route("/golem", get(identity))
        .fallback(manifest)
        .with_state((served, source))
}

fn platform_of(name: &str) -> Option<&'static str> {
    match name {
        "ios" => Some("ios"),
        "android" => Some("android"),
        _ => None,
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn status(code: StatusCode, message: impl Into<String>) -> Response {
    (code, message.into()).into_response()
}

async fn manifest(State((served, source)): State<Shared>, headers: HeaderMap) -> Response {
    let Some(host) = served.host_allowed(&headers) else {
        return status(StatusCode::FORBIDDEN, "unexpected Host");
    };
    let Some(platform) = header_str(&headers, "expo-platform").and_then(platform_of) else {
        return status(StatusCode::BAD_REQUEST, "expo-platform is ios or android");
    };
    let Some(runtime_version) = header_str(&headers, "expo-runtime-version") else {
        return status(StatusCode::BAD_REQUEST, "no expo-runtime-version");
    };
    let current_update_id = header_str(&headers, "expo-current-update-id").map(str::to_string);
    let record = |answer: Answer| {
        served.record(
            &source,
            Fetched::Manifest {
                platform: platform.to_string(),
                runtime_version: runtime_version.to_string(),
                current_update_id: current_update_id.clone(),
                answer,
            },
        );
    };

    let export = match served.export(platform).await {
        Ok(export) => export,
        Err(e) => {
            let error = format!("{e:#}");
            record(Answer::NoExport {
                error: error.clone(),
            });
            return status(StatusCode::NOT_FOUND, error);
        }
    };
    if export.runtime_version != runtime_version {
        record(Answer::RuntimeMismatch {
            export: export.runtime_version.clone(),
        });
        return status(
            StatusCode::NOT_FOUND,
            format!(
                "the app's runtime version is {runtime_version}, the export's is {}",
                export.runtime_version
            ),
        );
    }
    if let Some(problem) = export.launch_problem() {
        record(Answer::NotOnLaunch {
            problem: problem.clone(),
        });
        return status(StatusCode::NOT_FOUND, problem);
    }
    let (name, body) = if current_update_id.as_deref() == Some(export.id.as_str()) {
        record(Answer::NoUpdate {
            id: export.id.clone(),
        });
        ("directive", expo::no_update_available())
    } else {
        record(Answer::Update {
            id: export.id.clone(),
        });
        (
            "manifest",
            export.manifest(&format!("http://{host}"), platform),
        )
    };
    let (content_type, body) = expo::multipart(name, &body);
    let mut response = body.into_response();
    let headers = response.headers_mut();
    for (name, value) in [
        ("expo-protocol-version", "1"),
        ("expo-sfv-version", "0"),
        ("cache-control", "private, max-age=0"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    if let Ok(value) = HeaderValue::from_str(&content_type) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    response
}

async fn asset(
    State((served, source)): State<Shared>,
    UrlPath((platform, path)): UrlPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if served.host_allowed(&headers).is_none() {
        return status(StatusCode::FORBIDDEN, "unexpected Host");
    }
    let Some(platform) = platform_of(&platform) else {
        return status(StatusCode::NOT_FOUND, "no such platform");
    };
    let export = match served.export(platform).await {
        Ok(export) => export,
        Err(e) => return status(StatusCode::NOT_FOUND, format!("{e:#}")),
    };
    let Some((file, content_type)) = export.file(&path) else {
        return status(StatusCode::NOT_FOUND, "not in the manifest");
    };
    let bytes = match tokio::fs::read(&file).await {
        Ok(bytes) => bytes,
        Err(e) => return status(StatusCode::NOT_FOUND, format!("{}: {e}", file.display())),
    };
    served.record(
        &source,
        if path == export.launch_asset {
            Fetched::LaunchAsset {
                update_id: export.id.clone(),
            }
        } else {
            Fetched::Asset
        },
    );
    ([(header::CONTENT_TYPE, content_type)], bytes).into_response()
}

/// Who serves this port, so a second golem that finds it taken can say so.
async fn identity(State((served, _)): State<Shared>, headers: HeaderMap) -> Response {
    if served.host_allowed(&headers).is_none() {
        return status(StatusCode::FORBIDDEN, "unexpected Host");
    }
    (
        [(header::CONTENT_TYPE, "application/json")],
        served.identity.to_string(),
    )
        .into_response()
}

/// Serve `router` on `listeners` until the returned task is aborted.
fn serve(listeners: Vec<tokio::net::TcpListener>, app: Router) -> Vec<tokio::task::JoinHandle<()>> {
    listeners
        .into_iter()
        .map(|listener| {
            let app = app.clone();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            })
        })
        .collect()
}

/// One updates port: its state, its listeners, and the runs using it.
struct Port {
    served: Arc<Served>,
    leases: usize,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Each Android device's own listener port, by serial.
    devices: HashMap<String, u16>,
}

impl Drop for Port {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// The updates servers the daemon runs, by port. A port binds when the first
/// run that needs it starts and closes after the last one ends.
#[derive(Clone, Default)]
pub struct UpdatesServers {
    ports: Arc<Mutex<HashMap<u16, Port>>>,
    /// Serializes binding, so two runs that start together share one port.
    acquiring: Arc<tokio::sync::Mutex<()>>,
    /// What `/golem` answers: who serves the port.
    identity: Arc<serde_json::Value>,
}

/// A run's hold on an updates port; the port closes when the last is dropped.
pub struct UpdatesLease {
    servers: UpdatesServers,
    served: Arc<Served>,
}

impl std::fmt::Debug for UpdatesLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdatesLease")
            .field("port", &self.served.port)
            .field("root", &self.served.root)
            .finish()
    }
}

impl UpdatesServers {
    /// `identity` is what `/golem` answers, so another golem that finds a
    /// port taken can name this daemon.
    pub fn new(identity: serde_json::Value) -> Self {
        Self {
            identity: Arc::new(identity),
            ..Self::default()
        }
    }

    /// Serve the exports in `root` on `port`, or join the run that already
    /// does.
    pub async fn acquire(&self, port: u16, root: &Path) -> Result<UpdatesLease> {
        let _acquiring = self.acquiring.lock().await;
        if let Some(served) = self.join(port, root)? {
            return Ok(UpdatesLease {
                servers: self.clone(),
                served,
            });
        }
        let listeners = bind_loopback(port).await?;
        let served = Arc::new(Served::new(
            port,
            root.to_path_buf(),
            (*self.identity).clone(),
        ));
        let tasks = serve(listeners, router(served.clone(), Source::Host));
        if let Ok(mut ports) = self.ports.lock() {
            ports.insert(
                port,
                Port {
                    served: served.clone(),
                    leases: 1,
                    tasks,
                    devices: HashMap::new(),
                },
            );
        }
        Ok(UpdatesLease {
            servers: self.clone(),
            served,
        })
    }

    fn join(&self, port: u16, root: &Path) -> Result<Option<Arc<Served>>> {
        let Ok(mut ports) = self.ports.lock() else {
            return Ok(None);
        };
        let Some(entry) = ports.get_mut(&port) else {
            return Ok(None);
        };
        if entry.served.root != root {
            return Err(golem_events::coded(
                FailureCode::HostUpdatesPortInUse,
                anyhow::anyhow!(
                    "updates port {port} is serving {} for another run; this run's export is in {}. \
                     Give the apps different updates_port values, or let the other run finish",
                    entry.served.root.display(),
                    root.display()
                ),
            ));
        }
        entry.leases += 1;
        Ok(Some(entry.served.clone()))
    }

    fn release(&self, port: u16) {
        let Ok(mut ports) = self.ports.lock() else {
            return;
        };
        let last = ports.get_mut(&port).is_some_and(|entry| {
            entry.leases -= 1;
            entry.leases == 0
        });
        if last {
            ports.remove(&port);
        }
    }
}

impl UpdatesLease {
    /// What this port served.
    pub fn served(&self) -> &Arc<Served> {
        &self.served
    }

    /// The host port of Android device `serial`'s own listener, bound on the
    /// first call; point `adb reverse` from the device's updates port at it.
    pub async fn device_port(&self, serial: &str) -> Result<u16> {
        let port = self.served.port;
        if let Some(existing) = self
            .servers
            .ports
            .lock()
            .ok()
            .and_then(|ports| ports.get(&port)?.devices.get(serial).copied())
        {
            return Ok(existing);
        }
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let device_port = listener.local_addr()?.port();
        let tasks = serve(
            vec![listener],
            router(self.served.clone(), Source::Device(serial.to_string())),
        );
        let Ok(mut ports) = self.servers.ports.lock() else {
            return Ok(device_port);
        };
        match ports.get_mut(&port) {
            Some(entry) => {
                entry.tasks.extend(tasks);
                entry.devices.insert(serial.to_string(), device_port);
            }
            None => tasks.iter().for_each(tokio::task::JoinHandle::abort),
        }
        Ok(device_port)
    }
}

impl Drop for UpdatesLease {
    fn drop(&mut self) {
        self.servers.release(self.served.port);
    }
}

/// Bind `port` on 127.0.0.1, and on ::1 where the host has it: a simulator
/// may resolve `localhost` to either.
async fn bind_loopback(port: u16) -> Result<Vec<tokio::net::TcpListener>> {
    // A port the last run released closes once its aborted task is next
    // polled, not at once: a run that follows right after retries briefly
    // rather than failing on this daemon's own closing listener.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
    let v4 = loop {
        match tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
            Ok(listener) => break listener,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(port_taken(port).await);
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(e) => return Err(e.into()),
        }
    };
    let mut listeners = vec![v4];
    if let Ok(v6) =
        tokio::net::TcpListener::bind(SocketAddr::from((Ipv6Addr::LOCALHOST, port))).await
    {
        listeners.push(v6);
    }
    Ok(listeners)
}

/// The error for a taken updates port, naming its holder when it is golem.
/// Never falls back to another port: the app's build asks this one, and
/// would run its own JS.
async fn port_taken(port: u16) -> anyhow::Error {
    let holder = golem_common::http::client_builder()
        .timeout(std::time::Duration::from_millis(500))
        .build()
        .ok()
        .map(|client| {
            client
                .get(format!("http://127.0.0.1:{port}/golem"))
                .header(header::HOST, format!("127.0.0.1:{port}"))
                .send()
        });
    let golem = match holder {
        Some(request) => match request.await {
            Ok(response) => response.json::<serde_json::Value>().await.ok(),
            Err(_) => None,
        },
        None => None,
    };
    let who = match golem {
        Some(id) => format!(
            "another golem daemon ({}, {}) is serving updates on it",
            id["binary"].as_str().unwrap_or("unknown binary"),
            id["socket"].as_str().unwrap_or("unknown socket"),
        ),
        None => format!("another program holds it (`lsof -nP -iTCP:{port} -sTCP:LISTEN` names it)"),
    };
    golem_events::coded(
        FailureCode::HostUpdatesPortInUse,
        anyhow::anyhow!(
            "updates port {port} is taken: {who}. The app's build asks this port for its update, \
             so golem cannot use another"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::updates::expo::tests::write_export;

    fn identity() -> serde_json::Value {
        serde_json::json!({ "golem": "0.0.0", "binary": "/opt/golem", "socket": "/tmp/g.sock" })
    }

    async fn free_port() -> u16 {
        let l = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        l.local_addr().expect("addr").port()
    }

    struct Req<'a> {
        port: u16,
        path: &'a str,
        host: String,
        headers: Vec<(&'a str, String)>,
    }

    async fn get(req: Req<'_>) -> (u16, HeaderMap, Vec<u8>) {
        let client = golem_common::http::client();
        let mut builder = client
            .get(format!("http://127.0.0.1:{}{}", req.port, req.path))
            .header(header::HOST, req.host);
        for (k, v) in req.headers {
            builder = builder.header(k, v);
        }
        let response = builder.send().await.expect("send");
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        (
            status,
            headers,
            response.bytes().await.expect("body").to_vec(),
        )
    }

    fn manifest_req(port: u16, runtime: &str) -> Req<'static> {
        Req {
            port,
            path: "/manifest",
            host: format!("localhost:{port}"),
            headers: vec![
                ("expo-platform", "ios".into()),
                ("expo-runtime-version", runtime.into()),
            ],
        }
    }

    async fn serving(root: &Path) -> (UpdatesServers, UpdatesLease, u16) {
        let port = free_port().await;
        let servers = UpdatesServers::new(identity());
        let lease = servers.acquire(port, root).await.expect("acquire");
        (servers, lease, port)
    }

    #[tokio::test]
    async fn a_manifest_request_gets_the_exports_manifest_and_is_recorded() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_export(&tmp.path().join("ios"), "ios", b"bundle", "rv1");
        let (_servers, lease, port) = serving(tmp.path()).await;

        let (status, headers, body) = get(manifest_req(port, "rv1")).await;
        assert_eq!(status, 200);
        assert_eq!(headers["expo-protocol-version"], "1");
        let body = String::from_utf8(body).expect("utf8");
        assert!(body.contains("name=\"manifest\""), "{body}");
        assert!(
            body.contains(&format!("http://localhost:{port}/assets/ios/")),
            "{body}"
        );

        let fetches = lease.served().fetches();
        assert_eq!(fetches.len(), 1);
        assert_eq!(fetches[0].source, Source::Host);
        assert!(matches!(
            &fetches[0].what,
            Fetched::Manifest { answer: Answer::Update { .. }, runtime_version, .. } if runtime_version == "rv1"
        ));
    }

    #[tokio::test]
    async fn the_manifest_answers_on_the_path_the_build_names() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_export(&tmp.path().join("ios"), "ios", b"bundle", "rv1");
        let (_servers, _lease, port) = serving(tmp.path()).await;
        let mut req = manifest_req(port, "rv1");
        req.path = "/api/manifest";
        let (status, _, body) = get(req).await;
        assert_eq!(status, 200);
        assert!(String::from_utf8_lossy(&body).contains("name=\"manifest\""));
    }

    #[tokio::test]
    async fn the_bundle_download_is_recorded_with_the_update_id() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_export(&tmp.path().join("ios"), "ios", b"bundle", "rv1");
        let (_servers, lease, port) = serving(tmp.path()).await;
        let id = lease.served().export("ios").await.expect("load").id.clone();

        let (status, headers, body) = get(Req {
            port,
            path: "/assets/ios/_expo/static/js/ios/index-abc.hbc",
            host: format!("127.0.0.1:{port}"),
            headers: vec![],
        })
        .await;
        assert_eq!(status, 200);
        assert_eq!(headers[header::CONTENT_TYPE], "application/javascript");
        assert_eq!(body, b"bundle");
        let (status, _, _) = get(Req {
            port,
            path: "/assets/ios/assets/0b218d03",
            host: format!("127.0.0.1:{port}"),
            headers: vec![],
        })
        .await;
        assert_eq!(status, 200);

        let what: Vec<Fetched> = lease
            .served()
            .fetches()
            .into_iter()
            .map(|f| f.what)
            .collect();
        assert_eq!(
            what,
            vec![Fetched::LaunchAsset { update_id: id }, Fetched::Asset]
        );
    }

    #[tokio::test]
    async fn an_app_already_on_the_update_is_told_there_is_none() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_export(&tmp.path().join("ios"), "ios", b"bundle", "rv1");
        let (_servers, lease, port) = serving(tmp.path()).await;
        let id = lease.served().export("ios").await.expect("load").id.clone();

        let mut req = manifest_req(port, "rv1");
        req.headers.push(("expo-current-update-id", id.clone()));
        let (status, _, body) = get(req).await;
        assert_eq!(status, 200);
        assert!(String::from_utf8_lossy(&body).contains("noUpdateAvailable"));
        assert!(matches!(
            &lease.served().fetches()[0].what,
            Fetched::Manifest { answer: Answer::NoUpdate { id: got }, .. } if *got == id
        ));
    }

    #[tokio::test]
    async fn a_runtime_version_mismatch_is_refused_and_recorded_with_both_values() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_export(&tmp.path().join("ios"), "ios", b"bundle", "rv-export");
        let (_servers, lease, port) = serving(tmp.path()).await;

        let (status, _, body) = get(manifest_req(port, "rv-build")).await;
        assert_eq!(status, 404);
        let body = String::from_utf8(body).expect("utf8");
        assert!(
            body.contains("rv-build") && body.contains("rv-export"),
            "{body}"
        );
        assert!(matches!(
            &lease.served().fetches()[0].what,
            Fetched::Manifest { answer: Answer::RuntimeMismatch { export }, .. } if export == "rv-export"
        ));
    }

    #[tokio::test]
    async fn an_export_the_app_would_not_wait_for_is_refused_and_recorded() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("ios");
        write_export(&dir, "ios", b"bundle", "rv1");
        std::fs::write(
            dir.join(expo::EXPO_CONFIG_FILE),
            r#"{"updates":{"fallbackToCacheTimeout":0}}"#,
        )
        .expect("config");
        let (_servers, lease, port) = serving(tmp.path()).await;
        let (status, _, body) = get(manifest_req(port, "rv1")).await;
        assert_eq!(status, 404);
        assert!(
            String::from_utf8_lossy(&body).contains("fallbackToCacheTimeout"),
            "{body:?}"
        );
        assert!(matches!(
            &lease.served().fetches()[0].what,
            Fetched::Manifest {
                answer: Answer::NotOnLaunch { .. },
                ..
            }
        ));
    }

    #[tokio::test]
    async fn an_export_is_read_again_only_when_it_changes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("ios");
        write_export(&dir, "ios", b"bundle", "rv1");
        let served = Served::new(0, tmp.path().to_path_buf(), serde_json::json!({}));
        let first = served.export("ios").await.expect("load");
        let again = served.export("ios").await.expect("load");
        assert!(
            Arc::ptr_eq(&first, &again),
            "an unchanged export SHALL not be read again"
        );

        write_export(&dir, "ios", b"new bundle", "rv-two");
        let next = served.export("ios").await.expect("load");
        assert_eq!(next.runtime_version, "rv-two");
    }

    #[tokio::test]
    async fn no_export_is_refused_and_recorded() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (_servers, lease, port) = serving(tmp.path()).await;
        let (status, _, _) = get(manifest_req(port, "rv1")).await;
        assert_eq!(status, 404);
        assert!(matches!(
            &lease.served().fetches()[0].what,
            Fetched::Manifest {
                answer: Answer::NoExport { .. },
                ..
            }
        ));
    }

    #[tokio::test]
    async fn a_request_naming_another_host_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_export(&tmp.path().join("ios"), "ios", b"bundle", "rv1");
        let (_servers, lease, port) = serving(tmp.path()).await;
        for host in [
            "evil.example.com".to_string(),
            format!("evil.example.com:{port}"),
            format!("localhost:{}", port.wrapping_add(1)),
        ] {
            let mut req = manifest_req(port, "rv1");
            req.host = host.clone();
            let (status, _, _) = get(req).await;
            assert_eq!(status, 403, "{host}");
            let (status, _, _) = get(Req {
                port,
                path: "/assets/ios/_expo/static/js/ios/index-abc.hbc",
                host: host.clone(),
                headers: vec![],
            })
            .await;
            assert_eq!(status, 403, "{host}");
        }
        assert!(lease.served().fetches().is_empty());
    }

    #[tokio::test]
    async fn a_file_the_manifest_does_not_list_is_not_served() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_export(&tmp.path().join("ios"), "ios", b"bundle", "rv1");
        let (_servers, _lease, port) = serving(tmp.path()).await;
        for path in ["/assets/ios/metadata.json", "/assets/ios/runtimeVersion"] {
            let (status, _, _) = get(Req {
                port,
                path,
                host: format!("localhost:{port}"),
                headers: vec![],
            })
            .await;
            assert_eq!(status, 404, "{path}");
        }
    }

    #[tokio::test]
    async fn a_device_listener_records_its_device() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_export(&tmp.path().join("ios"), "ios", b"bundle", "rv1");
        let (_servers, lease, port) = serving(tmp.path()).await;
        let device_port = lease
            .device_port("emulator-5554")
            .await
            .expect("device port");
        assert_eq!(
            lease.device_port("emulator-5554").await.expect("again"),
            device_port
        );

        // Through `adb reverse`, the request names the updates port as Host
        // but arrives on the device's listener.
        let mut req = manifest_req(device_port, "rv1");
        req.host = format!("localhost:{port}");
        let (status, _, body) = get(req).await;
        assert_eq!(status, 200);
        assert!(
            String::from_utf8_lossy(&body).contains(&format!("http://localhost:{port}/assets/")),
            "asset URLs name the port the device asks"
        );
        assert_eq!(
            lease.served().fetches()[0].source,
            Source::Device("emulator-5554".into())
        );
    }

    #[tokio::test]
    async fn runs_with_the_same_export_share_the_port_and_it_closes_after_the_last() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_export(&tmp.path().join("ios"), "ios", b"bundle", "rv1");
        let (servers, first, port) = serving(tmp.path()).await;
        let second = servers.acquire(port, tmp.path()).await.expect("join");
        drop(first);
        let (status, _, _) = get(manifest_req(port, "rv1")).await;
        assert_eq!(status, 200, "the port stays open while a run holds it");
        drop(second);
        tokio::task::yield_now().await;
        let closed = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await;
        assert!(closed.is_ok(), "the port is free after the last run");
    }

    #[tokio::test]
    async fn a_run_right_after_the_last_one_rebinds_the_port() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_export(&tmp.path().join("ios"), "ios", b"bundle", "rv1");
        let (servers, lease, port) = serving(tmp.path()).await;
        drop(lease);
        let again = servers.acquire(port, tmp.path()).await.expect("rebind");
        let (status, _, _) = get(manifest_req(port, "rv1")).await;
        assert_eq!(status, 200);
        drop(again);
    }

    #[tokio::test]
    async fn another_export_on_the_same_port_is_refused() {
        let a = tempfile::tempdir().expect("tempdir");
        let b = tempfile::tempdir().expect("tempdir");
        let (servers, _lease, port) = serving(a.path()).await;
        let err = servers
            .acquire(port, b.path())
            .await
            .expect_err("other root");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(FailureCode::HostUpdatesPortInUse)
        );
        assert!(format!("{err:#}").contains(&a.path().display().to_string()));
    }

    #[tokio::test]
    async fn a_port_another_golem_holds_is_refused_naming_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (_other_daemon, _lease, port) = serving(tmp.path()).await;
        let err = UpdatesServers::new(identity())
            .acquire(port, tmp.path())
            .await
            .expect_err("taken");
        assert_eq!(
            golem_events::extract_code(&err),
            Some(FailureCode::HostUpdatesPortInUse)
        );
        let message = format!("{err:#}");
        assert!(message.contains("another golem daemon"), "{message}");
        assert!(message.contains("/tmp/g.sock"), "{message}");
    }

    #[tokio::test]
    async fn a_port_another_program_holds_is_refused() {
        let other = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let port = other.local_addr().expect("addr").port();
        let tmp = tempfile::tempdir().expect("tempdir");
        let err = UpdatesServers::new(identity())
            .acquire(port, tmp.path())
            .await
            .expect_err("taken");
        let message = format!("{err:#}");
        assert!(message.contains("another program holds it"), "{message}");
        assert!(
            message.contains(&format!("lsof -nP -iTCP:{port}")),
            "{message}"
        );
    }
}
