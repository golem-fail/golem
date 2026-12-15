//! The JS dev servers the daemon starts for `golem run --dev`.
//!
//! An `[[apps]]` entry's `dev_server` command runs only when no server
//! answers on the dev port. The daemon owns what it starts, not the run that
//! asked: each `--dev` run holds a lease for as long as it is connected, and
//! the daemon stops a server it started when the last lease ends. A server
//! that was already running belongs to whoever started it, and golem leaves
//! it alone.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::watch;

/// How long a probe of the dev port may take.
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// What a run asks for: a server on `port`, started by `command` if none
/// answers there.
#[derive(Debug, Clone)]
pub struct DevServerRequest {
    pub port: u16,
    pub command: String,
    /// `dev_server_env`, added to the client's environment.
    pub env: Vec<(String, String)>,
    /// The project root, where the command runs.
    pub cwd: PathBuf,
    /// Where the server's output goes.
    pub log: PathBuf,
    /// The client's environment, which the command inherits.
    pub child_env: Option<golem_common::command::ChildEnv>,
}

/// How a run got its server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Acquired {
    /// A server golem did not start answered on the port.
    Reused,
    /// A server the daemon started for an earlier run, still running.
    Joined,
    /// The daemon started the command for this run.
    Started,
}

struct Owned {
    pgid: i32,
    leases: usize,
    exited: watch::Receiver<Option<String>>,
}

/// The servers the daemon started, by port.
#[derive(Clone, Default)]
pub struct DevServers {
    owned: Arc<Mutex<HashMap<u16, Owned>>>,
    /// Serializes acquires, so two runs that find the port closed at once
    /// start one server between them.
    acquiring: Arc<tokio::sync::Mutex<()>>,
}

/// A run's hold on a server the daemon started. Dropping the last one stops
/// the server.
pub struct Lease {
    servers: DevServers,
    port: u16,
    /// The server's process group: a lease on a server that exited must not
    /// count against the one started in its place.
    pgid: i32,
    /// Becomes `Some(status)` when the server exits.
    pub exited: watch::Receiver<Option<String>>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.servers.release(self.port, self.pgid);
    }
}

