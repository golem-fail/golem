//! The run viewer's HTTP server: each run at `/<token>/`, and its events as
//! server-sent events at `/<token>/events`.
//!
//! Every route needs a token, and every token resolves through
//! [`Runs::resolve`], so a path that is not a valid token gets the same 404
//! as an unknown one. The events come from the run's `events.jsonl`, where
//! secrets are already masked, not from the run's event channel: the file
//! serves a live run, a finished one and one from before a daemon restart
//! alike, and its line numbers are the SSE ids a reconnecting tab resumes
//! from.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use axum::extract::{Path as UrlPath, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use golem_report::event_log;
use golem_report::run_index;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use super::{assets, Runs};

/// The port the viewer listens on unless `[viewer] bind` says otherwise. A
/// fixed port keeps a run's URL working after the daemon restarts.
pub const DEFAULT_PORT: u16 = 7777;

/// How often an open stream looks for new lines in `events.jsonl`.
const POLL: Duration = Duration::from_millis(250);

/// How often an idle stream sends a comment, so that a closed tab fails a
/// write and its stream ends.
const KEEP_ALIVE: Duration = Duration::from_secs(15);

/// The viewer server: bound on first use, then up until the daemon exits.
pub struct Viewer {
    runs: Arc<Runs>,
    bind: Option<SocketAddr>,
    viewers: Arc<AtomicU32>,
    holds: Arc<Holds>,
    bound: tokio::sync::Mutex<Option<Bound>>,
}

/// Which runs are served now. A run is served while something holds it: a
/// connected `golem serve` that names it, a `golem serve --detach` until no
/// tab has shown it for its idle timeout, or the run itself while it goes.
/// Without a hold, a tab left open would keep the daemon, and the devices
/// it booted, up for as long as the tab stays open.
pub struct Holds {
    runs: Arc<Runs>,
    state: std::sync::Mutex<HashMap<String, HoldState>>,
}

#[derive(Debug, Default)]
struct HoldState {
    /// Connected `golem serve` commands that name the run.
    clients: u32,
    /// Open tabs that show it.
    tabs: u32,
    /// A detached hold: how long after its last tab it lasts, and until when.
    detached: Option<(Duration, Instant)>,
}

impl Holds {
    fn new(runs: Arc<Runs>) -> Self {
        Self {
            runs,
            state: std::sync::Mutex::default(),
        }
    }

    /// Whether `token` is served now. A detached hold with a tab open is
    /// pushed back as this is asked, which every open stream does.
    pub fn serving(&self, token: &str) -> bool {
        if self.runs.is_live(token) {
            return true;
        }
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let Some(hold) = state.get_mut(token) else {
            return false;
        };
        let now = Instant::now();
        if let Some((idle, until)) = hold.detached.as_mut() {
            if hold.tabs > 0 {
                *until = now + *idle;
            }
        }
        hold.clients > 0 || hold.detached.is_some_and(|(_, until)| until > now)
    }

    /// Whether a detached hold still runs, which keeps the daemon up so its
    /// URL works with no tab open yet.
    pub fn detached(&self) -> bool {
        let now = Instant::now();
        self.state.lock().is_ok_and(|state| {
            state
                .values()
                .any(|h| h.detached.is_some_and(|(_, until)| until > now))
        })
    }

    /// Whether a tab shows run `token` now.
    pub fn watched(&self, token: &str) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.get(token).is_some_and(|h| h.tabs > 0))
    }

    fn change(&self, token: &str, f: impl FnOnce(&mut HoldState)) {
        if let Ok(mut state) = self.state.lock() {
            f(state.entry(token.to_string()).or_default());
        }
    }
}

/// A connected `golem serve`'s hold on its runs, released when dropped.
pub struct Hold {
    holds: Arc<Holds>,
    tokens: Vec<String>,
}

impl Drop for Hold {
    fn drop(&mut self) {
        for token in &self.tokens {
            self.holds
                .change(token, |h| h.clients = h.clients.saturating_sub(1));
        }
    }
}

struct Bound {
    started: Started,
    task: tokio::task::JoinHandle<()>,
}

/// Where the server listens, and what a user should know about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    /// The URL a run's token is appended to, with no trailing slash.
    pub base_url: String,
    pub warnings: Vec<String>,
}

impl Viewer {
    pub fn new(runs: Arc<Runs>, bind: Option<SocketAddr>) -> Self {
        Self {
            holds: Arc::new(Holds::new(runs.clone())),
            runs,
            bind,
            viewers: Arc::default(),
            bound: tokio::sync::Mutex::default(),
        }
    }

