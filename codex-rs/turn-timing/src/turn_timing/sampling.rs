use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;

use codex_protocol::protocol::NextSampleBlockReason;
use codex_protocol::protocol::ToolLifecycleContext;
use codex_protocol::protocol::ToolLifecycleTimerWait;

use super::{
    ArchiveEvent, ArchiveProducer, PROCESS_WAIT_ATTRIBUTION_SEALED, TurnTimingState,
    TurnTimingStateInner, u128_to_u64_ms,
};

impl TurnTimingStateInner {
    pub(super) fn current_generation_id(&self) -> codex_protocol::protocol::SamplingGenerationId {
        codex_protocol::protocol::SamplingGenerationId(
            self.current_generation_index.map(super::generation_id)
                .unwrap_or_else(|| super::PENDING_GENERATION.to_owned()),
        )
    }
}

/// Only current wait counts and the existing event sink, not an execution history.
#[derive(Default)]
pub(super) struct LiveTurnPhase {
    sink: Option<(
        String,
        async_channel::Sender<codex_protocol::protocol::Event>,
    )>,
    gates: [u32; 4],
    sampling: Option<NextSampleBlockReason>,
    published: Vec<codex_protocol::protocol::HarnessPhase>,
}

impl LiveTurnPhase {
    fn publish(&mut self) {
        use codex_protocol::protocol::HarnessPhase;
        let mut phases = [
            HarnessPhase::ResourceResolution,
            HarnessPhase::DiffTracker,
            HarnessPhase::WorkspaceGate,
            HarnessPhase::EvidenceTracker,
        ]
        .into_iter()
        .zip(self.gates)
        .filter_map(|(phase, count)| (count > 0).then_some(phase))
        .collect::<Vec<_>>();
        let sampling = match self.sampling {
            Some(NextSampleBlockReason::WaitingForDelivery) => Some(HarnessPhase::Delivery),
            Some(NextSampleBlockReason::WaitingForProcessCleanup) => {
                Some(HarnessPhase::ProcessCleanup)
            }
            Some(NextSampleBlockReason::WaitingForGate) => Some(HarnessPhase::WorkspaceGate),
            Some(NextSampleBlockReason::ReadyToSample) if phases.is_empty() => {
                Some(HarnessPhase::ReadyToSample)
            }
            _ => None,
        };
        if let Some(phase) = sampling
            && !phases.contains(&phase)
        {
            phases.push(phase);
        }
        if phases == self.published {
            return;
        }
        let Some((turn_id, sender)) = &self.sink else {
            return;
        };
        // A full event queue can reject this offer. Keep the last accepted snapshot
        // so a later update can retry the current phases without blocking.
        let event = codex_protocol::protocol::Event {
            id: turn_id.clone(),
            msg: codex_protocol::protocol::EventMsg::TurnPhaseChanged(
                codex_protocol::protocol::TurnPhaseChangedEvent {
                    turn_id: turn_id.clone(),
                    phases: phases.clone(),
                },
            ),
        };
        if sender.try_send(event).is_ok() {
            self.published = phases;
        }
    }
}

impl TurnTimingState {
    pub fn bind_live_phase_events(
        &self,
        turn_id: String,
        sender: async_channel::Sender<codex_protocol::protocol::Event>,
    ) {
        self.live_phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sink = Some((turn_id, sender));
    }

    pub fn adjust_live_gate(&self, gate: usize, entering: bool) {
        let mut live = self
            .live_phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        live.gates[gate] = if entering {
            live.gates[gate].saturating_add(1)
        } else {
            live.gates[gate].saturating_sub(1)
        };
        live.publish();
    }

    pub(super) fn set_live_sampling_phase(&self, reason: Option<NextSampleBlockReason>) {
        let mut live = self
            .live_phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        live.sampling = reason;
        live.publish();
    }

    pub fn sampling_generation_id(&self) -> String {
        self.state().current_generation_id().0
    }

    pub fn lifecycle_context(&self) -> ToolLifecycleContext {
        ToolLifecycleContext {
            relay_queue_depth: self.relay_queue_depth.load(Ordering::Acquire),
            parallel_gate_waiter_count: self.parallel_gate_waiter_count.load(Ordering::Acquire),
            sampling_gate_waiter_count: self.sampling_gate_waiter_count.load(Ordering::Acquire),
            process_output_waiter_count: self.process_output_waiter_count.load(Ordering::Acquire),
            active_tool_count: self.active_tool_count.load(Ordering::Acquire),
        }
    }

    pub fn adjust_relay_queue_depth(&self, delta: i32) {
        self.adjust_counter(&self.relay_queue_depth, delta);
    }

    pub fn adjust_parallel_gate_waiters(&self, delta: i32) {
        self.adjust_counter(&self.parallel_gate_waiter_count, delta);
    }

    pub fn adjust_sampling_gate_waiters(&self, delta: i32) {
        self.adjust_counter(&self.sampling_gate_waiter_count, delta);
    }

    pub fn adjust_process_output_waiters(&self, delta: i32) {
        self.adjust_counter(&self.process_output_waiter_count, delta);
    }

    pub fn adjust_active_tools(&self, delta: i32) {
        self.adjust_counter(&self.active_tool_count, delta);
    }

    #[expect(
        clippy::expect_used,
        reason = "The update closure unconditionally returns Some"
    )]
    fn adjust_counter(&self, counter: &AtomicU32, delta: i32) {
        let magnitude = delta.unsigned_abs();
        let previous = counter
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                Some(if delta >= 0 {
                    value.saturating_add(magnitude)
                } else {
                    value.saturating_sub(magnitude)
                })
            })
            .expect("counter updates always return a value");
        let exact = if delta >= 0 {
            previous.checked_add(magnitude)
        } else {
            previous.checked_sub(magnitude)
        };
        if exact.is_none() {
            self.state().saturated();
        }
    }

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
