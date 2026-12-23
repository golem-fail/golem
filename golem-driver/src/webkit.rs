//! WebKit Inspector Protocol client for iOS WebView DOM access (simulator).
//!
//! Connects to the iOS simulator's WebKit Inspector service via Unix domain
//! socket, performs the binary plist RPC handshake, and evaluates JavaScript
//! in WKWebView pages — the same `IntersectionObserver` DOM traversal used
//! by the Android CDP path.
//!
//! Flow:
//! 1. Discover the inspector socket via glob on `/private/tmp/com.apple.launchd.*`
//! 2. Connect and perform the RPC handshake (reportIdentifier → listing → socketSetup)
//! 3. Send `Runtime.evaluate` with DOM traversal JS via `_rpc_forwardSocketData:`
//! 4. Returns JSON tree matching the companion format (with visible_bounds)
//!
//! Physical device support (usbmuxd + lockdown TLS) is a future extension —
//! the transport is behind a trait to allow swapping the underlying stream.

use anyhow::{Context, Result};
use std::path::PathBuf;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

// ---------------------------------------------------------------------------
// Socket discovery
// ---------------------------------------------------------------------------

/// Find WebKit Inspector Unix domain socket candidates for the iOS simulator.
///
/// The simulator's launchd publishes sockets under per-session directories.
/// Apple moved the base path across macOS releases:
/// - macOS 14 (Sonoma) / Xcode 15 and earlier: `/private/tmp/com.apple.launchd.*/`
/// - macOS 15 (Sequoia) / Xcode 26 and later: `/private/var/tmp/com.apple.launchd.*/`
///
/// Stale sockets from prior sim sessions accumulate in both paths. We search
/// both and let the caller probe each — stale sockets fail `connect()` fast
/// (no listener), so the extra candidates cost no meaningful time.
pub(crate) async fn find_inspector_sockets() -> Vec<PathBuf> {
    let bases = [
        PathBuf::from("/private/var/tmp"),
        PathBuf::from("/private/tmp"),
    ];
    let mut candidates = Vec::new();
    for base in &bases {
        let mut entries = match tokio::fs::read_dir(base).await {
            Ok(e) => e,
            Err(_) => continue,
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with("com.apple.launchd.") {
                let socket_path = entry.path().join("com.apple.webinspectord_sim.socket");
                if tokio::fs::metadata(&socket_path).await.is_ok() {
                    candidates.push(socket_path);
                }
            }
        }
    }
    candidates
}

/// Find inspector sockets owned by the simulator with the given UDID.
///
/// When multiple simulators are booted (e.g. iPhone + iPad in a multi-flow
/// run) every booted sim has its own `com.apple.launchd.*/com.apple.webinspectord_sim.socket`.
/// Without filtering, two drivers concurrently calling `connect()` can both
/// pick the same socket — first one wins, the second ends up driving the
/// wrong WebView. Filter by walking `lsof` to find the `launchd_sim` PID
/// holding each socket, then querying each PID's full command line
/// (`Devices/{UDID}/...` is part of the launchd_sim args).
///
/// Falls back to the unfiltered list when `lsof` / `ps` are unavailable
/// or the UDID can't be resolved — same behaviour as before for the
/// single-sim case.
pub(crate) async fn find_inspector_sockets_for_udid(udid: &str) -> Vec<PathBuf> {
    // Each booted simulator's `launchd_sim` opens its inspector socket
    // and keeps it open. `lsof -U +c 0` lists every Unix socket with
    // its owning process — far more reliable than `read_dir` on
    // `/private/var/tmp`, which misses sandboxed sim dirs (the actual
    // inspector dir is created with permissions that exclude other
    // users from `read_dir`, even though the listening process holds
    // the socket open and we can `connect()` to it just fine).
    let live = enumerate_live_inspector_sockets().await;
    if live.is_empty() {
        // lsof unavailable or no booted sims — fall back to filesystem
        // discovery so single-sim hosts without `lsof` still work.
        return find_inspector_sockets().await;
    }
    let mut filtered = Vec::new();
    for (pid, socket) in &live {
        if pid_owns_udid(*pid, udid).await {
            filtered.push(socket.clone());
        }
    }
    if filtered.is_empty() {
        // No UDID match — return live sockets so the caller can still
        // probe (better than empty). Includes the case where ps
        // command-line lookups failed.
        live.into_iter().map(|(_, s)| s).collect()
    } else {
        filtered
    }
}

/// Enumerate `(launchd_sim PID, socket path)` pairs from `lsof -U +c 0`.
async fn enumerate_live_inspector_sockets() -> Vec<(u32, PathBuf)> {
    let output = match tokio::process::Command::new("lsof")
        .args(["-U", "+c", "0"])
        .output()
        .await
    {
        Ok(o) if o.status.success() => o,
        _ => return Vec::new(),
    };
    let text = String::from_utf8_lossy(&output.stdout);
    parse_lsof_inspector_lines(&text)
}

/// Parse `(launchd_sim PID, socket path)` pairs out of `lsof -U +c 0` output.
///
/// Pure helper extracted from [`enumerate_live_inspector_sockets`] so the
/// column/marker parsing can be unit-tested without spawning `lsof`.
fn parse_lsof_inspector_lines(text: &str) -> Vec<(u32, PathBuf)> {
    let mut pairs: Vec<(u32, PathBuf)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for line in text.lines() {
        if !line.contains("launchd_sim") || !line.contains("webinspectord_sim.socket") {
            continue;
        }
        let mut fields = line.split_whitespace();
        let _name = fields.next();
        let pid: u32 = match fields.next().and_then(|s| s.parse().ok()) {
            Some(p) => p,
            None => continue,
        };
        // The socket path is the last whitespace-delimited token. Slicing
        // from the last `/private/var/tmp/` (or `/private/tmp/`) marker
        // is more robust than counting columns.
        let path = match line.rfind("/private/").map(|i| &line[i..]) {
            Some(p) => PathBuf::from(p.trim()),
            None => continue,
        };
        if seen.insert((pid, path.clone())) {
            pairs.push((pid, path));
        }
    }
    pairs
}

/// Check whether a `launchd_sim` PID's command line names the given UDID.
///
/// `ps -p $PID -ww -o command=` returns one line, and `-ww` keeps the
/// arg vector intact for individual PIDs (the truncation that bites
/// `ps -ax` is per-row terminal-width, which only narrows the view —
/// not the actual command). We look for `Devices/{UDID}` as a substring.
async fn pid_owns_udid(pid: u32, udid: &str) -> bool {
    let output = match tokio::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-ww", "-o", "command="])
        .output()
        .await
    {
        Ok(o) if o.status.success() => o,
        _ => return false,
    };
    let text = String::from_utf8_lossy(&output.stdout);
    text.contains(&format!("Devices/{udid}"))
}

// ---------------------------------------------------------------------------
// Transport: framed binary plist over Unix socket
// ---------------------------------------------------------------------------

/// Simulator transport: 4-byte big-endian length-prefixed binary plist
/// messages over a Unix domain socket.
pub(crate) struct SimulatorTransport {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    /// Buffer for partial message reassembly (WIRPartialMessageKey).
    partial_buf: Vec<u8>,
}

impl SimulatorTransport {
    /// Connect to the inspector socket.
    pub(crate) async fn connect(path: &std::path::Path) -> Result<Self> {
        let stream = tokio::net::UnixStream::connect(path)
            .await
            .with_context(|| format!("failed to connect to {}", path.display()))?;
        let (reader, writer) = stream.into_split();
        Ok(Self {
            reader,
            writer,
            partial_buf: Vec::new(),
        })
    }

    /// Send a plist value as a length-prefixed binary plist message.
    async fn send_plist(&mut self, msg: &plist::Value) -> Result<()> {
        let mut buf = Vec::new();
        plist::to_writer_binary(&mut buf, msg).context("failed to serialize plist")?;
        let len = buf.len() as u32;
        self.writer.write_all(&len.to_be_bytes()).await?;
        self.writer.write_all(&buf).await?;
        self.writer.flush().await?;
        Ok(())
    }

    /// Receive a complete plist message, handling partial message reassembly.
    ///
    /// The WebKit Inspector protocol splits large messages using
    /// `WIRPartialMessageKey` (intermediate chunks) and `WIRFinalMessageKey`
    /// (last chunk). We accumulate partials and return the reassembled plist.
    async fn recv_plist(&mut self) -> Result<plist::Value> {
        loop {
            let msg = self.recv_raw_plist().await?;

            // Check for partial/final message keys
            if let Some(dict) = msg.as_dictionary() {
                if let Some(partial) = dict.get("WIRPartialMessageKey") {
                    if let Some(data) = partial.as_data() {
                        self.partial_buf.extend_from_slice(data);
                        continue; // Wait for more chunks
                    }
                }
                if let Some(final_part) = dict.get("WIRFinalMessageKey") {
                    if let Some(data) = final_part.as_data() {
                        self.partial_buf.extend_from_slice(data);
                        let reassembled: plist::Value = plist::from_bytes(&self.partial_buf)
                            .context("failed to parse reassembled plist")?;
                        self.partial_buf.clear();
                        return Ok(reassembled);
                    }
                }
            }

            // Not a partial message — return directly
            if !self.partial_buf.is_empty() {
                // Shouldn't happen: got a non-partial after partials without a final.
                // Clear buffer and return what we got.
                self.partial_buf.clear();
            }
            return Ok(msg);
        }
    }