    /// Serve `tokens` while the returned hold lives.
    pub fn hold(&self, tokens: Vec<String>) -> Hold {
        for token in &tokens {
            self.holds.change(token, |h| h.clients += 1);
        }
        Hold {
            holds: self.holds.clone(),
            tokens,
        }
    }

    /// Serve `tokens` until no tab has shown one for `idle`.
    pub fn detach(&self, tokens: &[String], idle: Duration) {
        let until = Instant::now() + idle;
        for token in tokens {
            self.holds
                .change(token, |h| h.detached = Some((idle, until)));
        }
    }

    /// Which runs are served now.
    pub fn holds(&self) -> &Arc<Holds> {
        &self.holds
    }

    /// The runs this server shows.
    pub fn runs(&self) -> &Arc<Runs> {
        &self.runs
    }

    /// Start the server if it is not up yet.
    pub async fn start(&self) -> Result<Started> {
        let mut bound = self.bound.lock().await;
        if let Some(b) = bound.as_ref() {
            return Ok(b.started.clone());
        }
        let (listener, warnings) = bind(self.bind).await?;
        let addr = listener
            .local_addr()
            .context("reading the viewer's address")?;
        let app = router(Arc::new(Shared {
            runs: self.runs.clone(),
            hosts: allowed_hosts(addr),
            viewers: self.viewers.clone(),
            holds: self.holds.clone(),
        }));
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let started = Started {
            base_url: base_url(addr),
            warnings,
        };
        eprintln!("  [viewer] serving runs on {addr}");
        *bound = Some(Bound {
            started: started.clone(),
            task,
        });
        Ok(started)
    }

    /// How many event streams are open: one per tab that shows a run.
    pub fn viewers(&self) -> u32 {
        self.viewers.load(Ordering::Acquire)
    }
}

impl std::fmt::Debug for Viewer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Viewer")
            .field("bind", &self.bind)
            .finish_non_exhaustive()
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        if let Some(b) = self.bound.get_mut().take() {
            b.task.abort();
        }
    }
}

async fn bind(config: Option<SocketAddr>) -> Result<(tokio::net::TcpListener, Vec<String>)> {
    let mut warnings = Vec::new();
    let listener = match config {
        Some(addr) => {
            let listener = tokio::net::TcpListener::bind(addr).await.with_context(|| {
                format!(
                    "the viewer cannot listen on {addr} ([viewer] bind in ~/.golem/config.toml)"
                )
            })?;
            if !addr.ip().is_loopback() {
                warnings.push(format!(
                    "the viewer listens on {addr}, beyond this machine: anyone who can reach it \
                     and has a run's URL can watch that run, over plain HTTP"
                ));
            }
            listener
        }
        None => match tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, DEFAULT_PORT)).await {
            Ok(listener) => listener,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
                let port = listener.local_addr()?.port();
                warnings.push(format!(
                    "port {DEFAULT_PORT} is in use, so the viewer is on port {port}, and its URLs \
                     change when the daemon restarts; set [viewer] bind in ~/.golem/config.toml \
                     to pick a port"
                ));
                listener
            }
            Err(e) => return Err(e).context("the viewer cannot listen on loopback"),
        },
    };
    Ok((listener, warnings))
}

fn base_url(addr: SocketAddr) -> String {
    if addr.ip().is_unspecified() {
        format!("http://127.0.0.1:{}", addr.port())
    } else {
        format!("http://{addr}")
    }
}

/// The `Host` values the server answers: its own address, and `localhost`
/// on loopback. A web page that points its own domain at 127.0.0.1 (DNS
/// rebinding) sends its own name and is refused. `None` when bound to every
/// address, where any name can reach it: the user chose that, and was warned.
fn allowed_hosts(addr: SocketAddr) -> Option<Vec<String>> {
    if addr.ip().is_unspecified() {
        return None;
    }
    let port = addr.port();
    let mut hosts = vec![addr.to_string()];
    if addr.ip().is_loopback() {
        hosts.push(format!("localhost:{port}"));
    }
    Some(hosts)
}

struct Shared {
    runs: Arc<Runs>,
    hosts: Option<Vec<String>>,
    viewers: Arc<AtomicU32>,
    holds: Arc<Holds>,
}

impl Shared {
    /// The folder of `token`, or the status that refuses the request: 410
    /// for a run nothing serves now.
    fn folder(&self, headers: &HeaderMap, token: &str) -> Result<PathBuf, StatusCode> {
        if let Some(hosts) = &self.hosts {
            let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
            if !host.is_some_and(|h| hosts.iter().any(|a| a == h)) {
                return Err(StatusCode::FORBIDDEN);
            }
        }
        let folder = self
            .runs
            .resolve(token, SystemTime::now())
            .ok_or(StatusCode::NOT_FOUND)?;
        if !self.holds.serving(token) {
            return Err(StatusCode::GONE);
        }
        Ok(folder)
    }
}

