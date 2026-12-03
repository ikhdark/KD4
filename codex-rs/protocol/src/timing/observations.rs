//! Opt-in, content-free owner observations that can outlive a core turn.
//! Unlike the numeric client probe, this lane preserves exact string identities
//! and causal references. A receipt is not a provider or paint observation.
//! Runtime-async receipts acknowledge admission only. Confirm evidence by
//! finding the exact event in the journal; don't count a missing event as an
//! observed outcome. Scope binding reports whether the writer was available.
//! A gap reports a lost tail when it can be written; I/O failure or process
//! exit can leave an unconfirmed tail without a gap.
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;

use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::ThreadId;
use crate::protocol::TurnAbortReason;

const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_ROW_BYTES: usize = 1024 * 1024;
const MAX_SEGMENTS: u32 = 128;
const LANES: [&str; 4] = ["runtime", "mobile", "lifecycle", "request"];

struct Journal {
    lanes: [Option<SynchronousLane>; 4],
    unavailable_lanes: Vec<&'static str>,
    directory: PathBuf,
    rollover: bool,
}

const LANE_SUFFIXES: [&str; 4] = ["", "-mobile", "-lifecycle", "-request"];
const LANE_LIMITS: [usize; 4] = [MAX_BYTES, MAX_BYTES, 64 * 1024, 4 * 1024 * 1024];
const OVERFLOW_RESERVE: usize = 1024;

// One atomic reserves the global receipt sequence and a bounded async lane
// ticket together. A ticket orders rows even if a producer is descheduled
// before sending. Keep the two lane cursors and close bits below the sequence.
const CURSOR_BITS: u32 = 9;
const QUEUE_CAPACITY: usize = 1 << (CURSOR_BITS - 1);
const CURSOR_MASK: u64 = (1 << CURSOR_BITS) - 1;
const LANE_BITS: u32 = CURSOR_BITS + 1;
const SEQUENCE_SHIFT: u32 = 2 * LANE_BITS;
const SEQUENCE_STEP: u64 = 1 << SEQUENCE_SHIFT;
const NO_LOSS: u64 = u64::MAX;
static SEQUENCER: AtomicU64 = AtomicU64::new(0);

fn next_sequence() -> Option<u64> {
    // At 44 bits, the sequence limit is far beyond the total events that
    // can fit in a process's bounded journal segments.
    SEQUENCER
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |state| {
            state.checked_add(SEQUENCE_STEP)
        })
        .ok()
        .map(|old| (old >> SEQUENCE_SHIFT) + 1)
}

#[derive(Clone, Copy)]
enum AsyncLane {
    Runtime,
    Terminal,
}

impl AsyncLane {
    fn shift(self) -> u32 {
        match self {
            Self::Runtime => 0,
            Self::Terminal => LANE_BITS,
        }
    }

    fn tail(self, state: u64) -> u64 {
        (state >> self.shift()) & CURSOR_MASK
    }

    fn close_bit(self) -> u64 {
        1 << (self.shift() + CURSOR_BITS)
    }
}

struct AsyncHandoffState {
    lane: AsyncLane,
    released: AtomicU64,
    first_loss_ns: AtomicU64,
    writer_stopped: AtomicBool,
}

impl AsyncHandoffState {
    fn new(lane: AsyncLane) -> Self {
        Self {
            lane,
            released: AtomicU64::new(0),
            first_loss_ns: AtomicU64::new(NO_LOSS),
            writer_stopped: AtomicBool::new(false),
        }
    }

    fn available(&self) -> bool {
        SEQUENCER.load(Ordering::Acquire) & self.lane.close_bit() == 0
            && !self.writer_stopped.load(Ordering::Acquire)
    }

    fn reserve(&self, at_ns: u64) -> Option<(u64, u64)> {
        let mut old = SEQUENCER.load(Ordering::Acquire);
        loop {
            if old & self.lane.close_bit() != 0 || self.writer_stopped.load(Ordering::Acquire) {
                return None;
            }
            let ticket = self.lane.tail(old);
            let released = self.released.load(Ordering::Acquire);
            // Outstanding tickets include producers descheduled before send.
            // A half-range bound makes occupied ring slots unambiguous.
            let queued = ticket.wrapping_sub(released) & CURSOR_MASK;
            let full = queued == QUEUE_CAPACITY as u64;
            let advanced = old.checked_add(SEQUENCE_STEP).filter(|_| !full);
            let new = if let Some(advanced) = advanced {
                let shift = self.lane.shift();
                (advanced & !(CURSOR_MASK << shift)) | (((ticket + 1) & CURSOR_MASK) << shift)
            } else {
                old | self.lane.close_bit()
            };
            match SEQUENCER.compare_exchange_weak(old, new, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) if advanced.is_some() => return Some((new >> SEQUENCE_SHIFT, ticket)),
                Ok(_) => {
                    self.publish_loss(at_ns);
                    return None;
                }
                Err(current) => old = current,
            }
        }
    }

    fn note_loss(&self, at_ns: u64) {
        let bit = self.lane.close_bit();
        if SEQUENCER.fetch_or(bit, Ordering::AcqRel) & bit == 0 {
            self.publish_loss(at_ns);
        }
    }

    fn publish_loss(&self, at_ns: u64) {
        self.first_loss_ns.store(at_ns.min(NO_LOSS - 1), Ordering::Release);
    }
}

struct AsyncHandoff<T> {
    sender: mpsc::SyncSender<(u64, T)>,
    state: Arc<AsyncHandoffState>,
    worker: thread::Thread,
}

impl<T> AsyncHandoff<T> {
    fn available(&self) -> bool {
        self.state.available()
    }

    fn note_loss(&self, at_ns: u64) {
        self.state.note_loss(at_ns);
        self.worker.unpark();
    }

    fn send(&self, at_ns: u64, row: impl FnOnce(u64, Receipt) -> T) -> Option<Receipt> {
        let reservation = self.state.reserve(at_ns);
        let Some((sequence, ticket)) = reservation else {
            self.worker.unpark();
            return None;
        };
        let receipt = receipt_for(sequence, at_ns, at_ns);
        if self.sender.try_send((ticket, row(sequence, receipt.clone()))).is_err() {
            // Capacity is reserved before try_send. A handoff failure cannot
            // be bridged by pending later tickets (e.g. the writer exited).
            self.state.writer_stopped.store(true, Ordering::Release);
            self.worker.unpark();
            return None;
        }
        self.worker.unpark();
        Some(receipt)
    }
}

