//! Why the next sample cannot start yet: block reasons, ready-to-sample time and pending timer waits.

mod live_phase;
mod waiter_gauges;

use std::sync::atomic::Ordering;

use codex_protocol::protocol::NextSampleBlockReason;
use codex_protocol::protocol::ToolLifecycleTimerWait;

use super::{
    ArchiveEvent, ArchiveProducer, PROCESS_WAIT_ATTRIBUTION_SEALED, TurnTimingState,
    TurnTimingStateInner, u128_to_u64_ms,
};
pub(super) use live_phase::LiveTurnPhase;

impl TurnTimingState {
    pub fn record_next_sample_block_reason(&self, reason: NextSampleBlockReason) {
        self.set_live_sampling_phase(Some(reason));
        self.record_tool_sample_block_reason(reason);
    }

    /// Per-tool observers may outlive model work and cannot author the turn's live phase.
    pub fn record_tool_sample_block_reason(&self, reason: NextSampleBlockReason) {
        let mut archive = ArchiveProducer::default();
        self.apply_tool_sample_block_reason(&mut self.state(), &mut archive, reason);
    }

    /// Preserve legacy attribution when the collector is available. An
    /// optional attribution must never postpone polling a process wait timer.
    pub fn observe_process_wait_before(
        &self,
        deadline: std::time::Instant,
        reason: NextSampleBlockReason,
    ) -> Option<u64> {
        let deadline_at_ms = self.tool_deadline_origin_ns.get().and_then(|start| {
            codex_protocol::timing::process_monotonic_ns_at(deadline)
                .and_then(|at| at.checked_sub(*start))
                .map(u128_to_u64_ms)
        });
        let mut archive = ArchiveProducer::default();
        let mut state = match self.state.try_lock() {
            Ok(state) => state,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                let _ = self.missed_process_wait_attributions.try_update(
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                    |count| {
                        (count < PROCESS_WAIT_ATTRIBUTION_SEALED - 1).then(|| count + 1)
                    },
                );
                return deadline_at_ms;
            }
        };
        if state.completed_snapshot.is_none() {
            self.apply_tool_sample_block_reason(&mut state, &mut archive, reason);
        }
        deadline_at_ms
    }

    fn apply_tool_sample_block_reason(
        &self,
        state: &mut TurnTimingStateInner,
        archive: &mut ArchiveProducer,
        reason: NextSampleBlockReason,
    ) {
        state.archive_record(archive, false, || ArchiveEvent::SampleBlockReason { reason });
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        state.ready_to_sample_ns = if reason == NextSampleBlockReason::ReadyToSample {
            state
                .ready_to_sample_ns
                .or_else(|| state.elapsed_since_start(sample.time.monotonic_ns))
        } else {
            None
        };
        for tool_call in state.tool_calls.iter_mut().rev() {
            if tool_call.model_resumed_at_ms.is_some() {
                break;
            }
            tool_call.next_sample_block_reason = reason;
        }
    }

    pub async fn record_next_sample_block_reason_async(&self, reason: NextSampleBlockReason) {
        self.record_next_sample_block_reason(reason);
    }

    /// Record an async tool observer without changing the live sampling phase.
    pub async fn record_tool_sample_block_reason_async(&self, reason: NextSampleBlockReason) {
        self.record_tool_sample_block_reason(reason);
    }

    /// Reserve both sampling observations before returning to live admission.
    pub async fn record_sampling_timer_wait_and_block_reason(
        &self,
        wait: ToolLifecycleTimerWait,
        next_reason: impl FnOnce() -> NextSampleBlockReason,
    ) -> NextSampleBlockReason {
        self.record_pending_tool_timer_wait(wait);
        let reason = next_reason();
        self.record_next_sample_block_reason(reason);
        reason
    }

    pub fn record_pending_tool_timer_wait(&self, wait: ToolLifecycleTimerWait) {
        let mut archive = ArchiveProducer::default();
        let mut state = self.state();
        state.archive_record(&mut archive, false, || ArchiveEvent::TimerWait { wait: wait.clone() });
        for tool_call in state.tool_calls.iter_mut().rev() {
            if tool_call.model_resumed_at_ms.is_some() {
                break;
            }
            crate::tool_dispatch_trace::push_bounded_timer_wait(
                &mut tool_call.timer_waits,
                &mut tool_call.timer_waits_omitted_count,
                wait.clone(),
            );
            tool_call.reentry_count = tool_call.reentry_count.saturating_add(1);
        }
    }
}
