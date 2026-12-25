//! Counts the notices sent when a turn stops making progress.

use super::super::ConvergenceGuardNotice;
use super::super::TurnTimingState;

impl TurnTimingState {
    pub fn record_no_progress_directive(&self) {
        let mut state = self.state();
        state.counters.no_progress_directive_count =
            state.counters.no_progress_directive_count.saturating_add(1);
    }

    pub fn record_proven_loop_activation(&self) {
        let mut state = self.state();
        state.counters.proven_loop_activation_count = state
            .counters
            .proven_loop_activation_count
            .saturating_add(1);
    }

    /// A delivered cross-continuation guard notice (also counted as a directive).
    pub fn record_convergence_guard_notice(&self, notice: ConvergenceGuardNotice) {
        let mut state = self.state();
        let counter = match notice {
            ConvergenceGuardNotice::ProgressAssessment => {
                &mut state.counters.progress_assessment_count
            }
            ConvergenceGuardNotice::BatchingAdvice => &mut state.counters.batching_advice_count,
            ConvergenceGuardNotice::WaitAdvice => &mut state.counters.wait_advice_count,
        };
        *counter = counter.saturating_add(1);
    }
}