fn not_found() -> Response {
    refuse(StatusCode::NOT_FOUND)
}

/// A refusal. Never cached: a browser may keep a 404 or 410 by default,
/// and a run refused now is served again once `golem serve` names it.
fn refuse(status: StatusCode) -> Response {
    let text = if status == StatusCode::GONE {
        "This run is not being served now. `golem serve` serves it again.\n".to_string()
    } else {
        let reason = status.canonical_reason().unwrap_or("refused");
        format!("{}\n", reason.to_lowercase())
    };
    (
        status,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        text,
    )
        .into_response()
}

fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/{token}", get(to_page))
        .route("/{token}/", get(page))
        .route("/{token}/events", get(events))
        .route("/{token}/run", get(run_info))
        .route("/{token}/assets/{*path}", get(asset))
        .route("/{token}/file/{*path}", get(run_file))
        .route("/{token}/flow/{*name}", get(flow_chart))
        .fallback(|| async { not_found() })
        .with_state(shared)
}

async fn to_page(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    UrlPath(token): UrlPath<String>,
) -> Response {
    if let Err(refused) = shared.folder(&headers, &token) {
        return refuse(refused);
    }
    (
        StatusCode::MOVED_PERMANENTLY,
        [(header::LOCATION, format!("/{token}/"))],
    )
        .into_response()
}

/// What the viewer's pages may load: only the daemon itself, with no inline
/// script, so a page works offline and an event's text cannot run as code.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
                   media-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; \
                   frame-ancestors 'none'";

/// Headers every response to a page or its files carries.
fn guard(mut response: Response) -> Response {
    let h = response.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    // The token is the URL's secret: keep it out of other sites' logs.
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn page(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    UrlPath(token): UrlPath<String>,
) -> Response {
    if let Err(refused) = shared.folder(&headers, &token) {
        return refuse(refused);
    }
    match assets::get("index.html") {
        Some(index) => guard(assets::respond(index, &headers)),
        None => not_found(),
    }
}

/// What the page shows about the run beyond its events: its id, and the
/// short form `golem serve` takes for it, and each failure code's
/// fragment, so the page renders codes as the CLI does.
async fn run_info(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    UrlPath(token): UrlPath<String>,
) -> Response {
    if let Err(refused) = shared.folder(&headers, &token) {
        return refuse(refused);
    }
    let short = shared.runs.short_id(&token);
    let mut response = serde_json::json!({
        "id": token,
        "short": short,
        "codes": code_fragments(),
    })
    .to_string()
    .into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    guard(response)
}

/// Each failure code, as events name it, to its fragment (`F404`); a
/// severity letter in front makes the code the CLI prints (`EF404`).
fn code_fragments() -> serde_json::Map<String, serde_json::Value> {
    golem_events::FailureCode::ALL
        .iter()
        .filter_map(|code| match serde_json::to_value(code) {
            Ok(serde_json::Value::String(name)) => Some((name, code.fragment().into())),
            _ => None,
        })
        .collect()
}

async fn asset(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    UrlPath((token, path)): UrlPath<(String, String)>,
) -> Response {
    if let Err(refused) = shared.folder(&headers, &token) {
        return refuse(refused);
    }
    match assets::get(&path) {
        Some(asset) => {
            let mut response = guard(assets::respond(asset, &headers));
            // The tab's icon is fetched again on every change of the URL's
            // fragment unless it may be kept; scripts and styles stay
            // `no-store` so a new golem's page never runs an old script.
            if path.ends_with(".png") {
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("private, max-age=86400"),
                );
            }
            response
        }
        None => not_found(),
    }
}

/// A file the run wrote, named by the absolute path its events give, such
/// as a step's screenshot. Only a file inside the run's folder is served:
/// the path is resolved first, so `..` and symlinks cannot lead out.
async fn run_file(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    UrlPath((token, path)): UrlPath<(String, String)>,
) -> Response {
    let folder = match shared.folder(&headers, &token) {
        Ok(folder) => folder,
        Err(refused) => return refuse(refused),
    };
    let Some(file) = inside(&folder, &path) else {
        return not_found();
    };
    let Some(kind) = file_type(&file) else {
        return not_found();
    };
    match tokio::fs::read(&file).await {
        Ok(bytes) => {
            let mut response = bytes.into_response();
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
            guard(response)
        }
        Err(_) => not_found(),
    }
}

