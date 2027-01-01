//! Owns one nested call from dequeue to its reply.

use std::time::Instant;

use codex_code_mode::CellId;
use codex_code_mode::NestedTransportOutcome;
use serde_json::Value as JsonValue;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::tools::code_mode::ExecContext;
use crate::tools::code_mode::delegate::LaunchQueue;
use crate::tools::parallel::input_change_refusal;

pub(super) enum DispatchProgress {
    ReadinessGate,
    GateCancelled,
    GateTimedOut,
    ScopeRefused,
    ChildExecution,
    ChildReturned(NestedTransportOutcome),
    ResponseEnqueue(NestedTransportOutcome),
}

impl DispatchProgress {
    fn labels(&self) -> (&'static str, &'static str) {
        match self {
            Self::ReadinessGate => ("readiness_gate", "abandoned"),
            Self::GateCancelled => ("readiness_gate", "gate_cancelled"),
            Self::GateTimedOut => ("readiness_gate", "gate_timed_out"),
            Self::ScopeRefused => ("environment_gate", "scope_refused"),
            Self::ChildExecution => ("child_execution", "abandoned"),
            Self::ChildReturned(outcome) => ("child_execution", outcome.as_str()),
            Self::ResponseEnqueue(outcome) => ("response_enqueue", outcome.as_str()),
        }
    }
}

/// One terminal observation per dequeued invocation, including gate refusal,
/// cancellation, task abort and unwinding before a child starts.
pub(super) struct NestedDispatchObservation {
    pub(super) journal: Option<codex_protocol::timing::observations::Span>,
    pub(super) turn_id: String,
    pub(super) cell_id: String,
    pub(super) call_id: String,
    pub(super) tool_name: String,
    pub(super) enqueued_at: Instant,
    pub(super) progress: DispatchProgress,
}

impl Drop for NestedDispatchObservation {
    fn drop(&mut self) {
        let (phase, outcome) = self.progress.labels();
        if let Some(journal) = self.journal.take() {
            journal.finish(outcome, serde_json::json!({"phase":phase,
                "shared_ns":codex_code_mode::shared_monotonic_now()}));
        }
        info!(target: crate::tools::code_mode::delegate::DISPATCH_TRACE_TARGET, {
            event.name = "codex.code_mode_nested_tool.attempt_terminal",
            turn_id = %self.turn_id, runtime_cell_id = %self.cell_id,
            runtime_tool_call_id = %self.call_id, tool_name = %self.tool_name,
            phase, transport_outcome = outcome,
            total_ms = duration_ms(self.enqueued_at.elapsed()),
        }, "nested dispatch attempt reached its terminal boundary");
    }
}

pub(super) fn duration_ms(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

impl LaunchQueue {
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Launches wait in order behind the one that is held back"
    )]
    pub(super) async fn enter(&self, exec: &ExecContext, cell_id: &CellId) -> tokio::sync::MutexGuard<'_, ()> {
        let head = self.head.lock().await;
        while exec.session.services.code_mode_service.launch_backpressured(cell_id) {
            self.changed.notified().await;
        }
        head
    }
}

pub(super) async fn invoke_with_user_intent(
    exec: &ExecContext,
    cell_id: &CellId,
    observation: &NestedDispatchObservation,
    authoring_epoch: u64,
    mut launch_turn: Option<tokio::sync::MutexGuard<'_, ()>>,
    cancellation: &CancellationToken,
    invocation: impl std::future::Future<Output = Result<JsonValue, String>>,
) -> Result<JsonValue, String> {
    tokio::pin!(invocation);
    let mut admitted = false;
    std::future::poll_fn(|cx| {
        if admitted {
            return std::future::Future::poll(invocation.as_mut(), cx);
        }
        match exec.session.input_queue.admit_code_mode_tool(authoring_epoch, || {
            if cancellation.is_cancelled() {
                return std::task::Poll::Ready(Err(crate::tools::code_mode::delegate::nested_tool_cancelled(cell_id, false)));
            }
            admitted = true;
            let first_poll = std::future::Future::poll(invocation.as_mut(), cx);
            drop(launch_turn.take());
            first_poll
        }) {
            Ok(result) => result,
            Err(current_epoch) => {
                // No tool entered the packet. Keep the per-callback refusal,
                // but report steering once with the cell, not as failed tools.
                exec.session.services.code_mode_service.record_input_refusal(cell_id);
                let failure = input_change_refusal(
                    cell_id.as_str(),
                    authoring_epoch,
                    current_epoch,
                    Some(&observation.call_id),
                );
                std::task::Poll::Ready(Err(failure.model_message()))
            }
        }
    }).await
}
