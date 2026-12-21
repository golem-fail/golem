//! `events.jsonl`: a run's events, one JSON object per line, written as they
//! happen.
//!
//! Each line is a [`golem_events::WireEvent`] whose `seq` is the line's
//! number, counted from 1, so a reader that lost its place resumes after the
//! last `seq` it saw. Secret values are masked as in every other output.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

/// The log's file name in a results directory.
pub const FILE_NAME: &str = "events.jsonl";

/// An open `events.jsonl`.
#[derive(Debug)]
pub struct EventLog {
    file: File,
    path: PathBuf,
    last_seq: u64,
}

impl EventLog {
    /// Start a new log in `dir`, replacing one a previous run left there.
    pub fn create(dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(FILE_NAME);
        let file = File::create(&path)?;
        Ok(Self {
            file,
            path,
            last_seq: 0,
        })
    }

    /// Continue the log in `dir`, numbering on from its last line; start one
    /// if there is none.
    pub fn append(dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(FILE_NAME);
        let last_seq = match File::open(&path) {
            Ok(file) => BufReader::new(file).lines().count() as u64,
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e),
        };
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            file,
            path,
            last_seq,
        })
    }

    /// Where the log is.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append `event` as the next line.
    pub fn write(&mut self, event: &golem_events::Event) -> io::Result<()> {
        let mut wire = golem_events::WireEvent::from(event);
        wire.seq = self.last_seq + 1;
        let json = serde_json::to_string(&wire)?;
        let mut line = golem_common::secrets::mask(&json).into_owned();
        line.push('\n');
        // One write per line, unbuffered: a reader tailing the file sees each
        // event as it happens, and never half a line from a buffer flush.
        self.file.write_all(line.as_bytes())?;
        self.last_seq = wire.seq;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_events::channel::event_channel;
    use golem_events::{DeviceId, EventKind, WireEvent};

    async fn events(kinds: Vec<EventKind>) -> Vec<golem_events::Event> {
        let (tx, subs) = event_channel();
        let mut rx = subs.subscribe();
        for kind in kinds {
            tx.emit(DeviceId("android/Pixel".into()), kind);
        }
        let mut out = Vec::new();
        while let Ok(event) = rx.try_recv() {
            out.push(event);
        }
        out
    }

    fn flow_started(name: &str) -> EventKind {
        EventKind::FlowStarted {
            flow_name: name.into(),
            os_major: 36,
            repeat: None,
            path: None,
            flow_run: None,
        }
    }

    fn read(path: &Path) -> Vec<WireEvent> {
        std::fs::read_to_string(path)
            .expect("read log")
            .lines()
            .map(|l| serde_json::from_str(l).expect("each line is one event"))
            .collect()
    }

    #[tokio::test]
    async fn each_event_is_one_line_numbered_from_1() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut log = EventLog::create(tmp.path()).expect("create");
        for event in events(vec![flow_started("a"), flow_started("b")]).await {
            log.write(&event).expect("write");
        }
        let lines = read(log.path());
        assert_eq!(lines.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2]);
        assert!(
            matches!(&lines[1].kind, EventKind::FlowStarted { flow_name, .. } if flow_name == "b")
        );
        assert_eq!(lines[0].device_id.0, "android/Pixel");
    }

    #[tokio::test]
    async fn a_line_is_on_disk_as_soon_as_it_is_written() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut log = EventLog::create(tmp.path()).expect("create");
        let evs = events(vec![flow_started("a")]).await;
        log.write(&evs[0]).expect("write");
        assert_eq!(read(&tmp.path().join(FILE_NAME)).len(), 1);
    }

    #[tokio::test]
    async fn create_replaces_an_old_log_and_append_numbers_on() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let evs = events(vec![flow_started("a"), flow_started("b")]).await;
        let mut old = EventLog::create(tmp.path()).expect("create");
        old.write(&evs[0]).expect("write");
        old.write(&evs[1]).expect("write");

        let mut more = EventLog::append(tmp.path()).expect("append");
        more.write(&evs[0]).expect("write");
        assert_eq!(
            read(more.path()).iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        let mut fresh = EventLog::create(tmp.path()).expect("create");
        fresh.write(&evs[1]).expect("write");
        assert_eq!(
            read(fresh.path()).iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![1]
        );
    }

    #[tokio::test]
    async fn a_secret_value_is_written_as_its_reference() {
        let secret = "s3cr3t-event-log-value";
        golem_common::secrets::register(secret, "${qa.password}");
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut log = EventLog::create(tmp.path()).expect("create");
        for event in events(vec![flow_started(&format!("login as {secret}"))]).await {
            log.write(&event).expect("write");
        }
        let text = std::fs::read_to_string(log.path()).expect("read");
        assert!(!text.contains(secret), "{text}");
        assert!(text.contains("${qa.password}"), "{text}");
    }
}
