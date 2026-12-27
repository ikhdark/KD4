//! Content-free owner observations that can outlive a core turn.
//! Rows preserve exact string identities and causal references. A receipt is not a provider or paint observation.
//! Runtime-async receipts acknowledge admission only. Confirm evidence by
//! finding the exact event in the journal; don't count a missing event as an
//! observed outcome. Scope binding reports whether the writer was available.
//! A gap reports a lost tail when it can be written; I/O failure or process
//! exit can leave an unconfirmed tail without a gap. A standalone normal drain
//! can wait for admitted async rows without putting I/O on the producer path.
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use serde::Serialize;
use serde_json::{Value, json};

mod async_lanes;
mod journal_selection;
mod retention;
mod row_encoding;
pub mod structural;

pub use async_lanes::{
    AgentJoinObservation, AgentJoinState, ClientRenderReceipt, CoreTerminalOutcome,
    DurableRolloutSpan, JOURNAL_DRAIN_UNCONFIRMED, Span, TerminalPhase, TerminalSpan, drain_after_normal_shutdown,
    enqueue_runtime, prepare_runtime_async_lane, prepare_terminal_lane, record_agent_joined,
    record_core_terminal, runtime_async_enabled, terminal_enabled,
};
use async_lanes::next_sequence;
pub use journal_selection::JournalIdentity;
pub use journal_selection::configure_process;
pub use journal_selection::journal_directory;
pub use journal_selection::journal_identity;
use journal_selection::selection;
use row_encoding::EventFacts;
use row_encoding::MAX_ROW_BYTES;
use row_encoding::PreparedRow;
use row_encoding::Segment;

const RUNTIME_ASYNC_SUFFIX: &str = "-async";
const TERMINAL_SUFFIX: &str = "-terminal";

const MAX_BYTES: usize = 32 * 1024 * 1024;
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

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum GapReason {
    RowTooLarge,
    ByteLimit,
    RowExceedsSegmentCapacity,
    SegmentLimit,
    RowSerializationFailed,
    RolloverCreateFailed,
    RuntimeAsyncHandoffLoss,
    TerminalHandoffLoss,
}

struct LaneTarget<'a> {
    directory: &'a Path,
    name: &'static str,
    suffix: &'static str,
    limit: usize,
    rollover: bool,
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
            // An explicit directory belongs to whoever named it.
            if selection().create_at_home {
                retention::start(directory.clone(), super::process_clock_domain_id());
            }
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

/// Tells repeated operations of one process apart when they have no identity of their own.
pub fn next_instance() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn rollover_enabled() -> bool {
    // An explicit non-"1" value preserves the original one-segment budget.
    std::env::var_os("CODEX_RUNTIME_OBSERVATIONS_ROLLOVER").is_none_or(|value| value == "1")
}

fn occurrence_now() -> Option<u64> {
    u64::try_from(super::process_monotonic_ns()).ok()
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
        self.finish_row(&mut row, target, sequence, receipt)?;
        let reason = if row.buffer.too_large {
            Some(GapReason::RowTooLarge)
        } else if self.fits(row.buffer.bytes.len(), OVERFLOW_RESERVE, target.limit) {
            None
        } else if !target.rollover {
            Some(GapReason::ByteLimit)
        } else if self.sequence == 0 {
            // An oversized first row cannot link a successor to an empty file.
            Some(GapReason::RowExceedsSegmentCapacity)
        } else if self.segment + 1 >= MAX_SEGMENTS {
            Some(GapReason::SegmentLimit)
        } else {
            self.try_rollover(&mut row, target, sequence, receipt).err()
        };
        if let Some(reason) = reason {
            let len = row.buffer.bytes.len();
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

    fn finish_row(
        &self,
        row: &mut PreparedRow,
        target: &LaneTarget<'_>,
        sequence: u64,
        receipt: &Receipt,
    ) -> Option<()> {
        row.finish(
            target,
            sequence,
            receipt,
            self.sequence.checked_add(1)?,
            Segment {
                journal_segment: self.segment,
                previous_segment_last_id: self.previous_segment_last_id.as_deref(),
            },
        )
    }

    fn try_rollover(
        &mut self,
        row: &mut PreparedRow,
        target: &LaneTarget<'_>,
        sequence: u64,
        receipt: &Receipt,
    ) -> Result<(), GapReason> {
        let next = self.segment + 1;
        row.finish(
            target,
            sequence,
            receipt,
            1,
            Segment {
                journal_segment: next,
                previous_segment_last_id: self.last_id.as_deref(),
            },
        )
        .ok_or(GapReason::RowSerializationFailed)?;
        // Check the fully linked next-segment encoding before creating a
        // file. A rejected row leaves its gap in the last retained segment.
        if row.buffer.too_large {
            return Err(GapReason::RowTooLarge);
        }
        if row.buffer.bytes.len() + OVERFLOW_RESERVE > target.limit {
            return Err(GapReason::RowExceedsSegmentCapacity);
        }
        let path = target.directory.join(format!(
            "runtime-{}-{}{}-part{next:06}.jsonl",
            std::process::id(), super::process_clock_domain_id(), target.suffix
        ));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|_| GapReason::RolloverCreateFailed)?;
        self.file = file;
        self.segment = next;
        self.bytes = 0;
        self.sequence = 0;
        self.previous_segment_last_id = self.last_id.clone();
        Ok(())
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
        self.finish_row(&mut row, target, sequence, receipt)?;
        if row.buffer.too_large {
            return None;
        }
        // Mark the retained segment in its existing reserve. Opening another
        // file could itself be the cause of the gap.
        self.append(row.buffer.bytes, receipt, target.limit)
    }

    // A failed start must stop the lane before its finish. A gap or I/O failure
    // already stops the writer; only an encoding failure still needs a gap.
    fn write_async_row(
        &mut self,
        facts: &EventFacts<'_>,
        sequence: u64,
        receipt: &Receipt,
        target: &LaneTarget<'_>,
    ) -> Option<()> {
        let written = PreparedRow::new(facts)
            .and_then(|row| self.write(row, sequence, receipt, target, &[]));
        if written.is_none() && !self.stopped {
            let _ = self.write_handoff_gap(receipt.at_ns, GapReason::RowSerializationFailed, target);
        }
        written
    }

    fn write_handoff_gap(
        &mut self,
        first_dropped_at_ns: u64,
        reason: GapReason,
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
