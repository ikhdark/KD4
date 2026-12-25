//! Owns how long an admitted interaction observes its process.

use codex_protocol::protocol::ToolLifecycleTimerWait;
use codex_protocol::protocol::ToolLifecycleWakeReason;
use tokio::time::Duration;
use tokio::time::Instant;

use crate::tools::tool_dispatch_trace::active_tool_dispatch_timing;
use crate::unified_exec::MIN_YIELD_TIME_MS;
use crate::unified_exec::head_tail_buffer::HeadTailBuffer;

use super::WriteStdinRequest;
use super::admission::AdmittedInteraction;

// Record the manager's actual deadline, including failures before collection.
pub(super) struct WriteStdinWait(pub(super) ToolLifecycleTimerWait);

impl Drop for WriteStdinWait {
    fn drop(&mut self) {
        if let Some(timing) = active_tool_dispatch_timing() {
            timing.record_timer_wait(self.0.clone());
        }
    }
}

pub(super) struct ObservationWindow {
    pub(super) start: Instant,
    pub(super) deadline: Instant,
    pub(super) wait: WriteStdinWait,
}

/// `None` when the admission deadline passed before the window could open.
pub(super) async fn open_observation_window(
    request: &WriteStdinRequest<'_>,
    admitted: &AdmittedInteraction,
    input_operation: bool,
) -> Option<ObservationWindow> {
    let yield_time_ms = {
        // Empty polls use configurable background timeout bounds. Non-empty
        // writes keep a fixed max cap so interactive stdin remains responsive.
        // Only undelivered output justifies a sub-five-second empty poll.
        // The interaction guard serializes this check with acknowledgement.
        let new_output = if input_operation {
            false
        } else {
            let output = match tokio::time::timeout_at(admitted.admission_deadline, admitted.handles.output_buffer.lock()).await {
                Ok(output) => output,
                Err(_) => return None,
            };
            output.has_uncollected_output()
                || output
                    .pending_output()
                    .is_some_and(HeadTailBuffer::has_uncollected_output)
        };
        let minimum = if !input_operation && !new_output {
            crate::unified_exec::MIN_EMPTY_YIELD_TIME_MS
        } else {
            MIN_YIELD_TIME_MS
        };
        request.yield_time_ms.max(minimum).min(admitted.max_yield)
    };
    // The yield timeout bounds the write and process-reaction window.
    // Failure cleanup confirms termination under its separate deadline.
    let start = Instant::now();
    // Whatever the caller asked for, observation ends inside the nested
    // budget that queueing has already drawn down. The minimum yield
    // durations above bound the request, never the enclosing deadline.
    let deadline = admitted.queue_started_at + Duration::from_millis(yield_time_ms);
    let deadline = admitted.observation_bound.map_or(deadline, |bound| deadline.min(bound));
    let effective_timeout_ms =
        u64::try_from(deadline.saturating_duration_since(start).as_millis())
            .unwrap_or(u64::MAX);
    let wait = WriteStdinWait(ToolLifecycleTimerWait {
        wait_kind: "write_stdin_yield".to_string(),
        requested_timeout_ms: Some(request.yield_time_ms),
        effective_timeout_ms: Some(effective_timeout_ms),
        deadline_at_ms: active_tool_dispatch_timing()
            .and_then(|timing| timing.deadline_after_ms(effective_timeout_ms)),
        wake_reason: ToolLifecycleWakeReason::Cancelled,
        sequence: 0,
    });
    Some(ObservationWindow { start, deadline, wait })
}