struct AsyncReader<T> {
    receiver: mpsc::Receiver<(u64, T)>,
    state: Arc<AsyncHandoffState>,
    pending: [Option<T>; QUEUE_CAPACITY],
    head: u64,
}

enum AsyncRead<T> {
    Row(T),
    Loss(u64),
    Closed,
}

impl<T> AsyncReader<T> {
    fn new(receiver: mpsc::Receiver<(u64, T)>, state: Arc<AsyncHandoffState>) -> Self {
        Self {
            receiver,
            state,
            pending: std::array::from_fn(|_| None),
            head: 0,
        }
    }

    fn read(&mut self) -> AsyncRead<T> {
        loop {
            if self.state.writer_stopped.load(Ordering::Acquire) {
                return AsyncRead::Closed;
            }
            if let Some(row) = self.pending[self.head as usize % QUEUE_CAPACITY].take() {
                self.head = (self.head + 1) & CURSOR_MASK;
                self.state.released.store(self.head, Ordering::Release);
                return AsyncRead::Row(row);
            }
            match self.receiver.try_recv() {
                Ok((ticket, row)) => {
                    self.pending[ticket as usize % QUEUE_CAPACITY] = Some(row);
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => return AsyncRead::Closed,
                Err(mpsc::TryRecvError::Empty) => {}
            }
            let packed = SEQUENCER.load(Ordering::Acquire);
            if packed & self.state.lane.close_bit() != 0
                && self.state.lane.tail(packed) == self.head
            {
                let loss = self.state.first_loss_ns.load(Ordering::Acquire);
                if loss != NO_LOSS {
                    return AsyncRead::Loss(loss);
                }
            }
            // A sender or the close winner unparks after publishing. Only
            // the writer can wait for an earlier reservation to arrive.
            thread::park();
        }
    }
}

struct SynchronousLane {
    lane: Mutex<Lane>,
    stopped: AtomicBool,
}

struct Lane {
    file: File,
    sequence: u64,
    bytes: usize,
    stopped: bool,
    segment: u32,
    last_id: Option<String>,
    previous_segment_last_id: Option<String>,
}

struct LaneTarget<'a> {
    directory: &'a Path,
    name: &'static str,
    suffix: &'static str,
    limit: usize,
    rollover: bool,
}

struct JournalSelection {
    requested: bool,
    directory: Option<PathBuf>,
    create_at_home: bool,
}

static APP_SERVER_SELECTION: OnceLock<JournalSelection> = OnceLock::new();

/// The standalone app-server owns recording from startup. Inherit an explicit
/// destination from existing isolated recording workloads; absence of these
/// variables (or a path alone) cannot disable or redirect automatic recording.
pub fn configure_app_server(codex_home: &Path) {
    let _ = APP_SERVER_SELECTION.get_or_init(|| {
        let override_dir = legacy_selection()
            .directory
            .as_ref()
            .filter(|path| path.is_absolute())
            .cloned();
        JournalSelection {
            requested: true,
            create_at_home: override_dir.is_none(),
            directory: Some(override_dir.unwrap_or_else(|| codex_home.join("runtime/observations"))),
        }
    });
}

fn legacy_selection() -> &'static JournalSelection {
    static LEGACY_SELECTION: OnceLock<JournalSelection> = OnceLock::new();
    LEGACY_SELECTION.get_or_init(|| {
        let requested = std::env::var("CODEX_RUNTIME_OBSERVATIONS").as_deref() == Ok("1");
        JournalSelection {
            requested,
            directory: requested
                .then(|| std::env::var_os("CODEX_RUNTIME_OBSERVATIONS_DIR"))
                .flatten()
                .map(PathBuf::from),
            create_at_home: false,
        }
    })
}

fn selection() -> &'static JournalSelection {
    APP_SERVER_SELECTION.get().unwrap_or_else(|| legacy_selection())
}

fn journal_directory() -> Option<&'static Path> {
    let selection = selection();
    let directory = selection.directory.as_deref().filter(|path| path.is_absolute())?;
    static HOME_DIRECTORY_READY: OnceLock<bool> = OnceLock::new();
    if selection.create_at_home
        && !*HOME_DIRECTORY_READY.get_or_init(|| std::fs::create_dir_all(directory).is_ok())
    {
        return None;
    }
    Some(directory)
}

fn journal() -> Option<&'static Journal> {
    let directory = journal_directory()?;
    static JOURNAL: OnceLock<Option<Journal>> = OnceLock::new();
    JOURNAL
        .get_or_init(|| {
            if !directory.is_dir() {
                return None;
            }
            let directory = directory.to_path_buf();
            let ordinary = Lane::open(&directory, LANE_SUFFIXES[0])?;
            let lanes = [
                Some(ordinary),
                Lane::open(&directory, LANE_SUFFIXES[1]),
                Lane::open(&directory, LANE_SUFFIXES[2]),
                Lane::open(&directory, LANE_SUFFIXES[3]),
            ];
            let unavailable_lanes = LANES
                .into_iter()
                .zip(&lanes)
                .filter_map(|(name, lane)| lane.is_none().then_some(name))
                .collect();
            Some(Journal {
                lanes: lanes.map(|lane| lane.map(|lane| SynchronousLane {
                    lane: Mutex::new(lane),
                    stopped: AtomicBool::new(false),
                })),
                unavailable_lanes,
                directory,
                rollover: rollover_enabled(),
            })
        })
        .as_ref()
}

pub fn enabled() -> bool {
    journal().is_some()
}

/// Snapshot of the synchronous lanes that opened in this producer. It does
/// not attest that anything was written or that asynchronous lanes drained.
pub fn startup_status() -> (bool, Option<PathBuf>, Vec<&'static str>) {
    let requested = selection().requested;
    let directory = selection().directory.as_ref().filter(|path| path.is_absolute()).cloned();
    let lanes = journal()
        .map(|journal| {
            LANES
                .into_iter()
                .zip(&journal.lanes)
                .filter_map(|(name, lane)| {
                    let lane = lane.as_ref()?;
                    (!lane.stopped.load(Ordering::Acquire)).then_some(name)
                })
                .collect()
        })
        .unwrap_or_default();
    (requested, directory, lanes)
}

#[derive(Clone, Debug)]
pub struct Receipt {
    pub id: String,
    /// Owning-boundary occurrence, independent of file/admission order.
    pub at_ns: u64,
    ordered_at_ns: u64,
}

