//! The orchestrator's socket protocol: one daemon per socket owns every
//! device lease, and each `golem` command is a client that submits its work
//! and waits for that work only. [`crate::daemon`] starts and stops the
//! daemon; this module is the server it runs and the client side of the
//! protocol.
//!
//! Protocol: JSON objects terminated by newline over a unix domain socket,
//! `~/.golem/golem.sock` unless `GOLEM_SOCKET` names another.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use crate::suite::{SuiteConfig, SuiteRunner};

/// Build the orchestrator socket path under a supplied base directory,
/// creating the `.golem` directory if it does not yet exist.
///
/// Split out from [`socket_path`] so tests can inject a temp base instead
/// of touching the real `~/.golem`.
fn socket_path_in(base: &Path) -> PathBuf {
    let dir = base.join(".golem");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("golem.sock")
}

/// The longest path a Unix socket takes: `sun_path` less its closing NUL.
const MAX_SOCKET_PATH: usize = if cfg!(target_os = "macos") { 103 } else { 107 };

/// Why `path` cannot be a Unix socket: it is longer than the OS allows.
/// Checked before any connect, which would otherwise fail on every attempt
/// and read as a daemon that does not answer.
pub fn check_socket_path(path: &Path) -> std::result::Result<(), String> {
    let len = path.as_os_str().len();
    if len <= MAX_SOCKET_PATH {
        return Ok(());
    }
    Err(format!(
        "the daemon socket path is {len} bytes, and this system allows {MAX_SOCKET_PATH}: {}. \
         Set GOLEM_SOCKET to a shorter path, such as /tmp/golem.sock",
        path.display()
    ))
}

/// The orchestrator socket: `GOLEM_SOCKET`, else `~/.golem/golem.sock`.
pub fn socket_path() -> PathBuf {
    if let Some(path) = std::env::var_os("GOLEM_SOCKET").filter(|p| !p.is_empty()) {
        return PathBuf::from(path);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    socket_path_in(Path::new(&home))
}

/// Which golem a daemon or client is. A client and its daemon must match
/// exactly: the daemon installs the companion of its own version, and a
/// daemon left running by an earlier build of the same version would run
/// a client's flows with old code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub version: String,
    /// The executable's path, size and modification time, hashed: it
    /// changes with every build, even at an unchanged version.
    pub build: String,
    pub binary: String,
}

impl Identity {
    /// This process's identity.
    pub fn current() -> Self {
        let exe = std::env::current_exe().ok();
        let binary = exe
            .as_ref()
            .map_or_else(|| "unknown".to_string(), |p| p.display().to_string());
        let build = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            binary.hash(&mut h);
            if let Some(meta) = exe.as_ref().and_then(|p| std::fs::metadata(p).ok()) {
                meta.len().hash(&mut h);
                if let Ok(modified) = meta.modified() {
                    modified.hash(&mut h);
                }
            }
            format!("{:016x}", h.finish())
        };
        Identity {
            version: env!("CARGO_PKG_VERSION").to_string(),
            build,
            binary,
        }
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "version": self.version,
            "build": self.build,
            "binary": self.binary,
        })
    }

    fn from_json(v: &serde_json::Value) -> Self {
        let field = |k: &str| v[k].as_str().unwrap_or_default().to_string();
        Identity {
            version: field("version"),
            build: field("build"),
            binary: field("binary"),
        }
    }
}

/// Whether version `a` is older than `b`, comparing dotted numeric parts.
pub(crate) fn version_older(a: &str, b: &str) -> bool {
    let parts = |v: &str| -> Vec<u64> {
        v.split(|c: char| !c.is_ascii_digit())
            .filter(|p| !p.is_empty())
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    };
    parts(a) < parts(b)
}

/// What a daemon answered to `hello`.
pub enum Hello {
    /// Same golem: the stream is ready for a `submit`.
    Ready(UnixStream),
    /// The daemon is finishing its work before it exits.
    Draining {
        daemon: Identity,
        runs: u64,
        sessions: u64,
    },
    /// The daemon is an older version, or another build of this version.
    Stale {
        stream: UnixStream,
        daemon: Identity,
    },
    /// The daemon is a newer version than this client.
    Newer { daemon: Identity },
}

/// Why `hello` got no answer.
#[derive(Debug)]
pub enum HelloFailure {
    /// Nothing listens on the socket: no file, or a file nothing accepts on.
    Absent,
    /// Something accepted the connection but did not answer properly. It may
    /// be a daemon under load, so its socket is not stale.
    Unresponsive(anyhow::Error),
}

/// How long a daemon has to answer `hello` before it counts as
/// unresponsive.
pub const HELLO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Introduce `me` to the daemon on `path`, which has `timeout` to answer.
pub async fn hello(
    path: &Path,
    me: &Identity,
    timeout: std::time::Duration,
) -> std::result::Result<Hello, HelloFailure> {
    let stream = match UnixStream::connect(path).await {
        Ok(stream) => stream,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Err(HelloFailure::Absent)
        }
        Err(e) => return Err(HelloFailure::Unresponsive(e.into())),
    };
    exchange_hello(stream, me, timeout)
        .await
        .map_err(HelloFailure::Unresponsive)
}

/// Connect to the daemon that is running, whatever its build, without
/// replacing or starting one: a named session lives in that daemon.
pub async fn attach(
    path: &Path,
    me: &Identity,
    timeout: std::time::Duration,
) -> Result<UnixStream> {
    check_socket_path(path).map_err(|m| anyhow::anyhow!(m))?;
    let mut stream = match UnixStream::connect(path).await {
        Ok(stream) => stream,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            anyhow::bail!("no golem daemon is running, so no session is open; start one with `golem session start`")
        }
        Err(e) => return Err(e).context("failed to connect to the golem daemon"),
    };
    let mut msg = me.to_json();
    msg["type"] = serde_json::json!("hello");
    stream
        .write_all(format!("{msg}\n").as_bytes())
        .await
        .context("failed to send hello")?;
    let line = read_reply_line(&mut stream, timeout)
        .await
        .context("no answer to hello")?;
    let reply: serde_json::Value =
        serde_json::from_str(line.trim()).context("invalid hello reply")?;
    if reply["type"] != "hello" {
        anyhow::bail!("the running golem daemon is too old for sessions: {line}");
    }
    Ok(stream)
}

async fn exchange_hello(
    mut stream: UnixStream,
    me: &Identity,
    timeout: std::time::Duration,
) -> Result<Hello> {
    let mut msg = me.to_json();
    msg["type"] = serde_json::json!("hello");
    stream
        .write_all(format!("{msg}\n").as_bytes())
        .await
        .context("failed to send hello")?;
    let line = read_reply_line(&mut stream, timeout)
        .await
        .context("no answer to hello")?;
    let reply: serde_json::Value =
        serde_json::from_str(line.trim()).context("invalid hello reply")?;
    if reply["type"] == "error"
        && reply["message"]
            .as_str()
            .is_some_and(|m| m.contains("unknown message type"))
    {
        // A golem from before the handshake. It cannot drain, but it exits
        // once its own run is done; until then it holds devices.
        return Ok(Hello::Draining {
            daemon: Identity {
                version: "older".into(),
                build: String::new(),
                binary: "unknown".into(),
            },
            runs: 1,
            sessions: 0,
        });
    }
    if reply["type"] != "hello" {
        anyhow::bail!("unexpected reply to hello: {line}");
    }
    let daemon = Identity::from_json(&reply);
    if reply["draining"].as_bool() == Some(true) {
        let runs = reply["runs"].as_u64().unwrap_or(0);
        let sessions = reply["sessions"].as_u64().unwrap_or(0);
        return Ok(Hello::Draining {
            daemon,
            runs,
            sessions,
        });
    }
    if daemon.version == me.version && daemon.build == me.build {
        return Ok(Hello::Ready(stream));
    }
    if version_older(&me.version, &daemon.version) {
        return Ok(Hello::Newer { daemon });
    }
    Ok(Hello::Stale { stream, daemon })
}

/// Ask the daemon on `stream` to finish its work and exit.
pub async fn drain(mut stream: UnixStream) -> Result<()> {
    stream
        .write_all(b"{\"type\":\"drain\"}\n")
        .await
        .context("failed to send drain")?;
    read_reply_line(&mut stream, HELLO_TIMEOUT)
        .await
        .context("no answer to drain")?;
    Ok(())
}

/// Read one newline-terminated line byte by byte, so nothing past it is
/// consumed from a stream the caller goes on using.
async fn read_reply_line(stream: &mut UnixStream, timeout: std::time::Duration) -> Result<String> {
    use tokio::io::AsyncReadExt;
    let mut line = Vec::new();
    let read = async {
        loop {
            let mut byte = [0u8; 1];
            if stream.read(&mut byte).await? == 0 {
                anyhow::bail!("connection closed");
            }
            if byte[0] == b'\n' {
                return Ok(());
            }
            line.push(byte[0]);
        }
    };
    tokio::time::timeout(timeout, read)
        .await
        .context("timed out")??;
    Ok(String::from_utf8_lossy(&line).into_owned())
}