/// The flow file a flow run kept (`<flow>/flow.toml`), with its chart: the
/// flow by its name as `FlowStarted` gives it, and `?repeat=N` (0-based, as
/// `FlowStarted` numbers repeats) when the run repeats.
async fn flow_chart(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    UrlPath((token, name)): UrlPath<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    let folder = match shared.folder(&headers, &token) {
        Ok(folder) => folder,
        Err(refused) => return refuse(refused),
    };
    let repeat = match query.as_deref().and_then(|q| q.strip_prefix("repeat=")) {
        None if query.is_none() => None,
        Some(n) => match n.parse::<u32>() {
            Ok(n) => Some(n),
            Err(_) => return not_found(),
        },
        None => return not_found(),
    };
    let mut dir = folder;
    if let Some(r) = repeat {
        dir = dir.join(format!("run_{}", u64::from(r) + 1));
    }
    let file = dir
        .join(golem_runner::capture::sanitize_filename(&name))
        .join("flow.toml");
    let Ok(source) = tokio::fs::read_to_string(&file).await else {
        return not_found();
    };
    let body = match super::flow::chart(&source) {
        Ok(chart) => serde_json::json!({ "source": source, "chart": chart }),
        Err(e) => serde_json::json!({ "source": source, "error": format!("{e:#}") }),
    };
    let mut response = body.to_string().into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    guard(response)
}

/// `path` (absolute, without its leading `/`) resolved, if it is a file in
/// `folder`.
fn inside(folder: &std::path::Path, path: &str) -> Option<PathBuf> {
    let file = std::fs::canonicalize(std::path::Path::new("/").join(path)).ok()?;
    let folder = std::fs::canonicalize(folder).ok()?;
    (file.starts_with(&folder) && file.is_file()).then_some(file)
}

/// The content type of a run file the viewer shows; none for any other.
fn file_type(file: &std::path::Path) -> Option<&'static str> {
    match file.extension()?.to_str()? {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "mp4" => Some("video/mp4"),
        "json" => Some("application/json"),
        "txt" | "log" => Some("text/plain; charset=utf-8"),
        _ => None,
    }
}

async fn events(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    UrlPath(token): UrlPath<String>,
) -> Response {
    let folder = match shared.folder(&headers, &token) {
        Ok(folder) => folder,
        Err(refused) => return refuse(refused),
    };
    let after = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let tail = Tail {
        folder,
        offset: 0,
        line: 0,
        after,
        pending: VecDeque::new(),
        _presence: Presence::new(&shared.viewers, &shared.holds, &token),
        holds: shared.holds.clone(),
        stopped: false,
        token,
    };
    let stream = futures_util::stream::unfold(tail, |mut tail| async move {
        loop {
            if !tail.holds.serving(&tail.token) {
                // Say so once, so the page stops reconnecting, then end.
                // With data: a browser drops an event whose data is empty.
                if tail.stopped {
                    return None;
                }
                tail.stopped = true;
                let event = Event::default().event("stopped").data("stopped");
                return Some((Ok::<_, Infallible>(event), tail));
            }
            if let Some((seq, data)) = tail.pending.pop_front() {
                let event = Event::default().id(seq.to_string()).data(data);
                return Some((Ok::<_, Infallible>(event), tail));
            }
            match tail.read().await {
                Read::More => {}
                Read::Nothing => tokio::time::sleep(POLL).await,
                Read::End => return None,
            }
        }
    });
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(KEEP_ALIVE))
        .into_response()
}

/// Counts an open event stream while it lives, in all and for its run.
struct Presence {
    viewers: Arc<AtomicU32>,
    holds: Arc<Holds>,
    token: String,
}

impl Presence {
    fn new(viewers: &Arc<AtomicU32>, holds: &Arc<Holds>, token: &str) -> Self {
        viewers.fetch_add(1, Ordering::AcqRel);
        holds.change(token, |h| h.tabs += 1);
        Self {
            viewers: viewers.clone(),
            holds: holds.clone(),
            token: token.to_string(),
        }
    }
}

impl Drop for Presence {
    fn drop(&mut self) {
        self.viewers.fetch_sub(1, Ordering::AcqRel);
        self.holds
            .change(&self.token, |h| h.tabs = h.tabs.saturating_sub(1));
    }
}

/// A stream's place in a run's `events.jsonl`.
struct Tail {
    folder: PathBuf,
    token: String,
    /// Bytes read so far, up to the end of the last whole line.
    offset: u64,
    /// Lines read so far: the `seq` of the last one.
    line: u64,
    /// The last id the tab has; lines up to it are skipped.
    after: u64,
    pending: VecDeque<(u64, String)>,
    _presence: Presence,
    holds: Arc<Holds>,
    /// Whether the stream said the run stopped being served.
    stopped: bool,
}