/// Call only at an owning boundary. data must contain identities, counts and
/// outcomes, never commands, environment values, message bodies or credentials.
/// A receipt confirms append, not a filesystem flush. No retry runs.
pub fn record(
    kind: &str,
    thread: &str,
    turn: &str,
    operation: &str,
    data: Value,
) -> Option<Receipt> {
    if !selection().requested {
        return None;
    }
    record_at(occurrence_now()?, kind, thread, turn, operation, data)
}

/// Append a receipt using an owning-boundary timestamp captured in this
/// process's monotonic clock domain, e.g. before handing off to a writer.
/// The same content and append-confirmation contract as [record] applies.
pub fn record_at(
    at_ns: u64,
    kind: &str,
    thread: &str,
    turn: &str,
    operation: &str,
    data: Value,
) -> Option<Receipt> {
    let journal = journal()?;
    // Frame detail must not exhaust the budget for request disposition or
    // socket lifecycle. Keep the retirement reserve independent of both.
    let requested_lane = if kind == "mobile_connection_retired" {
        2
    } else if kind.starts_with("mobile_rpc_") || kind.starts_with("mobile_socket_") {
        3
    } else if kind.starts_with("mobile_") {
        1
    } else {
        0
    };
    // A secondary file failure must not disable ordinary observations. Fall
    // back to the original shared budget and explicitly report lost isolation.
    let index = if journal.lanes[requested_lane].is_some() { requested_lane } else { 0 };
    let lane_handle = journal.lanes[index].as_ref()?;
    if lane_handle.stopped.load(Ordering::Acquire) {
        return None;
    }
    let facts = EventFacts::new(kind, [thread, turn, operation], &data, &journal.unavailable_lanes);
    let row = PreparedRow::new(&facts)?;
    let mut lane = lane_handle.lane.lock().ok()?;
    if lane.stopped {
        return None;
    }
    let sequence = next_sequence()?;
    let receipt = make_receipt(sequence, at_ns, occurrence_now()?)?;
    let target = LaneTarget {
        directory: &journal.directory,
        name: LANES[index],
        suffix: LANE_SUFFIXES[index],
        limit: LANE_LIMITS[index],
        rollover: journal.rollover,
    };
    let written = lane.write(row, sequence, &receipt, &target, &journal.unavailable_lanes);
    if lane.stopped {
        lane_handle.stopped.store(true, Ordering::Release);
    }
    written.map(|()| receipt)
}

fn rollover_enabled() -> bool {
    // An explicit non-"1" value preserves the original one-segment budget.
    std::env::var_os("CODEX_RUNTIME_OBSERVATIONS_ROLLOVER").is_none_or(|value| value == "1")
}

fn occurrence_now() -> Option<u64> {
    u64::try_from(super::process_monotonic_ns()).ok()
}

#[derive(Serialize)]
struct EventFacts<'a> {
    kind: &'a str,
    thread_id: &'a str,
    turn_id: &'a str,
    operation_id: &'a str,
    data: &'a Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    unavailable_journal_lanes: Option<&'a [&'static str]>,
}

impl<'a> EventFacts<'a> {
    fn new(
        kind: &'a str,
        [thread_id, turn_id, operation_id]: [&'a str; 3],
        data: &'a Value,
        unavailable_journal_lanes: &'a [&'static str],
    ) -> Self {
        Self {
            kind,
            thread_id,
            turn_id,
            operation_id,
            data,
            unavailable_journal_lanes: (!unavailable_journal_lanes.is_empty())
                .then_some(unavailable_journal_lanes),
        }
    }
}

#[derive(Serialize)]
struct RowOrder<'a> {
    version: u8,
    pid: u32,
    clock_id: &'static str,
    id: &'a str,
    seq: u64,
    journal_lane: &'static str,
    lane_seq: u64,
    // Keep the v1 file-order clock nondecreasing even when concurrent owning
    // boundaries reach serialization or admission out of occurrence order.
    at_ns: u64,
    occurred_at_ns: u64,
    #[serde(flatten)]
    segment: Option<Segment<'a>>,
}

#[derive(Serialize)]
struct Segment<'a> {
    journal_segment: u32,
    previous_segment_last_id: Option<&'a str>,
}

// Exact JSON encoding, bounded before the serializer can grow the buffer or
// traverse additional data. The same limit also applies to the assembled row.
#[derive(Default)]
struct RowBuffer {
    bytes: Vec<u8>,
    too_large: bool,
}