/// Try to connect to the orchestrator listening on `path`.
///
/// Returns the connected stream if successful, or an error if no server
/// is running (socket doesn't exist or connection refused).
pub async fn try_connect(path: &Path) -> Result<UnixStream> {
    if !path.exists() {
        return Err(golem_events::coded(
            golem_events::FailureCode::HostOrchestratorIpc,
            anyhow::anyhow!("no socket at {}", path.display()),
        ));
    }

    let stream = UnixStream::connect(path)
        .await
        .with_context(|| format!("failed to connect to {}", path.display()))?;

    // Verify the server is alive with a ping
    let mut stream = stream;
    let msg = serde_json::json!({"type": "ping"});
    stream
        .write_all(format!("{}\n", msg).as_bytes())
        .await
        .context("failed to send ping")?;

    let mut reader = BufReader::new(&mut stream);
    let mut line = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        reader.read_line(&mut line),
    )
    .await
    .context("ping timeout")?
    .context("failed to read pong")?;

    if !line.contains("pong") {
        return Err(golem_events::coded(
            golem_events::FailureCode::HostOrchestratorIpc,
            anyhow::anyhow!("unexpected response to ping: {line}"),
        ));
    }

    // Reconnect since we consumed the stream in the ping check
    let stream = UnixStream::connect(path).await?;
    Ok(stream)
}

/// The orchestrator server.
///
/// Listens on a unix socket and handles client connections in a background
/// task. Every submit shares one ResourceManager AND one InstallCache, so
/// concurrent runs coordinate device allocation *and* skip install scripts
/// on devices where a previous submit already installed. Cache lifetime =
/// server lifetime.
pub struct OrchestratorServer {
    accept: tokio::task::JoinHandle<()>,
    path: PathBuf,
    /// False once [`stop_accepting`](Self::stop_accepting) has unlinked the
    /// socket: by then a new daemon may own a socket at the same path.
    owns_socket: std::sync::atomic::AtomicBool,
    shared: ServerShared,
    /// Count of connected clients.
    active_clients: std::sync::Arc<std::sync::atomic::AtomicU32>,
    /// When the last client disconnected, or when the server started; `None`
    /// while a client is connected.
    idle_since: std::sync::Arc<std::sync::Mutex<Option<std::time::Instant>>>,
}

/// Counts a run while it lives.
pub(crate) struct RunGuard(std::sync::Arc<std::sync::atomic::AtomicU64>);

impl RunGuard {
    fn new(counter: &std::sync::Arc<std::sync::atomic::AtomicU64>) -> Self {
        counter.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        RunGuard(counter.clone())
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// State every client handler shares.
#[derive(Clone)]
struct ServerShared {
    resource_mgr: std::sync::Arc<golem_devices::resource_manager::ResourceManager>,
    install_cache: golem_runner::installer::InstallCache,
    /// Set once any submit asks for `--keep-devices`: the daemon then leaves
    /// the devices it booted running when it exits.
    keep_devices: std::sync::Arc<std::sync::atomic::AtomicBool>,
    identity: std::sync::Arc<Identity>,
    /// Set by a newer client's `drain`: refuse new work, exit when the
    /// running work is done.
    draining: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Submits in progress.
    active_runs: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Open sessions.
    active_sessions: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// The sessions opened by name, which outlive their connection.
    named: crate::session_ipc::Named,
    /// The cap on the devices that sessions hold.
    session_slots: std::sync::Arc<crate::session::Slots>,
    /// The dev servers started for `--dev` runs.
    dev_servers: crate::dev_server::DevServers,
    /// The update servers of apps with `updates` set.
    updates_servers: crate::updates::UpdatesServers,
    /// Each run's token, for the run viewer.
    runs: std::sync::Arc<crate::viewer::Runs>,
    /// The run viewer's HTTP server, started by the first `viewer` message.
    viewer: std::sync::Arc<crate::viewer::server::Viewer>,
}

/// The user's `[viewer]` config; the defaults, with a warning, when it does
/// not read.
fn viewer_config() -> crate::viewer::Config {
    match crate::viewer::user_config_path().and_then(|p| crate::viewer::Config::read(&p)) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("  [viewer] {e:#}; using the defaults");
            crate::viewer::Config::default()
        }
    }
}

impl OrchestratorServer {
    /// The resource manager every submit allocates devices from.
    pub fn resource_mgr(
        &self,
    ) -> &std::sync::Arc<golem_devices::resource_manager::ResourceManager> {
        &self.shared.resource_mgr
    }

    /// Whether any submit so far asked to keep the devices golem booted.
    pub fn keep_devices(&self) -> bool {
        self.shared
            .keep_devices
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether a newer client asked this daemon to drain and no run is
    /// left: time to exit.
    pub fn drained(&self) -> bool {
        use std::sync::atomic::Ordering;
        self.shared.draining.load(Ordering::Acquire)
            && self.shared.active_runs.load(Ordering::Acquire) == 0
            && self.shared.active_sessions.load(Ordering::Acquire) == 0
    }

    /// Hold a run open, as a submit in progress does. For tests.
    #[cfg(test)]
    pub(crate) fn begin_run(&self) -> RunGuard {
        RunGuard::new(&self.shared.active_runs)
    }

    /// How long no client has been connected, no session has been open
    /// and no tab has shown a run; zero while any holds.
    pub fn idle_for(&self) -> std::time::Duration {
        let Ok(mut since) = self.idle_since.lock() else {
            return std::time::Duration::ZERO;
        };
        // A named session has no connection between its calls, and a tab
        // that shows a run has none to the socket.
        if self
            .shared
            .active_sessions
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
            || self.shared.viewer.viewers() > 0
            || self.shared.viewer.holds().detached()
        {
            if since.is_some() {
                *since = Some(std::time::Instant::now());
            }
            return std::time::Duration::ZERO;
        }
        since.map_or(std::time::Duration::ZERO, |since| since.elapsed())
    }

    /// Stop accepting connections and unlink the socket, so a client that
    /// connects from now on finds no daemon. Clients already connected keep
    /// their handlers.
    pub fn stop_accepting(&self) {
        self.accept.abort();
        if self
            .owns_socket
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// Wait until every connected client has disconnected.
    pub async fn wait_for_clients(&self) {
        use std::sync::atomic::Ordering;
        while self.active_clients.load(Ordering::Acquire) > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
}

impl Drop for OrchestratorServer {
    fn drop(&mut self) {
        self.stop_accepting();
    }
}

/// Start the orchestrator server on `path`.
///
/// Binds the unix socket and spawns a task that accepts connections and
/// handles their messages. Binding fails when a socket file already exists
/// at `path`: [`crate::daemon`] decides, under its lock, whether a leftover
/// socket is stale.
pub async fn start_server(path: &Path, identity: &Identity) -> Result<OrchestratorServer> {
    let listener = UnixListener::bind(path)
        .with_context(|| format!("failed to bind socket at {}", path.display()))?;

    let viewer = viewer_config();
    let runs = crate::viewer::Runs::open(crate::viewer::index_path(path), viewer.token_ttl);
    let shared = ServerShared {
        resource_mgr: std::sync::Arc::new(golem_devices::resource_manager::ResourceManager::new(
            golem_devices::concurrency::ConcurrencyConfig::default(),
        )),
        install_cache: golem_runner::installer::InstallCache::new(),
        keep_devices: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        identity: std::sync::Arc::new(identity.clone()),
        draining: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        active_runs: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        active_sessions: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        named: crate::session_ipc::Named::default(),
        session_slots: std::sync::Arc::new(crate::session::Slots::from_env()),
        dev_servers: crate::dev_server::DevServers::default(),
        updates_servers: crate::updates::UpdatesServers::new(serde_json::json!({
            "golem": identity.version,
            "binary": identity.binary,
            "socket": path.display().to_string(),
        })),
        runs: runs.clone(),
        viewer: std::sync::Arc::new(crate::viewer::server::Viewer::new(runs, viewer.bind)),
    };
    let active_clients = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let idle_since = std::sync::Arc::new(std::sync::Mutex::new(Some(std::time::Instant::now())));

    let sh = shared.clone();
    let ac = active_clients.clone();
    let idle = idle_since.clone();
    let accept = tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let sh = sh.clone();
                    let ac = ac.clone();
                    let idle = idle.clone();
                    ac.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    if let Ok(mut since) = idle.lock() {
                        *since = None;
                    }
                    tokio::spawn(async move {
                        handle_client(stream, &sh).await;
                        if ac.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1 {
                            if let Ok(mut since) = idle.lock() {
                                *since = Some(std::time::Instant::now());
                            }
                        }
                    });
                }
                Err(e) => {
                    eprintln!("  [orchestrator] accept error: {e}");
                    break;
                }
            }
        }
    });

    Ok(OrchestratorServer {
        accept,
        path: path.to_path_buf(),
        owns_socket: std::sync::atomic::AtomicBool::new(true),
        shared,
        active_clients,
        idle_since,
    })
}

/// Handle a single client connection.
/// One line to a client, with each secret value masked: everything the
/// daemon sends (run events, results, session replies) passes here.
pub(crate) fn wire_line(msg: &impl std::fmt::Display) -> Vec<u8> {
    let line = msg.to_string();
    let mut out = golem_common::secrets::mask(&line).into_owned().into_bytes();
    out.push(b'\n');
    out
}

