//! Audit events waiting to be sent to the company's console.
//!
//! One file, `company-audit.jsonl`: a header line with the next sequence
//! number, then one line per event the console has not confirmed. Events are
//! appended as they happen and the file is rewritten once some are confirmed,
//! so nothing is lost or renumbered by a restart.

use super::client::clean_text;
use crate::{config::write_atomic, lock_unpoisoned};
use host_core::audit::AuditEvent;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs, io,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

const FILE: &str = "company-audit.jsonl";
/// The most events the console takes at once.
pub(crate) const BATCH: usize = 200;
/// Events kept while the console can't be reached; the oldest go first.
const MAX_EVENTS: usize = 10_000;
/// The largest number the console takes. A viewer can claim any file size.
const MAX_NUMBER: u64 = (1 << 53) - 1;

/// Delete the queue saved in `dir`.
pub(crate) fn remove(dir: &Path) -> io::Result<()> {
    match fs::remove_file(dir.join(FILE)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// What the console gets of an event. There is no path and no address here,
/// so neither can be sent by accident.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct QueuedEvent {
    pub(crate) seq: u64,
    at: u64,
    pub(crate) event: String,
    peer_id: Option<String>,
    /// Whether the company's relay checked `peer_id`.
    #[serde(default)]
    verified: Option<bool>,
    detail: Option<String>,
    duration_seconds: Option<u64>,
    filename: Option<String>,
    size_bytes: Option<u64>,
}

impl QueuedEvent {
    /// For events queued by versions that didn't check the numbers.
    fn clamped(mut self) -> Self {
        self.duration_seconds = self.duration_seconds.map(|seconds| seconds.min(MAX_NUMBER));
        self.size_bytes = self.size_bytes.map(|bytes| bytes.min(MAX_NUMBER));
        self
    }

    fn new(seq: u64, event: &AuditEvent) -> Self {
        Self {
            seq,
            at: event.at,
            event: clean_text(&event.event, 64),
            peer_id: event.peer_id.as_deref().map(|id| clean_text(id, 32)),
            verified: event.peer_id.as_ref().and(event.verified),
            detail: event.detail.as_deref().map(|detail| clean_text(&without_paths(detail), 300)),
            duration_seconds: event.duration_seconds.map(|seconds| seconds.min(MAX_NUMBER)),
            filename: event.filename.as_deref().map(|name| clean_text(name.rsplit(['/', '\\']).next().unwrap_or_default(), 255)),
            size_bytes: event.size_bytes.map(|bytes| bytes.min(MAX_NUMBER)),
        }
    }
}

/// Details can quote an OS error that names a folder. Cuts the text before
/// the first word with a path separator.
fn without_paths(detail: &str) -> String {
    let Some(separator) = detail.find(['/', '\\']) else { return detail.to_owned() };
    let start = detail[..separator].rfind(char::is_whitespace).unwrap_or(0);
    format!("{} [path left out]", detail[..start].trim_end_matches([' ', ':', '"', '\'', '(']))
}

#[derive(Serialize, Deserialize)]
struct Header { next_seq: u64 }

struct Open {
    path: PathBuf,
    next_seq: u64,
    events: VecDeque<QueuedEvent>,
}

impl Open {
    fn load(dir: &Path) -> Self {
        let path = dir.join(FILE);
        let text = match fs::read(&path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Self { path, next_seq: 1, events: VecDeque::new() },
            Err(error) => {
                log::warn!("could not read the company audit queue: {error}");
                String::new()
            }
        };
        let mut lines = text.lines();
        let header = lines.next().and_then(|line| serde_json::from_str::<Header>(line).ok());
        // A damaged line (a crash while writing it) loses only that event.
        let events: VecDeque<QueuedEvent> = lines.filter_map(|line| serde_json::from_str(line).ok()).map(QueuedEvent::clamped).collect();
        let after_last = events.back().map_or(1, |event| event.seq.saturating_add(1));
        // Numbers the console has already seen would be ignored, so without
        // the header start above anything counted up from 1.
        let floor = header.map_or_else(|| SystemTime::now().duration_since(UNIX_EPOCH).map_or(1, |now| now.as_secs()), |header| header.next_seq);
        let queue = Self { path, next_seq: floor.max(after_last), events };
        queue.rewrite();
        queue
    }

    fn rewrite(&self) {
        let mut bytes = serde_json::to_vec(&Header { next_seq: self.next_seq }).unwrap_or_default();
        bytes.push(b'\n');
        for event in &self.events {
            bytes.extend(serde_json::to_vec(event).unwrap_or_default());
            bytes.push(b'\n');
        }
        if let Err(error) = write_atomic(&self.path, &bytes) {
            log::warn!("could not save the company audit queue: {error}");
        }
    }

    fn push(&mut self, event: &AuditEvent) {
        let event = QueuedEvent::new(self.next_seq, event);
        self.next_seq += 1;
        let line = serde_json::to_vec(&event).unwrap_or_default();
        self.events.push_back(event);
        if self.events.len() > MAX_EVENTS {
            // Drop a batch at a time so a full queue isn't rewritten for
            // every event.
            log::warn!("the company audit queue is full; dropping the oldest events");
            self.events.drain(..BATCH);
            return self.rewrite();
        }
        if !self.path.exists() {
            return self.rewrite();
        }
        let appended = fs::OpenOptions::new().append(true).open(&self.path).and_then(|mut file| {
            file.write_all(&[line.as_slice(), b"\n"].concat())?;
            // Otherwise a power cut after sending could reuse its number.
            file.sync_data()
        });
        if let Err(error) = appended {
            log::warn!("could not save an event to the company audit queue: {error}");
        }
    }
}

/// Closed (and touching no file) unless this device is in a company.
#[derive(Default)]
pub(crate) struct AuditQueue(Mutex<Option<Open>>);

impl AuditQueue {
    pub(crate) fn open(&self, dir: &Path) {
        *lock_unpoisoned(&self.0) = Some(Open::load(dir));
    }

    /// Forget everything that wasn't sent.
    pub(crate) fn discard(&self, dir: &Path) {
        *lock_unpoisoned(&self.0) = None;
        let _ = remove(dir);
    }

    pub(crate) fn push(&self, event: &AuditEvent) {
        if let Some(open) = lock_unpoisoned(&self.0).as_mut() {
            open.push(event);
        }
    }

    pub(crate) fn len(&self) -> usize {
        lock_unpoisoned(&self.0).as_ref().map_or(0, |open| open.events.len())
    }

    /// The oldest events not yet confirmed, up to `most`.
    pub(crate) fn batch(&self, most: usize) -> Vec<QueuedEvent> {
        lock_unpoisoned(&self.0).as_ref().map_or_else(Vec::new, |open| open.events.iter().take(most).cloned().collect())
    }

    /// The console has every event up to `seq`.
    pub(crate) fn confirm(&self, seq: u64) {
        if let Some(open) = lock_unpoisoned(&self.0).as_mut() {
            let before = open.events.len();
            while open.events.front().is_some_and(|event| event.seq <= seq) {
                open.events.pop_front();
            }
            if open.events.len() != before {
                open.rewrite();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::company::mock::temp_dir;

    fn event(name: &str) -> AuditEvent {
        AuditEvent::new(name, Some("123456789".into()))
    }

    fn seqs(queue: &AuditQueue) -> Vec<u64> {
        queue.batch(BATCH).iter().map(|event| event.seq).collect()
    }

    #[test]
    fn numbers_and_unsent_events_survive_a_restart() {
        let dir = temp_dir("queue");
        let queue = AuditQueue::default();
        queue.push(&event("ignored"));
        assert_eq!((queue.len(), fs::read_dir(&dir).unwrap().count()), (0, 0), "closed means no file");
        queue.open(&dir);
        for name in ["a", "b", "c"] { queue.push(&event(name)); }
        queue.confirm(2);
        let queue = AuditQueue::default();
        queue.open(&dir);
        assert_eq!(seqs(&queue), [3]);
        queue.confirm(3);
        // Nothing left to read the numbers from but the header.
        let queue = AuditQueue::default();
        queue.open(&dir);
        queue.push(&event("d"));
        assert_eq!(seqs(&queue), [4]);
        queue.discard(&dir);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_damaged_file_keeps_what_it_can_and_never_reuses_numbers() {
        let dir = temp_dir("queue-damaged");
        let queue = AuditQueue::default();
        queue.open(&dir);
        for name in ["a", "b"] { queue.push(&event(name)); }
        let path = dir.join(FILE);
        let text = fs::read_to_string(&path).unwrap();
        // Cut in the middle of the last line.
        fs::write(&path, &text[..text.len() - 10]).unwrap();
        queue.open(&dir);
        queue.push(&event("c"));
        assert_eq!(seqs(&queue), [1, 2]);
        fs::write(&path, "garbage\n").unwrap();
        queue.open(&dir);
        queue.push(&event("d"));
        assert!(seqs(&queue)[0] > 1_000_000_000);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn paths_and_addresses_never_leave_the_device() {
        let mut sent = event("file_delete").with_path("/home/me/secret").with_file("../up/plan.txt", Some(4)).with_detail("failed: could not remove /home/me/secret folder/x");
        sent.address = Some("203.0.113.9".into());
        let json = serde_json::to_string(&QueuedEvent::new(1, &sent)).unwrap();
        for private in ["path\":", "address", "203.0.113.9", "/home", "secret", "../up"] {
            assert!(!json.contains(private), "{private} in {json}");
        }
        assert!(json.contains("plan.txt") && json.contains("failed: could not remove [path left out]"), "{json}");
        assert_eq!(without_paths(r#"failed: "C:\Users\me" is busy"#), "failed [path left out]");
        assert_eq!(without_paths("files blocked"), "files blocked");
    }

    #[test]
    fn numbers_the_console_cannot_store_are_clamped() {
        let dir = temp_dir("queue-numbers");
        let mut huge = event("file_upload_rejected").with_file("a", Some(u64::MAX));
        huge.duration_seconds = Some(1 << 63);
        huge.verified = Some(false);
        let queued = QueuedEvent::new(1, &huge);
        assert_eq!((queued.size_bytes, queued.duration_seconds, queued.verified), (Some(MAX_NUMBER), Some(MAX_NUMBER), Some(false)));
        // One left in the file by an older version, without the newer field.
        fs::write(dir.join(FILE), format!("{{\"next_seq\":2}}\n{{\"seq\":1,\"at\":1,\"event\":\"x\",\"size_bytes\":{}}}\n", u64::MAX)).unwrap();
        let queue = AuditQueue::default();
        queue.open(&dir);
        assert_eq!(queue.batch(BATCH)[0].size_bytes, Some(MAX_NUMBER));
        // Without a viewer there is nothing to verify.
        let mut nobody = AuditEvent::new("x", None);
        nobody.verified = Some(true);
        assert_eq!(QueuedEvent::new(1, &nobody).verified, None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_long_outage_drops_the_oldest_events() {
        let dir = temp_dir("queue-full");
        let queue = AuditQueue::default();
        queue.open(&dir);
        {
            let mut open = lock_unpoisoned(&queue.0);
            let open = open.as_mut().unwrap();
            for seq in 1..=MAX_EVENTS as u64 { open.events.push_back(QueuedEvent::new(seq, &event("x"))); }
            open.next_seq = MAX_EVENTS as u64 + 1;
        }
        queue.push(&event("newest"));
        assert_eq!(queue.len(), MAX_EVENTS + 1 - BATCH);
        assert_eq!(seqs(&queue)[0], BATCH as u64 + 1);
        let _ = fs::remove_dir_all(dir);
    }
}