    /// Read a single length-prefixed plist frame from the socket.
    async fn recv_raw_plist(&mut self) -> Result<plist::Value> {
        let mut len_buf = [0u8; 4];
        self.reader
            .read_exact(&mut len_buf)
            .await
            .context("failed to read plist length header")?;
        let len = u32::from_be_bytes(len_buf) as usize;

        if len == 0 {
            return Err(golem_events::coded(
                golem_events::FailureCode::DeviceWebviewComms,
                anyhow::anyhow!("WebKit Inspector: received zero-length message"),
            ));
        }
        if len > 64 * 1024 * 1024 {
            return Err(golem_events::coded(
                golem_events::FailureCode::DeviceWebviewComms,
                anyhow::anyhow!("WebKit Inspector message too large: {len} bytes"),
            ));
        }

        let mut buf = vec![0u8; len];
        self.reader
            .read_exact(&mut buf)
            .await
            .with_context(|| format!("failed to read plist body ({len} bytes)"))?;

        plist::from_bytes(&buf)
            .with_context(|| format!("failed to deserialize plist ({len} bytes)"))
    }
}

// ---------------------------------------------------------------------------
// RPC helpers
// ---------------------------------------------------------------------------

/// Build an RPC message dictionary: `{ "__selector": selector, "__argument": args }`.
fn build_rpc(selector: &str, args: plist::Dictionary) -> plist::Value {
    let mut msg = plist::Dictionary::new();
    msg.insert(
        "__selector".to_string(),
        plist::Value::String(selector.to_string()),
    );
    msg.insert("__argument".to_string(), plist::Value::Dictionary(args));
    plist::Value::Dictionary(msg)
}

/// Extract selector and argument from an incoming RPC message.
fn parse_rpc(msg: &plist::Value) -> Option<(&str, &plist::Dictionary)> {
    let dict = msg.as_dictionary()?;
    let selector = dict.get("__selector")?.as_string()?;
    let args = dict.get("__argument")?.as_dictionary()?;
    Some((selector, args))
}