impl Write for RowBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let needed = self.bytes.len().saturating_add(bytes.len());
        if needed > MAX_ROW_BYTES {
            self.too_large = true;
            return Err(std::io::Error::other("observation row exceeds byte limit"));
        }
        if needed > self.bytes.capacity() {
            let target = needed.max(self.bytes.capacity().saturating_mul(2)).min(MAX_ROW_BYTES);
            self.bytes.reserve_exact(target - self.bytes.len());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct PreparedRow {
    buffer: RowBuffer,
    prefix_len: Option<usize>,
}

impl PreparedRow {
    fn new(facts: &EventFacts<'_>) -> Option<Self> {
        let mut buffer = RowBuffer::default();
        let prefix_len = match serde_json::to_writer(&mut buffer, facts) {
            Ok(()) => {
                // Remove the closing brace so bounded order fields can be
                // appended as siblings without reencoding the payload.
                buffer.bytes.pop()?;
                buffer.bytes.push(b',');
                Some(buffer.bytes.len())
            }
            Err(_) if buffer.too_large => {
                buffer = RowBuffer::default();
                None
            }
            Err(_) => return None,
        };
        Some(Self { buffer, prefix_len })
    }

    fn finish(
        &mut self,
        lane: &Lane,
        target: &LaneTarget<'_>,
        sequence: u64,
        receipt: &Receipt,
    ) -> Option<()> {
        let Some(prefix_len) = self.prefix_len else {
            self.buffer.too_large = true;
            return Some(());
        };
        self.buffer.bytes.truncate(prefix_len);
        self.buffer.too_large = false;
        let order = RowOrder {
            version: 1,
            pid: std::process::id(),
            clock_id: super::process_clock_domain_id(),
            id: &receipt.id,
            seq: sequence,
            journal_lane: target.name,
            lane_seq: lane.sequence.checked_add(1)?,
            at_ns: receipt.ordered_at_ns,
            occurred_at_ns: receipt.at_ns,
            segment: target.rollover.then_some(Segment {
                journal_segment: lane.segment,
                previous_segment_last_id: lane.previous_segment_last_id.as_deref(),
            }),
        };
        let fields = serde_json::to_vec(&order).ok()?;
        if self.buffer.write_all(&fields[1..]).is_err() && !self.buffer.too_large {
            return None;
        }
        Some(())
    }
}

impl Lane {
    fn open(directory: &Path, suffix: &str) -> Option<Self> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(directory.join(format!(
                "runtime-{}-{}{}.jsonl",
                std::process::id(),
                super::process_clock_domain_id(),
                suffix
            )))
            .ok()?;
        Some(Self {
            file,
            sequence: 0,
            bytes: 0,
            stopped: false,
            segment: 0,
            last_id: None,
            previous_segment_last_id: None,
        })
    }

    fn write(
        &mut self,
        mut row: PreparedRow,
        sequence: u64,
        receipt: &Receipt,
        target: &LaneTarget<'_>,
        unavailable_lanes: &[&'static str],
    ) -> Option<()> {
        row.finish(self, target, sequence, receipt)?;
        let mut rollover_failed = false;
        if target.rollover && !row.buffer.too_large
            && !self.fits(row.buffer.bytes.len(), OVERFLOW_RESERVE, target.limit)
            && self.segment + 1 < MAX_SEGMENTS
        {
            let path = target.directory.join(format!(
                "runtime-{}-{}{}-part{:06}.jsonl",
                std::process::id(), super::process_clock_domain_id(), target.suffix, self.segment + 1
            ));
            if let Ok(file) = OpenOptions::new().write(true).create_new(true).open(path) {
                self.file = file;
                self.segment += 1;
                self.bytes = 0;
                self.sequence = 0;
                self.previous_segment_last_id = self.last_id.clone();
                row.finish(self, target, sequence, receipt)?;
            } else {
                rollover_failed = true;
            }
        }
        let len = row.buffer.bytes.len();
        if row.buffer.too_large || !self.fits(len, OVERFLOW_RESERVE, target.limit) {
            let reason = if row.buffer.too_large { "row_too_large" }
                else if rollover_failed { "rollover_create_failed" }
                else if target.rollover { "segment_limit" }
                else { "byte_limit" };
            if target.suffix == RUNTIME_ASYNC_SUFFIX {
                // An admission ID never identifies a replacement gap record.
                let _ = self.write_handoff_gap(receipt.at_ns, reason, target);
                return None;
            }
            let mut data = json!({"retained_bytes":self.bytes, "reason":reason,
                "first_dropped_at_ns":receipt.at_ns, "last_retained_event_id":self.last_id});
            if row.buffer.too_large {
                data["row_bytes_at_least"] = json!(MAX_ROW_BYTES + 1);
            } else {
                data["row_bytes"] = json!(len);
            }
            if target.suffix == TERMINAL_SUFFIX {
                // The terminal overflow must not borrow a dropped receipt's ID.
                let _ = self.write_async_gap(target, &data);
            } else {
                let _ = self.write_gap(sequence, receipt, target, &data, unavailable_lanes);
            }
            return None;
        }
        self.append(row.buffer.bytes, receipt, target.limit)
    }

    fn fits(&self, len: usize, reserve: usize, limit: usize) -> bool {
        len <= MAX_ROW_BYTES && len + reserve <= limit.saturating_sub(self.bytes)
    }

    fn append(&mut self, mut bytes: Vec<u8>, receipt: &Receipt, limit: usize) -> Option<()> {
        if !self.fits(bytes.len(), 1, limit) {
            self.stopped = true;
            return None;
        }
        bytes.reserve_exact(1);
        bytes.push(b'\n');
        if self.file.write_all(&bytes).is_err() {
            self.stopped = true;
            return None;
        }
        self.sequence += 1;
        self.last_id = Some(receipt.id.clone());
        self.bytes += bytes.len();
        Some(())
    }

    fn write_gap(
        &mut self,
        sequence: u64,
        receipt: &Receipt,
        target: &LaneTarget<'_>,
        data: &Value,
        unavailable_lanes: &[&'static str],
    ) -> Option<()> {
        self.stopped = true;
        let facts = EventFacts::new("capture_overflow", ["", "", ""], data, unavailable_lanes);
        let mut row = PreparedRow::new(&facts)?;
        row.finish(self, target, sequence, receipt)?;
        if row.buffer.too_large {
            return None;
        }
        // Mark the retained segment in its existing reserve. Opening another
        // file could itself be the cause of the gap.
        self.append(row.buffer.bytes, receipt, target.limit)
    }

    fn write_handoff_gap(
        &mut self,
        first_dropped_at_ns: u64,
        reason: &str,
        target: &LaneTarget<'_>,
    ) -> Option<()> {
        let data = json!({"reason":reason, "first_dropped_at_ns":first_dropped_at_ns,
            "last_retained_event_id":self.last_id});
        self.write_async_gap(target, &data)
    }

    fn write_async_gap(&mut self, target: &LaneTarget<'_>, data: &Value) -> Option<()> {
        self.stopped = true;
        let sequence = next_sequence()?;
        let at_ns = occurrence_now()?;
        let receipt = receipt_for(sequence, at_ns, at_ns);
        self.write_gap(sequence, &receipt, target, data, &[])
    }
}

const RUNTIME_ASYNC_LANE: &str = "runtime-async";
const RUNTIME_ASYNC_SUFFIX: &str = "-async";
const MAX_RUNTIME_ASYNC_ROW_BYTES: usize = 64 * 1024;
const MAX_RUNTIME_ASYNC_DEPTH: usize = 32;
static RUNTIME_ASYNC: OnceLock<Option<RuntimeAsyncSink>> = OnceLock::new();

type RuntimeAsyncSink = AsyncHandoff<RuntimeAsyncRow>;

struct RuntimeAsyncRow {
    sequence: u64,
    receipt: Receipt,
    kind: String,
    scope: [String; 3],
    data: Value,
    span_timing: RuntimeSpanTiming,
}

enum RuntimeSpanTiming {
    Event,
    Start(Arc<AtomicU64>),
    Finish(Arc<AtomicU64>),
}

/// Prepare at startup or scope binding, outside a hot observer. Returns false
/// when disabled, setup failed, or admission already stopped. A true result
/// means the writer has been launched; it does not prove a file open or append.
pub fn prepare_runtime_async_lane() -> bool {
    RUNTIME_ASYNC
        .get_or_init(|| {
            let directory = journal_directory()?.to_path_buf();
            let _ = super::process_clock_domain_id();
            let rollover = rollover_enabled();
            let (sender, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
            let state = Arc::new(AsyncHandoffState::new(AsyncLane::Runtime));
            let worker_state = Arc::clone(&state);
            let worker = thread::Builder::new()
                .name("runtime-async-observations".into())
                .spawn(move || {
                    if let Some(lane) = Lane::open(&directory, RUNTIME_ASYNC_SUFFIX) {
                        write_runtime_async_lane(
                            lane,
                            &directory,
                            rollover,
                            AsyncReader::new(receiver, Arc::clone(&worker_state)),
                        );
                    }
                    worker_state.writer_stopped.store(true, Ordering::Release);
                })
                .ok()?;
            Some(RuntimeAsyncSink {
                sender,
                state,
                worker: worker.thread().clone(),
            })
        })
        .as_ref()
        .is_some_and(RuntimeAsyncSink::available)
}

fn runtime_async_sink() -> Option<&'static RuntimeAsyncSink> {
    RUNTIME_ASYNC.get()?.as_ref().filter(|sink| sink.available())
}

/// Check the prepared lane without initializing it or waiting for the writer.
pub fn runtime_async_enabled() -> bool {
    runtime_async_sink().is_some()
}

/// Hand off content-free owner observations without waiting for capacity, a
/// producer lock, or the writer. This receipt is not confirmation of append.
/// The first admission loss closes the FIFO prefix after any admission
/// already in flight; there is no synchronous fallback or retry.
pub fn enqueue_runtime(
    kind: &str,
    thread: &str,
    turn: &str,
    operation: &str,
    data: Value,
) -> Option<Receipt> {
    enqueue_runtime_at(occurrence_now()?, kind, thread, turn, operation, data)
}

fn enqueue_runtime_at(
    at_ns: u64,
    kind: &str,
    thread: &str,
    turn: &str,
    operation: &str,
    data: Value,
) -> Option<Receipt> {
    enqueue_runtime_row(at_ns, kind, thread, turn, operation, data, RuntimeSpanTiming::Event)
}

fn enqueue_runtime_row(
    at_ns: u64,
    kind: &str,
    thread: &str,
    turn: &str,
    operation: &str,
    data: Value,
    span_timing: RuntimeSpanTiming,
) -> Option<Receipt> {
    let sink = runtime_async_sink()?;
    let mut budget = MAX_RUNTIME_ASYNC_ROW_BYTES - 512; // fixed row envelope
    if kind == "capture_overflow"
        || [kind, thread, turn, operation]
            .into_iter()
            .try_for_each(|value| charge_runtime_async_string(&mut budget, value))
            .is_none()
        || charge_runtime_async_value(&mut budget, &data, 0).is_none()
    {
        sink.note_loss(at_ns);
        return None;
    }
    let kind = kind.to_owned();
    let scope = [thread.to_owned(), turn.to_owned(), operation.to_owned()];
    sink.send(at_ns, |sequence, receipt| RuntimeAsyncRow {
        sequence,
        receipt,
        kind,
        scope,
        data,
        span_timing,
    })
}

fn charge_runtime_async_bytes(budget: &mut usize, bytes: usize) -> Option<()> {
    *budget = budget.checked_sub(bytes)?;
    Some(())
}

fn charge_runtime_async_string(budget: &mut usize, value: &str) -> Option<()> {
    // Worst-case JSON escaping, without walking or serializing the string.
    charge_runtime_async_bytes(budget, value.len().checked_mul(6)?)
}

fn charge_runtime_async_value(budget: &mut usize, value: &Value, depth: usize) -> Option<()> {
    if depth >= MAX_RUNTIME_ASYNC_DEPTH {
        return None;
    }
    // Covers quotes, delimiters, and scalar literals, and also bounds the
    // number of tiny values that can be walked or retained in one queue row.
    charge_runtime_async_bytes(budget, 16)?;
    match value {
        Value::String(value) => charge_runtime_async_string(budget, value)?,
        // The workspace enables arbitrary_precision, so account for the
        // stored numeric string, not just the usual machine number widths.
        Value::Number(value) => charge_runtime_async_bytes(budget, value.as_str().len())?,
        Value::Array(values) => {
            for value in values {
                charge_runtime_async_value(budget, value, depth + 1)?;
            }
        }
        Value::Object(values) => {
            for (key, value) in values {
                charge_runtime_async_string(budget, key)?;
                charge_runtime_async_value(budget, value, depth + 1)?;
            }
        }
        Value::Null | Value::Bool(_) => {}
    }
    Some(())
}

fn make_receipt(sequence: u64, at_ns: u64, ordered_at_ns: u64) -> Option<Receipt> {
    (at_ns <= ordered_at_ns).then(|| receipt_for(sequence, at_ns, ordered_at_ns))
}

fn receipt_for(sequence: u64, at_ns: u64, ordered_at_ns: u64) -> Receipt {
    Receipt {
        id: format!("{}:{sequence}", super::process_clock_domain_id()),
        at_ns,
        ordered_at_ns,
    }
}

fn order_async_receipt(receipt: &mut Receipt, previous_at_ns: &mut u64) {
    // A previous ticket's occurrence was captured before this ticket was
    // acquired. Clamping to that occurrence keeps file order nondecreasing
    // without advancing a start past the point when its owner could proceed.
    *previous_at_ns = (*previous_at_ns).max(receipt.at_ns);
    receipt.ordered_at_ns = *previous_at_ns;
}

fn write_runtime_async_lane(
    mut lane: Lane,
    directory: &Path,
    rollover: bool,
    mut reader: AsyncReader<RuntimeAsyncRow>,
) {
    let target = LaneTarget {
        directory,
        name: RUNTIME_ASYNC_LANE,
        suffix: RUNTIME_ASYNC_SUFFIX,
        limit: MAX_BYTES,
        rollover,
    };
    let mut previous_at_ns = 0;
    loop {
        match reader.read() {
            AsyncRead::Row(mut pending) => {
                order_async_receipt(&mut pending.receipt, &mut previous_at_ns);
                match pending.span_timing {
                    RuntimeSpanTiming::Event => {}
                    RuntimeSpanTiming::Start(start) => {
                        start.store(pending.receipt.ordered_at_ns, Ordering::Relaxed);
                    }
                    RuntimeSpanTiming::Finish(start) => {
                        pending.data["start_ns"] = start.load(Ordering::Relaxed).into();
                    }
                }
                let facts = EventFacts::new(
                    &pending.kind,
                    pending.scope.each_ref().map(String::as_str),
                    &pending.data,
                    &[],
                );
                let written = PreparedRow::new(&facts).and_then(|row| {
                    lane.write(row, pending.sequence, &pending.receipt, &target, &[])
                });
                if written.is_none() {
                    if !lane.stopped {
                        let _ = lane.write_handoff_gap(
                            pending.receipt.at_ns, "row_serialization_failed", &target,
                        );
                    }
                    break;
                }
            }
            AsyncRead::Loss(first_dropped_at_ns) => {
                let _ = lane.write_handoff_gap(
                    first_dropped_at_ns, "runtime_async_handoff_loss", &target,
                );
                break;
            }
            AsyncRead::Closed => break,
        }
    }
}

const TERMINAL_LANE: &str = "terminal";
const TERMINAL_SUFFIX: &str = "-terminal";
const MAX_TERMINAL_ID_BYTES: usize = 4096;
static TERMINAL: OnceLock<Option<TerminalSink>> = OnceLock::new();

type TerminalSink = AsyncHandoff<TerminalRow>;

struct TerminalRow {
    sequence: u64,
    receipt: Receipt,
    thread: String,
    turn: String,
    operation: String,
    observation: TerminalObservation,
}

/// Start the detached writer at startup or scope binding, never at a durability
/// boundary. True means a handoff is expected, not that a row persisted.
pub fn prepare_terminal_lane() -> bool {
    TERMINAL
        .get_or_init(|| {
            let directory = journal_directory()?.to_path_buf();
            // Even the first producer can read the initialized process clock.
            let _ = super::process_clock_domain_id();
            let rollover = rollover_enabled();
            let (sender, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
            let state = Arc::new(AsyncHandoffState::new(AsyncLane::Terminal));
            let worker_state = Arc::clone(&state);
            let worker = thread::Builder::new()
                .name("terminal-observations".into())
                .spawn(move || {
                    let _ = write_terminal_lane(
                        directory, rollover, AsyncReader::new(receiver, Arc::clone(&worker_state)),
                    );
                    worker_state.writer_stopped.store(true, Ordering::Release);
                })
                .ok()?;
            Some(TerminalSink {
                sender,
                state,
                worker: worker.thread().clone(),
            })
        })
        .as_ref()
        .is_some_and(TerminalSink::available)
}

fn terminal_sink() -> Option<&'static TerminalSink> {
    TERMINAL.get()?.as_ref().filter(|sink| sink.available())
}

pub fn terminal_enabled() -> bool {
    terminal_sink().is_some()
}

impl AsyncHandoff<TerminalRow> {
    fn enqueue(
        &self,
        thread: &str,
        turn: &str,
        operation: &str,
        observation: TerminalObservation,
    ) -> Option<Receipt> {
        let at_ns = occurrence_now()?;
        if [thread, turn, operation]
            .into_iter()
            .any(|id| id.len() > MAX_TERMINAL_ID_BYTES)
        {
            self.note_loss(at_ns);
            return None;
        }
        let thread = thread.into();
        let turn = turn.into();
        let operation = operation.into();
        self.send(at_ns, |sequence, receipt| TerminalRow {
            sequence,
            receipt,
            thread,
            turn,
            operation,
            observation,
        })
    }
}

/// A terminal outcome could not acquire its exact scope without waiting.
pub fn note_terminal_scope_loss() {
    if let Some(sink) = terminal_sink()
        && let Some(at_ns) = occurrence_now()
    {
        sink.note_loss(at_ns);
    }
}

fn write_terminal_lane(
    directory: PathBuf,
    rollover: bool,
    mut reader: AsyncReader<TerminalRow>,
) -> Option<()> {
    let mut lane = Lane::open(&directory, TERMINAL_SUFFIX)?;
    let target = LaneTarget {
        directory: &directory,
        name: TERMINAL_LANE,
        suffix: TERMINAL_SUFFIX,
        limit: MAX_BYTES,
        rollover,
    };
    let mut previous_at_ns = 0;
    loop {
        match reader.read() {
            AsyncRead::Row(mut pending) => {
                order_async_receipt(&mut pending.receipt, &mut previous_at_ns);
                let (kind, data) = pending.observation.into_parts(pending.receipt.ordered_at_ns);
                let facts = EventFacts::new(
                    kind, [&pending.thread, &pending.turn, &pending.operation], &data, &[],
                );
                let written = PreparedRow::new(&facts).and_then(|row| {
                    lane.write(row, pending.sequence, &pending.receipt, &target, &[])
                });
                // If a start cannot be retained, the writer cannot advance to
                // its finish. No retry or later row can bridge a file failure.
                if written.is_none() {
                    if !lane.stopped {
                        let _ = lane.write_handoff_gap(
                            pending.receipt.at_ns, "row_serialization_failed", &target,
                        );
                    }
                    return None;
                }
            }
            AsyncRead::Loss(first_dropped_at_ns) => {
                return lane.write_handoff_gap(first_dropped_at_ns, "terminal_handoff_loss", &target);
            }
            AsyncRead::Closed => return None,
        }
    }
}

pub enum CoreTerminalOutcome {
    Success,
    Failed,
    Cancelled(TurnAbortReason),
}

pub fn record_core_terminal(scope: &str, turn: &str, outcome: CoreTerminalOutcome, persist: bool) {
    if let Some(sink) = terminal_sink() {
        let _ = sink.enqueue("", scope, turn, TerminalObservation::Core { outcome, persist });
    }
}

/// Terminal state of an exact assignment attempt observed by its selected-child wait.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentJoinState {
    Completed,
    NeedsMain,
    Violated,
    Abandoned,
}

/// Content-free facts for the selected-child join observation.
#[derive(Serialize)]
pub struct AgentJoinObservation {
    pub child_thread_id: ThreadId,
    pub assignment_id: Uuid,
    pub attempt_id: Uuid,
    pub state: AgentJoinState,
    pub receipt_available: bool,
}

/// Hand off a selected-child join to the prepared lane; never wait for the writer.
pub fn record_agent_joined(scope: &str, operation: &str, join: AgentJoinObservation) {
    if let Some(sink) = terminal_sink() {
        let _ = sink.enqueue("", scope, operation, TerminalObservation::AgentJoined(join));
    }
}

#[derive(Clone, Copy)]
pub enum TerminalPhase {
    RolloutAppend,
    RolloutBarrier,
}

impl TerminalPhase {
    fn kinds_and_ack(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::RolloutAppend => (
                "terminal_rollout_append_started",
                "terminal_rollout_append_finished",
                "append_acknowledged",
            ),
            Self::RolloutBarrier => (
                "terminal_rollout_barrier_started",
                "terminal_rollout_barrier_finished",
                "barrier_acknowledged",
            ),
        }
    }
}