async fn handle_client(stream: UnixStream, shared: &ServerShared) {
    let (reader, writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let writer = std::sync::Arc::new(tokio::sync::Mutex::new(writer));
    let mut line = String::new();
    // A client from before the handshake would submit relative paths and
    // no environment, which this daemon would resolve against its own.
    let mut greeted = false;
    let session = crate::session_ipc::ConnSession::default();
    // The runs a connected `golem serve` names, served until it goes.
    let mut viewer_hold: Option<crate::viewer::server::Hold> = None;

    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) => break, // client disconnected
            Ok(_) => {
                let json: serde_json::Value = match serde_json::from_str(line.trim()) {
                    Ok(v) => v,
                    Err(e) => {
                        let resp = serde_json::json!({"type": "error", "message": format!("invalid JSON: {e}")});
                        let mut w = writer.lock().await;
                        let _ = w.write_all(&wire_line(&resp)).await;
                        continue;
                    }
                };

                match json["type"].as_str() {
                    Some("hello") => {
                        greeted = true;
                        let mut resp = shared.identity.to_json();
                        resp["type"] = serde_json::json!("hello");
                        resp["pid"] = serde_json::json!(std::process::id());
                        resp["draining"] = serde_json::json!(shared
                            .draining
                            .load(std::sync::atomic::Ordering::Acquire));
                        resp["runs"] = serde_json::json!(shared
                            .active_runs
                            .load(std::sync::atomic::Ordering::Acquire));
                        resp["sessions"] = serde_json::json!(shared
                            .active_sessions
                            .load(std::sync::atomic::Ordering::Acquire));
                        let mut w = writer.lock().await;
                        let _ = w.write_all(&wire_line(&resp)).await;
                    }
                    Some("drain") => {
                        shared
                            .draining
                            .store(true, std::sync::atomic::Ordering::Release);
                        eprintln!("  [orchestrator] draining for a newer golem");
                        let mut w = writer.lock().await;
                        let _ = w.write_all(b"{\"type\":\"draining\"}\n").await;
                    }
                    Some("ping") => {
                        let mut w = writer.lock().await;
                        let _ = w.write_all(b"{\"type\":\"pong\"}\n").await;
                    }
                    Some("status") => {
                        let resp = serde_json::json!({
                            "type": "status",
                            "version": env!("CARGO_PKG_VERSION"),
                            "pid": std::process::id(),
                        });
                        let mut w = writer.lock().await;
                        let _ = w.write_all(&wire_line(&resp)).await;
                    }
                    Some("submit") if !greeted => {
                        let resp = serde_json::json!({
                            "type": "error",
                            "message": format!(
                                "this golem is older than the running daemon {} ({}); \
                                 upgrade it, or set GOLEM_SOCKET to use a separate daemon",
                                shared.identity.version, shared.identity.binary
                            ),
                        });
                        let mut w = writer.lock().await;
                        let _ = w.write_all(&wire_line(&resp)).await;
                    }
                    Some(kind) if greeted && kind.starts_with("session_") => {
                        crate::session_ipc::spawn(
                            json,
                            session.clone(),
                            crate::session_ipc::Resources {
                                resource_mgr: shared.resource_mgr.clone(),
                                install_cache: shared.install_cache.clone(),
                                slots: shared.session_slots.clone(),
                                sessions: shared.active_sessions.clone(),
                                runs: shared.runs.clone(),
                                viewer: shared.viewer.clone(),
                            },
                            shared.named.clone(),
                            writer.clone(),
                        );
                    }
                    Some("dev_server") if greeted => {
                        let _run = RunGuard::new(&shared.active_runs);
                        let acquired = match parse_dev_server_request(&json) {
                            Ok(req) => shared.dev_servers.acquire(&req).await,
                            Err(e) => Err(e),
                        };
                        let (how, lease) = match acquired {
                            Ok(a) => a,
                            Err(e) => {
                                let resp = serde_json::json!({
                                    "type": "error",
                                    "message": format!("{e:#}"),
                                });
                                let mut w = writer.lock().await;
                                let _ = w.write_all(&wire_line(&resp)).await;
                                continue;
                            }
                        };
                        let resp = serde_json::json!({
                            "type": "dev_server",
                            "acquired": match how {
                                crate::dev_server::Acquired::Reused => "reused",
                                crate::dev_server::Acquired::Joined => "joined",
                                crate::dev_server::Acquired::Started => "started",
                            },
                        });
                        {
                            let mut w = writer.lock().await;
                            let _ = w.write_all(&wire_line(&resp)).await;
                        }
                        // The lease lasts as long as the client's connection.
                        let mut exited = lease.as_ref().map(|l| l.exited.clone());
                        let mut rest = String::new();
                        loop {
                            tokio::select! {
                                read = reader.read_line(&mut rest) => match read {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) => rest.clear(),
                                },
                                status = server_exit(&mut exited) => {
                                    let resp = serde_json::json!({
                                        "type": "dev_server_exited",
                                        "status": status,
                                    });
                                    let mut w = writer.lock().await;
                                    let _ = w.write_all(&wire_line(&resp)).await;
                                    exited = None;
                                }
                            }
                        }
                        drop(lease);
                        return;
                    }
                    Some("viewer") if greeted => {
                        let tokens: Vec<String> = json["tokens"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|t| t.as_str().map(str::to_string))
                            .collect();
                        match json["detach_secs"].as_u64() {
                            Some(secs) => shared
                                .viewer
                                .detach(&tokens, std::time::Duration::from_secs(secs)),
                            None if viewer_hold.is_none() => {
                                viewer_hold = Some(shared.viewer.hold(tokens));
                            }
                            None => {}
                        }
                        let resp = match shared.viewer.start().await {
                            Ok(started) => serde_json::json!({
                                "type": "viewer",
                                "base_url": started.base_url,
                                "warnings": started.warnings,
                                "viewers": shared.viewer.viewers(),
                                "draining": shared
                                    .draining
                                    .load(std::sync::atomic::Ordering::Acquire),
                            }),
                            Err(e) => serde_json::json!({
                                "type": "error",
                                "message": format!("{e:#}"),
                            }),
                        };
                        let mut w = writer.lock().await;
                        let _ = w.write_all(&wire_line(&resp)).await;
                    }
                    Some("probe") if greeted => {
                        let resp = match crate::interactive::parse_probe_request(&json) {
                            Ok(req) => match crate::interactive::run_probe(&req).await {
                                Ok((report, device)) => serde_json::json!({
                                    "type": "probe_result",
                                    "device": device,
                                    "toon": golem_runner::probe::render_toon(&report),
                                    "report": golem_runner::probe::render_json(&report),
                                }),
                                Err(e) => serde_json::json!({
                                    "type": "error",
                                    "message": format!("{e:#}"),
                                }),
                            },
                            Err(e) => serde_json::json!({
                                "type": "error",
                                "message": format!("{e:#}"),
                            }),
                        };
                        let mut w = writer.lock().await;
                        let _ = w.write_all(&wire_line(&resp)).await;
                    }
                    Some("submit")
                        if shared.draining.load(std::sync::atomic::Ordering::Acquire) =>
                    {
                        let resp = serde_json::json!({
                            "type": "error",
                            "message": "the golem daemon is draining for a newer golem; run again",
                        });
                        let mut w = writer.lock().await;
                        let _ = w.write_all(&wire_line(&resp)).await;
                    }
                    Some("submit") => {
                        let _run = RunGuard::new(&shared.active_runs);
                        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
                        let submit = handle_submit(&json, shared, &writer, cancel_rx);
                        tokio::pin!(submit);
                        // The client sends nothing while its suite runs, so
                        // end-of-stream means it is gone (Ctrl-C, killed):
                        // cancel the suite rather than run it for nobody.
                        let mut rest = String::new();
                        loop {
                            tokio::select! {
                                () = &mut submit => break,
                                read = reader.read_line(&mut rest) => match read {
                                    Ok(0) | Err(_) => {
                                        let _ = cancel_tx.send(true);
                                        submit.await;
                                        return;
                                    }
                                    Ok(_) => rest.clear(),
                                },
                            }
                        }
                    }
                    Some(other) => {
                        let resp = serde_json::json!({"type": "error", "message": format!("unknown message type: {other}")});
                        let mut w = writer.lock().await;
                        let _ = w.write_all(&wire_line(&resp)).await;
                    }
                    None => {
                        let resp =
                            serde_json::json!({"type": "error", "message": "missing 'type' field"});
                        let mut w = writer.lock().await;
                        let _ = w.write_all(&wire_line(&resp)).await;
                    }
                }
            }
            Err(e) => {
                // Client disconnects mid-read are normal (especially
                // in-process clients drop the socket as soon as
                // submit_and_wait returns). Stay quiet unless --debug.
                if golem_common::is_debug() {
                    eprintln!("  [orchestrator] read error: {e}");
                }
                break;
            }
        }
    }
    session.disconnect().await;
}

