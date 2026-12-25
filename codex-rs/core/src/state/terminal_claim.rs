//! Owns which finalizer may end a turn, including the interrupt durability fence.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;

use codex_protocol::protocol::SamplingGenerationId;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::OwnedMutexGuard;
use tokio_util::sync::CancellationToken;

use crate::state::lock_recovering_poison;

#[derive(Debug)]
pub(crate) struct TurnTerminalCoordinator {
    turn_id: String,
    terminal_decision_gate: std::sync::Mutex<()>,
    claimed: AtomicBool,
    analytics_emission_claimed: AtomicBool,
    interaction_released: AtomicBool,
    completion_notify: Notify,
    interrupt_fence_state: AtomicU8,
    interrupt_resolution_notify: Notify,
    sampling_admission_gate: Arc<Mutex<()>>,
    tool_call_acceptance: Arc<ToolCallAcceptanceGate>,
    wake_generation: AtomicU64,
}

/// The interrupt durability fence is one state machine, not three independent
/// facts. In particular, terminal admission is legal only after the interrupted
/// output is durable (or its persistence attempt has definitively failed), while
/// provider sampling stays fenced until terminal cleanup releases the state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
enum InterruptFenceState {
    Open = 0,
    PendingPersistence = 1,
    OutputDurable = 2,
    PersistenceFailed = 3,
}

/// Serializes tool-call admission against terminal sealing. Timing observes
/// accepted calls, but it does not own this lifecycle decision.
#[derive(Debug, Default)]
pub(crate) struct ToolCallAcceptanceGate {
    sealed: std::sync::Mutex<bool>,
    process_handoff: CancellationToken,
}

impl ToolCallAcceptanceGate {
    pub(crate) fn try_accept(&self, accept: impl FnOnce() -> bool) -> bool {
        let sealed = lock_recovering_poison(&self.sealed);
        !*sealed && accept()
    }

    /// End nested process observation, not the process or its output custody.
    /// A poll admitted before sealing can reach the collector after the seal.
    pub(crate) fn process_handoff(&self) -> &CancellationToken {
        &self.process_handoff
    }

    fn seal(&self, record_seal: impl FnOnce()) {
        let mut sealed = lock_recovering_poison(&self.sealed);
        if !*sealed {
            *sealed = true;
            self.process_handoff.cancel();
            record_seal();
        }
    }
}

#[derive(Debug)]
pub(crate) enum SamplingAdmission<T = ()> {
    Allowed(T),
    Fenced(SamplingGenerationId),
    Closed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TerminalWakeResult {
    Applied,
    PersistenceFailed,
    Stale,
}

impl InterruptFenceState {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::PendingPersistence,
            2 => Self::OutputDurable,
            3 => Self::PersistenceFailed,
            _ => Self::Open,
        }
    }

    fn is_fenced(self) -> bool {
        self != Self::Open
    }

    fn terminal_ready(self) -> bool {
        matches!(self, Self::OutputDurable | Self::PersistenceFailed)
    }
}

impl TurnTerminalCoordinator {

    pub(crate) fn new_with_tool_call_acceptance(
        turn_id: String,
        tool_call_acceptance: Arc<ToolCallAcceptanceGate>,
    ) -> Arc<Self> {
        Arc::new(Self {
            turn_id,
            terminal_decision_gate: std::sync::Mutex::new(()),
            claimed: AtomicBool::new(false),
            analytics_emission_claimed: AtomicBool::new(false),
            interaction_released: AtomicBool::new(false),
            completion_notify: Notify::new(),
            interrupt_fence_state: AtomicU8::new(InterruptFenceState::Open as u8),
            interrupt_resolution_notify: Notify::new(),
            sampling_admission_gate: Arc::new(Mutex::new(())),
            tool_call_acceptance,
            wake_generation: AtomicU64::new(1),
        })
    }

    pub(crate) fn seal_tool_call_acceptance(&self, timing: &crate::turn_timing::TurnTimingState) {
        self.tool_call_acceptance
            .seal(|| timing.record_tool_call_acceptance_closed());
    }