#[derive(Clone, Copy)]
enum TerminalSpanKind {
    Core(TerminalPhase),
    DurableRollout,
}

impl TerminalSpanKind {
    fn operation(self, turn: &str) -> &str {
        match self {
            Self::Core(_) => turn,
            Self::DurableRollout => "writer_barrier",
        }
    }

    fn started(self) -> (&'static str, Value) {
        match self {
            Self::Core(phase) => (phase.kinds_and_ack().0, Value::Null),
            Self::DurableRollout => (
                "durable_rollout_started",
                json!({"scope":"ordered_rollout_and_payload_sync_not_a_state_db_or_client_ack"}),
            ),
        }
    }

    fn finished_kind(self) -> &'static str {
        match self {
            Self::Core(phase) => phase.kinds_and_ack().1,
            Self::DurableRollout => "durable_rollout_finished",
        }
    }
}

enum TerminalEnd {
    OwnerOutcome(&'static str),
    RolloutSynced {
        materialized: bool,
        pending_items: usize,
        namespace_sync_pending: bool,
    },
}

impl TerminalEnd {
    fn into_parts(self) -> (&'static str, Value) {
        match self {
            Self::OwnerOutcome(outcome) => (outcome, Value::Null),
            Self::RolloutSynced {
                materialized,
                pending_items,
                namespace_sync_pending,
            } => {
                let reason = if materialized {
                    "exact_index_revision_unavailable_at_sync"
                } else {
                    "index_not_materialized"
                };
                (
                    "synced",
                    json!({
                        "checkpoint":{"available":false, "reason":reason},
                        "materialized":materialized,
                        "pending_items":pending_items,
                        "namespace_sync_pending":namespace_sync_pending,
                    }),
                )
            }
        }
    }
}

enum TerminalObservation {
    Core {
        outcome: CoreTerminalOutcome,
        persist: bool,
    },
    AgentJoined(AgentJoinObservation),
    Start {
        kind: TerminalSpanKind,
        file_at_ns: Arc<AtomicU64>,
    },
    Finish {
        kind: TerminalSpanKind,
        start: Receipt,
        file_at_ns: Arc<AtomicU64>,
        end: TerminalEnd,
    },
}

impl TerminalObservation {
    fn into_parts(self, at_ns: u64) -> (&'static str, Value) {
        match self {
            Self::Core { outcome, persist } => (
                "core_terminal",
                match outcome {
                    CoreTerminalOutcome::Success => json!({"outcome":"success", "persist":persist}),
                    CoreTerminalOutcome::Failed => json!({"outcome":"failed", "persist":persist}),
                    CoreTerminalOutcome::Cancelled(reason) => {
                        json!({"outcome":"cancelled", "reason":reason, "persist":persist})
                    }
                },
            ),
            Self::AgentJoined(join) => ("agent_joined", json!(join)),
            Self::Start { kind, file_at_ns } => {
                file_at_ns.store(at_ns, Ordering::Relaxed);
                kind.started()
            }
            Self::Finish { kind, start, file_at_ns, end } => {
                let (outcome, facts) = end.into_parts();
                (
                    kind.finished_kind(),
                    json!({"start_event_id":start.id, "start_ns":file_at_ns.load(Ordering::Relaxed), "outcome":outcome, "facts":facts}),
                )
            }
        }
    }
}

/// Terminal-only span. Queue admission is not a receipt of journal persistence.
pub struct TerminalSpan {
    span: QueuedTerminalSpan,
    phase: TerminalPhase,
}

pub struct DurableRolloutSpan(QueuedTerminalSpan);

struct QueuedTerminalSpan {
    start: Option<Receipt>,
    file_at_ns: Arc<AtomicU64>,
    kind: TerminalSpanKind,
    thread: String,
    turn: String,
}

impl TerminalSpan {
    pub fn start(phase: TerminalPhase, thread: &str, turn: &str) -> Option<Self> {
        Some(Self {
            span: QueuedTerminalSpan::start(TerminalSpanKind::Core(phase), thread, turn)?,
            phase,
        })
    }