/// Extract JSON message data from an `_rpc_applicationSentData:` message.
/// Only returns data destined for our sender_id.
fn extract_message_data(msg: &plist::Value, sender_id: &str) -> Option<String> {
    let (selector, args) = parse_rpc(msg)?;
    if selector != "_rpc_applicationSentData:" {
        return None;
    }
    // Check if this message is for us
    let dest = args.get("WIRDestinationKey")?.as_string()?;
    if dest != sender_id {
        return None;
    }
    // Extract the JSON data
    let data = args.get("WIRMessageDataKey")?;
    match data {
        plist::Value::Data(bytes) => String::from_utf8(bytes.clone()).ok(),
        plist::Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// WebKit Inspector client
// ---------------------------------------------------------------------------

/// What `select_page` found.
#[derive(Debug)]
pub(crate) struct PageSelection {
    pub choice: PageChoice,
    /// URLs of loaded pages another inspector client holds.
    pub held: Vec<String>,
    /// Loaded pages golem could open but not read, and why.
    pub unread: Vec<UnreadPage>,
}

#[derive(Debug)]
pub(crate) struct UnreadPage {
    pub url: String,
    pub reason: String,
}

/// The app's `WIRApplicationIdentifierKey`, when its bundle id is `bundle_id`.
/// With no bundle id, the foreground app's (`WIRIsApplicationActiveKey` 2).
fn app_id_if_bundle(app: &plist::Dictionary, bundle_id: &str) -> Option<String> {
    let bundle = app
        .get("WIRApplicationBundleIdentifierKey")
        .and_then(|v| v.as_string())?;
    let matches = if bundle_id.is_empty() {
        let foreground = app
            .get("WIRIsApplicationActiveKey")
            .and_then(|v| v.as_unsigned_integer())
            == Some(2);
        foreground && !bundle.contains("WebKit.WebContent")
    } else {
        bundle == bundle_id
    };
    if !matches {
        return None;
    }
    app.get("WIRApplicationIdentifierKey")
        .and_then(|v| v.as_string())
        .map(str::to_string)
}

/// A page in the app's inspector listing.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ListedPage {
    pub page_id: u64,
    pub url: String,
    /// Another inspector client (Safari's Web Inspector, another golem) has
    /// the page open. It answers only that client.
    pub held: bool,
}

/// Which page to read, after probing each candidate's `visibilityState`.
#[derive(Debug, PartialEq)]
pub(crate) enum PageChoice {
    One(u64),
    /// No page is on screen.
    None,
    /// This many pages report being on screen, and nothing says which
    /// WebView shows which.
    Ambiguous(usize),
}

impl ListedPage {
    fn is_blank(&self) -> bool {
        self.url.is_empty() || self.url == "about:blank"
    }

    /// Worth probing: a loaded page nobody else holds.
    pub(crate) fn is_candidate(&self) -> bool {
        !self.is_blank() && !self.held
    }
}

/// The pages of one `WIRListingKey`, without service workers. `own_connection`
/// is golem's connection id: a page it already has open is not held.
pub(crate) fn parse_listing(listing: &plist::Dictionary, own_connection: &str) -> Vec<ListedPage> {
    let mut pages: Vec<ListedPage> = listing
        .iter()
        .filter_map(|(key, val)| {
            let page = val.as_dictionary()?;
            let str_of = |k: &str| page.get(k).and_then(|v| v.as_string()).unwrap_or("");
            if str_of("WIRTypeKey") == "WIRTypeServiceWorker" {
                return None;
            }
            let page_id = page
                .get("WIRPageIdentifierKey")
                .and_then(|v| v.as_unsigned_integer())
                .or_else(|| key.parse::<u64>().ok())?;
            let holder = str_of("WIRConnectionIdentifierKey");
            Some(ListedPage {
                page_id,
                url: str_of("WIRURLKey").to_string(),
                held: !holder.is_empty() && holder != own_connection,
            })
        })
        .collect();
    pages.sort_by_key(|p| p.page_id);
    pages
}

/// The target id in a `Target.targetCreated` for the page itself. A page also
/// announces targets for its frames and workers, on some iOS versions (26.2)
/// before its own, and those don't run scripts for golem.
fn created_page_target(msg: &serde_json::Value) -> Option<&str> {
    if msg.get("method")?.as_str()? != "Target.targetCreated" {
        return None;
    }
    let info = msg.get("params")?.get("targetInfo")?;
    match info.get("type").and_then(|v| v.as_str()) {
        Some("page") | None => info.get("targetId")?.as_str(),
        Some(_) => None,
    }
}

/// Choose from each probed candidate's `document.visibilityState`. A page in
/// a window reports `visible` even when native UI covers it: occlusion is the
/// native tree's call, not this one's.
pub(crate) fn choose_page(probed: &[(u64, bool)]) -> PageChoice {
    let visible: Vec<u64> = probed
        .iter()
        .filter(|(_, v)| *v)
        .map(|(id, _)| *id)
        .collect();
    match visible.as_slice() {
        [] => PageChoice::None,
        [one] => PageChoice::One(*one),
        many => PageChoice::Ambiguous(many.len()),
    }
}

/// How long an inspector command waits while its page sends nothing.
const INSPECTOR_QUIET_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// How long a visibility probe waits for its page. A page that doesn't
/// answer is skipped, not waited on for the full inspector timeout.
const PAGE_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Safari, or the browser sheets an app shows: one page on screen at a time,
/// among pages that are the user's own tabs.
fn is_browser(bundle_id: &str) -> bool {
    bundle_id == crate::IOS_BROWSER || bundle_id == crate::ios::BROWSER_SHEET_BUNDLE
}

/// How long to wait for a listing golem asked for.
const LISTING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// High-level WebKit Inspector client. Manages the RPC handshake and
/// provides `evaluate_js()` for running JavaScript in a WKWebView page.
pub(crate) struct WebKitInspector {
    transport: SimulatorTransport,
    connection_id: String,
    bundle_id: String,
    app_id: String,
    /// The page open on this connection, if any.
    page_id: Option<u64>,
    sender_id: String,
    /// Target ID from Target.targetCreated (iOS 12.2+ protocol).
    target_id: Option<String>,
    next_cmd_id: u32,
}

impl WebKitInspector {
    /// Discover the simulator inspector socket, connect, find `bundle_id`'s
    /// app and open its page on screen. Tries each candidate socket until
    /// one works. Succeeds without a page open when none is on screen.
    ///
    /// `target_udid` constrains discovery to one simulator's socket when
    /// multiple sims are booted. `connection_id` is the driver's own, kept
    /// across reconnects, so a page golem still holds isn't taken for one
    /// another client holds.
    pub(crate) async fn connect(
        target_udid: Option<&str>,
        bundle_id: &str,
        connection_id: &str,
    ) -> Result<(Self, PageSelection)> {
        let candidates = match target_udid {
            Some(udid) => find_inspector_sockets_for_udid(udid).await,
            None => find_inspector_sockets().await,
        };
        if candidates.is_empty() {
            return Err(golem_events::coded(
                golem_events::FailureCode::DeviceWebviewComms,
                anyhow::anyhow!("no WebKit Inspector socket found — is a simulator running?"),
            ));
        }

        let mut last_err = None;
        for socket_path in &candidates {
            let transport = match SimulatorTransport::connect(socket_path).await {
                Ok(t) => t,
                Err(_) => continue, // Stale socket — try next
            };
            let mut inspector = Self {
                transport,
                connection_id: connection_id.to_string(),
                bundle_id: bundle_id.to_string(),
                app_id: String::new(),
                page_id: None,
                sender_id: String::new(),
                target_id: None,
                next_cmd_id: 1,
            };

            match inspector.handshake().await {
                Ok(pages) => match inspector.select_page(&pages).await {
                    Ok(selection) => return Ok((inspector, selection)),
                    Err(e) => last_err = Some(e),
                },
                Err(e) => {
                    golem_common::diag::debug(format!(
                        "[webkit] handshake failed on {}: {e}",
                        socket_path.display()
                    ));
                    last_err = Some(e);
                }
            }
        }

        Err(golem_events::coded(
            golem_events::FailureCode::DeviceWebviewComms,
            last_err.unwrap_or_else(|| {
                anyhow::anyhow!(
                    "all {} inspector sockets failed to connect",
                    candidates.len()
                )
            }),
        ))
    }

    /// True when a page is open on this connection.
    pub(crate) fn has_page(&self) -> bool {
        self.page_id.is_some()
    }

    fn app_args(&self) -> plist::Dictionary {
        let mut args = plist::Dictionary::new();
        args.insert(
            "WIRConnectionIdentifierKey".to_string(),
            plist::Value::String(self.connection_id.clone()),
        );
        args.insert(
            "WIRApplicationIdentifierKey".to_string(),
            plist::Value::String(self.app_id.clone()),
        );
        args
    }

    async fn request_listing(&mut self) -> Result<()> {
        let args = self.app_args();
        self.transport
            .send_plist(&build_rpc("_rpc_forwardGetListing:", args))
            .await
    }

    /// Register with the inspector and find the app under test, by bundle id,
    /// then return its listing. The daemon registers a freshly launched app
    /// asynchronously, so its `applicationConnected` can come seconds after
    /// the connected-application list.
    ///
    /// The daemon pushes a listing after the handshake only sometimes, so
    /// golem asks for it.
    async fn handshake(&mut self) -> Result<Vec<ListedPage>> {
        self.send_with_connection("_rpc_reportIdentifier:").await?;
        self.await_app_listing().await
    }

    /// Read `bundle_id`'s pages on this connection from now on, and open its
    /// page on screen if there is one.
    ///
    /// The connection is kept rather than replaced: closing an inspector
    /// socket while `webinspectord` writes to it kills the daemon with
    /// SIGPIPE, and launchd holds its relaunch for about 10 s, so the next
    /// connection waits that long for its first answer.
    pub(crate) async fn retarget(&mut self, bundle_id: &str) -> Result<PageSelection> {
        self.close_page().await?;
        self.bundle_id = bundle_id.to_string();
        self.app_id.clear();
        self.send_with_connection("_rpc_getConnectedApplications:")
            .await?;
        let pages = self.await_app_listing().await?;
        self.select_page(&pages).await
    }

    async fn send_with_connection(&mut self, selector: &str) -> Result<()> {
        let mut args = plist::Dictionary::new();
        args.insert(
            "WIRConnectionIdentifierKey".to_string(),
            plist::Value::String(self.connection_id.clone()),
        );
        self.transport.send_plist(&build_rpc(selector, args)).await
    }

    /// Wait for the app under test to be listed among the connected
    /// applications, then for its page listing.
    async fn await_app_listing(&mut self) -> Result<Vec<ListedPage>> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        while tokio::time::Instant::now() < deadline {
            let msg = match tokio::time::timeout(
                std::time::Duration::from_secs(15),
                self.transport.recv_plist(),
            )
            .await
            {
                Ok(Ok(msg)) => msg,
                Ok(Err(e)) => {
                    return Err(golem_events::coded(
                        golem_events::FailureCode::DeviceWebviewComms,
                        anyhow::anyhow!("handshake recv failed: {e:#}"),
                    ))
                }
                Err(_) => break,
            };
            let Some((selector, rpc_args)) = parse_rpc(&msg) else {
                continue;
            };
            let found = match selector {
                "_rpc_reportConnectedApplicationList:" => rpc_args
                    .get("WIRApplicationDictionaryKey")
                    .and_then(|v| v.as_dictionary())
                    .and_then(|apps| {
                        apps.values()
                            .filter_map(|a| a.as_dictionary())
                            .find_map(|a| app_id_if_bundle(a, &self.bundle_id))
                    }),
                "_rpc_applicationConnected:" | "_rpc_applicationUpdated:" => {
                    app_id_if_bundle(rpc_args, &self.bundle_id)
                }
                "_rpc_applicationSentListing:" if !self.app_id.is_empty() => {
                    let from = rpc_args
                        .get("WIRApplicationIdentifierKey")
                        .and_then(|v| v.as_string());
                    if from == Some(self.app_id.as_str()) {
                        let pages = rpc_args
                            .get("WIRListingKey")
                            .and_then(|v| v.as_dictionary())
                            .map(|l| parse_listing(l, &self.connection_id))
                            .unwrap_or_default();
                        return Ok(pages);
                    }
                    None
                }
                _ => None,
            };
            if let Some(app_id) = found {
                if self.app_id.is_empty() {
                    self.app_id = app_id;
                    self.request_listing().await?;
                }
            }
        }

        Err(golem_events::coded(
            golem_events::FailureCode::DeviceWebviewComms,
            if self.app_id.is_empty() {
                anyhow::anyhow!(
                    "{} has no inspectable WebView — does the WKWebView have isInspectable = true?",
                    self.bundle_id
                )
            } else {
                anyhow::anyhow!("no page listing from {}", self.bundle_id)
            },
        ))
    }

    /// Ask for the app's listing again, for a read whose page went off
    /// screen or is still blank.
    pub(crate) async fn refresh_listing(&mut self) -> Result<Vec<ListedPage>> {
        self.request_listing().await?;
        let deadline = tokio::time::Instant::now() + LISTING_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let msg = match tokio::time::timeout(left, self.transport.recv_plist()).await {
                Ok(msg) => msg?,
                Err(_) => {
                    return Err(golem_events::coded(
                        golem_events::FailureCode::DeviceWebviewComms,
                        anyhow::anyhow!("no page listing from {}", self.bundle_id),
                    ))
                }
            };
            let Some(("_rpc_applicationSentListing:", rpc_args)) = parse_rpc(&msg) else {
                continue;
            };
            if rpc_args
                .get("WIRApplicationIdentifierKey")
                .and_then(|v| v.as_string())
                != Some(self.app_id.as_str())
            {
                continue;
            }
            return Ok(rpc_args
                .get("WIRListingKey")
                .and_then(|v| v.as_dictionary())
                .map(|l| parse_listing(l, &self.connection_id))
                .unwrap_or_default());
        }
    }

    /// Probe each candidate page's visibility, then leave the one on screen
    /// open, or none.
    pub(crate) async fn select_page(&mut self, pages: &[ListedPage]) -> Result<PageSelection> {
        self.close_page().await?;
        let mut probed = Vec::new();
        let mut unread = Vec::new();
        // A browser shows one tab at a time, so its first visible page is the
        // one: newest first, the likeliest to be on screen. Probing the rest
        // would cost each background tab, frozen ones up to the probe's
        // timeout, on every selection. An app's WebViews are all probed,
        // since two on screen at once must be told apart.
        let browser = is_browser(&self.bundle_id);
        let mut candidates: Vec<&ListedPage> = pages.iter().filter(|p| p.is_candidate()).collect();
        if browser {
            candidates.reverse();
        }
        for page in candidates {
            self.open_page(page.page_id).await?;
            let visible = match self
                .evaluate_js_within("document.visibilityState", PAGE_PROBE_TIMEOUT)
                .await
            {
                Ok(state) => {
                    probed.push((page.page_id, state == "visible"));
                    state == "visible"
                }
                Err(e) => {
                    unread.push(UnreadPage {
                        url: page.url.clone(),
                        reason: e.to_string(),
                    });
                    false
                }
            };
            self.close_page().await?;
            if browser && visible {
                unread.clear();
                break;
            }
        }
        let choice = choose_page(&probed);
        if let PageChoice::One(id) = choice {
            self.open_page(id).await?;
        }
        let held = pages
            .iter()
            .filter(|p| p.held && !p.is_blank())
            .map(|p| p.url.clone())
            .collect();
        Ok(PageSelection {
            choice,
            held,
            unread,
        })
    }

    /// Open `page_id` on this connection.
    async fn open_page(&mut self, page_id: u64) -> Result<()> {
        self.page_id = Some(page_id);
        self.sender_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        self.target_id = None;
        let mut setup_args = self.app_args();
        setup_args.insert(
            "WIRPageIdentifierKey".to_string(),
            plist::Value::Integer(page_id.into()),
        );
        setup_args.insert(
            "WIRSenderKey".to_string(),
            plist::Value::String(self.sender_id.clone()),
        );
        setup_args.insert(
            "WIRAutomaticallyPause".to_string(),
            plist::Value::Boolean(false),
        );
        self.transport
            .send_plist(&build_rpc("_rpc_forwardSocketSetup:", setup_args))
            .await?;

        // Wait for the page's Target.targetCreated (iOS 12.2+ protocol): it
        // carries the targetId that commands are wrapped for.
        let target_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < target_deadline {
            let msg = match tokio::time::timeout(
                std::time::Duration::from_secs(3),
                self.transport.recv_plist(),
            )
            .await
            {
                Ok(Ok(msg)) => msg,
                Ok(Err(_)) | Err(_) => break,
            };

            if let Some(json_data) = extract_message_data(&msg, &self.sender_id) {
                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&json_data) {
                    if let Some(target_id) = created_page_target(&parsed) {
                        self.target_id = Some(target_id.to_string());
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    /// Close the page open on this connection, if any, so the page answers
    /// other clients again.
    async fn close_page(&mut self) -> Result<()> {
        let Some(page_id) = self.page_id.take() else {
            return Ok(());
        };
        let mut args = self.app_args();
        args.insert(
            "WIRPageIdentifierKey".to_string(),
            plist::Value::Integer(page_id.into()),
        );
        args.insert(
            "WIRSenderKey".to_string(),
            plist::Value::String(self.sender_id.clone()),
        );
        self.target_id = None;
        self.transport
            .send_plist(&build_rpc("_rpc_forwardDidClose:", args))
            .await
    }

    /// Send a JSON inspector command via `_rpc_forwardSocketData:`.
    /// If we have a Target ID (iOS 12.2+), wraps the command in
    /// `Target.sendMessageToTarget`.
    async fn send_inspector_cmd(&mut self, cmd: &serde_json::Value) -> Result<()> {
        let page_id = self.page_id.ok_or_else(|| {
            golem_events::coded(
                golem_events::FailureCode::DeviceWebviewComms,
                anyhow::anyhow!("no WebView page is open"),
            )
        })?;
        let outer = if let Some(ref target_id) = self.target_id {
            // iOS 12.2+ requires wrapping in Target.sendMessageToTarget
            let wrapper_id = self.next_cmd_id;
            self.next_cmd_id += 1;
            serde_json::json!({
                "id": wrapper_id,
                "method": "Target.sendMessageToTarget",
                "params": {
                    "targetId": target_id,
                    "message": cmd.to_string()
                }
            })
        } else {
            cmd.clone()
        };

        let cmd_str = outer.to_string();
        let mut args = plist::Dictionary::new();
        args.insert(
            "WIRConnectionIdentifierKey".to_string(),
            plist::Value::String(self.connection_id.clone()),
        );
        args.insert(
            "WIRApplicationIdentifierKey".to_string(),
            plist::Value::String(self.app_id.clone()),
        );
        args.insert(
            "WIRPageIdentifierKey".to_string(),
            plist::Value::Integer(page_id.into()),
        );
        args.insert(
            "WIRSenderKey".to_string(),
            plist::Value::String(self.sender_id.clone()),
        );
        args.insert(
            "WIRSocketDataKey".to_string(),
            plist::Value::Data(cmd_str.into_bytes()),
        );
        self.transport
            .send_plist(&build_rpc("_rpc_forwardSocketData:", args))
            .await
    }

    /// Wait for a Target.dispatchMessageFromTarget response matching the given cmd_id.
    async fn recv_inspector_response(
        &mut self,
        cmd_id: u32,
        quiet: std::time::Duration,
    ) -> Result<serde_json::Value> {
        let deadline = tokio::time::Instant::now() + quiet * 2;
        while tokio::time::Instant::now() < deadline {
            let msg = match tokio::time::timeout(quiet, self.transport.recv_plist()).await {
                Ok(Ok(msg)) => msg,
                Ok(Err(e)) => {
                    return Err(golem_events::coded(
                        golem_events::FailureCode::DeviceWebviewComms,
                        anyhow::anyhow!("recv failed: {e:#}"),
                    ))
                }
                Err(_) => {
                    return Err(golem_events::coded(
                        golem_events::FailureCode::DeviceWebviewComms,
                        anyhow::anyhow!(
                            "timeout ({}s) waiting for inspector response",
                            quiet.as_secs()
                        ),
                    ))
                }
            };

            let json_str = match extract_message_data(&msg, &self.sender_id) {
                Some(s) => s,
                None => continue,
            };

            let resp: serde_json::Value = match serde_json::from_str(&json_str) {
                Ok(v) => v,
                Err(_) => continue,
            };

            // Unwrap Target.dispatchMessageFromTarget
            let inner = if resp.get("method").and_then(|v| v.as_str())
                == Some("Target.dispatchMessageFromTarget")
            {
                let msg_str = resp
                    .get("params")
                    .and_then(|p| p.get("message"))
                    .and_then(|m| m.as_str())
                    .unwrap_or("");
                match serde_json::from_str::<serde_json::Value>(msg_str) {
                    Ok(v) => v,
                    Err(_) => continue,
                }
            } else {
                resp
            };

            if inner.get("id").and_then(|v| v.as_u64()) == Some(cmd_id as u64) {
                return Ok(inner);
            }
        }
        Err(golem_events::coded(
            golem_events::FailureCode::DeviceWebviewComms,
            anyhow::anyhow!("timeout waiting for inspector response (cmd_id={cmd_id})"),
        ))
    }

    /// Evaluate JavaScript in the connected WKWebView page.
    /// Returns the string result.
    ///
    /// WebKit Inspector doesn't support `awaitPromise` on `Runtime.evaluate`
    /// the way CDP does. For async expressions (Promises), we use a two-step
    /// approach: evaluate to get the Promise objectId, then `Runtime.awaitPromise`.
    pub(crate) async fn evaluate_js(&mut self, expression: &str) -> Result<String> {
        self.evaluate_js_within(expression, INSPECTOR_QUIET_TIMEOUT)
            .await
    }

    /// `evaluate_js`, giving up when the page sends nothing for `quiet`.
    async fn evaluate_js_within(
        &mut self,
        expression: &str,
        quiet: std::time::Duration,
    ) -> Result<String> {
        // Step 1: Evaluate expression (without returnByValue to get objectId for Promises)
        let eval_id = self.next_cmd_id;
        self.next_cmd_id += 1;
        let eval_cmd = serde_json::json!({
            "id": eval_id,
            "method": "Runtime.evaluate",
            "params": {
                "expression": expression,
                "returnByValue": false
            }
        });
        self.send_inspector_cmd(&eval_cmd).await?;
        let eval_resp = self.recv_inspector_response(eval_id, quiet).await?;

        if let Some(err) = eval_resp.get("error") {
            let message = err.get("message").and_then(|m| m.as_str());
            return Err(golem_events::coded(
                golem_events::FailureCode::DeviceWebviewComms,
                anyhow::anyhow!(
                    "the page's inspector refused: {}",
                    message.map_or_else(|| err.to_string(), str::to_string)
                ),
            ));
        }

        // Check for exception
        if let Some(err) = eval_resp
            .get("result")
            .and_then(|r| r.get("exceptionDetails"))
        {
            return Err(golem_events::coded(
                golem_events::FailureCode::DeviceWebviewComms,
                anyhow::anyhow!("WebKit JS evaluation error: {err}"),
            ));
        }

        let result_obj = eval_resp
            .get("result")
            .and_then(|r| r.get("result"))
            .context("missing result in evaluation response")?;

        let result_type = result_obj
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        // `undefined` / `null` are valid outcomes for fire-and-forget
        // evaluations (e.g. `window.__golemSetLocation(lat, lon)` whose
        // function body returns nothing). Treat them as empty strings,
        // not errors — otherwise the caller marks the inspector failed
        // even though the JS ran successfully.
        if result_type == "undefined" || result_type == "null" {
            return Ok(String::new());
        }

        // If the result is a string, return it directly
        if result_type == "string" {
            if let Some(value) = result_obj.get("value").and_then(|v| v.as_str()) {
                return Ok(value.to_string());
            }
        }

        // If the result is a Promise, use Runtime.awaitPromise
        if result_obj.get("className").and_then(|v| v.as_str()) == Some("Promise") {
            let obj_id = result_obj
                .get("objectId")
                .and_then(|v| v.as_str())
                .context("Promise missing objectId")?;

            let await_id = self.next_cmd_id;
            self.next_cmd_id += 1;
            let await_cmd = serde_json::json!({
                "id": await_id,
                "method": "Runtime.awaitPromise",
                "params": {
                    "promiseObjectId": obj_id,
                    "returnByValue": true
                }
            });
            self.send_inspector_cmd(&await_cmd).await?;
            let await_resp = self.recv_inspector_response(await_id, quiet).await?;

            if let Some(err) = await_resp
                .get("result")
                .and_then(|r| r.get("exceptionDetails"))
            {
                return Err(golem_events::coded(
                    golem_events::FailureCode::DeviceWebviewComms,
                    anyhow::anyhow!("WebKit JS await error: {err}"),
                ));
            }

            if let Some(value) = await_resp
                .get("result")
                .and_then(|r| r.get("result"))
                .and_then(|r| r.get("value"))
                .and_then(|v| v.as_str())
            {
                return Ok(value.to_string());
            }

            return Err(golem_events::coded(
                golem_events::FailureCode::DeviceWebviewComms,
                anyhow::anyhow!(
                    "WebKit awaitPromise missing string value: {}",
                    serde_json::to_string_pretty(&await_resp).unwrap_or_default()
                ),
            ));
        }

        // For other types, try to get value directly
        if let Some(value) = result_obj.get("value").and_then(|v| v.as_str()) {
            return Ok(value.to_string());
        }

        Err(golem_events::coded(
            golem_events::FailureCode::DeviceWebviewComms,
            anyhow::anyhow!(
                "WebKit unexpected result type '{}': {}",
                result_type,
                serde_json::to_string_pretty(&eval_resp).unwrap_or_default()
            ),
        ))
    }
}

// ---------------------------------------------------------------------------
// Public API: fetch WebView DOM
// ---------------------------------------------------------------------------

/// Map webview DOM coords to screen coords as a `(dx, dy)` offset added to
/// each node's bounds. `ios.rs` folded the NATIVE safe-area inset into
/// `webview_bounds_top`; for a `viewport-fit=cover` page (detected by a
/// non-zero CSS `env(safe-area-inset-top)`) the layout viewport top is the
/// screen top, so that inset must be cancelled — using the value actually
/// added (`native_safe_area_top`), NOT the CSS env, which can differ (e.g.
/// native 54 vs CSS 62 on a Dynamic-Island device) and would over-cancel,
/// shifting every element up by the difference. Non-cover pages cancel
/// nothing.
///
/// The visual-viewport offset is deliberately NOT subtracted, though the
/// parameters are still taken so the caller keeps reporting them. It used to
/// be, for the soft-keyboard case: `getBoundingClientRect()` was understood to
/// stay layout-viewport-relative while iOS shifted only the visual viewport,
/// so the on-screen position was `bcr - vv.offsetTop`. That is no longer how
/// WKWebView behaves. Measured on iOS 26.5, tree against a `--trace`
/// screenshot of the same instant, keyboard up:
///
/// - iPhone 17: element on screen at 216pt, `bcr` 216, `vv.offsetTop` 46 —
///   subtracting put it at 170, which is precisely where the field ABOVE sits.
/// - iPad A16: element on screen at 402pt, `bcr` 402, `vv.offsetTop` 337 —
///   subtracting put it at 97.
///
/// In both, `bcr` already equalled the true screen position. Keyboard down,
/// `vv.offsetTop` is 0 and the term was a no-op, which is why only the
/// keyboard-up path was ever wrong.
fn webview_screen_offset(
    webview_bounds_left: i32,
    webview_bounds_top: i32,
    css_safe_area_left: i32,
    css_safe_area_top: i32,
    native_safe_area_top: i32,
    vv_offset_left: i32,
    vv_offset_top: i32,
) -> (i32, i32) {
    // Un-contaminate the safe-area probe before testing it. The JS reads
    // env() off a `position:fixed` element's `getBoundingClientRect()`, and
    // fixed elements track the VISUAL viewport on iOS — so with the keyboard
    // up the probe reports `env - vv.offsetTop`, not `env`. Adding the offset
    // back recovers the real value, exactly (measured: -34+96=62 and
    // -305+337=32, against native insets of 54 and 32).
    //
    // Corrected here rather than in the JS because that script is shared with
    // the Android CDP path, which consumes neither of these fields: changing
    // the probe element regressed Android webview e2e, and changing how it is
    // read regressed iOS. Arithmetic on values we already have costs nothing
    // and touches neither.
    let css_top = css_safe_area_top + vv_offset_top;
    let css_left = css_safe_area_left + vv_offset_left;
    let cancel_top = if css_top > 0 { native_safe_area_top } else { 0 };
    let dx = webview_bounds_left - css_left;
    let dy = webview_bounds_top - cancel_top;
    (dx, dy)
}

/// Whether the web view lays its page out below the native top safe-area
/// inset: its layout viewport, in points, is at least that inset shorter than
/// its frame. A web view that does not inset its content (Capacitor's default
/// `contentInset: "never"`) lays out at full frame height from the screen
/// top, even when the page never declares `viewport-fit=cover`, so the CSS
/// `env()` probe cannot see it.
///
/// The layout height converts to points through the layout WIDTH, which
/// fills the frame width: `visualViewport.scale` would also carry pinch and
/// focus zoom. Missing measurements keep the inset, the behaviour before
/// this check existed.
fn content_inset_applied(
    layout_width_css: i32,
    layout_height_css: i32,
    webview_size: Option<(i32, i32)>,
    native_safe_area_top: i32,
) -> bool {
    let Some((webview_width, webview_height)) = webview_size else {
        return true;
    };
    if layout_width_css <= 0
        || layout_height_css <= 0
        || webview_width <= 0
        || native_safe_area_top <= 0
    {
        return true;
    }
    let layout_height_pt =
        i64::from(layout_height_css) * i64::from(webview_width) / i64::from(layout_width_css);
    // 1pt of slack for rounding between CSS and native frames.
    layout_height_pt + i64::from(native_safe_area_top) <= i64::from(webview_height) + 1
}

/// What the traversal script's `meta` reports about how the page is laid out
/// in its web view, in CSS px.
#[derive(Debug, Default)]
struct PageGeometry {
    /// The CSS `env(safe-area-inset-*)` probe: non-zero when the page
    /// declared `viewport-fit=cover`, so its layout viewport extends behind
    /// the status bar / Dynamic Island.
    css_safe_area_left: i32,
    css_safe_area_top: i32,
    /// How far iOS shifted the visual viewport, e.g. for the soft keyboard.
    vv_offset_left: i32,
    vv_offset_top: i32,
    layout_width: i32,
    layout_height: i32,
}

impl PageGeometry {
    fn from_meta(meta: Option<&serde_json::Value>) -> Self {
        let dim = |group: &str, key: &str| {
            meta.and_then(|m| m.get(group))
                .and_then(|g| g.get(key))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0) as i32
        };
        Self {
            css_safe_area_left: dim("cssSafeAreaInset", "left"),
            css_safe_area_top: dim("cssSafeAreaInset", "top"),
            vv_offset_left: dim("visualViewport", "offsetLeft"),
            vv_offset_top: dim("visualViewport", "offsetTop"),
            layout_width: dim("layoutViewport", "width"),
            layout_height: dim("layoutViewport", "height"),
        }
    }
}

/// Where the page's CSS origin sits on screen. `webview_bounds_top` already
/// has `native_safe_area_top` folded in by `ios.rs`; this decides how much
/// of that inset the page really sits below. Taking both the fold-out for a
/// web view that does not inset its content and the cover-page cancel here,
/// from the one `native_safe_area_top`, keeps the two from disagreeing
/// about the amount.
fn page_screen_offset(
    webview_bounds_left: i32,
    webview_bounds_top: i32,
    webview_size: Option<(i32, i32)>,
    native_safe_area_top: i32,
    page: &PageGeometry,
) -> (i32, i32) {
    let (webview_bounds_top, native_safe_area_top) = if content_inset_applied(
        page.layout_width,
        page.layout_height,
        webview_size,
        native_safe_area_top,
    ) {
        (webview_bounds_top, native_safe_area_top)
    } else {
        (webview_bounds_top - native_safe_area_top, 0)
    };
    webview_screen_offset(
        webview_bounds_left,
        webview_bounds_top,
        page.css_safe_area_left,
        page.css_safe_area_top,
        native_safe_area_top,
        page.vv_offset_left,
        page.vv_offset_top,
    )
}

/// Fetch the live DOM tree from an iOS WKWebView via WebKit Inspector.
///
/// Connects to the simulator's inspector socket, evaluates the DOM traversal
/// JavaScript (with IntersectionObserver for visible_bounds), and returns a
/// JSON tree matching the companion format — offset by the WebView's screen
/// position.
///
/// Returns `None` if:
/// - No inspector socket found (simulator not running)
/// - No inspectable WKWebView (isInspectable not set)
/// - JS evaluation fails
///
/// On success returns the screen-offset DOM tree and the CSS
/// `env(safe-area-inset-top)` the page reported — the caller keeps the latter
/// as a diagnostic on `HierarchyMeta` (it is NOT the value used for the offset;
/// see `webview_screen_offset`).
/// What one read of the open page gave.
pub(crate) enum DomRead {
    /// The page's DOM in screen coordinates, and the CSS safe-area top it
    /// reported.
    Dom(serde_json::Value, i32),
    /// The page is off screen or still blank: choose the page again.
    NotShown,
    /// The inspector connection is gone.
    Lost,
}

pub(crate) async fn fetch_webview_dom(
    inspector: &mut WebKitInspector,
    webview_bounds_left: i32,
    webview_bounds_top: i32,
    // The web view's native frame size, to tell whether its content is inset.
    webview_size: Option<(i32, i32)>,
    // The NATIVE safe-area top inset that `ios.rs` folded into
    // `webview_bounds_top`. Used to cancel exactly that inset for cover pages
    // (the page's CSS env can differ and must not be used as the amount).
    native_safe_area_top: i32,
) -> DomRead {
    let dom_json = match inspector
        .evaluate_js(crate::cdp::DOM_TRAVERSAL_JS.trim())
        .await
    {
        Ok(json) => json,
        Err(e) => {
            golem_common::diag::debug(format!("[webkit] JS evaluation failed: {e}"));
            return DomRead::Lost;
        }
    };

    let wrapper: serde_json::Value = match serde_json::from_str(&dom_json) {
        Ok(v) => v,
        Err(e) => {
            golem_common::diag::debug(format!("[webkit] failed to parse DOM JSON: {e}"));
            return DomRead::Lost;
        }
    };

    if let Some(meta) = wrapper.get("meta") {
        let url = meta.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let hidden = meta.get("visibility").and_then(|v| v.as_str()) == Some("hidden");
        if url == "about:blank" || url.is_empty() || hidden {
            return DomRead::NotShown;
        }
    }

    // iOS visual zoom: when an input is focused, WKWebView zooms in.
    // getBoundingClientRect returns CSS pixels relative to the visual viewport.
    // Native accessibility tree uses screen points. The transform:
    //   screen = bcr * visualViewport.scale + webview_screen_offset
    // When not zoomed (scale=1), this simplifies to bcr + offset.
    let vv_scale = wrapper
        .get("meta")
        .and_then(|m| m.get("visualViewport"))
        .and_then(|v| v.get("scale"))
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let page = PageGeometry::from_meta(wrapper.get("meta"));
    if let Some(mut tree) = wrapper.get("tree").cloned() {
        if (vv_scale - 1.0).abs() > 0.01 {
            crate::cdp::scale_bounds_by_dpr(&mut tree, vv_scale);
        }
        let (dx, dy) = page_screen_offset(
            webview_bounds_left,
            webview_bounds_top,
            webview_size,
            native_safe_area_top,
            &page,
        );
        crate::cdp::offset_bounds(&mut tree, dx, dy);
        DomRead::Dom(tree, page.css_safe_area_top)
    } else {
        DomRead::Lost
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict(pairs: &[(&str, plist::Value)]) -> plist::Dictionary {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    fn app(id: &str, bundle: &str, active: u64) -> plist::Dictionary {
        dict(&[
            (
                "WIRApplicationIdentifierKey",
                plist::Value::String(id.into()),
            ),
            (
                "WIRApplicationBundleIdentifierKey",
                plist::Value::String(bundle.into()),
            ),
            (
                "WIRIsApplicationActiveKey",
                plist::Value::Integer(active.into()),
            ),
        ])
    }

    fn page(id: u64, url: &str, kind: &str, holder: Option<&str>) -> plist::Value {
        let mut d = dict(&[
            ("WIRPageIdentifierKey", plist::Value::Integer(id.into())),
            ("WIRURLKey", plist::Value::String(url.into())),
            ("WIRTypeKey", plist::Value::String(kind.into())),
        ]);
        if let Some(h) = holder {
            d.insert(
                "WIRConnectionIdentifierKey".into(),
                plist::Value::String(h.into()),
            );
        }
        plist::Value::Dictionary(d)
    }

    #[test]
    fn the_app_under_test_is_found_by_bundle_id() {
        let shop = app("PID:82147", "com.example.shop", 2);
        assert_eq!(
            app_id_if_bundle(&shop, "com.example.shop").as_deref(),
            Some("PID:82147")
        );
        let safari = app("PID:5", "com.apple.mobilesafari", 1);
        assert_eq!(app_id_if_bundle(&safari, "com.example.shop"), None);
    }

    #[test]
    fn without_a_bundle_id_the_foreground_app_is_read_never_a_web_content_process() {
        let app_b = app("PID:9940", "fail.golem.testb", 2);
        assert_eq!(app_id_if_bundle(&app_b, "").as_deref(), Some("PID:9940"));
        let background = app("PID:5", "com.apple.mobilesafari", 1);
        assert_eq!(app_id_if_bundle(&background, ""), None);
        let content = app("PID:7", "process-com.apple.WebKit.WebContent", 2);
        assert_eq!(app_id_if_bundle(&content, ""), None);
    }

    #[test]
    fn a_listing_keeps_pages_and_marks_those_another_client_holds() {
        let listing = dict(&[
            (
                "6",
                page(6, "https://staging.example.com/", "WIRTypeWebPage", None),
            ),
            (
                "10",
                page(
                    10,
                    "https://staging.example.com/login",
                    "WIRTypeWebPage",
                    Some("SAFARI"),
                ),
            ),
            (
                "11",
                page(
                    11,
                    "https://example.com/mine",
                    "WIRTypeWebPage",
                    Some("GOLEM"),
                ),
            ),
            (
                "12",
                page(
                    12,
                    "https://example.com/sw.js",
                    "WIRTypeServiceWorker",
                    None,
                ),
            ),
        ]);
        let pages = parse_listing(&listing, "GOLEM");
        let summary: Vec<(u64, bool)> = pages.iter().map(|p| (p.page_id, p.held)).collect();
        assert_eq!(summary, vec![(6, false), (10, true), (11, false)]);
    }

    #[test]
    fn blank_and_held_pages_are_not_probed() {
        let blank = ListedPage {
            page_id: 1,
            url: "about:blank".into(),
            held: false,
        };
        let held = ListedPage {
            page_id: 2,
            url: "https://a/".into(),
            held: true,
        };
        let loaded = ListedPage {
            page_id: 3,
            url: "https://a/".into(),
            held: false,
        };
        assert!(!blank.is_candidate());
        assert!(!held.is_candidate());
        assert!(loaded.is_candidate());
    }

    #[test]
    fn the_one_visible_page_is_chosen_over_a_hidden_one() {
        // An app with tabs, after a tab switch: the home tab's page is kept alive off screen.
        assert_eq!(choose_page(&[(6, false), (10, true)]), PageChoice::One(10));
    }

    #[test]
    fn no_visible_page_is_no_page() {
        assert_eq!(choose_page(&[(6, false)]), PageChoice::None);
        assert_eq!(choose_page(&[]), PageChoice::None);
    }

    #[test]
    fn two_visible_pages_are_ambiguous() {
        assert_eq!(
            choose_page(&[(1, true), (2, true)]),
            PageChoice::Ambiguous(2)
        );
    }

    // webview_screen_offset: cover pages cancel the NATIVE inset (what was
    // added), not the CSS env — the bug that put every webview element ~8pt
    // too high when native(54) ≠ CSS(62).
    #[test]
    fn webview_offset_cover_cancels_native_inset_not_css() {
        // native inset 54 folded into webview_bounds_top; CSS env reports 62.
        let (_, dy) = webview_screen_offset(0, 54, 0, 62, 54, 0, 0);
        assert_eq!(
            dy, 0,
            "cover cancels the native 54, not the CSS 62 (was -8)"
        );
    }

    // content_inset_applied: measured on iPhone 17 / iOS 26.5, a 402x874pt
    // web view with a 62pt native top inset (#266).
    #[test]
    fn an_inset_web_view_keeps_the_native_inset() {
        // `contentInset: "automatic"` (and Tauri): layout 778 = 874 - 62 - 34.
        assert!(content_inset_applied(402, 778, Some((402, 874)), 62));
    }

    #[test]
    fn a_web_view_that_does_not_inset_its_content_drops_the_native_inset() {
        // Capacitor's default `contentInset: "never"`: the page lays out at
        // full frame height from the screen top, with no viewport-fit=cover.
        assert!(!content_inset_applied(402, 874, Some((402, 874)), 62));
    }

    #[test]
    fn a_web_view_inset_only_at_the_bottom_drops_the_top_inset() {
        // Starts below native chrome, so only the home indicator is inset.
        assert!(!content_inset_applied(402, 840, Some((402, 874)), 62));
    }

    #[test]
    fn inset_detection_converts_through_layout_width_not_zoom() {
        // No viewport meta: a 980 CSS px layout scaled into 402pt. The same
        // inset web view as above, so the inset is kept.
        assert!(content_inset_applied(980, 1897, Some((402, 874)), 62));
        assert!(!content_inset_applied(980, 2131, Some((402, 874)), 62));
    }

    #[test]
    fn missing_measurements_keep_the_native_inset() {
        assert!(content_inset_applied(0, 0, Some((402, 874)), 62));
        assert!(content_inset_applied(402, 874, None, 62));
        assert!(content_inset_applied(402, 874, Some((402, 874)), 0));
    }

    // page_screen_offset: top-anchored / embedded web view x cover /
    // non-cover page. iPhone 17 / iOS 26.5 numbers: a 62pt native top inset,
    // which `ios.rs` has already folded into the web view's top. A web view
    // embedded below a native header sits clear of the status bar, so iOS
    // neither insets its content nor reports a CSS safe-area inset for it.

    fn laid_out(css_top: i32, layout_height: i32) -> PageGeometry {
        PageGeometry {
            css_safe_area_top: css_top,
            layout_width: 402,
            layout_height,
            ..PageGeometry::default()
        }
    }

    #[test]
    fn a_top_anchored_web_view_puts_a_plain_page_below_the_inset() {
        // Frame at 0, 402x874; content inset, so the layout is 874 - 62 - 34.
        let (_, dy) = page_screen_offset(0, 62, Some((402, 874)), 62, &laid_out(0, 778));
        assert_eq!(dy, 62);
    }

    #[test]
    fn a_top_anchored_web_view_puts_a_cover_page_at_the_screen_top() {
        let (_, dy) = page_screen_offset(0, 62, Some((402, 874)), 62, &laid_out(62, 874));
        assert_eq!(dy, 0);
    }

    #[test]
    fn an_embedded_web_view_puts_a_plain_page_at_its_frame() {
        // Frame at 174, 402x700, fully laid out: the folded-in 62 comes out.
        let (_, dy) = page_screen_offset(0, 174 + 62, Some((402, 700)), 62, &laid_out(0, 700));
        assert_eq!(dy, 174, "the native inset SHALL NOT be added (was 236)");
    }

    #[test]
    fn an_embedded_web_view_puts_a_cover_page_at_its_frame() {
        // viewport-fit=cover changes nothing below the status bar: env() is 0.
        let (_, dy) = page_screen_offset(0, 174 + 62, Some((402, 700)), 62, &laid_out(0, 700));
        assert_eq!(dy, 174);
    }

    #[test]
    fn page_geometry_reads_the_traversal_meta() {
        let meta = serde_json::json!({
            "cssSafeAreaInset": { "top": 62, "left": 4 },
            "visualViewport": { "scale": 1.0, "offsetLeft": 2.0, "offsetTop": 46.5 },
            "layoutViewport": { "width": 402, "height": 778 },
        });
        let g = PageGeometry::from_meta(Some(&meta));
        assert_eq!(
            (
                g.css_safe_area_left,
                g.css_safe_area_top,
                g.vv_offset_left,
                g.vv_offset_top
            ),
            (4, 62, 2, 46)
        );
        assert_eq!((g.layout_width, g.layout_height), (402, 778));
        let empty = PageGeometry::from_meta(None);
        assert_eq!((empty.css_safe_area_top, empty.layout_height), (0, 0));
    }

    #[test]
    fn webview_offset_noncover_keeps_inset() {
        // Non-cover (CSS env 0): cancel nothing → content sits below the inset.
        let (_, dy) = webview_screen_offset(0, 54, 0, 0, 54, 0, 0);
        assert_eq!(dy, 54);
    }

    // The tuples below are transcribed from live iOS 26.5 runs, each checked
    // against a `--trace` screenshot of the same instant. `css_safe_area_top`
    // is the RAW value the JS probe reported — contaminated by the keyboard
    // where it was — so the arithmetic under test is exercised end to end.
    // Keep the numbers literal.

    #[test]
    fn keyboard_up_iphone_lands_the_element_where_it_is() {
        // iPhone 17, cover page, typing in the Search field. On screen at
        // 216pt with `bcr` 216, so the mapping must not move it. Probe read
        // 15 while the real env is 62; `vv.offsetTop` 46 recovers it.
        let (_, dy) = webview_screen_offset(0, 54, 0, 15, 54, 0, 46);
        assert_eq!(
            dy, 0,
            "bcr is already the on-screen position: the cover inset SHALL \
             cancel and the visual-viewport offset SHALL NOT be re-applied"
        );
    }

    #[test]
    fn keyboard_up_iphone_survives_a_negative_probe_reading() {
        // Same device, bigger keyboard shift (form_fill's email field): the
        // probe reports -34. Uncorrected, `-34 > 0` is false, the cover
        // cancellation switches off and every element jumps 54pt.
        let (_, dy) = webview_screen_offset(0, 54, 0, -34, 54, 0, 96);
        assert_eq!(
            dy, 0,
            "a negative probe reading is contamination, not a non-cover page"
        );
    }

    #[test]
    fn keyboard_up_ipad_survives_a_large_negative_probe_reading() {
        // iPad A16: on screen at 402pt, `bcr` 402, probe -305, vv 337.
        // The error scales with the keyboard, not the device.
        let (_, dy) = webview_screen_offset(0, 32, 0, -305, 32, 0, 337);
        assert_eq!(dy, 0, "-305 + 337 = 32 = the real env inset");
    }

    #[test]
    fn keyboard_down_readings_are_unchanged() {
        // These were always correct and must stay byte-identical: with
        // `vv.offsetTop` at 0 the correction is a no-op on both axes.
        assert_eq!(webview_screen_offset(0, 54, 0, 62, 54, 0, 0).1, 0);
        assert_eq!(webview_screen_offset(0, 32, 0, 32, 32, 0, 0).1, 0);
    }

    #[test]
    fn webview_offset_subtracts_the_css_inset_horizontally() {
        // The horizontal axis has no native/CSS split to reconcile: a landscape
        // notch inset is reported by CSS only, so `css_safe_area_left` is what
        // gets subtracted — after the same un-contamination, since a fixed
        // element's rect is shifted on both axes.
        let (dx, _) = webview_screen_offset(100, 0, 44, 0, 0, 6, 0);
        assert_eq!(
            dx, 50,
            "dx SHALL be webview_left - (css_safe_area_left + vv_offset_left)"
        );
    }

    #[test]
    fn webview_offset_is_identity_without_insets_or_viewport_shift() {
        // The common case — no safe area, no keyboard — must not move anything.
        let (dx, dy) = webview_screen_offset(12, 34, 0, 0, 0, 0, 0);
        assert_eq!(
            (dx, dy),
            (12, 34),
            "a plain webview SHALL offset by its own origin only"
        );
    }

    // 1. build_rpc nests the selector and argument dictionary under the
    //    expected `__selector` / `__argument` keys.
    #[test]
    fn build_rpc_wraps_selector_and_argument() {
        let mut args = plist::Dictionary::new();
        args.insert("k".to_string(), plist::Value::String("v".to_string()));
        let msg = build_rpc("_rpc_reportIdentifier:", args);

        let dict = msg
            .as_dictionary()
            .expect("build_rpc SHALL produce a dictionary");
        assert_eq!(
            dict.get("__selector").and_then(|v| v.as_string()),
            Some("_rpc_reportIdentifier:"),
            "selector SHALL be stored under __selector"
        );
        let arg = dict
            .get("__argument")
            .and_then(|v| v.as_dictionary())
            .expect("__argument SHALL be a dictionary");
        assert_eq!(
            arg.get("k").and_then(|v| v.as_string()),
            Some("v"),
            "argument dictionary SHALL be preserved verbatim"
        );
    }

    // 2. build_rpc round-trips through parse_rpc: what we build is what we parse.
    #[test]
    fn build_rpc_round_trips_through_parse_rpc() {
        let mut args = plist::Dictionary::new();
        args.insert("WIRX".to_string(), plist::Value::String("y".to_string()));
        let msg = build_rpc("_rpc_forwardSocketData:", args);

        let (selector, parsed_args) =
            parse_rpc(&msg).expect("parse_rpc SHALL parse a build_rpc message");
        assert_eq!(
            selector, "_rpc_forwardSocketData:",
            "parsed selector SHALL match the built selector"
        );
        assert_eq!(
            parsed_args.get("WIRX").and_then(|v| v.as_string()),
            Some("y"),
            "parsed argument dictionary SHALL match"
        );
    }

    // 3. parse_rpc returns None when the value is not a dictionary at all.
    #[test]
    fn parse_rpc_rejects_non_dictionary() {
        let msg = plist::Value::String("not a dict".to_string());
        assert!(
            parse_rpc(&msg).is_none(),
            "parse_rpc SHALL return None for a non-dictionary value"
        );
    }

    // 4. parse_rpc returns None when the `__selector` key is missing.
    #[test]
    fn parse_rpc_rejects_missing_selector() {
        let mut dict = plist::Dictionary::new();
        dict.insert(
            "__argument".to_string(),
            plist::Value::Dictionary(plist::Dictionary::new()),
        );
        let msg = plist::Value::Dictionary(dict);
        assert!(
            parse_rpc(&msg).is_none(),
            "parse_rpc SHALL return None when __selector is absent"
        );
    }

    // 5. parse_rpc returns None when `__selector` is present but not a string.
    #[test]
    fn parse_rpc_rejects_non_string_selector() {
        let mut dict = plist::Dictionary::new();
        dict.insert("__selector".to_string(), plist::Value::Integer(7.into()));
        dict.insert(
            "__argument".to_string(),
            plist::Value::Dictionary(plist::Dictionary::new()),
        );
        let msg = plist::Value::Dictionary(dict);
        assert!(
            parse_rpc(&msg).is_none(),
            "parse_rpc SHALL return None when __selector is not a string"
        );
    }

    // 6. parse_rpc returns None when `__argument` is missing or not a dictionary.
    #[test]
    fn parse_rpc_rejects_missing_or_non_dict_argument() {
        // Missing __argument entirely.
        let mut missing = plist::Dictionary::new();
        missing.insert(
            "__selector".to_string(),
            plist::Value::String("_rpc_x:".to_string()),
        );
        assert!(
            parse_rpc(&plist::Value::Dictionary(missing)).is_none(),
            "parse_rpc SHALL return None when __argument is absent"
        );

        // __argument present but the wrong type.
        let mut wrong_type = plist::Dictionary::new();
        wrong_type.insert(
            "__selector".to_string(),
            plist::Value::String("_rpc_x:".to_string()),
        );
        wrong_type.insert(
            "__argument".to_string(),
            plist::Value::String("nope".to_string()),
        );
        assert!(
            parse_rpc(&plist::Value::Dictionary(wrong_type)).is_none(),
            "parse_rpc SHALL return None when __argument is not a dictionary"
        );
    }

    /// Helper: build an `_rpc_applicationSentData:` message with the given
    /// destination and a message-data value, ready for extract_message_data.
    fn sent_data_msg(
        selector: &str,
        dest: Option<&str>,
        data: Option<plist::Value>,
    ) -> plist::Value {
        let mut args = plist::Dictionary::new();
        if let Some(d) = dest {
            args.insert(
                "WIRDestinationKey".to_string(),
                plist::Value::String(d.to_string()),
            );
        }
        if let Some(v) = data {
            args.insert("WIRMessageDataKey".to_string(), v);
        }
        build_rpc(selector, args)
    }

    // 7. extract_message_data pulls the JSON string when destination matches
    //    and the payload is binary Data (the on-wire representation).
    #[test]
    fn extract_message_data_returns_data_payload_for_matching_dest() {
        let msg = sent_data_msg(
            "_rpc_applicationSentData:",
            Some("SENDER-1"),
            Some(plist::Value::Data(b"{\"id\":1}".to_vec())),
        );
        assert_eq!(
            extract_message_data(&msg, "SENDER-1").as_deref(),
            Some("{\"id\":1}"),
            "extract_message_data SHALL decode the Data payload as UTF-8"
        );
    }

    // 8. extract_message_data also accepts a String payload directly.
    #[test]
    fn extract_message_data_returns_string_payload() {
        let msg = sent_data_msg(
            "_rpc_applicationSentData:",
            Some("SENDER-1"),
            Some(plist::Value::String("hello".to_string())),
        );
        assert_eq!(
            extract_message_data(&msg, "SENDER-1").as_deref(),
            Some("hello"),
            "extract_message_data SHALL pass through a String payload"
        );
    }

    // 9. extract_message_data returns None for a different selector.
    #[test]
    fn extract_message_data_rejects_other_selector() {
        let msg = sent_data_msg(
            "_rpc_reportCurrentState:",
            Some("SENDER-1"),
            Some(plist::Value::String("hello".to_string())),
        );
        assert!(
            extract_message_data(&msg, "SENDER-1").is_none(),
            "extract_message_data SHALL ignore non-applicationSentData selectors"
        );
    }

    // 10. extract_message_data returns None when the destination is not us.
    #[test]
    fn extract_message_data_rejects_mismatched_destination() {
        let msg = sent_data_msg(
            "_rpc_applicationSentData:",
            Some("SOMEONE-ELSE"),
            Some(plist::Value::String("hello".to_string())),
        );
        assert!(
            extract_message_data(&msg, "SENDER-1").is_none(),
            "extract_message_data SHALL drop messages addressed to another sender"
        );
    }

    // 11. extract_message_data returns None when the destination key is absent.
    #[test]
    fn extract_message_data_rejects_missing_destination() {
        let msg = sent_data_msg(
            "_rpc_applicationSentData:",
            None,
            Some(plist::Value::String("hello".to_string())),
        );
        assert!(
            extract_message_data(&msg, "SENDER-1").is_none(),
            "extract_message_data SHALL return None when WIRDestinationKey is missing"
        );
    }

    // 12. extract_message_data returns None when the message-data value has an
    //     unsupported type (neither Data nor String).
    #[test]
    fn extract_message_data_rejects_unsupported_payload_type() {
        let msg = sent_data_msg(
            "_rpc_applicationSentData:",
            Some("SENDER-1"),
            Some(plist::Value::Integer(42.into())),
        );
        assert!(
            extract_message_data(&msg, "SENDER-1").is_none(),
            "extract_message_data SHALL return None for a non-text payload"
        );
    }

    // 13. extract_message_data returns None when the Data payload is not valid UTF-8.
    #[test]
    fn extract_message_data_rejects_invalid_utf8_data() {
        let msg = sent_data_msg(
            "_rpc_applicationSentData:",
            Some("SENDER-1"),
            Some(plist::Value::Data(vec![0xff, 0xfe, 0xfd])),
        );
        assert!(
            extract_message_data(&msg, "SENDER-1").is_none(),
            "extract_message_data SHALL return None when the Data is not UTF-8"
        );
    }

    // 14. extract_message_data returns None when the message-data key is absent.
    #[test]
    fn extract_message_data_rejects_missing_data_key() {
        let msg = sent_data_msg("_rpc_applicationSentData:", Some("SENDER-1"), None);
        assert!(
            extract_message_data(&msg, "SENDER-1").is_none(),
            "extract_message_data SHALL return None when WIRMessageDataKey is missing"
        );
    }

    // 15. extract_message_data returns None when the message is not RPC-shaped
    //     (no __selector / __argument), exercising the parse_rpc short-circuit.
    #[test]
    fn extract_message_data_rejects_non_rpc_message() {
        let msg = plist::Value::String("garbage".to_string());
        assert!(
            extract_message_data(&msg, "SENDER-1").is_none(),
            "extract_message_data SHALL return None for a non-RPC message"
        );
    }

    // 16. parse_lsof_inspector_lines pulls (pid, path) from a matching row and
    //     skips rows that do not name both launchd_sim and the inspector socket.
    #[test]
    fn parse_lsof_inspector_lines_extracts_matching_rows() {
        let text = "\
launchd_sim 4321 user 5u unix 0x0 0t0 /private/var/tmp/com.apple.launchd.ABC/com.apple.webinspectord_sim.socket
sshd 99 user 3u unix 0x0 0t0 /private/var/tmp/other.socket
launchd_sim 7777 user 6u unix 0x0 0t0 /private/tmp/com.apple.webinspectord_sim.socket\n";
        let pairs = parse_lsof_inspector_lines(text);
        assert_eq!(
            pairs,
            vec![
                (
                    4321u32,
                    PathBuf::from(
                        "/private/var/tmp/com.apple.launchd.ABC/com.apple.webinspectord_sim.socket"
                    )
                ),
                (
                    7777u32,
                    PathBuf::from("/private/tmp/com.apple.webinspectord_sim.socket")
                ),
            ],
            "parse_lsof_inspector_lines SHALL keep only launchd_sim inspector-socket rows"
        );
    }

    // 17. parse_lsof_inspector_lines de-duplicates identical (pid, path) pairs.
    #[test]
    fn parse_lsof_inspector_lines_dedups_repeated_pairs() {
        let row =
            "launchd_sim 5555 user 5u unix 0x0 0t0 /private/var/tmp/com.apple.webinspectord_sim.socket";
        let text = format!("{row}\n{row}\n");
        let pairs = parse_lsof_inspector_lines(&text);
        assert_eq!(
            pairs,
            vec![(
                5555u32,
                PathBuf::from("/private/var/tmp/com.apple.webinspectord_sim.socket")
            )],
            "parse_lsof_inspector_lines SHALL emit each (pid, path) pair once"
        );
    }

    // 18. parse_lsof_inspector_lines skips matching rows whose PID column does
    //     not parse, and rows with no /private/ socket-path marker.
    #[test]
    fn parse_lsof_inspector_lines_skips_unparseable_rows() {
        let text = "\
launchd_sim notapid user 5u unix 0x0 0t0 /private/var/tmp/com.apple.webinspectord_sim.socket
launchd_sim 8888 user 6u unix 0x0 0t0 some-non-private-path-with-webinspectord_sim.socket\n";
        assert!(
            parse_lsof_inspector_lines(text).is_empty(),
            "parse_lsof_inspector_lines SHALL skip rows with a bad PID or no /private/ path"
        );
    }

    // 19. parse_lsof_inspector_lines returns an empty vec for empty input.
    #[test]
    fn parse_lsof_inspector_lines_empty_input() {
        assert!(
            parse_lsof_inspector_lines("").is_empty(),
            "parse_lsof_inspector_lines SHALL return no pairs for empty input"
        );
    }

    /// Reads one length-prefixed frame the way `webinspectord` would.
    async fn read_frame(stream: &mut tokio::net::UnixStream) -> plist::Value {
        let mut len = [0u8; 4];
        stream.read_exact(&mut len).await.expect("frame length");
        let mut buf = vec![0u8; u32::from_be_bytes(len) as usize];
        stream.read_exact(&mut buf).await.expect("frame body");
        plist::from_bytes(&buf).expect("frame plist")
    }

    async fn write_frame(stream: &mut tokio::net::UnixStream, msg: &plist::Value) {
        let mut buf = Vec::new();
        plist::to_writer_binary(&mut buf, msg).expect("serialize");
        stream
            .write_all(&(buf.len() as u32).to_be_bytes())
            .await
            .expect("write length");
        stream.write_all(&buf).await.expect("write body");
    }

    fn target_created(id: &str, kind: Option<&str>) -> serde_json::Value {
        let mut info = serde_json::json!({ "targetId": id });
        if let Some(kind) = kind {
            info["type"] = kind.into();
        }
        serde_json::json!({
            "method": "Target.targetCreated",
            "params": { "targetInfo": info }
        })
    }

    #[test]
    fn only_the_page_itself_is_taken_as_its_target() {
        let page = target_created("page-7", Some("page"));
        assert_eq!(created_page_target(&page), Some("page-7"));
        let untyped = target_created("page-7", None);
        assert_eq!(created_page_target(&untyped), Some("page-7"));
        for kind in ["frame", "worker", "service-worker"] {
            let other = target_created("other-1", Some(kind));
            assert_eq!(created_page_target(&other), None, "{kind}");
        }
        let gone = serde_json::json!({
            "method": "Target.targetDestroyed", "params": { "targetId": "page-7" }
        });
        assert_eq!(created_page_target(&gone), None);
    }

    fn inspector_on(transport: SimulatorTransport) -> WebKitInspector {
        WebKitInspector {
            transport,
            connection_id: "CONN".into(),
            bundle_id: "com.example.app".into(),
            app_id: "PID:1".into(),
            page_id: None,
            sender_id: String::new(),
            target_id: None,
            next_cmd_id: 1,
        }
    }

    /// Sends `msg` to the client that opened the page as `sender`.
    async fn send_data(stream: &mut tokio::net::UnixStream, sender: &str, msg: serde_json::Value) {
        let data = plist::Value::Data(msg.to_string().into_bytes());
        write_frame(
            stream,
            &sent_data_msg("_rpc_applicationSentData:", Some(sender), Some(data)),
        )
        .await;
    }

    #[tokio::test]
    async fn a_page_whose_frame_is_announced_first_is_still_read() {
        let path = std::env::temp_dir().join(format!("golem-wi-{}.sock", uuid::Uuid::new_v4()));
        let listener = tokio::net::UnixListener::bind(&path).expect("bind fake inspector");
        let daemon = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let setup = read_frame(&mut stream).await;
            let (selector, args) = parse_rpc(&setup).expect("rpc");
            assert_eq!(selector, "_rpc_forwardSocketSetup:");
            let sender = args
                .get("WIRSenderKey")
                .and_then(|v| v.as_string())
                .expect("sender")
                .to_string();
            let frame = target_created("frame-1", Some("frame"));
            send_data(&mut stream, &sender, frame).await;
            let page = target_created("page-1", Some("page"));
            send_data(&mut stream, &sender, page).await;
            // Hold the socket open until the client is done with it.
            let mut rest = Vec::new();
            let _ = stream.read_to_end(&mut rest).await;
        });

        let transport = SimulatorTransport::connect(&path).await.expect("connect");
        let mut inspector = inspector_on(transport);
        inspector.open_page(1).await.expect("open");
        assert_eq!(inspector.target_id.as_deref(), Some("page-1"));
        drop(inspector);
        daemon.await.expect("fake inspector saw the page open");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn retarget_reads_another_app_on_the_same_connection() {
        let path = std::env::temp_dir().join(format!("golem-wi-{}.sock", uuid::Uuid::new_v4()));
        let listener = tokio::net::UnixListener::bind(&path).expect("bind fake inspector");
        let daemon = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let ask = read_frame(&mut stream).await;
            let (selector, args) = parse_rpc(&ask).expect("rpc");
            assert_eq!(
                selector, "_rpc_getConnectedApplications:",
                "retarget SHALL ask the open connection for its applications"
            );
            assert_eq!(
                args.get("WIRConnectionIdentifierKey")
                    .and_then(|v| v.as_string()),
                Some("CONN"),
                "retarget SHALL keep the connection's own id"
            );
            let mut apps = plist::Dictionary::new();
            apps.insert(
                "PID:1".into(),
                plist::Value::Dictionary(app("PID:1", "com.example.first", 1)),
            );
            apps.insert(
                "PID:2".into(),
                plist::Value::Dictionary(app("PID:2", "com.example.second", 1)),
            );
            let mut list = plist::Dictionary::new();
            list.insert(
                "WIRApplicationDictionaryKey".into(),
                plist::Value::Dictionary(apps),
            );
            write_frame(
                &mut stream,
                &build_rpc("_rpc_reportConnectedApplicationList:", list),
            )
            .await;

            let ask = read_frame(&mut stream).await;
            let (selector, args) = parse_rpc(&ask).expect("rpc");
            assert_eq!(selector, "_rpc_forwardGetListing:");
            assert_eq!(
                args.get("WIRApplicationIdentifierKey")
                    .and_then(|v| v.as_string()),
                Some("PID:2"),
                "retarget SHALL ask for the new app's listing"
            );
            let mut listing = plist::Dictionary::new();
            listing.insert("WIRApplicationIdentifierKey".into(), "PID:2".into());
            listing.insert(
                "WIRListingKey".into(),
                plist::Value::Dictionary(plist::Dictionary::new()),
            );
            write_frame(
                &mut stream,
                &build_rpc("_rpc_applicationSentListing:", listing),
            )
            .await;
            // Hold the socket open until the client is done with it.
            let mut rest = Vec::new();
            let _ = stream.read_to_end(&mut rest).await;
        });

        let mut inspector = WebKitInspector {
            transport: SimulatorTransport::connect(&path).await.expect("connect"),
            connection_id: "CONN".into(),
            bundle_id: "com.example.first".into(),
            app_id: "PID:1".into(),
            page_id: None,
            sender_id: String::new(),
            target_id: None,
            next_cmd_id: 1,
        };
        let selection = inspector
            .retarget("com.example.second")
            .await
            .expect("retarget SHALL succeed when the new app is listed");
        assert_eq!(selection.choice, PageChoice::None);
        assert_eq!(inspector.app_id, "PID:2");
        assert_eq!(inspector.bundle_id, "com.example.second");
        drop(inspector);
        daemon
            .await
            .expect("fake inspector saw the expected messages");
        let _ = std::fs::remove_file(&path);
    }
}
