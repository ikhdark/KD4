//! Owns naming what blocks the next sample.

use codex_protocol::protocol::NextSampleBlockReason;
use codex_protocol::protocol::ToolLifecycleTimerWait;
use tracing::trace;

use crate::turn_timing::TurnTimingState;

pub(in crate::session::turn) fn reconcile_turn_progress(
    turn_timing_state: &TurnTimingState,
    pending_tool_count: usize,
    active_without_pending_passes: &mut u8,
) -> NextSampleBlockReason {
    let context = turn_timing_state.lifecycle_context();
    if pending_tool_count == 0 && context.active_tool_count > 0 {
        *active_without_pending_passes = active_without_pending_passes.saturating_add(1);
        trace!(target: "codex_core::session::turn",
            active_without_pending_passes = *active_without_pending_passes,
            active_tool_count = context.active_tool_count,
            "active tool lifecycle is awaiting a later reconciliation pass"
        );
    } else {
        *active_without_pending_passes = 0;
    }

    if context.active_tool_count > 0 {
        NextSampleBlockReason::WaitingForTool
    } else if context.relay_queue_depth > 0 {
        NextSampleBlockReason::WaitingForDelivery
    } else if context.parallel_gate_waiter_count > 0 || context.sampling_gate_waiter_count > 0 {
        NextSampleBlockReason::WaitingForGate
    } else if context.process_output_waiter_count > 0 {
        NextSampleBlockReason::WaitingForProcessCleanup
    } else if pending_tool_count > 0 {
        NextSampleBlockReason::WaitingForTool
    } else {
        NextSampleBlockReason::ReadyToSample
    }
}

pub(in crate::session::turn) fn hold_sampling_readiness_for_ordered_prefix(
    reason: NextSampleBlockReason,
) -> NextSampleBlockReason {
    if reason == NextSampleBlockReason::ReadyToSample {
        // The provider request is not dispatchable until its sampling boundary (and, when
        // present, the matching tool manifest) has joined the ordered rollout. Keep the timing
        // state blocked until that append and context binding both succeed.
        NextSampleBlockReason::WaitingForDelivery
    } else {
        reason
    }
}

// Completion, relay enqueue and tool admission must not wait for diagnostic
// archive I/O. Keep their live reconciliation and reservation at the caller.
pub(crate) fn reconcile_turn_progress_event(
    turn_timing_state: &TurnTimingState,
    pending_tool_count: usize,
    event: &'static str,
) -> NextSampleBlockReason {
    let mut active_without_pending_passes = 0;
    record_reconciliation(
        turn_timing_state,
        pending_tool_count,
        &mut active_without_pending_passes,
        event,
    )
}

pub(crate) async fn reconcile_turn_progress_event_async(
    turn_timing_state: &TurnTimingState,
    pending_tool_count: usize,
    event: &'static str,
) {
    let mut active_without_pending_passes = 0;
    record_reconciliation_async(
        turn_timing_state,
        pending_tool_count,
        &mut active_without_pending_passes,
        event,
    )
    .await;
}

pub(super) fn record_reconciliation(
    turn_timing_state: &TurnTimingState,
    pending_tool_count: usize,
    active_without_pending_passes: &mut u8,
    event: &'static str,
) -> NextSampleBlockReason {
    let reason = reconcile_turn_progress(
        turn_timing_state,
        pending_tool_count,
        active_without_pending_passes,
    );
    turn_timing_state.record_next_sample_block_reason(reason);
    trace_reconciliation(reason, pending_tool_count, event);
    reason
}

async fn record_reconciliation_async(
    turn_timing_state: &TurnTimingState,
    pending_tool_count: usize,
    active_without_pending_passes: &mut u8,
    event: &'static str,
) {
    let reason = reconcile_turn_progress(
        turn_timing_state,
        pending_tool_count,
        active_without_pending_passes,
    );
    turn_timing_state.record_next_sample_block_reason_async(reason).await;
    trace_reconciliation(reason, pending_tool_count, event);
}

pub(in crate::session::turn) async fn record_sampling_timer_reconciliation(
    turn_timing_state: &TurnTimingState,
    wait: ToolLifecycleTimerWait,
    active_without_pending_passes: &mut u8,
    event: &'static str,
) {
    let reason = turn_timing_state
        .record_sampling_timer_wait_and_block_reason(wait, || {
            reconcile_turn_progress(turn_timing_state, 0, active_without_pending_passes)
        })
        .await;
    trace_reconciliation(reason, 0, event);
}

fn trace_reconciliation(reason: NextSampleBlockReason, pending_tool_count: usize, event: &'static str) {
    trace!(target: "codex_core::session::turn", ?reason, pending_tool_count, event, "turn progress reconciled");
}