    pub fn finish(mut self, acknowledged: bool) {
        let outcome = if acknowledged {
            self.phase.kinds_and_ack().2
        } else {
            "error"
        };
        self.span.close(TerminalEnd::OwnerOutcome(outcome));
    }

    /// Observe the actual recorder barrier. This does not prepare or wait for the lane.
    pub fn start_durable_rollout(thread: &str) -> Option<DurableRolloutSpan> {
        QueuedTerminalSpan::start(TerminalSpanKind::DurableRollout, thread, "")
            .map(DurableRolloutSpan)
    }
}

impl DurableRolloutSpan {
    pub fn finish(
        mut self,
        materialized: bool,
        pending_items: usize,
        namespace_sync_pending: bool,
    ) {
        self.0.close(TerminalEnd::RolloutSynced {
            materialized,
            pending_items,
            namespace_sync_pending,
        });
    }
}

impl QueuedTerminalSpan {
    fn start(kind: TerminalSpanKind, thread: &str, turn: &str) -> Option<Self> {
        let sink = terminal_sink()?;
        let file_at_ns = Arc::new(AtomicU64::new(0));
        let start = sink.enqueue(
            thread,
            turn,
            kind.operation(turn),
            TerminalObservation::Start { kind, file_at_ns: Arc::clone(&file_at_ns) },
        )?;
        Some(Self {
            start: Some(start),
            file_at_ns,
            kind,
            thread: thread.into(),
            turn: turn.into(),
        })
    }