impl DevServers {
    /// Find or start the server `req` asks for. A lease comes back only for
    /// a server the daemon owns.
    pub async fn acquire(&self, req: &DevServerRequest) -> Result<(Acquired, Option<Lease>)> {
        let _turn = self.acquiring.lock().await;
        if let Some(lease) = self.join(req.port) {
            return Ok((Acquired::Joined, Some(lease)));
        }
        if port_answers(req.port).await {
            return Ok((Acquired::Reused, None));
        }
        let (pgid, exited) = spawn(req)?;
        self.lock().insert(
            req.port,
            Owned {
                pgid,
                leases: 1,
                exited: exited.clone(),
            },
        );
        Ok((
            Acquired::Started,
            Some(Lease {
                servers: self.clone(),
                port: req.port,
                pgid,
                exited,
            }),
        ))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u16, Owned>> {
        self.owned.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A new lease on the server the daemon runs on `port`. One that exited
    /// is forgotten, so the caller starts it again.
    fn join(&self, port: u16) -> Option<Lease> {
        let mut owned = self.lock();
        let server = owned.get_mut(&port)?;
        if server.exited.borrow().is_some() {
            owned.remove(&port);
            return None;
        }
        server.leases += 1;
        Some(Lease {
            servers: self.clone(),
            port,
            pgid: server.pgid,
            exited: server.exited.clone(),
        })
    }

    fn release(&self, port: u16, pgid: i32) {
        let mut owned = self.lock();
        let Some(server) = owned.get_mut(&port).filter(|s| s.pgid == pgid) else {
            return;
        };
        server.leases = server.leases.saturating_sub(1);
        if server.leases == 0 {
            let pgid = server.pgid;
            owned.remove(&port);
            stop_group(pgid);
        }
    }

    /// Leases held on `port`'s server, for tests.
    #[cfg(test)]
    fn leases(&self, port: u16) -> usize {
        self.lock().get(&port).map_or(0, |s| s.leases)
    }
}

/// Whether anything accepts a connection on `port` at localhost.
async fn port_answers(port: u16) -> bool {
    for host in ["127.0.0.1", "::1"] {
        let connect = tokio::net::TcpStream::connect((host, port));
        if let Ok(Ok(_)) = tokio::time::timeout(PROBE_TIMEOUT, connect).await {
            return true;
        }
    }
    false
}

/// Start `req.command` in its own process group, with its output in
/// `req.log`. Returns the group id and a watch that becomes the exit status.
fn spawn(req: &DevServerRequest) -> Result<(i32, watch::Receiver<Option<String>>)> {
    if let Some(dir) = req.log.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let log = std::fs::File::create(&req.log)
        .with_context(|| format!("creating the dev server log {}", req.log.display()))?;
    let err = log.try_clone()?;
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c").arg(&req.command);
    if let Some(env) = &req.child_env {
        env.apply(&mut cmd);
    }
    cmd.current_dir(&req.cwd)
        .envs(req.env.iter().map(|(k, v)| (k, v)))
        // Expo CLI and the React Native CLI start on this port by default.
        .env("RCT_METRO_PORT", req.port.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(err)
        .process_group(0);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("starting the dev server `{}`", req.command))?;
    let pgid = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .context("the dev server exited as it started")?;
    let (tx, rx) = watch::channel(None);
    tokio::spawn(async move {
        let status = match child.wait().await {
            Ok(s) => s.to_string(),
            Err(e) => format!("unknown ({e})"),
        };
        let _ = tx.send(Some(status));
    });
    Ok((pgid, rx))
}

/// Stop the server's whole process group: `expo start` runs Metro in a child
/// of its own, which a signal to the shell alone would leave running.
fn stop_group(pgid: i32) {
    // SAFETY: killpg takes no pointers; a stale group id fails with ESRCH.
    unsafe {
        libc::killpg(pgid, libc::SIGTERM);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(port: u16, command: &str, dir: &std::path::Path) -> DevServerRequest {
        DevServerRequest {
            port,
            command: command.to_string(),
            env: vec![("GOLEM_TEST_VALUE".to_string(), "from-env".to_string())],
            cwd: dir.to_path_buf(),
            log: dir.join("dev-server.log"),
            child_env: None,
        }
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bind")
            .local_addr()
            .expect("addr")
            .port()
    }

    #[tokio::test]
    async fn a_server_already_on_the_port_is_reused_and_not_leased() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let dir = tempfile::tempdir().expect("tempdir");
        let servers = DevServers::default();
        let (how, lease) = servers
            .acquire(&request(port, "exit 1", dir.path()))
            .await
            .expect("acquire");
        assert_eq!(how, Acquired::Reused);
        assert!(
            lease.is_none(),
            "golem SHALL not own a server it did not start"
        );
        assert!(!dir.path().join("dev-server.log").exists());
    }

    #[tokio::test]
    async fn a_started_server_is_shared_and_stops_after_the_last_lease() {
        let port = free_port();
        let dir = tempfile::tempdir().expect("tempdir");
        let servers = DevServers::default();
        let req = request(
            port,
            "echo \"$GOLEM_TEST_VALUE $RCT_METRO_PORT\"; exec sleep 30",
            dir.path(),
        );

        let (how, first) = servers.acquire(&req).await.expect("first");
        assert_eq!(how, Acquired::Started);
        let first = first.expect("lease");
        let log = dir.path().join("dev-server.log");
        for _ in 0..100 {
            if std::fs::read_to_string(&log).is_ok_and(|l| l.ends_with('\n')) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let (how, second) = servers.acquire(&req).await.expect("second");
        assert_eq!(how, Acquired::Joined, "a second run SHALL share the server");
        assert_eq!(servers.leases(port), 2);

        drop(second);
        assert_eq!(servers.leases(port), 1);
        assert!(
            first.exited.borrow().is_none(),
            "the server SHALL outlive one of two runs"
        );

        let mut exited = first.exited.clone();
        drop(first);
        tokio::time::timeout(Duration::from_secs(5), exited.wait_for(Option::is_some))
            .await
            .expect("the server SHALL stop after the last lease")
            .expect("watch");
        let log = std::fs::read_to_string(&log).expect("log");
        assert_eq!(log.trim(), format!("from-env {port}"));
    }

    #[tokio::test]
    async fn a_server_that_exited_is_started_again() {
        let port = free_port();
        let dir = tempfile::tempdir().expect("tempdir");
        let servers = DevServers::default();
        let req = request(port, "exit 3", dir.path());
        let (_, lease) = servers.acquire(&req).await.expect("first");
        let mut lease = lease.expect("lease");
        let status = tokio::time::timeout(
            Duration::from_secs(5),
            lease.exited.wait_for(Option::is_some),
        )
        .await
        .expect("exit")
        .expect("watch")
        .clone();
        assert!(status.is_some_and(|s| s.contains('3')));
        let (how, again) = servers.acquire(&req).await.expect("again");
        assert_eq!(how, Acquired::Started);
        drop(lease);
        assert_eq!(
            servers.leases(port),
            1,
            "the dead server's lease SHALL not count against its replacement"
        );
        drop(again);
    }
}