/// The subset of `SuiteConfig` fields that are decoded purely from the
/// submit message's JSON `config` object. The remaining `SuiteConfig`
/// fields (project_apps, device_settings, project_record, stream_human)
/// come from non-JSON sources and are assembled at the call site.
struct SubmitConfigFields {
    platform_override: Option<golem_devices::Platform>,
    seed: Option<u64>,
    verbose: bool,
    debug: bool,
    no_perf: bool,
    no_teardown: bool,
    browser_headed: bool,
    keep_devices: bool,
    no_results: bool,
    start: Option<String>,
    output_dir: PathBuf,
    project_root: PathBuf,
    vars: Vec<(String, String)>,
    coverage_override: Option<golem_parser::CoverageStrategy>,
    a11y_override: Option<golem_parser::A11yLevel>,
    a11y_min_confidence_override: Option<f32>,
    rebuild: bool,
    no_build: bool,
    dev: bool,
    dev_port: u16,
    record: bool,
    no_record: bool,
    trace: bool,
    repeat: u32,
    max_concurrency: Option<usize>,
    max_device_wait: Option<std::time::Duration>,
    stub_fail_on_runs: Option<Vec<u32>>,
    profile: Option<String>,
    pin_udids: Option<Vec<String>>,
}

/// The run's `events.jsonl` in `output_dir`; none with `--no-results`, or
/// when it cannot be created, which does not fail the run.
fn open_event_log(
    output_dir: &std::path::Path,
    no_results: bool,
) -> Option<golem_report::event_log::EventLog> {
    if no_results {
        return None;
    }
    match golem_report::event_log::EventLog::create(output_dir) {
        Ok(log) => Some(log),
        Err(e) => {
            eprintln!(
                "  [orchestrator] could not create the event log in {}: {e}",
                output_dir.display()
            );
            None
        }
    }
}

/// Index the run in `output_dir` for the viewer under the token of
/// `run_history`, or under a new token for an `--output-dir` run. Failing
/// does not fail the run.
fn begin_viewer_run(
    runs: &std::sync::Arc<crate::viewer::Runs>,
    output_dir: &std::path::Path,
    history: &serde_json::Value,
) -> Option<crate::viewer::LiveRun> {
    let token = history["token"]
        .as_str()
        .filter(|t| golem_report::history::is_token(t))
        .map_or_else(
            || golem_report::history::new_token(std::time::SystemTime::now()),
            str::to_string,
        );
    match runs.begin(output_dir, &token) {
        Ok(live) => Some(live),
        Err(e) => {
            eprintln!(
                "  [orchestrator] could not write the run's token in {}: {e}",
                output_dir.display()
            );
            None
        }
    }
}

/// With `viewer.on`, start the viewer and return the URL that shows `run`,
/// and its token.
pub(crate) async fn watch(
    viewer: &crate::viewer::server::Viewer,
    run: Option<&crate::viewer::LiveRun>,
) -> Option<(String, String)> {
    let run = run?;
    let on = crate::viewer::user_config_path()
        .and_then(|path| crate::viewer::Config::read(&path))
        .map_or_else(
            |e| {
                eprintln!("  [viewer] {e:#}");
                false
            },
            |config| config.on,
        );
    if !on {
        return None;
    }
    match viewer.start().await {
        Ok(started) => Some((
            format!("{}/{}/", started.base_url, run.token()),
            run.token().to_string(),
        )),
        Err(e) => {
            eprintln!("  [viewer] could not start: {e:#}");
            None
        }
    }
}

/// For a submit with `run_history` (no `--output-dir`): create the run's
/// folder, locked as in progress, then prune the older runs. Neither step
/// fails the run; a folder that could not be created is created unlocked by
/// the first result write.
fn begin_run_history(
    history: &serde_json::Value,
    no_results: bool,
) -> Option<golem_report::history::RunLock> {
    let root = PathBuf::from(history["root"].as_str()?);
    let token = history["token"].as_str()?;
    if !golem_report::history::is_token(token) {
        eprintln!("  [orchestrator] run_history token {token:?} is not a run token; ignored");
        return None;
    }
    let lock = if no_results {
        None
    } else {
        match golem_report::history::begin_run(&root, token) {
            Ok((_, lock)) => Some(lock),
            Err(e) => {
                eprintln!(
                    "  [orchestrator] could not create the run folder under {}: {e}",
                    root.display()
                );
                None
            }
        }
    };
    let limits = golem_report::history::Limits {
        keep: history["keep"]
            .as_u64()
            .map(|n| usize::try_from(n).unwrap_or(usize::MAX)),
        max_age: history["max_age_secs"]
            .as_u64()
            .map(std::time::Duration::from_secs),
    };
    match golem_report::history::prune(&root, limits, std::time::SystemTime::now()) {
        Ok(pruned) => {
            for (path, e) in pruned.failed {
                eprintln!(
                    "  [orchestrator] could not delete old run {}: {e}",
                    path.display()
                );
            }
        }
        Err(e) => eprintln!(
            "  [orchestrator] could not list the runs in {}: {e}",
            root.display()
        ),
    }
    lock
}

/// Parse the submit message's `config` JSON object into the
/// JSON-derived `SuiteConfig` fields. Pure: no I/O except the
/// `project_root` default which reads `current_dir` when the field is
/// absent (mirroring the original inline logic exactly).
fn parse_submit_config(cfg: &serde_json::Value) -> SubmitConfigFields {
    let platform_override = cfg["platform"].as_str().and_then(|p| match p {
        "ios" => Some(golem_devices::Platform::Ios),
        "android" => Some(golem_devices::Platform::Android),
        _ => None,
    });
    let seed = cfg["seed"].as_u64();
    let verbose = cfg["verbose"].as_bool().unwrap_or(false);
    let debug = cfg["debug"].as_bool().unwrap_or(false);
    let no_perf = cfg["no_perf"].as_bool().unwrap_or(false);
    let no_teardown = cfg["no_teardown"].as_bool().unwrap_or(false);
    let browser_headed = cfg["browser_headed"].as_bool().unwrap_or(false);
    let keep_devices = cfg["keep_devices"].as_bool().unwrap_or(false);
    let no_results = cfg["no_results"].as_bool().unwrap_or(false);
    let start = cfg["start"].as_str().map(String::from);
    let output_dir: PathBuf = cfg["output_dir"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".golem/results"));
    let project_root: PathBuf = cfg["project_root"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let vars: Vec<(String, String)> = cfg["vars"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let pair = item.as_array()?;
                    let k = pair.first()?.as_str()?.to_string();
                    let v = pair.get(1)?.as_str()?.to_string();
                    Some((k, v))
                })
                .collect()
        })
        .unwrap_or_default();
    let coverage_override = cfg["coverage"].as_str().and_then(|c| match c {
        "one" => Some(golem_parser::CoverageStrategy::One),
        "min" => Some(golem_parser::CoverageStrategy::Min),
        "smart" => Some(golem_parser::CoverageStrategy::Smart),
        "full" => Some(golem_parser::CoverageStrategy::Full),
        _ => None,
    });
    let a11y_override = cfg["a11y"].as_str().and_then(|c| match c {
        "off" => Some(golem_parser::A11yLevel::Off),
        "critical" => Some(golem_parser::A11yLevel::Critical),
        "relaxed" => Some(golem_parser::A11yLevel::Relaxed),
        "strict" => Some(golem_parser::A11yLevel::Strict),
        _ => None,
    });
    let a11y_min_confidence_override = cfg["a11y_min_confidence"].as_f64().map(|v| v as f32);
    let rebuild = cfg["rebuild"].as_bool().unwrap_or(false);
    let no_build = cfg["no_build"].as_bool().unwrap_or(false);
    let dev = cfg["dev"].as_bool().unwrap_or(false);
    let dev_port = cfg["dev_port"].as_u64().unwrap_or(8081) as u16;
    let record = cfg["record"].as_bool().unwrap_or(false);
    let no_record = cfg["no_record"].as_bool().unwrap_or(false);
    let trace = cfg["trace"].as_bool().unwrap_or(false);
    let repeat = cfg["repeat"]
        .as_u64()
        .map(|n| n.clamp(1, 100) as u32)
        .unwrap_or(1);
    let max_device_wait = cfg["max_device_wait_ms"]
        .as_u64()
        .map(std::time::Duration::from_millis);
    // Stub mode: an array (possibly empty) activates stub mode; absent
    // (null / missing) means real devices. Values are 1-based run indices.
    let stub_fail_on_runs = cfg["stub_fail_on_runs"].as_array().map(|arr| {
        arr.iter()
            .filter_map(|v| v.as_u64().map(|n| n as u32))
            .collect()
    });
    let max_concurrency = cfg["max_concurrency"].as_u64().map(|n| n as usize);
    let profile = cfg["profile"].as_str().map(str::to_string);
    let pin_udids = cfg["pin_udids"].as_array().map(|arr| {
        arr.iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect()
    });

    SubmitConfigFields {
        platform_override,
        seed,
        verbose,
        debug,
        no_perf,
        no_teardown,
        browser_headed,
        keep_devices,
        no_results,
        start,
        output_dir,
        project_root,
        vars,
        coverage_override,
        a11y_override,
        a11y_min_confidence_override,
        rebuild,
        no_build,
        dev,
        dev_port,
        record,
        no_record,
        trace,
        repeat,
        max_concurrency,
        max_device_wait,
        stub_fail_on_runs,
        profile,
        pin_udids,
    }
}

