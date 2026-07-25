use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::lineage::LineageId;
use crate::usage::Usage;

/// One structured event in a session's log. Serializes with an `event` tag plus
/// its own fields, e.g. `{"event":"usage","usage":{...}}`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    SessionStart {
        session_id: String,
    },
    SessionEnd,
    LineageSeen {
        has_tools: bool,
    },
    Usage {
        usage: Usage,
    },
    WarmFired {
        cycle: u32,
        idle_for_sec: f64,
        subagent_active: bool,
    },
    WarmResult {
        cycle: u32,
        usage: Usage,
        ttl_refreshed: bool,
    },
    WarmError {
        cycle: u32,
        error: String,
    },
    CapReached {
        cycle: u32,
    },
    ResumeDetected,
    /// A managed route moved this session to a different account (rate limit).
    /// The cached prefix on the old account is lost, so this is worth seeing.
    AccountSwitched {
        from: String,
        to: String,
        reason: String,
    },
    /// Daemon extension: an upstream request failed before or without usage
    /// (send error, or a stream that errored/aborted). Never emitted by thermos,
    /// which relied on mitmproxy always pairing request/response hooks.
    UpstreamError {
        status: Option<u16>,
        error: String,
    },
}

/// A full event log line: timestamp + lineage + the event's own fields, flattened.
#[derive(Debug, Serialize)]
pub struct EventRecord {
    pub ts: f64,
    pub lineage_id: LineageId,
    #[serde(flatten)]
    pub event: Event,
}

impl EventRecord {
    /// Serialize to a single JSONL line (with trailing newline).
    pub fn to_line(&self) -> String {
        let mut s = serde_json::to_string(self).expect("event record serialization cannot fail");
        s.push('\n');
        s
    }
}

/// The on-disk summary.json rollup. Cost figures are in base-input-token units
/// (token counts weighted by their cache multiplier); multiply `net_savings` by
/// the model's per-input-token price to get dollars.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SummaryJson {
    pub warms_fired: u64,
    pub cache_read_total: u64,
    pub rewrite_avoided_tokens: u64,
    pub episodes: u64,
    pub warm_cost: f64,
    pub rewrite_avoided_cost: f64,
    pub net_savings: f64,
}

// ---- Writer thread ----------------------------------------------------------

enum WriterMsg {
    Append { session_id: String, line: String },
    WriteSummary { session_id: String, json: String },
    Barrier { ack: oneshot::Sender<()> },
    Shutdown,
}

/// Cloneable handle to the single event-writer thread. Emitters never touch the
/// disk: they serialize a line and hand it off through an unbounded channel.
#[derive(Clone)]
pub struct EventWriterHandle {
    tx: std::sync::mpsc::Sender<WriterMsg>,
}

impl EventWriterHandle {
    pub fn append(&self, session_id: String, line: String) {
        let _ = self.tx.send(WriterMsg::Append { session_id, line });
    }

    pub fn write_summary(&self, session_id: String, json: String) {
        let _ = self.tx.send(WriterMsg::WriteSummary { session_id, json });
    }

    /// Await until every message enqueued before this call has reached disk.
    pub async fn barrier(&self) {
        let (ack, rx) = oneshot::channel();
        if self.tx.send(WriterMsg::Barrier { ack }).is_ok() {
            let _ = rx.await;
        }
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(WriterMsg::Shutdown);
    }
}

/// Spawn the dedicated writer thread rooted at `dir`. It owns one append handle
/// per session's events.jsonl and writes summaries atomically (tmp + rename).
/// The returned JoinHandle must be joined after `shutdown()` to guarantee flush.
pub fn spawn_event_writer(dir: PathBuf) -> (EventWriterHandle, std::thread::JoinHandle<()>) {
    let (tx, rx) = std::sync::mpsc::channel::<WriterMsg>();
    let join = std::thread::Builder::new()
        .name("switchboard-eventlog".into())
        .spawn(move || writer_loop(&dir, rx))
        .expect("spawn event writer thread");
    (EventWriterHandle { tx }, join)
}

