//! Bounded native client observations, written beside the runtime
//! observations journal whenever this process has one. No message bodies.
//!
//! Records use the existing process clock domain, not a second wall/QPC clock.
//! Missing files, partial writes, overflow (stage 0) and missing endpoints fail
//! qualification; none of them is evidence that an operation did not occur.
//! A finalized journal also needs a complete terminal seal (stage 1).
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::Duration;

const MAX_BYTES: u64 = 8 * 1024 * 1024;
const TERMINAL_ROW_RESERVE: u64 = 512;
const QUEUE_CAPACITY: usize = 4096;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const OVERFLOW_STAGE: u64 = 0;
const SEAL_STAGE: u64 = 1;

static JOURNAL: OnceLock<Option<Probe>> = OnceLock::new();

struct Probe {
    admission: Arc<Mutex<Admission>>,
    finished: Mutex<mpsc::Receiver<()>>,
}

struct Admission {
    // The writer never holds this lock during file work.
    sender: Option<mpsc::SyncSender<Event>>,
    terminal: Option<Terminal>,
}

enum Terminal {
    Overflow(Event),
    Seal,
}

#[derive(Clone, Copy)]
struct Event {
    at_ns: u64,
    stage: u64,
    connection: u64,
    thread: u64,
    turn: u64,
    operation: u64,
    values: [u64; 4],
}

fn now_ns() -> u64 {
    u64::try_from(super::process_monotonic_ns()).unwrap_or(u64::MAX)
}

struct Journal {
    file: File,
    sequence: u64,
    bytes: u64,
    domain: u64,
}

impl Journal {
    fn encode(&self, event: Event) -> serde_json::Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec(&[
            1,
            u64::from(std::process::id()),
            self.domain,
            self.sequence + 1,
            event.at_ns,
            event.stage,
            event.connection,
            event.thread,
            event.turn,
            event.operation,
            event.values[0],
            event.values[1],
            event.values[2],
            event.values[3],
        ])?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    fn append(&mut self, bytes: &[u8]) -> Option<()> {
        if self.bytes + bytes.len() as u64 > MAX_BYTES {
            return None;
        }
        self.file.write_all(bytes).ok()?;
        self.bytes += bytes.len() as u64;
        self.sequence += 1;
        Some(())
    }

    fn drain(
        &mut self,
        receiver: mpsc::Receiver<Event>,
        admission: &Mutex<Admission>,
    ) -> Option<()> {
        while let Ok(event) = receiver.recv() {
            let bytes = self.encode(event).ok()?;
            if self.bytes + bytes.len() as u64 > MAX_BYTES - TERMINAL_ROW_RESERVE {
                let overflow = self.encode(Event { stage: OVERFLOW_STAGE, ..event }).ok()?;
                return self.append(&overflow);
            }
            self.append(&bytes)?;
        }
        let terminal = admission.lock().ok()?.terminal.take()?;
        let row = match terminal {
            Terminal::Overflow(event) => Event { stage: OVERFLOW_STAGE, ..event },
            Terminal::Seal => Event {
                at_ns: now_ns(),
                stage: SEAL_STAGE,
                connection: 0,
                thread: 0,
                turn: 0,
                operation: 0,
                values: [0; 4],
            },
        };
        let bytes = self.encode(row).ok()?;
        self.append(&bytes)
    }
}

fn probe() -> Option<&'static Probe> {
    if let Some(probe) = JOURNAL.get() {
        return probe.as_ref();
    }
    // Records beside this process's runtime observations. An unselected
    // journal is asked again later, never latched off.
    let directory: PathBuf = super::observations::journal_directory()?.to_path_buf();
    JOURNAL
        .get_or_init(|| {
            if !directory.is_dir() {
                return None;
            }
            let clock_domain = super::process_clock_domain_id();
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(directory.join(format!(
                    "client-probe-{}-{clock_domain}.jsonl",
                    std::process::id(),
                )))
                .ok()?;
            let (sender, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
            let (finished_tx, finished) = mpsc::channel();
            let admission = Arc::new(Mutex::new(Admission {
                sender: Some(sender),
                terminal: None,
            }));
            let worker_admission = Arc::clone(&admission);
            let mut journal = Journal {
                file,
                sequence: 0,
                bytes: 0,
                domain: key(clock_domain),
            };
            thread::Builder::new()
                .name("client-probe-observations".into())
                .spawn(move || {
                    let _ = journal.drain(receiver, &worker_admission);
                    drop(journal);
                    let _ = finished_tx.send(());
                })
                .ok()?;
            Some(Probe { admission, finished: Mutex::new(finished) })
        })
        .as_ref()
}

/// Prepare the writer on the cold/owner path.
pub fn enabled() -> bool {
    probe().is_some()
}

/// FNV-1a identity only, never a content digest or proof of uniqueness.
pub fn key(value: &str) -> u64 {
    value
        .as_bytes()
        .iter()
        .fold(0xcbf29ce484222325, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        })
}

pub fn instance() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    if enabled() {
        NEXT.fetch_add(1, Ordering::Relaxed)
    } else {
        0
    }
}

/// v1: version, PID, domain key, sequence, process ns, stage, connection,
/// thread key, turn key, operation key, and four owner-defined numeric values.
/// Stages 100/101/102 = runtime ready/shutdown/join; 110/111/112 = facade;
/// 120 = extension warning enqueue outcome; 121 = public client receipt.
/// A hot-boundary record offers to the bounded writer, not to the filesystem.
pub fn record(
    stage: u64,
    connection: u64,
    thread: u64,
    turn: u64,
    operation: u64,
    values: [u64; 4],
) {
    // Only the journal owner can publish terminal stages.
    if matches!(stage, OVERFLOW_STAGE | SEAL_STAGE) || matches!(JOURNAL.get(), Some(None)) {
        return;
    }
    let at_ns = now_ns();
    let Some(probe) = probe() else { return };
    let Ok(mut admission) = probe.admission.lock() else { return };
    let Some(sender) = &admission.sender else { return };
    let event = Event { at_ns, stage, connection, thread, turn, operation, values };
    if let Err(error) = sender.try_send(event) {
        if let mpsc::TrySendError::Full(event) = error {
            admission.terminal = Some(Terminal::Overflow(event));
        }
        // Close the prefix after a handoff loss or writer failure.
        admission.sender.take();
    }
}

/// Finalize an existing journal after a normal, process-owned drain.
/// A failed or overflowing journal is never sealed. If the writer cannot
/// finish within the shutdown budget, no seal is inferred by this operation.
pub fn seal_after_normal_drain() {
    let Some(Some(probe)) = JOURNAL.get() else { return };
    let Ok(mut admission) = probe.admission.lock() else { return };
    if admission.sender.is_some() {
        admission.terminal = Some(Terminal::Seal);
        admission.sender.take();
    }
    drop(admission);
    if let Ok(finished) = probe.finished.lock() {
        let _ = finished.recv_timeout(DRAIN_TIMEOUT);
    }
}