/// A `dev_server` message's request.
fn parse_dev_server_request(
    msg: &serde_json::Value,
) -> Result<crate::dev_server::DevServerRequest> {
    let port = msg["port"]
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .context("dev_server: missing port")?;
    let command = msg["command"]
        .as_str()
        .context("dev_server: missing command")?
        .to_string();
    let env = msg["env"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|pair| {
            Some((
                pair.get(0)?.as_str()?.to_string(),
                pair.get(1)?.as_str()?.to_string(),
            ))
        })
        .collect();
    Ok(crate::dev_server::DevServerRequest {
        port,
        command,
        env,
        cwd: PathBuf::from(msg["cwd"].as_str().context("dev_server: missing cwd")?),
        log: PathBuf::from(msg["log"].as_str().context("dev_server: missing log")?),
        child_env: parse_child_env(msg),
    })
}

/// The exit status of the dev server `exited` watches. Pending for ever when
/// there is none to watch.
async fn server_exit(exited: &mut Option<tokio::sync::watch::Receiver<Option<String>>>) -> String {
    let Some(rx) = exited else {
        return std::future::pending().await;
    };
    let status = rx
        .wait_for(Option::is_some)
        .await
        .map(|s| s.clone().unwrap_or_default());
    match status {
        Ok(status) => status,
        Err(_) => std::future::pending().await,
    }
}

/// The client's environment and working directory from a submit's
/// `config`: `client_env` as `[[key, value], …]` and `client_cwd`. `None`
/// when the client sent no environment.
pub(crate) fn parse_child_env(cfg: &serde_json::Value) -> Option<golem_common::command::ChildEnv> {
    let vars = cfg["client_env"]
        .as_array()?
        .iter()
        .filter_map(|pair| {
            let pair = pair.as_array()?;
            Some((
                pair.first()?.as_str()?.to_string(),
                pair.get(1)?.as_str()?.to_string(),
            ))
        })
        .collect();
    Some(golem_common::command::ChildEnv {
        cwd: cfg["client_cwd"].as_str().map(PathBuf::from),
        vars,
    })
}

/// Handle a "submit" message: run the suite and stream events to the client.
async fn handle_submit(
    json: &serde_json::Value,
    shared: &ServerShared,
    writer: &std::sync::Arc<tokio::sync::Mutex<tokio::net::unix::OwnedWriteHalf>>,
    cancel: tokio::sync::watch::Receiver<bool>,
) {
    let paths: Vec<PathBuf> = json["flow_paths"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(PathBuf::from))
                .collect()
        })
        .unwrap_or_default();

    if paths.is_empty() {
        let resp = serde_json::json!({"type": "error", "message": "no flow_paths provided"});
        let mut w = writer.lock().await;
        let _ = w.write_all(&wire_line(&resp)).await;
        return;
    }

    let cfg = &json["config"];
    let SubmitConfigFields {
        platform_override,
        seed,
        verbose,
        debug,
        no_perf,
        no_teardown,
        browser_headed,
        keep_devices,
        no_results,
        start,
        output_dir,
        project_root,
        vars,
        coverage_override,
        a11y_override,
        a11y_min_confidence_override,
        rebuild,
        no_build,
        dev,
        dev_port,
        record,
        no_record,
        trace,
        repeat,
        max_concurrency,
        max_device_wait,
        stub_fail_on_runs,
        profile,
        pin_udids,
    } = parse_submit_config(cfg);
    if keep_devices {
        shared
            .keep_devices
            .store(true, std::sync::atomic::Ordering::Release);
    }

    // Held until this function returns, after the result files are written:
    // a run folder is in progress, and safe from pruning, while it is locked.
    let _run_lock = begin_run_history(&cfg["run_history"], no_results);
    let _live_run = (!no_results)
        .then(|| begin_viewer_run(&shared.runs, &output_dir, &cfg["run_history"]))
        .flatten();

    // Re-read the project's golem.toml from the client's project_root so
    // apps pick up bundle IDs, install scripts, and device defaults the
    // CLI saw locally. `ProjectAppConfig` isn't `Serialize`, so
    // round-tripping through the wire isn't practical — this is cheaper
    // anyway (one TOML parse per submit).
    let (project_config, _) = match crate::project::ProjectConfig::load_from(&project_root) {
        Ok(pc) => pc,
        Err(e) => {
            let resp = serde_json::json!({
                "type": "error",
                "message": format!("failed to load golem.toml under {}: {e}", project_root.display()),
            });
            let mut w = writer.lock().await;
            let _ = w.write_all(&wire_line(&resp)).await;
            return;
        }
    };

    // Create an event channel for streaming to the client.
    let (fwd_tx, fwd_rx) = golem_events::channel::event_channel();

    // Spawn a task that serializes events, writes them to the socket, and
    // logs them to the run's events.jsonl.
    let event_writer = writer.clone();
    let mut event_rx = fwd_rx.subscribe();
    drop(fwd_rx); // don't need the subscription factory after this
    let mut event_log = open_event_log(&output_dir, no_results);
    let stream_handle = tokio::spawn(async move {
        let mut client_gone = false;
        let mut missed = 0;
        while let Some(event) = golem_events::channel::recv_lossy(&mut event_rx, &mut missed).await
        {
            if let Some(log) = event_log.as_mut() {
                if let Err(e) = log.write(&event) {
                    eprintln!(
                        "  [orchestrator] stopped writing {}: {e}",
                        log.path().display()
                    );
                    event_log = None;
                }
            }
            // The log outlives the client: a run goes on after a client
            // disconnects, and its log is what is left to read.
            if client_gone {
                continue;
            }
            let wire: golem_events::WireEvent = (&event).into();
            if let Ok(json_str) = serde_json::to_string(&wire) {
                let line = format!("{{\"type\":\"event\",\"event\":{json_str}}}");
                let mut w = event_writer.lock().await;
                if w.write_all(&wire_line(&line)).await.is_err() {
                    client_gone = true;
                }
            }
            if client_gone && event_log.is_none() {
                break;
            }
        }
        if missed > 0 {
            eprintln!(
                "  [orchestrator] fell behind the run and did not stream or log {missed} events"
            );
        }
    });

    let watched = watch(&shared.viewer, _live_run.as_ref()).await;
    if let Some((url, _)) = &watched {
        fwd_tx.emit(
            golem_events::DeviceId("suite".into()),
            golem_events::EventKind::WatchUrl { url: url.clone() },
        );
    }

    let config = SuiteConfig {
        platform: platform_override,
        seed,
        verbose,
        debug,
        no_perf,
        no_teardown,
        browser_headed,
        keep_devices,
        no_results,
        start,
        vars,
        output_dir,
        project_root,
        project_apps: project_config.apps,
        coverage_override,
        a11y_override,
        a11y_min_confidence_override,
        rebuild,
        no_build,
        dev,
        dev_port,
        device_settings: project_config.device_settings,
        record,
        no_record,
        project_record: project_config.options.record,
        trace,
        live: watched.as_ref().map(|(_, token)| {
            let holds = shared.viewer.holds().clone();
            let token = token.clone();
            golem_runner::capture::LiveFrames::new(std::sync::Arc::new(move || {
                holds.watched(&token)
            }))
        }),
        repeat,
        max_concurrency,
        max_device_wait,
        stub_fail_on_runs,
        profile,
        // Server doesn't do its own human streaming — client handles output.
        stream_human: false,
        child_env: parse_child_env(cfg).map(std::sync::Arc::new),
        handoff: None,
        pin_udids,
        updates_servers: shared.updates_servers.clone(),
    };

    let mut runner = SuiteRunner::with_resource_manager(
        config,
        shared.resource_mgr.clone(),
        shared.install_cache.clone(),
    );
    // Host-side code (devices, drivers) reports through the run's scope,
    // so its lines reach this client. The slot empties when the suite is
    // done: a task the run left behind must not hold the stream open.
    let diag_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(fwd_tx.clone())));
    let diag_scope = golem_common::diag::Scope {
        debug,
        sink: {
            let diag_tx = diag_tx.clone();
            std::sync::Arc::new(move |level, message: &str| {
                let tx = diag_tx.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if let Some(tx) = tx {
                    tx.emit(
                        golem_events::DeviceId("suite".into()),
                        golem_events::EventKind::HostDiagnostic {
                            level: match level {
                                golem_common::diag::Level::Info => golem_events::DiagLevel::Info,
                                golem_common::diag::Level::Warn => golem_events::DiagLevel::Warn,
                                golem_common::diag::Level::Debug => golem_events::DiagLevel::Debug,
                            },
                            message: message.to_string(),
                        },
                    );
                }
            })
        },
    };
    runner.event_forwarder = Some(fwd_tx);
    runner.cancel = Some(cancel);

    // `no_results` is already in scope (consumed by SuiteConfig
    // above). Re-read from cfg avoids ordering coupling with the
    // SuiteConfig construction site.
    let no_results_for_write = cfg["no_results"].as_bool().unwrap_or(false);
    let include_junit = cfg["include_junit"].as_bool().unwrap_or(false);

    let result = golem_common::diag::scope(diag_scope, runner.run_suite(&paths)).await;
    if let Some((_, token)) = &watched {
        shared
            .viewer
            .detach(std::slice::from_ref(token), crate::viewer::AFTER_RUN);
    }
    // Drop the runner (and its forwarder sender) to close the event stream.
    drop(runner);
    diag_tx.lock().unwrap_or_else(|e| e.into_inner()).take();
    let _ = stream_handle.await;

    // Server-side result-file writing. The daemon owns the FS (it
    // knows the client's output_dir and runs alongside the device
    // pool). Files written here include results.json / results.toon
    // / optionally results.xml, plus everything per-flow already
    // written under run_*/. Mirrors `main.rs`'s server-mode write
    // so daemon + standalone parity is preserved.
    let server_output_dir: PathBuf = cfg["output_dir"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".golem/results"));
    let rerun_ctx: golem_report::rerun::RerunContext =
        serde_json::from_value(cfg["rerun"].clone()).unwrap_or_default();
    let resp = match result {
        Ok(mut report) => {
            golem_report::rerun::fill_rerun_commands(&mut report, &rerun_ctx);
            if !no_results_for_write {
                if let Err(e) = golem_report::output::write_results_to_dir(
                    &report,
                    &server_output_dir,
                    include_junit,
                ) {
                    eprintln!("  [orchestrator] result-file write failed: {e:#}");
                }
            }
            serde_json::json!({
                "type": "done",
                "report": {
                    "total_duration_ms": report.total_duration_ms,
                    "flows": report.flows.iter().map(|f| {
                        serde_json::json!({
                            "flow_name": f.flow_name,
                            "success": f.success,
                            "failed": f.is_failed(),
                            "warnings": f.warnings,
                            "duration_ms": f.duration_ms,
                            "device_name": f.device_name,
                            "seed": f.seed,
                        })
                    }).collect::<Vec<_>>(),
                    "output_dir": server_output_dir.display().to_string(),
                    "include_junit": include_junit,
                },
                "queue_wait": queue_wait_json(&golem_common::host_queue::queue_wait_stats()),
            })
        }
        Err(e) => {
            serde_json::json!({"type": "error", "message": format!("suite failed: {e:#}")})
        }
    };
    let mut w = writer.lock().await;
    let _ = w.write_all(&wire_line(&resp)).await;
}