    pub(crate) fn turn_id(&self) -> &str {
        &self.turn_id
    }

    pub(crate) fn wake_generation_id(&self) -> SamplingGenerationId {
        SamplingGenerationId(format!(
            "terminal-{}-{}",
            self.turn_id,
            self.wake_generation.load(Ordering::Acquire)
        ))
    }


    fn wake_generation_matches(&self, expected: &SamplingGenerationId) -> bool {
        &self.wake_generation_id() == expected
    }

    pub(crate) fn try_claim(self: &Arc<Self>) -> Option<TurnTerminalPermit> {
        self.try_claim_with_worker_state(false)
    }

    /// A stopped worker cannot finish a still-pending interrupt persistence
    /// barrier. Resolve that abandoned barrier as failed while atomically
    /// claiming finalization, without changing an established durable result.
    pub(crate) fn try_claim_after_worker_finished(self: &Arc<Self>) -> Option<TurnTerminalPermit> {
        self.try_claim_with_worker_state(true)
    }

    fn try_claim_with_worker_state(
        self: &Arc<Self>,
        worker_finished: bool,
    ) -> Option<TurnTerminalPermit> {
        let _decision = lock_recovering_poison(&self.terminal_decision_gate);
        let mut interrupt_fence = self.interrupt_fence_state();
        if worker_finished && interrupt_fence == InterruptFenceState::PendingPersistence {
            interrupt_fence = InterruptFenceState::PersistenceFailed;
            self.interrupt_fence_state
                .store(interrupt_fence as u8, Ordering::Release);
            self.interrupt_resolution_notify.notify_waiters();
        }
        if interrupt_fence.is_fenced() && !interrupt_fence.terminal_ready() {
            return None;
        }
        self.claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(TurnTerminalPermit {
            coordinator: Arc::clone(self),
            cleanup_completed: false,
        })
    }

    pub(crate) fn interaction_released(&self) -> bool {
        self.interaction_released.load(Ordering::Acquire)
    }

    pub(crate) fn mark_interaction_released(&self) {
        self.interaction_released.store(true, Ordering::Release);
        self.completion_notify.notify_waiters();
    }


    /// Deliver an interruption while admission is locked, fencing only an
    /// accepted delivery before its consumer can claim terminal completion.
    pub(crate) async fn mark_interrupt_pending_if(&self, accept: impl FnOnce() -> bool) -> bool {
        let _admission_gate = self.sampling_admission_gate.lock().await;
        let _decision = lock_recovering_poison(&self.terminal_decision_gate);
        if self.claimed.load(Ordering::Acquire) || self.interaction_released() || !accept() {
            return false;
        }
        self.wake_generation.fetch_add(1, Ordering::AcqRel);
        self.interrupt_fence_state.store(
            InterruptFenceState::PendingPersistence as u8,
            Ordering::Release,
        );
        // An older generation is stale now, even while this output is still pending.
        self.interrupt_resolution_notify.notify_waiters();
        true
    }

    pub(crate) async fn acquire_sampling_admission(&self) -> SamplingAdmission<OwnedMutexGuard<()>> {
        let guard = Arc::clone(&self.sampling_admission_gate).lock_owned().await;
        self.sampling_admission_with(guard)
    }

    pub(crate) fn sampling_admission(&self) -> SamplingAdmission {
        self.sampling_admission_with(())
    }

    fn sampling_admission_with<T>(&self, permit: T) -> SamplingAdmission<T> {
        let _decision = lock_recovering_poison(&self.terminal_decision_gate);
        if self.interrupt_fence_state().is_fenced() {
            // Tie the refusal to this generation, not a later interrupt that
            // might advance it before the caller starts waiting.
            SamplingAdmission::Fenced(self.wake_generation_id())
        } else if self.claimed.load(Ordering::Acquire) || self.interaction_released() {
            SamplingAdmission::Closed
        } else {
            SamplingAdmission::Allowed(permit)
        }
    }

