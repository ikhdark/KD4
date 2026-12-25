//! Runtime journal admission, span timing and client render observations.

mod client_render;
mod scoped_span;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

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
use super::super::GapReason;
use super::super::RUNTIME_ASYNC_SUFFIX;
use super::super::Receipt;
use super::super::journal_directory;
use super::super::occurrence_now;
use super::super::rollover_enabled;
pub use client_render::ClientRenderReceipt;
pub use scoped_span::Span;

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
                if lane.write_async_row(&facts, pending.sequence, &pending.receipt, &target).is_none() {
                    break;
                }
            }
            AsyncRead::Loss(first_dropped_at_ns) => {
                let _ = lane.write_handoff_gap(
                    first_dropped_at_ns, GapReason::RuntimeAsyncHandoffLoss, &target,
                );
                break;
            }
            AsyncRead::Closed => break,
        }
    }
}