/// Submit work to a running orchestrator and wait for results.
///
/// Sends the flow paths and config, then reads a stream of events
/// followed by a final "done" message. Events are fed to a local
/// human renderer so the client controls its own output format.
/// Tuple-shaped return so callers can both inspect the materialised
/// suite report (for stdout-format rendering, flake tally, etc.) and
/// branch on overall pass/fail.
pub struct SubmitOutcome {
    pub report: golem_report::SuiteReport,
    pub all_passed: bool,
    /// The daemon's host-queue congestion over the run.
    pub queue_wait: golem_common::host_queue::QueueWaitStats,
    /// The `Results: <dir>` line, rendered for stderr; `None` when the run
    /// wrote no results. The caller prints it last, so `tail` shows it.
    pub results_line: Option<String>,
}

/// The host-queue stats for the `done` message. They are process-global,
/// so they live in the daemon, not in the client that renders them.
fn queue_wait_json(stats: &golem_common::host_queue::QueueWaitStats) -> serde_json::Value {
    serde_json::json!({
        "total_us": stats.total.as_micros() as u64,
        "per_class": stats.per_class.iter().map(|c| serde_json::json!({
            "class": c.class.label(),
            "waited_us": c.waited.as_micros() as u64,
            "count": c.count,
        })).collect::<Vec<_>>(),
    })
}