    pub(crate) fn interrupt_pending(&self) -> bool {
        self.interrupt_fence_state().is_fenced()
    }

    /// Open terminal admission after the interrupted tool output has crossed
    /// its durability barrier. Sampling remains fenced until cleanup.
    pub(crate) fn mark_interrupt_output_durable(
        &self,
        expected_generation: &SamplingGenerationId,
    ) -> TerminalWakeResult {
        self.resolve_interrupt_persistence(
            expected_generation,
            InterruptFenceState::OutputDurable,
        )
    }

    pub(crate) fn mark_interrupt_persistence_failed(
        &self,
        expected_generation: &SamplingGenerationId,
    ) -> TerminalWakeResult {
        self.resolve_interrupt_persistence(
            expected_generation,
            InterruptFenceState::PersistenceFailed,
        )
    }

    fn resolve_interrupt_persistence(
        &self,
        expected_generation: &SamplingGenerationId,
        resolution: InterruptFenceState,
    ) -> TerminalWakeResult {
        let _decision = lock_recovering_poison(&self.terminal_decision_gate);
        if !self.wake_generation_matches(expected_generation) {
            return TerminalWakeResult::Stale;
        }
        if self.interrupt_fence_state() == InterruptFenceState::PendingPersistence {
            self.interrupt_fence_state
                .store(resolution as u8, Ordering::Release);
        }
        self.interrupt_resolution_notify.notify_waiters();
        TerminalWakeResult::Applied
    }

    pub(crate) async fn wait_for_interrupt_resolution(
        &self,
        expected_generation: &SamplingGenerationId,
    ) -> TerminalWakeResult {
        loop {
            let notified = self.interrupt_resolution_notify.notified();
            {
                // A newer interrupt's durable result cannot resolve an obsolete waiter.
                let _decision = lock_recovering_poison(&self.terminal_decision_gate);
                if !self.wake_generation_matches(expected_generation) {
                    return TerminalWakeResult::Stale;
                }
                match self.interrupt_fence_state() {
                    InterruptFenceState::PendingPersistence => {}
                    InterruptFenceState::PersistenceFailed => {
                        return TerminalWakeResult::PersistenceFailed;
                    }
                    InterruptFenceState::Open | InterruptFenceState::OutputDurable => {
                        return TerminalWakeResult::Applied;
                    }
                }
            }
            notified.await;
        }
    }

    fn release_interrupt_fence(&self) {
        let _decision = lock_recovering_poison(&self.terminal_decision_gate);
        self.interrupt_fence_state
            .store(InterruptFenceState::Open as u8, Ordering::Release);
        self.interrupt_resolution_notify.notify_waiters();
    }

    fn interrupt_fence_state(&self) -> InterruptFenceState {
        InterruptFenceState::from_u8(self.interrupt_fence_state.load(Ordering::Acquire))
    }

    pub(crate) async fn wait_completed(&self) {
        loop {
            let notified = self.completion_notify.notified();
            if self.interaction_released() {
                return;
            }
            notified.await;
        }
    }








}

pub(crate) struct TurnTerminalPermit {
    coordinator: Arc<TurnTerminalCoordinator>,
    cleanup_completed: bool,
}

impl TurnTerminalPermit {
    /// Claims the single best-effort analytics attempt for this coordinator.
    /// This marker is process-local and intentionally is not durable across restarts.
    pub(crate) fn try_claim_analytics_emission(&self) -> bool {
        self.coordinator
            .analytics_emission_claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(crate) fn mark_interaction_released(&self) {
        self.coordinator.mark_interaction_released();
    }

    pub(crate) fn complete_cleanup(mut self) {
        self.mark_interaction_released();
        self.coordinator.release_interrupt_fence();
        self.cleanup_completed = true;
    }
}

impl Drop for TurnTerminalPermit {
    fn drop(&mut self) {
        if !self.cleanup_completed {
            let _decision = lock_recovering_poison(&self.coordinator.terminal_decision_gate);
            self.coordinator.claimed.store(false, Ordering::Release);
        }
    }
}