    fn close(&mut self, end: TerminalEnd) {
        if let Some(start) = self.start.take()
            && let Some(sink) = terminal_sink()
        {
            let _ = sink.enqueue(
                &self.thread,
                &self.turn,
                self.kind.operation(&self.turn),
                TerminalObservation::Finish {
                    kind: self.kind,
                    start,
                    file_at_ns: Arc::clone(&self.file_at_ns),
                    end,
                },
            );
        }
    }
}

impl Drop for QueuedTerminalSpan {
    fn drop(&mut self) {
        self.close(TerminalEnd::OwnerOutcome("abandoned"));
    }
}

/// A dropped scope closes as abandoned: cancellation, an early error and
/// unwinding cannot be distinguished by Drop alone.
/// This guard owns no task, permission, lock, cancellation token or retry.
pub struct Span {
    start: Option<Receipt>,
    operation_started_ns: Option<u64>,
    queued_file_at_ns: Option<Arc<AtomicU64>>,
    kind: String,
    thread: String,
    turn: String,
    operation: String,
}

impl Span {
    pub fn start(kind: &str, thread: &str, turn: &str, operation: &str, data: Value) -> Self {
        Self::start_with(false, kind, thread, turn, operation, data)
    }

    /// Start, finish, and abandon on the prepared runtime-async lane. A finish
    /// relates to an admitted start, not necessarily to a retained start.
    pub fn start_queued(kind: &str, thread: &str, turn: &str, operation: &str, data: Value) -> Self {
        Self::start_with(true, kind, thread, turn, operation, data)
    }