/// The inverse of [`queue_wait_json`]. Classes this build does not know are
/// dropped from the breakdown but still count toward the total.
fn queue_wait_from_json(v: &serde_json::Value) -> golem_common::host_queue::QueueWaitStats {
    use golem_common::host_queue::{ClassWait, OpClass, QueueWaitStats};
    let per_class = v["per_class"]
        .as_array()
        .map(|classes| {
            classes
                .iter()
                .filter_map(|c| {
                    let label = c["class"].as_str()?;
                    let class = OpClass::ALL.iter().copied().find(|k| k.label() == label)?;
                    Some(ClassWait {
                        class,
                        waited: std::time::Duration::from_micros(c["waited_us"].as_u64()?),
                        count: c["count"].as_u64()?,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    QueueWaitStats {
        per_class,
        total: std::time::Duration::from_micros(v["total_us"].as_u64().unwrap_or(0)),
    }
}

pub async fn submit_and_wait(
    mut stream: UnixStream,
    flow_paths: &[PathBuf],
    config: &serde_json::Value,
    verbose: bool,
    debug: bool,
    stream_human: bool,
) -> Result<SubmitOutcome> {
    let repeat = config["repeat"].as_u64().unwrap_or(1).max(1);
    let repeat_suffix = if repeat > 1 {
        format!(", {repeat} times")
    } else {
        String::new()
    };
    eprintln!(
        "  [orchestrator] client — submitting {} flow(s){repeat_suffix}",
        flow_paths.len()
    );

    // Send submit message
    let paths: Vec<String> = flow_paths.iter().map(|p| p.display().to_string()).collect();
    let msg = serde_json::json!({
        "type": "submit",
        "flow_paths": paths,
        "config": config,
    });
    stream
        .write_all(format!("{}\n", msg).as_bytes())
        .await
        .context("failed to send submit message")?;

    // Create local event channel for rendering.
    let (local_tx, local_rx) = golem_events::channel::event_channel();

    // Spawn local human renderer only when the user wants human
    // output. With `--output toon` (etc.) we skip the stream so
    // stderr stays quiet and the chosen non-human format lands on
    // stdout cleanly.
    let human_handle = if stream_human {
        let human_rx = local_rx.subscribe();
        Some(tokio::spawn(async move {
            golem_report::stream::stream_human(human_rx, verbose, true, debug).await;
        }))
    } else {
        None
    };

    // Spawn local accumulator.
    let accumulator = std::sync::Arc::new(tokio::sync::Mutex::new(
        golem_report::accumulator::ReportAccumulator::new(),
    ));
    let acc_clone = accumulator.clone();
    let acc_rx = local_rx.subscribe();
    let acc_handle = tokio::spawn(async move {
        golem_report::accumulator::accumulate_events(acc_rx, &acc_clone).await;
    });
    drop(local_rx);

    // The client sends absolute paths, because the daemon does not run in
    // this directory; paths under it are shown relative again, as the user
    // gave them.
    let cwd_prefix = std::env::current_dir()
        .ok()
        .map(|cwd| format!("{}/", cwd.display()));

    // Read streamed events and final result.
    let mut reader = BufReader::new(&mut stream);
    let mut line = String::new();
    let mut all_passed = true;
    let queue_wait;
    let mut results_line = None;

    loop {
        line.clear();
        reader
            .read_line(&mut line)
            .await
            .context("lost connection to orchestrator")?;

        if line.is_empty() {
            return Err(golem_events::coded(
                golem_events::FailureCode::HostOrchestratorIpc,
                anyhow::anyhow!("orchestrator disconnected unexpectedly"),
            ));
        }

        let mut response: serde_json::Value =
            serde_json::from_str(line.trim()).context("invalid JSON from orchestrator")?;
        if let Some(prefix) = &cwd_prefix {
            relativize(&mut response, prefix);
        }

        match response["type"].as_str() {
            Some("event") => {
                // Deserialize and re-emit locally.
                if let Ok(wire) =
                    serde_json::from_value::<golem_events::WireEvent>(response["event"].clone())
                {
                    let event = wire.into_event();
                    local_tx.emit(event.device_id, event.kind);
                }
            }
            Some("done") => {
                queue_wait = queue_wait_from_json(&response["queue_wait"]);
                // The daemon's verdict, which holds even for a failure the
                // event stream never carried.
                if let Some(flows) = response["report"]["flows"].as_array() {
                    for flow in flows {
                        if flow["failed"].as_bool() != Some(false) {
                            all_passed = false;
                        }
                    }
                }
                // Mirror server-mode's `Results: ...` line so clients
                // running against a daemon get the same UX.
                let report = &response["report"];
                let server_output_dir = report["output_dir"].as_str().unwrap_or("");
                if !server_output_dir.is_empty() {
                    let include_junit = report["include_junit"].as_bool().unwrap_or(false);
                    let formats = if include_junit {
                        "json, toon, xml"
                    } else {
                        "json, toon"
                    };
                    let use_color = std::io::IsTerminal::is_terminal(&std::io::stderr());
                    if use_color {
                        let abs = std::fs::canonicalize(server_output_dir)
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|_| server_output_dir.to_string());
                        let uri = file_uri_str(&abs);
                        results_line = Some(format!(
                            "             \x1b[2mResults: \x1b]8;;{uri}\x1b\\{server_output_dir}/\x1b]8;;\x1b\\  ({formats})\x1b[0m"
                        ));
                    } else {
                        results_line = Some(format!(
                            "             Results: {server_output_dir}/  ({formats})"
                        ));
                    }
                }
                break;
            }
            Some("error") => {
                let msg = response["message"].as_str().unwrap_or("unknown error");
                return Err(golem_events::coded(
                    golem_events::FailureCode::HostOrchestratorIpc,
                    anyhow::anyhow!("Orchestrator error: {msg}"),
                ));
            }
            _ => {
                // Ignore unknown message types for forward compatibility.
            }
        }
    }

    // Close event channel and wait for renderers.
    drop(local_tx);
    if let Some(h) = human_handle {
        let _ = h.await;
    }
    let _ = acc_handle.await;

    // Now safe to consume the accumulator: both readers above have
    // exited (broadcast channel closed when `local_tx` dropped). The
    // outer caller uses this report for stdout-format rendering and
    // exit-code logic — server-side file writes already happened
    // before the daemon emitted `done`.
    let acc = std::sync::Arc::try_unwrap(accumulator)
        .map_err(|_| anyhow::anyhow!("accumulator still has live refs"))?
        .into_inner();
    let report = acc.into_suite_report();
    Ok(SubmitOutcome {
        report,
        all_passed,
        queue_wait,
        results_line,
    })
}

/// Add this process's environment and working directory to a request. The
/// daemon starts the processes the request needs (install scripts, `bash`,
/// `run`) with them, so they see the client's shell, not the environment
/// of whichever client started the daemon.
pub fn add_client_context(msg: &mut serde_json::Value) {
    let env: Vec<(String, String)> = std::env::vars().collect();
    msg["client_env"] = serde_json::json!(env);
    if let Ok(cwd) = std::env::current_dir() {
        msg["client_cwd"] = serde_json::json!(cwd.display().to_string());
    }
}

/// Send one request on `stream` and read its one-line reply. An `error`
/// reply becomes an `Err`.
pub async fn request(mut stream: UnixStream, msg: &serde_json::Value) -> Result<serde_json::Value> {
    stream
        .write_all(format!("{msg}\n").as_bytes())
        .await
        .context("failed to send the request")?;
    let mut line = String::new();
    BufReader::new(&mut stream)
        .read_line(&mut line)
        .await
        .context("lost connection to the golem daemon")?;
    let reply: serde_json::Value =
        serde_json::from_str(line.trim()).context("invalid reply from the golem daemon")?;
    if reply["type"] == "error" {
        return Err(golem_events::coded(
            golem_events::FailureCode::HostOrchestratorIpc,
            anyhow::anyhow!("{}", reply["message"].as_str().unwrap_or("unknown error")),
        ));
    }
    Ok(reply)
}

/// Strip `prefix` from every string in `value` that starts with it.
fn relativize(value: &mut serde_json::Value, prefix: &str) {
    match value {
        serde_json::Value::String(s) => {
            if let Some(rest) = s.strip_prefix(prefix) {
                *s = rest.to_string();
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(|v| relativize(v, prefix)),
        serde_json::Value::Object(map) => map.values_mut().for_each(|v| relativize(v, prefix)),
        _ => {}
    }
}

/// Build a `file://` URI from a string path with percent-encoding so
/// spaces and non-ASCII characters don't break OSC 8 hyperlinks.
/// Mirror of `main.rs::file_uri` for a string input — kept duplicate
/// rather than re-extracting because both crates avoid taking on a
/// utility module just for this two-callsite helper.
fn file_uri_str(path: &str) -> String {
    let mut out = String::from("file://");
    for &c in path.as_bytes() {
        let unreserved = c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_' | b'~' | b'/');
        if unreserved {
            out.push(c as char);
        } else {
            out.push_str(&format!("%{c:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // 1. A plain ASCII alphanumeric path keeps every byte and gains only the scheme.
    #[test]
    fn file_uri_str_plain_ascii_is_unchanged_after_scheme() {
        let uri = file_uri_str("/Users/dev/results");
        assert_eq!(
            uri, "file:///Users/dev/results",
            "plain ASCII path SHALL be appended verbatim after file://"
        );
    }

    // 2. The unreserved set (- . _ ~ /) SHALL pass through without percent-encoding.
    #[test]
    fn file_uri_str_unreserved_chars_pass_through() {
        let uri = file_uri_str("/a-b/c.d/e_f/g~h/");
        assert_eq!(
            uri, "file:///a-b/c.d/e_f/g~h/",
            "unreserved chars -._~/ SHALL not be percent-encoded"
        );
    }

    // 3. A space is reserved and SHALL be percent-encoded as %20.
    #[test]
    fn file_uri_str_space_is_percent_encoded() {
        let uri = file_uri_str("/a b");
        assert_eq!(
            uri, "file:///a%20b",
            "a space SHALL be encoded as %20 so OSC 8 links don't break"
        );
    }

    // 4. Reserved ASCII punctuation (e.g. % itself) SHALL be percent-encoded uppercase hex.
    #[test]
    fn file_uri_str_reserved_punctuation_is_uppercase_hex() {
        let uri = file_uri_str("a%b:c");
        assert_eq!(
            uri, "file://a%25b%3Ac",
            "reserved punctuation SHALL be encoded as uppercase two-digit hex"
        );
    }

    // 5. Multibyte UTF-8 (non-ASCII) SHALL be encoded per-byte, not per-char.
    #[test]
    fn file_uri_str_non_ascii_is_encoded_per_byte() {
        let uri = file_uri_str("/r\u{00e9}sum\u{00e9}.txt");
        assert_eq!(
            uri, "file:///r%C3%A9sum%C3%A9.txt",
            "each UTF-8 byte of a non-ASCII char SHALL be percent-encoded"
        );
    }

    // 6. An empty path yields just the scheme prefix.
    #[test]
    fn file_uri_str_empty_path_is_scheme_only() {
        let uri = file_uri_str("");
        assert_eq!(uri, "file://", "empty input SHALL produce just the scheme");
    }

    // 7. An empty config object SHALL produce all defaults (bools false,
    //    repeat 1, default output dir, current dir as project root, no overrides).
    #[test]
    fn parse_submit_config_empty_object_uses_defaults() {
        let cfg = serde_json::json!({});
        let f = parse_submit_config(&cfg);
        assert!(
            f.platform_override.is_none(),
            "absent platform SHALL be None"
        );
        assert!(f.seed.is_none(), "absent seed SHALL be None");
        assert!(
            !f.verbose && !f.debug && !f.no_perf,
            "absent bools SHALL default false"
        );
        assert!(
            !f.no_teardown && !f.keep_devices && !f.no_results,
            "absent bools SHALL default false"
        );
        assert!(f.start.is_none(), "absent start SHALL be None");
        assert_eq!(
            f.output_dir,
            PathBuf::from(".golem/results"),
            "absent output_dir SHALL default to .golem/results"
        );
        assert!(f.vars.is_empty(), "absent vars SHALL be empty");
        assert!(
            f.coverage_override.is_none(),
            "absent coverage SHALL be None"
        );
        assert!(
            f.a11y_min_confidence_override.is_none(),
            "absent a11y_min_confidence SHALL be None"
        );
        assert!(!f.rebuild && !f.no_build && !f.record && !f.no_record && !f.trace);
        assert!(!f.dev, "absent dev SHALL default false");
        assert_eq!(
            f.dev_port, 8081,
            "absent dev_port SHALL default to Metro's 8081"
        );
        assert_eq!(f.repeat, 1, "absent repeat SHALL default to 1");
        assert!(
            f.max_device_wait.is_none(),
            "absent max_device_wait SHALL be None"
        );
    }

    // A `--dev` run crosses the daemon socket as config JSON. The flag is
    // useless to the server unless both halves agree on the key names, and a
    // field added only to the client silently vanishes here.
    #[test]
    fn parse_submit_config_carries_dev_mode() {
        let f = parse_submit_config(&serde_json::json!({"dev": true, "dev_port": 19000}));
        assert!(f.dev, "dev SHALL survive the wire");
        assert_eq!(f.dev_port, 19000, "dev_port SHALL survive the wire");
    }

    // 8. Platform strings map to the matching enum; unknown strings map to None.
    #[test]
    fn parse_submit_config_platform_enum_mapping() {
        let ios = parse_submit_config(&serde_json::json!({"platform": "ios"}));
        assert_eq!(
            ios.platform_override,
            Some(golem_devices::Platform::Ios),
            "\"ios\" SHALL map to Platform::Ios"
        );
        let android = parse_submit_config(&serde_json::json!({"platform": "android"}));
        assert_eq!(
            android.platform_override,
            Some(golem_devices::Platform::Android),
            "\"android\" SHALL map to Platform::Android"
        );
        let bogus = parse_submit_config(&serde_json::json!({"platform": "web"}));
        assert!(
            bogus.platform_override.is_none(),
            "an unknown platform string SHALL map to None"
        );
    }

    // 9. Coverage strings map to each strategy; unknown strings map to None.
    #[test]
    fn parse_submit_config_coverage_enum_mapping() {
        use golem_parser::CoverageStrategy;
        let cases = [
            ("one", CoverageStrategy::One),
            ("min", CoverageStrategy::Min),
            ("smart", CoverageStrategy::Smart),
            ("full", CoverageStrategy::Full),
        ];
        for (s, expected) in cases {
            let f = parse_submit_config(&serde_json::json!({ "coverage": s }));
            assert_eq!(
                f.coverage_override,
                Some(expected),
                "coverage \"{s}\" SHALL map to its strategy"
            );
        }
        let bogus = parse_submit_config(&serde_json::json!({"coverage": "none"}));
        assert!(
            bogus.coverage_override.is_none(),
            "an unknown coverage string SHALL map to None"
        );
    }

    // 9b. a11y_min_confidence round-trips off the wire as an f32; absent → None.
    #[test]
    fn parse_submit_config_a11y_min_confidence() {
        let set = parse_submit_config(&serde_json::json!({"a11y_min_confidence": 0.7}));
        assert_eq!(
            set.a11y_min_confidence_override,
            Some(0.7_f32),
            "a11y_min_confidence SHALL round-trip as an f32"
        );
        let absent = parse_submit_config(&serde_json::json!({}));
        assert!(
            absent.a11y_min_confidence_override.is_none(),
            "absent a11y_min_confidence SHALL be None"
        );
    }

    // 10. repeat is clamped into [1, 100]: 0 -> 1, in-range passes through, >100 -> 100.
    #[test]
    fn parse_submit_config_repeat_is_clamped() {
        let zero = parse_submit_config(&serde_json::json!({"repeat": 0}));
        assert_eq!(zero.repeat, 1, "repeat 0 SHALL clamp up to 1");
        let mid = parse_submit_config(&serde_json::json!({"repeat": 42}));
        assert_eq!(mid.repeat, 42, "an in-range repeat SHALL pass through");
        let over = parse_submit_config(&serde_json::json!({"repeat": 9999}));
        assert_eq!(over.repeat, 100, "repeat above 100 SHALL clamp down to 100");
    }

    #[test]
    fn pin_udids_are_read_and_absent_means_any_device() {
        let f = parse_submit_config(&serde_json::json!({"pin_udids": ["A", "B"]}));
        assert_eq!(f.pin_udids, Some(vec!["A".to_string(), "B".to_string()]));
        assert_eq!(parse_submit_config(&serde_json::json!({})).pin_udids, None);
    }

    // 11. max_device_wait_ms becomes a Duration of that many milliseconds.
    #[test]
    fn parse_submit_config_max_device_wait_is_millis() {
        let f = parse_submit_config(&serde_json::json!({"max_device_wait_ms": 2500}));
        assert_eq!(
            f.max_device_wait,
            Some(std::time::Duration::from_millis(2500)),
            "max_device_wait_ms SHALL be read as milliseconds"
        );
    }

    // 12. vars decode only well-formed [k, v] string pairs; malformed entries are dropped.
    #[test]
    fn parse_submit_config_vars_keep_only_string_pairs() {
        let cfg = serde_json::json!({
            "vars": [
                ["KEY", "VALUE"],
                ["ONLY_KEY"],
                [1, 2],
                "not-an-array",
                ["K2", "V2"]
            ]
        });
        let f = parse_submit_config(&cfg);
        assert_eq!(
            f.vars,
            vec![
                ("KEY".to_string(), "VALUE".to_string()),
                ("K2".to_string(), "V2".to_string())
            ],
            "only well-formed [string, string] pairs SHALL be kept"
        );
    }

    // 13. output_dir and project_root honour explicit string values from the config.
    #[test]
    fn parse_submit_config_paths_honour_explicit_values() {
        let cfg = serde_json::json!({
            "output_dir": "/tmp/out",
            "project_root": "/tmp/proj"
        });
        let f = parse_submit_config(&cfg);
        assert_eq!(
            f.output_dir,
            PathBuf::from("/tmp/out"),
            "explicit output_dir SHALL be used verbatim"
        );
        assert_eq!(
            f.project_root,
            PathBuf::from("/tmp/proj"),
            "explicit project_root SHALL be used verbatim"
        );
    }

    #[tokio::test]
    async fn a_submit_without_hello_is_refused() {
        let dir = tempfile::Builder::new()
            .prefix("gis")
            .tempdir_in("/tmp")
            .expect("tempdir");
        let socket = dir.path().join("d.sock");
        let me = Identity {
            version: "1.2.3".into(),
            build: "b".into(),
            binary: "/opt/golem".into(),
        };
        let _server = start_server(&socket, &me).await.expect("server");
        let mut stream = UnixStream::connect(&socket).await.expect("connect");
        stream
            .write_all(b"{\"type\":\"submit\",\"flow_paths\":[\"x\"],\"config\":{}}\n")
            .await
            .expect("write");
        let reply = read_reply_line(&mut stream, HELLO_TIMEOUT)
            .await
            .expect("reply");
        assert!(
            reply.contains("older than the running daemon 1.2.3 (/opt/golem)"),
            "{reply}"
        );
        assert!(reply.contains("GOLEM_SOCKET"), "{reply}");
    }

    #[test]
    fn relativize_strips_the_prefix_from_nested_strings_only() {
        let mut v = serde_json::json!({
            "path": "/proj/.golem/results/a.png",
            "list": ["/proj/x", "/other/y", "/projx/z"],
            "n": 3,
            "msg": "wrote /proj/a",
        });
        relativize(&mut v, "/proj/");
        assert_eq!(
            v,
            serde_json::json!({
                "path": ".golem/results/a.png",
                "list": ["x", "/other/y", "/projx/z"],
                "n": 3,
                "msg": "wrote /proj/a",
            })
        );
    }

    #[test]
    fn queue_wait_stats_round_trip_the_wire() {
        use golem_common::host_queue::{ClassWait, OpClass, QueueWaitStats};
        let stats = QueueWaitStats {
            per_class: vec![ClassWait {
                class: OpClass::Install,
                waited: std::time::Duration::from_millis(1500),
                count: 2,
            }],
            total: std::time::Duration::from_millis(1500),
        };
        let back = queue_wait_from_json(&queue_wait_json(&stats));
        assert_eq!(back.total, stats.total);
        assert_eq!(back.per_class.len(), 1);
        assert_eq!(back.per_class[0].class, OpClass::Install);
        assert_eq!(back.per_class[0].count, 2);
        assert!(queue_wait_from_json(&serde_json::Value::Null).is_zero());
    }

    #[test]
    fn a_socket_path_longer_than_the_os_allows_is_refused() {
        assert!(check_socket_path(Path::new("/tmp/golem.sock")).is_ok());
        let long = PathBuf::from(format!("/tmp/{}/d.sock", "x".repeat(120)));
        let err = check_socket_path(&long).expect_err("too long");
        assert!(
            err.starts_with(&format!(
                "the daemon socket path is {} bytes, and this system allows {MAX_SOCKET_PATH}",
                long.as_os_str().len()
            )),
            "{err}"
        );
    }

    // 15. socket_path_in builds `<base>/.golem/golem.sock` under the
    //     supplied base and materializes the `.golem` directory.
    #[test]
    fn socket_path_in_builds_path_under_supplied_base() {
        let base = std::env::temp_dir().join(format!("golem-sockpath-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let sock = socket_path_in(&base);

        assert_eq!(
            sock,
            base.join(".golem").join("golem.sock"),
            "socket_path_in SHALL build <base>/.golem/golem.sock"
        );
        assert!(
            base.join(".golem").is_dir(),
            "socket_path_in SHALL create the .golem directory under the base"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A daemon that answers a submit with `done` and nothing else.
    async fn fake_daemon(server: UnixStream, flows: serde_json::Value) {
        let (read, mut write) = server.into_split();
        let mut submit = String::new();
        BufReader::new(read)
            .read_line(&mut submit)
            .await
            .expect("read submit");
        let done = serde_json::json!({
            "type": "done",
            "report": { "flows": flows, "total_duration_ms": 0 },
        });
        write
            .write_all(&wire_line(&done))
            .await
            .expect("write done");
    }

    async fn submit_to(flows: serde_json::Value) -> SubmitOutcome {
        let (client, server) = UnixStream::pair().expect("pair");
        let daemon = tokio::spawn(fake_daemon(server, flows));
        let outcome = submit_and_wait(
            client,
            &[PathBuf::from("x.test.toml")],
            &serde_json::json!({}),
            false,
            false,
            false,
        )
        .await
        .expect("submit");
        daemon.await.expect("daemon");
        outcome
    }

    #[tokio::test]
    async fn a_failure_only_the_daemon_knows_of_still_fails_the_run() {
        // No event carried this failure, so the events build no failed flow;
        // only the daemon's verdict in `done` says so.
        let outcome = submit_to(serde_json::json!([
            { "flow_name": "x.test", "success": false, "failed": true }
        ]))
        .await;
        assert!(outcome.report.flows.is_empty());
        assert!(!outcome.all_passed);
    }

    #[tokio::test]
    async fn a_skipped_flow_does_not_fail_the_run() {
        let outcome = submit_to(serde_json::json!([
            { "flow_name": "a", "success": true, "failed": false },
            { "flow_name": "b", "success": false, "failed": false }
        ]))
        .await;
        assert!(outcome.all_passed);
    }
}