fn writer_loop(dir: &Path, rx: std::sync::mpsc::Receiver<WriterMsg>) {
    let mut files: HashMap<String, File> = HashMap::new();
    loop {
        // Block for one message, then drain everything immediately available and
        // process it as a batch: append all lines, flush each touched file once,
        // then release barriers. Coalesces flushes under load; a lone record is
        // its own batch when traffic is sparse.
        let first = match rx.recv() {
            Ok(msg) => msg,
            Err(_) => break, // all senders dropped
        };
        let mut batch = vec![first];
        while let Ok(msg) = rx.try_recv() {
            batch.push(msg);
        }

        let mut touched: HashSet<String> = HashSet::new();
        let mut barriers: Vec<oneshot::Sender<()>> = Vec::new();
        let mut shutdown = false;

        for msg in batch {
            match msg {
                WriterMsg::Append { session_id, line } => {
                    if let Some(file) = open_events(&mut files, dir, &session_id)
                        && file.write_all(line.as_bytes()).is_ok()
                    {
                        touched.insert(session_id);
                    }
                }
                WriterMsg::WriteSummary { session_id, json } => {
                    write_summary_atomic(dir, &session_id, &json);
                }
                WriterMsg::Barrier { ack } => barriers.push(ack),
                WriterMsg::Shutdown => shutdown = true,
            }
        }

        for sid in &touched {
            if let Some(file) = files.get_mut(sid) {
                let _ = file.flush();
            }
        }
        for ack in barriers {
            let _ = ack.send(());
        }
        if shutdown {
            break;
        }
    }

    for (_, mut file) in files {
        let _ = file.flush();
    }
}

fn open_events<'a>(
    files: &'a mut HashMap<String, File>,
    dir: &Path,
    session_id: &str,
) -> Option<&'a mut File> {
    if !files.contains_key(session_id) {
        let session_dir = dir.join(session_id);
        if std::fs::create_dir_all(&session_dir).is_err() {
            return None;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(session_dir.join("events.jsonl"))
            .ok()?;
        files.insert(session_id.to_string(), file);
    }
    files.get_mut(session_id)
}

fn write_summary_atomic(dir: &Path, session_id: &str, json: &str) {
    let session_dir = dir.join(session_id);
    if std::fs::create_dir_all(&session_dir).is_err() {
        return;
    }
    let tmp = session_dir.join("summary.json.tmp");
    let final_path = session_dir.join("summary.json");
    // Write to tmp then rename: a reader never observes a torn summary.
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, &final_path);
    }
}

/// Read and parse a session's summary.json, if present and valid.
pub fn read_summary(dir: &Path, session_id: &str) -> Option<SummaryJson> {
    let path = dir.join(session_id).join("summary.json");
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_record_serializes_flat_with_tag() {
        let rec = EventRecord {
            ts: 1.5,
            lineage_id: LineageId::empty(),
            event: Event::LineageSeen { has_tools: true },
        };
        let line = rec.to_line();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["event"], "lineage_seen");
        assert_eq!(v["has_tools"], true);
        assert_eq!(v["ts"], 1.5);
        assert!(line.ends_with('\n'));
    }

    #[test]
    fn usage_event_nests_usage_object() {
        let rec = EventRecord {
            ts: 0.0,
            lineage_id: LineageId::empty(),
            event: Event::Usage {
                usage: Usage {
                    uncached_input: 1,
                    cache_read: 2,
                    cache_creation: 3,
                    output: 4,
                },
            },
        };
        let v: serde_json::Value = serde_json::from_str(&rec.to_line()).unwrap();
        assert_eq!(v["event"], "usage");
        assert_eq!(v["usage"]["cache_read"], 2);
    }

    #[tokio::test]
    async fn writer_appends_and_summarizes_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let (writer, join) = spawn_event_writer(dir.path().to_path_buf());

        writer.append("sess-a".into(), "{\"event\":\"session_start\"}\n".into());
        writer.append("sess-a".into(), "{\"event\":\"usage\"}\n".into());
        writer.write_summary("sess-a".into(), r#"{"warms_fired":2}"#.into());
        writer.barrier().await;

        let events =
            std::fs::read_to_string(dir.path().join("sess-a").join("events.jsonl")).unwrap();
        assert_eq!(events.lines().count(), 2);
        let summary = read_summary(dir.path(), "sess-a").unwrap();
        assert_eq!(summary.warms_fired, 2);

        writer.shutdown();
        join.join().unwrap();
    }

    #[test]
    fn read_summary_absent_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_summary(dir.path(), "ghost").is_none());
    }
}