    fn start_with(
        queued: bool,
        kind: &str,
        thread: &str,
        turn: &str,
        operation: &str,
        data: Value,
    ) -> Self {
        let mut queued_file_at_ns = None;
        let start = if selection().requested {
            occurrence_now().and_then(|at_ns| {
                let started = format!("{kind}_started");
                if queued {
                    let file_at_ns = Arc::new(AtomicU64::new(0));
                    let timing = RuntimeSpanTiming::Start(Arc::clone(&file_at_ns));
                    queued_file_at_ns = Some(file_at_ns);
                    enqueue_runtime_row(at_ns, &started, thread, turn, operation, data, timing)
                } else {
                    record_at(at_ns, &started, thread, turn, operation, data)
                }
            })
        } else {
            None
        };
        if start.is_none() {
            return Self {
                start: None,
                operation_started_ns: None,
                queued_file_at_ns: None,
                kind: String::new(),
                thread: String::new(),
                turn: String::new(),
                operation: String::new(),
            };
        }
        let mut span = Self {
            operation_started_ns: None,
            start,
            queued_file_at_ns,
            kind: kind.into(),
            thread: thread.into(),
            turn: turn.into(),
            operation: operation.into(),
        };
        span.operation_started_ns = occurrence_now();
        span
    }

    pub fn finish(mut self, outcome: &str, data: Value) {
        self.close(outcome, data);
    }

    fn close(&mut self, outcome: &str, data: Value) {
        if let Some(start) = self.start.take()
            && let Some(at_ns) = occurrence_now()
        {
            let mut facts = json!({"start_event_id":start.id, "start_ns":start.ordered_at_ns,
                "outcome":outcome, "facts":data});
            if let Some(operation_started_ns) = self.operation_started_ns {
                // The owner cannot begin until the start call has returned.
                // Keep the start receipt timestamp as independent evidence.
                facts["operation_started_ns"] = operation_started_ns.into();
            }
            let finished = format!("{}_finished", self.kind);
            if let Some(file_at_ns) = self.queued_file_at_ns.take() {
                let _ = enqueue_runtime_row(
                    at_ns, &finished, &self.thread, &self.turn, &self.operation, facts,
                    RuntimeSpanTiming::Finish(file_at_ns),
                );
            } else {
                let _ = record_at(at_ns, &finished, &self.thread, &self.turn, &self.operation, facts);
            }
        }
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        self.close("abandoned", Value::Null);
    }
}

/// Transfer this token with the exact output to its frontend. Mark dequeue and
/// scheduling at their owning boundaries, and paint only after that revision is painted.
/// All endpoints use this process clock; cross-process timestamps are not mixed.
/// The front end carries admitted IDs; verify retention and causal references
/// in the journal before using a pair as paint or dequeue evidence.
#[derive(Debug)]
pub struct ClientRenderReceipt {
    receipt: Receipt,
    thread: String,
    turn: String,
    output: String,
    revision: String,
    scheduled: Option<Receipt>,
}

impl ClientRenderReceipt {
    pub fn received(thread: &str, turn: &str, output: &str, revision: &str) -> Option<Self> {
        if !runtime_async_enabled() || output.is_empty() || revision.is_empty() {
            return None;
        }
        let at_ns = occurrence_now()?;
        let receipt = enqueue_runtime_at(
            at_ns,
            "client_output_received",
            thread,
            turn,
            output,
            json!({"revision":revision}),
        )?;
        Some(Self {
            receipt,
            thread: thread.into(),
            turn: turn.into(),
            output: output.into(),
            revision: revision.into(),
            scheduled: None,
        })
    }

    pub fn scheduled(&mut self, ui: &str, active_sessions: u32) {
        if self.scheduled.is_none()
            && let Some(at_ns) = occurrence_now()
        {
            self.scheduled = enqueue_runtime_at(
                at_ns,
                "client_output_scheduled",
                &self.thread,
                &self.turn,
                &self.output,
                json!({"receipt_id":self.receipt.id, "revision":self.revision,
                    "ui_id":ui, "active_sessions":active_sessions}),
            );
        }
    }

    pub fn dequeued(&self) {
        let Some(at_ns) = occurrence_now() else { return };
        let _ = enqueue_runtime_at(
            at_ns,
            "client_output_dequeued",
            &self.thread,
            &self.turn,
            &self.output,
            json!({"receipt_id":self.receipt.id, "revision":self.revision}),
        );
    }

    pub fn painted(self) {
        self.record_paint(None);
    }

    /// Prefer this when the frontend has an independently observed target view.
    pub fn painted_in(self, displayed_thread_id: &str) {
        self.record_paint(Some(displayed_thread_id));
    }

    fn record_paint(self, displayed_thread_id: Option<&str>) {
        let Some(at_ns) = occurrence_now() else { return };
        let displayed_thread_id = displayed_thread_id.unwrap_or(&self.thread);
        let _ = enqueue_runtime_at(
            at_ns,
            "client_output_painted",
            &self.thread,
            &self.turn,
            &self.output,
            json!({"receipt_id":self.receipt.id, "revision":self.revision,
                "scheduled_id":self.scheduled.as_ref().map(|receipt| &receipt.id),
                "displayed_thread_id":displayed_thread_id, "source":"paint_ack"}),
        );
    }
}
