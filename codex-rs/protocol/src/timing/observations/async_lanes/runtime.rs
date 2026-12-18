//! Runtime journal admission, span timing and client render observations.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use super::AsyncLane;
use super::AsyncRead;
use super::AsyncReader;
use super::RUNTIME_ASYNC;
use super::RuntimeAsyncSink;
use super::order_async_receipt;
use super::super::EventFacts;
use super::super::Lane;
use super::super::LaneTarget;
use super::super::MAX_BYTES;
use super::super::PreparedRow;
use super::super::RUNTIME_ASYNC_SUFFIX;
use super::super::Receipt;
use super::super::journal_directory;
use super::super::occurrence_now;
use super::super::record_at;
use super::super::rollover_enabled;
use super::super::selection;

const RUNTIME_ASYNC_LANE: &str = "runtime-async";
const MAX_RUNTIME_ASYNC_ROW_BYTES: usize = 64 * 1024;
const MAX_RUNTIME_ASYNC_DEPTH: usize = 32;

pub(super) struct RuntimeAsyncRow {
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
            RuntimeAsyncSink::spawn(AsyncLane::Runtime, "runtime-async-observations", move |reader| {
                if let Some(lane) = Lane::open(&directory, RUNTIME_ASYNC_SUFFIX) {
                    write_runtime_async_lane(lane, &directory, rollover, reader);
                }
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
