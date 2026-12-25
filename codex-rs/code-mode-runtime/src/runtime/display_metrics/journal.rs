//! Owns the bounded journal of display observations.

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::sync::OnceLock;

const JOURNAL_RECORD_LIMIT: usize = 256;

const JOURNAL_BYTE_LIMIT: usize = 256 * 1024;

const JOURNAL_FAILURE_RESERVE: usize = 512;

/// Set once the bounded journal can take no more rows, so later conversions
/// stop paying for snapshots nobody records.
static JOURNAL_CLOSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The journal sits beside this process's runtime observations.
pub(super) fn journal_directory() -> Option<&'static Path> {
    if JOURNAL_CLOSED.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    codex_protocol::timing::observations::journal_directory()
}

struct DisplayJournal {
    file: File,
    records: usize,
    charged_bytes: usize,
    next_sequence: u64,
    failed: bool,
}

impl DisplayJournal {
    fn open(directory: &Path) -> std::io::Result<Self> {
        if !directory.is_absolute() {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        for ancestor in directory.ancestors() {
            let metadata = std::fs::symlink_metadata(ancestor)?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if metadata.file_attributes() & 0x400 != 0 {
                    return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
                }
            }
        }
        let file = File::options()
            .write(true)
            .create_new(true)
            .open(directory.join(format!("display-metrics-{}.jsonl", std::process::id())))?;
        Ok(Self { file, records: 0, charged_bytes: 0, next_sequence: 1, failed: false })
    }

    fn fail(&mut self, reason: &'static str) {
        if self.failed {
            return;
        }
        self.failed = true;
        JOURNAL_CLOSED.store(true, std::sync::atomic::Ordering::Relaxed);
        let marker = serde_json::json!({
            "journal_kind": "failure", "version": 1,
            "process_id": std::process::id(), "sequence": self.next_sequence,
            "reason": reason,
        });
        if let Ok(mut bytes) = serde_json::to_vec(&marker) {
            bytes.push(b'\n');
            if bytes.len() <= JOURNAL_FAILURE_RESERVE
                && self.records < JOURNAL_RECORD_LIMIT
                && self.charged_bytes.saturating_add(bytes.len()) <= JOURNAL_BYTE_LIMIT
            {
                self.records += 1;
                self.charged_bytes += bytes.len();
                // A failed/partial marker is still rejected by the required
                // parser's strict LF/JSON/sequence/exact-call-count gates.
                let _ = self.file.write_all(&bytes);
            }
        }
    }

    fn append(&mut self, mut metric: serde_json::Value) {
        if self.failed {
            return;
        }
        metric["sequence"] = self.next_sequence.into();
        self.next_sequence = self.next_sequence.saturating_add(1);
        let Ok(mut bytes) = serde_json::to_vec(&metric) else {
            self.fail("serialization");
            return;
        };
        bytes.push(b'\n');
        if self.records >= JOURNAL_RECORD_LIMIT - 1 {
            self.fail("record_limit");
            return;
        }
        if self.charged_bytes.saturating_add(bytes.len())
            > JOURNAL_BYTE_LIMIT - JOURNAL_FAILURE_RESERVE
        {
            self.fail("byte_limit");
            return;
        }
        // Charge the whole attempted write: partial failures cannot exceed the
        // bound, and the reserved failure marker always fits.
        self.records += 1;
        self.charged_bytes += bytes.len();
        if self.file.write_all(&bytes).is_err() {
            self.fail("write_error");
        }
    }
}

pub(super) fn append_journal(metric: serde_json::Value) {
    static JOURNAL: OnceLock<Option<Mutex<DisplayJournal>>> = OnceLock::new();
    let Some(journal) = JOURNAL
        .get_or_init(|| {
            // Failure leaves a missing/empty journal, never a successful metric.
            // The required owning capture must reject it; do not fall back to logs.
            let journal = DisplayJournal::open(journal_directory()?).ok().map(Mutex::new);
            if journal.is_none() {
                JOURNAL_CLOSED.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            journal
        })
        .as_ref()
    else {
        return;
    };
    match journal.lock() {
        Ok(mut journal) => journal.append(metric),
        Err(poisoned) => poisoned.into_inner().fail("lock_poisoned"),
    }
}
