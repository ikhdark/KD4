//! Owns telling the model that it waits although no worker works.

use super::super::SamplingRequestSignalCollector;
use super::super::TurnExecutionControl;
use super::SamplingConvergenceDecision;

/// The key under which a wait says that no worker works and that its caller had all of its result
/// before.
pub(crate) const IDLE_WAIT_SIGNAL: &str = "idle_wait_v1";
/// The first one can be how the model learns of it, so the second is the first repetition.
const TOLD_AT: u32 = 2;

// The first words name the notice in recorded sessions.
const IDLE_WAITS: &str = concat!(
    "Idle waits: no worker works, and nothing has changed since the first of your last waits, so another wait cannot bring anything. ",
    "Do what the last result names, do the remaining work yourself, or give the answer.",
);

impl SamplingRequestSignalCollector {
    /// Whether the request did nothing but wait, each time for nothing.
    fn waited_for_nothing(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.is_wait_only() && state.idle_wait_count == state.effective_call_count()
    }
}

impl TurnExecutionControl {
    /// `None` when the request did something else. Any other action, input or effect starts the
    /// series again.
    pub(super) fn observe_idle_wait(
        &mut self,
        collector: &SamplingRequestSignalCollector,
    ) -> Option<SamplingConvergenceDecision> {
        if !collector.waited_for_nothing() {
            self.idle_waits = 0;
            return None;
        }
        self.idle_waits = self.idle_waits.saturating_add(1);
        Some(SamplingConvergenceDecision {
            directive: (self.idle_waits == TOLD_AT).then(|| IDLE_WAITS.to_string()),
            ..Default::default()
        })
    }
}
