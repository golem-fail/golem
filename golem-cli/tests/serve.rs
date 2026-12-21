//! `golem serve` as a real process, against a daemon it starts: each run's
//! URL, exit code 2 for a run it cannot name, and the idle timeout that a
//! connected tab holds off.
//!
//! nextest-SLOW by nature: the idle timeout is measured in whole seconds.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime};

use golem_report::history;
use golem_report::run_index::{self, Index};

struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("gsv")
            .tempdir_in("/tmp")
            .expect("tempdir");
        std::fs::create_dir_all(dir.path().join(".golem")).expect("mkdir");
        std::fs::write(
            dir.path().join(".golem/config.toml"),
            "[viewer]\nbind = \"127.0.0.1:0\"\n",
        )
        .expect("config");
        Self { dir }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn socket(&self) -> PathBuf {
        self.path().join("d.sock")
    }

    /// A finished run in `.golem/results/`, indexed as the daemon would.
    fn run(&self, started: SystemTime) -> String {
        let token = history::new_token(started);
        let folder = self.path().join(".golem/results").join(&token);
        run_index::write_token(&folder, &token).expect("token");
        std::fs::write(folder.join("events.jsonl"), "{\"seq\":1}\n").expect("log");
        let path = golem_orchestrator::viewer::index_path(&self.socket());
        let mut index = Index::load(&path);
        index.insert(&folder, &token);
        index.save(&path).expect("index");
        token
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_golem"));
        c.args(args)
            .current_dir(self.path())
            .env("HOME", self.path())
            .env("GOLEM_SOCKET", self.socket())
            .env("GOLEM_DAEMON_IDLE_SECS", "1")
            .env_remove("GOLEM_CONFIG")
            .env_remove("GOLEM_DAEMON_IN_PROCESS");
        c
    }

    fn output(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("golem")
    }

    fn spawn(&self, args: &[&str]) -> Child {
        self.command(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("golem serve")
    }
}

/// The first line `child` prints.
fn first_line(child: &mut Child) -> String {
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().expect("stdout"))
        .read_line(&mut line)
        .expect("read");
    line.trim_end().to_string()
}

/// Open `url` and return the connection and the status code.
fn open(url: &str) -> (TcpStream, u16) {
    let rest = url.strip_prefix("http://").expect("http url");
    let (host, path) = rest.split_at(rest.find('/').expect("path"));
    let mut stream = TcpStream::connect(host).expect("connect");
    write!(stream, "GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").expect("send");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let mut head = [0u8; 12];
    stream.read_exact(&mut head).expect("status line");
    let status = std::str::from_utf8(&head[9..12])
        .expect("ascii")
        .parse()
        .expect("status");
    (stream, status)
}