enum Read {
    More,
    Nothing,
    /// The folder is another run's now, or its log was replaced.
    End,
}

impl Tail {
    async fn read(&mut self) -> Read {
        let path = self.folder.join(event_log::FILE_NAME);
        let mut file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            Err(_) => return Read::Nothing,
        };
        let len = file.metadata().await.map_or(0, |m| m.len());
        if len < self.offset {
            return Read::End;
        }
        if len == self.offset {
            return Read::Nothing;
        }
        if file
            .seek(std::io::SeekFrom::Start(self.offset))
            .await
            .is_err()
        {
            return Read::Nothing;
        }
        let mut bytes = Vec::new();
        if file.read_to_end(&mut bytes).await.is_err() {
            return Read::Nothing;
        }
        // A line is the log's only once its newline is written.
        let Some(end) = bytes.iter().rposition(|&b| b == b'\n') else {
            return Read::Nothing;
        };
        if !run_index::holds_token(&self.folder, &self.token) {
            return Read::End;
        }
        for line in bytes[..end].split(|&b| b == b'\n') {
            self.line += 1;
            if self.line > self.after {
                self.pending
                    .push_back((self.line, String::from_utf8_lossy(line).into_owned()));
            }
        }
        self.offset += end as u64 + 1;
        Read::More
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_report::history;

    struct Served {
        _tmp: tempfile::TempDir,
        viewer: Viewer,
        port: u16,
        dir: PathBuf,
        token: String,
        live: Option<super::super::LiveRun>,
    }

