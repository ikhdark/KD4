//! Records the start and end of a scoped operation.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use serde_json::Value;
use serde_json::json;

use super::RuntimeSpanTiming;
use super::enqueue_runtime_row;
use super::super::super::Receipt;
use super::super::super::occurrence_now;
use super::super::super::record_at;
use super::super::super::selection;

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