fn wait(child: &mut Child, within: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().expect("wait") {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

#[test]
fn a_run_is_served_at_its_url_while_a_tab_shows_it() {
    let home = Home::new();
    let token = home.run(SystemTime::now());
    let mut serve = home.spawn(&["serve", &token[..20], "--idle-timeout", "1"]);
    let url = first_line(&mut serve);
    assert!(url.ends_with(&format!("/{token}/")), "{url}");

    let (_, page) = open(&url);
    assert_eq!(page, 200);
    let wrong = url.replace(&token, &history::new_token(SystemTime::now()));
    assert_eq!(open(&wrong).1, 404);

    let (tab, status) = open(&format!("{url}events"));
    assert_eq!(status, 200);
    assert_eq!(
        wait(&mut serve, Duration::from_millis(2500)),
        None,
        "golem serve SHALL wait while a tab is open"
    );
    drop(tab);
    let exited = wait(&mut serve, Duration::from_secs(8)).expect("SHALL stop once idle");
    assert!(exited.success(), "{exited:?}");
}

#[test]
fn each_run_gets_its_own_url_and_latest_serves_the_newest() {
    let home = Home::new();
    let older = home.run(SystemTime::now() - Duration::from_secs(60));
    let newer = home.run(SystemTime::now());

    let both = home.output(&["serve", &older, &newer, "--idle-timeout", "0"]);
    assert!(both.status.success(), "{both:?}");
    let urls: Vec<String> = String::from_utf8_lossy(&both.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(urls.len(), 2, "{urls:?}");
    assert!(urls[0].ends_with(&format!("/{older}/")));
    assert!(urls[1].ends_with(&format!("/{newer}/")));

    let latest = home.output(&["serve", "--latest", "--idle-timeout", "0"]);
    assert!(latest.status.success(), "{latest:?}");
    assert!(
        String::from_utf8_lossy(&latest.stdout)
            .trim_end()
            .ends_with(&format!("/{newer}/")),
        "{latest:?}"
    );

    let listed = home.output(&["serve", "--idle-timeout", "0"]);
    assert!(listed.status.success(), "{listed:?}");
    let text = String::from_utf8_lossy(&listed.stdout);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(lines[0].contains(&newer) && lines[0].ends_with(&format!("/{newer}/")));
    assert!(lines[1].contains(&older) && lines[1].ends_with(&format!("/{older}/")));
}

#[test]
fn a_run_that_names_none_or_several_exits_2_and_names_the_matches() {
    let home = Home::new();
    let now = SystemTime::now();
    let a = home.run(now);
    let b = home.run(now);
    let shared = &a[..8];
    assert!(b.starts_with(shared));

    let several = home.output(&["serve", shared]);
    assert_eq!(several.status.code(), Some(2), "{several:?}");
    let err = String::from_utf8_lossy(&several.stderr);
    assert!(err.contains(&a) && err.contains(&b), "{err}");

    let none = home.output(&["serve", "zzzzzz"]);
    assert_eq!(none.status.code(), Some(2), "{none:?}");
    assert!(none.stdout.is_empty());
}

#[test]
fn serve_lets_a_draining_daemon_go_and_serves_from_the_next() {
    use std::os::unix::net::UnixStream;
    let home = Home::new();
    let token = home.run(SystemTime::now());
    let mut serve = home.spawn(&["serve", &token, "--idle-timeout", "30"]);
    let mut out = BufReader::new(serve.stdout.take().expect("stdout"));
    let mut first = String::new();
    out.read_line(&mut first).expect("first url");

    let mut daemon = UnixStream::connect(home.socket()).expect("daemon");
    writeln!(daemon, "{{\"type\":\"drain\"}}").expect("drain");
    let mut reply = String::new();
    BufReader::new(&daemon)
        .read_line(&mut reply)
        .expect("reply");
    assert!(reply.contains("draining"), "{reply}");
    drop(daemon);

    // The new daemon binds another free port, so serve prints the URL again.
    let mut second = String::new();
    out.read_line(&mut second).expect("second url");
    assert_ne!(first, second);
    assert!(
        second.trim_end().ends_with(&format!("/{token}/")),
        "{second}"
    );
    assert_eq!(open(second.trim_end()).1, 200);
    serve.kill().expect("kill");
    let _ = serve.wait();
}

/// What an open stream sends, up to its `stopped` event or its end.
fn stream_text(mut tab: TcpStream, within: Duration) -> String {
    tab.set_read_timeout(Some(within)).expect("timeout");
    let mut text = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n) = tab.read(&mut buf) {
        if n == 0 {
            break;
        }
        text.extend_from_slice(&buf[..n]);
        if String::from_utf8_lossy(&text).contains("event: stopped\ndata: stopped") {
            break;
        }
    }
    String::from_utf8_lossy(&text).into_owned()
}

#[test]
fn ctrl_c_stops_serving_the_run_and_tells_its_tab() {
    let home = Home::new();
    let token = home.run(SystemTime::now());
    let mut serve = home.spawn(&["serve", &token]);
    let url = first_line(&mut serve);
    let (tab, status) = open(&format!("{url}events"));
    assert_eq!(status, 200);

    let interrupted = Command::new("kill")
        .args(["-INT", &serve.id().to_string()])
        .status()
        .expect("kill");
    assert!(interrupted.success());
    assert!(wait(&mut serve, Duration::from_secs(5)).is_some());

    let text = stream_text(tab, Duration::from_secs(5));
    assert!(text.contains("event: stopped\ndata: stopped"), "{text}");
    assert_eq!(open(&url).1, 410, "nothing serves it now");
}

#[test]
fn a_detached_serve_returns_and_the_daemon_serves_until_no_tab_shows_the_run() {
    let home = Home::new();
    let token = home.run(SystemTime::now());
    let mut serve = home.spawn(&["serve", &token, "--detach", "--idle-timeout", "1"]);
    let url = first_line(&mut serve);
    let exited = wait(&mut serve, Duration::from_secs(5)).expect("SHALL return");
    assert!(exited.success(), "{exited:?}");

    let (tab, status) = open(&format!("{url}events"));
    assert_eq!(status, 200);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(open(&url).1, 200, "a tab holds it past the idle timeout");
    drop(tab);
    std::thread::sleep(Duration::from_millis(2000));
    // With nothing served, the daemon may have exited already, too.
    let host = url
        .strip_prefix("http://")
        .and_then(|r| r.split('/').next())
        .expect("host");
    if TcpStream::connect(host).is_ok() {
        assert_eq!(open(&url).1, 410, "no tab for the idle timeout ends it");
    }
}