    async fn served() -> Served {
        let tmp = tempfile::tempdir().expect("tmp");
        let runs = Runs::open(tmp.path().join("golem.viewer.json"), run_index::DEFAULT_TTL);
        let dir = tmp.path().join("run");
        let token = history::new_token(SystemTime::now());
        let live = runs.begin(&dir, &token).expect("begin");
        let viewer = Viewer::new(runs, Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))));
        let started = viewer.start().await.expect("start");
        let port = started
            .base_url
            .rsplit(':')
            .next()
            .and_then(|p| p.parse().ok())
            .expect("port");
        Served {
            _tmp: tmp,
            viewer,
            port,
            dir,
            token,
            live: Some(live),
        }
    }

    fn write_lines(dir: &std::path::Path, n: usize) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(event_log::FILE_NAME))
            .expect("open");
        for _ in 0..n {
            file.write_all(b"{\"kind\":\"x\"}\n").expect("write");
        }
    }

    async fn get(port: u16, path: &str, host: &str) -> (u16, String) {
        let response = golem_common::http::client()
            .get(format!("http://127.0.0.1:{port}{path}"))
            .header(header::HOST, host)
            .send()
            .await
            .expect("send");
        let status = response.status().as_u16();
        (status, response.text().await.unwrap_or_default())
    }

    /// The ids of the first `n` events of a stream opened with `last_id`.
    async fn stream_ids(s: &Served, last_id: Option<u64>, n: usize) -> Vec<u64> {
        let mut request = golem_common::http::client()
            .get(format!("http://127.0.0.1:{}/{}/events", s.port, s.token))
            .header(header::HOST, format!("127.0.0.1:{}", s.port));
        if let Some(id) = last_id {
            request = request.header("last-event-id", id.to_string());
        }
        let mut response = request.send().await.expect("send");
        assert_eq!(response.status().as_u16(), 200);
        let mut text = String::new();
        let mut ids = Vec::new();
        while ids.len() < n {
            let chunk = tokio::time::timeout(Duration::from_secs(5), response.chunk())
                .await
                .expect("an event within 5 s")
                .expect("chunk")
                .expect("stream open");
            text.push_str(&String::from_utf8_lossy(&chunk));
            ids = text
                .lines()
                .filter_map(|l| l.strip_prefix("id: ").or_else(|| l.strip_prefix("id:")))
                .filter_map(|id| id.trim().parse().ok())
                .collect();
        }
        ids
    }

    #[tokio::test]
    async fn a_run_is_served_at_its_token_and_nothing_else_is() {
        let s = served().await;
        let host = format!("127.0.0.1:{}", s.port);
        let (status, body) = get(s.port, &format!("/{}/", s.token), &host).await;
        assert_eq!(status, 200);
        assert!(body.contains("assets/app.js"), "{body}");
        let (status, script) = get(s.port, &format!("/{}/assets/app.js", s.token), &host).await;
        assert_eq!(status, 200);
        assert!(script.contains("EventSource"), "{script}");

        let (status, info) = get(s.port, &format!("/{}/run", s.token), &host).await;
        assert_eq!(status, 200);
        let info: serde_json::Value = serde_json::from_str(&info).expect("JSON");
        assert_eq!(info["id"], s.token.as_str());
        assert_eq!(info["short"], &s.token[..super::super::SHORT_ID_MIN]);
        let code = golem_events::FailureCode::AppInstallFailed;
        assert_eq!(
            info["codes"]["AppInstallFailed"],
            code.fragment(),
            "a code's fragment, by the name events give it"
        );
        assert_eq!(
            info["codes"].as_object().map(|c| c.len()),
            Some(golem_events::FailureCode::ALL.len())
        );

        let wrong = history::new_token(SystemTime::now());
        for path in [
            format!("/{wrong}/"),
            format!("/{wrong}/run"),
            format!("/{wrong}/events"),
            format!("/{wrong}/assets/app.js"),
            format!("/{}/assets/nothing.js", s.token),
            "/".to_string(),
            "/run/".to_string(),
            "/../run/events".to_string(),
            format!("/{}/../events", s.token),
            format!("/{}x/", s.token),
        ] {
            assert_eq!(get(s.port, &path, &host).await.0, 404, "{path}");
        }
    }

    #[tokio::test]
    async fn a_flow_run_serves_the_flow_file_it_kept_with_its_chart() {
        let s = served().await;
        let host = format!("127.0.0.1:{}", s.port);
        let flow = "[flow]\nname = \"Sign in\"\n[[block]]\nname = \"a\"\n";
        std::fs::create_dir_all(s.dir.join("sign_in_test")).expect("dir");
        std::fs::write(s.dir.join("sign_in_test/flow.toml"), flow).expect("write");
        std::fs::create_dir_all(s.dir.join("run_2/sign_in_test")).expect("dir");
        std::fs::write(s.dir.join("run_2/sign_in_test/flow.toml"), "not toml [").expect("write");

        let url = |q: &str| format!("/{}/flow/{q}", s.token);
        let (status, body) = get(s.port, &url("sign_in.test"), &host).await;
        assert_eq!(status, 200);
        let body: serde_json::Value = serde_json::from_str(&body).expect("JSON");
        assert_eq!(body["source"], flow);
        assert_eq!(body["chart"]["blocks"][0]["name"], "a");

        let (status, body) = get(s.port, &url("sign_in.test?repeat=1"), &host).await;
        assert_eq!(status, 200, "repeat 1 (0-based) is the run_2 folder");
        let body: serde_json::Value = serde_json::from_str(&body).expect("JSON");
        assert!(
            body["error"].is_string(),
            "a file that no longer parses still shows: {body}"
        );

        for q in [
            "other",
            "..%2Fsign_in_test",
            "../sign_in_test",
            "sign_in.test?repeat=x",
            "sign_in.test?other=1",
            "sign_in.test?repeat=0",
        ] {
            assert_eq!(get(s.port, &url(q), &host).await.0, 404, "{q}");
        }
    }

    #[tokio::test]
    async fn a_request_for_a_foreign_host_is_refused() {
        let s = served().await;
        let path = format!("/{}/", s.token);
        assert_eq!(
            get(s.port, &path, &format!("localhost:{}", s.port)).await.0,
            200
        );
        for host in [
            "evil.example.com",
            &format!("evil.example.com:{}", s.port),
            "127.0.0.1",
        ] {
            assert_eq!(get(s.port, &path, host).await.0, 403, "{host}");
        }
    }

    #[tokio::test]
    async fn the_page_keeps_its_token_out_of_referrers_and_loads_only_from_the_daemon() {
        let s = served().await;
        let response = golem_common::http::client()
            .get(format!("http://127.0.0.1:{}/{}/", s.port, s.token))
            .send()
            .await
            .expect("send");
        assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
        let csp = response.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .expect("ascii");
        assert!(csp.starts_with("default-src 'none'"), "{csp}");
        assert!(!csp.contains("unsafe-inline"), "{csp}");
    }

    #[tokio::test]
    async fn a_run_file_is_served_only_from_inside_the_run_folder() {
        let s = served().await;
        let host = format!("127.0.0.1:{}", s.port);
        let shots = s.dir.join("flow/device/screenshots");
        std::fs::create_dir_all(&shots).expect("mkdir");
        std::fs::write(shots.join("1.png"), b"png").expect("png");
        std::fs::write(s.dir.join("notes.toml"), b"x").expect("toml");
        let outside = s._tmp.path().join("secret.png");
        std::fs::write(&outside, b"secret").expect("secret");
        std::os::unix::fs::symlink(&outside, shots.join("link.png")).expect("symlink");
        let url = |path: &std::path::Path| format!("/{}/file{}", s.token, path.display());

        let (status, body) = get(s.port, &url(&shots.join("1.png")), &host).await;
        assert_eq!((status, body.as_str()), (200, "png"));
        for path in [
            outside.clone(),
            shots.join("link.png"),
            shots.join("../../../../secret.png"),
            s.dir.join("notes.toml"),
            s.dir.join(".token"),
            s.dir.clone(),
        ] {
            assert_eq!(
                get(s.port, &url(&path), &host).await.0,
                404,
                "{}",
                path.display()
            );
        }
    }

    #[tokio::test]
    async fn a_stream_resumes_after_its_last_event_id_with_no_gap_or_repeat() {
        let s = served().await;
        write_lines(&s.dir, 5);
        assert_eq!(stream_ids(&s, None, 5).await, vec![1, 2, 3, 4, 5]);
        assert_eq!(stream_ids(&s, Some(3), 2).await, vec![4, 5]);
    }

    #[tokio::test]
    async fn a_stream_sends_lines_as_the_run_writes_them_and_holds_back_a_partial_one() {
        let s = served().await;
        write_lines(&s.dir, 1);
        let ids = tokio::spawn({
            let port = s.port;
            let token = s.token.clone();
            async move {
                let mut response = golem_common::http::client()
                    .get(format!("http://127.0.0.1:{port}/{token}/events"))
                    .send()
                    .await
                    .expect("send");
                let mut text = String::new();
                while text.matches("id:").count() < 3 {
                    let chunk = response.chunk().await.expect("chunk").expect("open");
                    text.push_str(&String::from_utf8_lossy(&chunk));
                }
                text
            }
        });
        tokio::time::sleep(POLL * 2).await;
        {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(s.dir.join(event_log::FILE_NAME))
                .expect("open");
            file.write_all(b"{\"kind\":").expect("partial");
            file.flush().expect("flush");
            tokio::time::sleep(POLL * 2).await;
            file.write_all(b"\"y\"}\n").expect("rest");
        }
        write_lines(&s.dir, 1);
        let text = tokio::time::timeout(Duration::from_secs(5), ids)
            .await
            .expect("three events")
            .expect("task");
        assert!(text.contains("data: {\"kind\":\"y\"}"), "{text}");
        assert!(!text.contains("data: {\"kind\":\n"), "{text}");
    }

    #[tokio::test]
    async fn an_open_stream_counts_as_a_viewer_until_it_closes() {
        let s = served().await;
        write_lines(&s.dir, 1);
        assert_eq!(s.viewer.viewers(), 0);
        let response = golem_common::http::client()
            .get(format!("http://127.0.0.1:{}/{}/events", s.port, s.token))
            .send()
            .await
            .expect("send");
        assert_eq!(s.viewer.viewers(), 1);
        drop(response);
        for _ in 0..100 {
            if s.viewer.viewers() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(s.viewer.viewers(), 0);
    }

    #[tokio::test]
    async fn a_stream_ends_when_a_new_run_takes_its_folder() {
        let mut s = served().await;
        write_lines(&s.dir, 1);
        let mut response = golem_common::http::client()
            .get(format!("http://127.0.0.1:{}/{}/events", s.port, s.token))
            .send()
            .await
            .expect("send");
        drop(s.live.take());
        let newer = history::new_token(SystemTime::now());
        let _newer = s.viewer.runs().begin(&s.dir, &newer).expect("begin");
        write_lines(&s.dir, 1);
        let mut text = String::new();
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            while let Ok(Some(chunk)) = response.chunk().await {
                text.push_str(&String::from_utf8_lossy(&chunk));
            }
        })
        .await;
        assert!(ended.is_ok(), "the stream SHALL end: {text}");
        assert!(!text.contains("id: 2"), "{text}");
    }

    async fn status(s: &Served, path: &str) -> u16 {
        get(
            s.port,
            &format!("/{}/{path}", s.token),
            &format!("127.0.0.1:{}", s.port),
        )
        .await
        .0
    }

    #[test]
    fn a_run_is_watched_while_a_tab_streams_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let runs = Runs::open(tmp.path().join("golem.viewer.json"), run_index::DEFAULT_TTL);
        let holds = Arc::new(Holds::new(runs));
        let viewers = Arc::new(AtomicU32::new(0));
        assert!(!holds.watched("t"));
        let tab = Presence::new(&viewers, &holds, "t");
        let other = Presence::new(&viewers, &holds, "u");
        assert!(holds.watched("t"));
        drop(tab);
        assert!(
            !holds.watched("t"),
            "the run's last tab SHALL end the watch"
        );
        assert!(holds.watched("u"));
        drop(other);
    }

    #[tokio::test]
    async fn a_finished_run_is_served_only_while_a_serve_holds_it() {
        let mut s = served().await;
        assert_eq!(status(&s, "").await, 200, "a run in progress is served");
        drop(s.live.take());
        assert_eq!(status(&s, "").await, 410);
        assert_eq!(status(&s, "run").await, 410);
        let gone = golem_common::http::client()
            .get(format!("http://127.0.0.1:{}/{}/", s.port, s.token))
            .send()
            .await
            .expect("send");
        assert_eq!(
            gone.headers()[header::CACHE_CONTROL],
            "no-store",
            "a browser SHALL ask again once the run is served again"
        );
        let hold = s.viewer.hold(vec![s.token.clone()]);
        assert_eq!(status(&s, "").await, 200);
        let second = s.viewer.hold(vec![s.token.clone()]);
        drop(hold);
        assert_eq!(status(&s, "").await, 200, "while another serve holds it");
        drop(second);
        assert_eq!(status(&s, "").await, 410);
    }

    #[tokio::test]
    async fn the_icon_may_be_kept_but_the_scripts_are_fetched_fresh() {
        let s = served().await;
        let cache = |path: &'static str| {
            let url = format!("http://127.0.0.1:{}/{}/assets/{path}", s.port, s.token);
            async move {
                let response = golem_common::http::client()
                    .get(url)
                    .send()
                    .await
                    .expect("send");
                response.headers()[header::CACHE_CONTROL]
                    .to_str()
                    .expect("ascii")
                    .to_owned()
            }
        };
        assert_eq!(cache("favicon.png").await, "private, max-age=86400");
        assert_eq!(cache("app.js").await, "no-store");
    }

    #[tokio::test]
    async fn an_open_tab_is_told_once_nothing_serves_its_run() {
        let mut s = served().await;
        write_lines(&s.dir, 1);
        let hold = s.viewer.hold(vec![s.token.clone()]);
        drop(s.live.take());
        let mut response = golem_common::http::client()
            .get(format!("http://127.0.0.1:{}/{}/events", s.port, s.token))
            .send()
            .await
            .expect("send");
        drop(hold);
        let mut text = String::new();
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            while let Ok(Some(chunk)) = response.chunk().await {
                text.push_str(&String::from_utf8_lossy(&chunk));
            }
        })
        .await;
        assert!(ended.is_ok(), "the stream SHALL end: {text}");
        assert!(text.contains("event: stopped\ndata: stopped"), "{text}");
        assert_eq!(s.viewer.viewers(), 0, "and stop counting as a tab");
    }

    #[tokio::test]
    async fn a_detached_run_is_served_until_no_tab_has_shown_it_for_its_idle_time() {
        let mut s = served().await;
        drop(s.live.take());
        let idle = Duration::from_millis(250);
        s.viewer.detach(std::slice::from_ref(&s.token), idle);
        assert!(s.viewer.holds().detached(), "it keeps the daemon up");
        let tab = golem_common::http::client()
            .get(format!("http://127.0.0.1:{}/{}/events", s.port, s.token))
            .send()
            .await
            .expect("send");
        assert_eq!(tab.status().as_u16(), 200);
        tokio::time::sleep(idle * 2).await;
        assert_eq!(
            status(&s, "").await,
            200,
            "a tab holds it past its idle time"
        );
        drop(tab);
        tokio::time::sleep(idle * 2).await;
        assert_eq!(status(&s, "").await, 410);
        assert!(!s.viewer.holds().detached());
    }

    #[tokio::test]
    async fn starting_twice_keeps_one_server() {
        let s = served().await;
        let again = s.viewer.start().await.expect("start");
        assert_eq!(again.base_url, format!("http://127.0.0.1:{}", s.port));
    }

    #[test]
    fn a_non_loopback_bind_answers_any_host_and_loopback_answers_its_own() {
        assert_eq!(allowed_hosts("0.0.0.0:7777".parse().expect("addr")), None);
        assert_eq!(
            allowed_hosts("127.0.0.1:7777".parse().expect("addr")),
            Some(vec!["127.0.0.1:7777".into(), "localhost:7777".into()])
        );
        assert_eq!(
            allowed_hosts("192.168.1.2:7777".parse().expect("addr")),
            Some(vec!["192.168.1.2:7777".into()])
        );
    }

    #[tokio::test]
    async fn a_non_loopback_bind_warns() {
        let (_l, warnings) = bind(Some("0.0.0.0:0".parse().expect("addr")))
            .await
            .expect("bind");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let (_l, warnings) = bind(Some("127.0.0.1:0".parse().expect("addr")))
            .await
            .expect("bind");
        assert!(warnings.is_empty(), "{warnings:?}");
    }
}
