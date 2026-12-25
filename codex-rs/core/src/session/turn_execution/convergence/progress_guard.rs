//! Owns when the turn is advised that it is not progressing.

use super::super::TurnExecutionControl;

// Cross-continuation convergence guard. These are triggers for one internal
// progress assessment or advisory, never a stop, cap or tool restriction:
// continued real progress always re-arms them.
/// Consecutive tool continuations without progress before the first assessment.
pub(in crate::session::turn_execution) const NO_PROGRESS_ASSESSMENT_THRESHOLD: u32 = 4;

/// Further no-progress continuations before a repeated assessment.
pub(super) const NO_PROGRESS_ASSESSMENT_REARM: u32 = 8;

/// Source reads/searches since the last progress that also prompt an assessment
/// once at least two continuations made no progress.
const SOURCE_ACTIONS_WITHOUT_PROGRESS_BUDGET: u32 = 24;

/// Consecutive single reads of already delivered evidence before advice.
/// A productive batch re-arms it; new input is handled by accepted_context_input.
const SERIAL_SINGLE_ACTION_THRESHOLD: u32 = 3;

/// Consecutive wait-only continuations without new information before wait advice.
const UNPRODUCTIVE_WAIT_THRESHOLD: u32 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConvergenceGuardKind {
    ProgressAssessment,
    BatchingAdvice,
    WaitAdvice,
}

impl ConvergenceGuardKind {
    /// The steering kind this notice is recorded under.
    pub(crate) fn steering_kind(self) -> &'static str {
        match self {
            Self::ProgressAssessment => "progress_assessment",
            Self::BatchingAdvice => "batching_advice",
            Self::WaitAdvice => "wait_advice",
        }
    }
}

/// What one settled continuation contributed, derived from existing signals.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ContinuationProgressObservation {
    pub(super) progressed: bool,
    pub(super) calls: usize,
    pub(super) source_actions: usize,
    pub(super) wait_only: bool,
    /// Only confirmed quiet process polls qualify for process-specific advice.
    pub(super) quiet_process_wait: bool,
    /// A dependency wait or a result whose semantics the guard cannot classify.
    pub(super) unclassified: bool,
    pub(super) observation_only: bool,
    pub(super) new_failure: bool,
    pub(super) covered_source_read: bool,
}

impl TurnExecutionControl {
    /// Updates the cross-continuation streaks. Real progress re-arms the
    /// assessment; a tool-free continuation is a protocol signal, not a cycle.
    pub(super) fn record_continuation_progress(&mut self, observation: ContinuationProgressObservation) {
        if observation.calls == 0 && !observation.progressed {
            return;
        }
        // A local projection can answer a pending notice, but its call count
        // alone cannot show that the model repeated a read.
        if (observation.calls != 0
            || (observation.observation_only
                && self.guard_notice_pending == Some(ConvergenceGuardKind::BatchingAdvice)))
            && let Some(kind) = self.guard_notice_pending.take()
        {
            let changed = match kind {
                ConvergenceGuardKind::ProgressAssessment => observation.progressed,
                ConvergenceGuardKind::BatchingAdvice => observation.calls > 1,
                ConvergenceGuardKind::WaitAdvice => !observation.quiet_process_wait,
            };
            self.guard_notice_outcome = Some((kind, changed));
        }
        if observation.progressed {
            self.reset_assessment(NO_PROGRESS_ASSESSMENT_THRESHOLD);
            self.unproductive_wait_streak = 0;
        } else if observation.wait_only {
            self.unproductive_wait_streak = if observation.quiet_process_wait {
                self.unproductive_wait_streak.saturating_add(1)
            } else {
                0
            };
        } else {
            self.unproductive_wait_streak = 0;
            // An unclassified result is neither a repeat nor progress: it does
            // not advance the streak, but its classified siblings' source
            // actions and the continuation itself still count, so a mixed loop
            // reaches the source budget or the longer bound below.
            if !observation.unclassified {
                self.no_progress_streak = self.no_progress_streak.saturating_add(1);
            }
            self.continuations_without_progress =
                self.continuations_without_progress.saturating_add(1);
            self.source_actions_since_progress = self.source_actions_since_progress.saturating_add(
                u32::try_from(observation.source_actions).unwrap_or(u32::MAX),
            );
        }
        // Novel reads can depend on one another. Only count a proven reread,
        // without changing progress accounting or the assessment above.
        let eligible = observation.observation_only
            && !observation.wait_only
            && !observation.new_failure;
        if eligible && observation.progressed && observation.calls > 1 {
            self.serial_single_action_streak = 0;
            self.batching_advice_issued = false;
        } else if eligible
            && !observation.progressed
            && observation.calls == 1
            && observation.source_actions == 1
            && observation.covered_source_read
        {
            self.serial_single_action_streak = self.serial_single_action_streak.saturating_add(1);
        } else {
            self.serial_single_action_streak = 0;
        }
    }

    /// A guard notice reached the model; its effect is read off the next tool
    /// continuation. A later notice replaces one the model never acted on.
    pub(crate) fn guard_notice_delivered(&mut self, kind: ConvergenceGuardKind) {
        self.guard_notice_pending = Some(kind);
    }

    /// The observed effect of the latest delivered guard notice, taken once.
    pub(crate) fn take_guard_notice_outcome(&mut self) -> Option<(ConvergenceGuardKind, bool)> {
        self.guard_notice_outcome.take()
    }

    /// Count from the last assessment or real progress. Carrying an old
    /// continuation count forward could re-trigger after one large batch,
    /// or delay the classified threshold by every earlier unknown result.
    pub(in crate::session::turn_execution) fn reset_assessment(&mut self, threshold: u32) {
        self.no_progress_streak = 0;
        self.continuations_without_progress = 0;
        self.source_actions_since_progress = 0;
        self.next_assessment_at = threshold;
    }

    /// At most one internal notice per continuation, only when one is due.
    pub(super) fn take_guard_directive(&mut self) -> Option<(ConvergenceGuardKind, String)> {
        if !self.wait_advice_issued && self.unproductive_wait_streak >= UNPRODUCTIVE_WAIT_THRESHOLD {
            self.wait_advice_issued = true;
            return Some((
                ConvergenceGuardKind::WaitAdvice,
                format!(
                    "Wait advice: the last {} continuations only polled a running process and received no new output or state change. Keep the same owner. In Code Mode use await_command for terminal collection, not to return on new output. For the next output or exit use manage_process/interact with empty chars and wait_for_output:true when available; otherwise use a longer owner wait. Act sooner only if independent work remains.",
                    self.unproductive_wait_streak
                ),
            ));
        }
        let budget_reached = self.continuations_without_progress >= 2
            && self.source_actions_since_progress >= SOURCE_ACTIONS_WITHOUT_PROGRESS_BUDGET;
        // Unclassified continuations do not advance the streak; they still
        // bound the assessment, one re-arm interval later than classified ones.
        let unclassified_bound_reached = self.continuations_without_progress
            >= self.next_assessment_at.saturating_add(NO_PROGRESS_ASSESSMENT_REARM);
        if self.no_progress_streak >= self.next_assessment_at
            || budget_reached
            || unclassified_bound_reached
        {
            let since_assessment = self.continuations_without_progress;
            let sources = self.source_actions_since_progress;
            self.reset_assessment(NO_PROGRESS_ASSESSMENT_REARM);
            return Some((
                ConvergenceGuardKind::ProgressAssessment,
                format!(
                    "Progress assessment: no new source evidence, independent workspace progress, validation result, failure, process output or plan change was confirmed across {since_assessment} counted tool continuations ({sources} source reads or searches). Unclassified results may still be useful. Do not repeat equivalent observations or widen the search. From the evidence already retained, take the next decisive step: edit, validate or finish; batch every remaining read or check whose target is already known into one response; or name the exact unresolved dependency and the observation that would resolve it. This is an internal checkpoint, not a limit: genuinely new evidence or a changed strategy may continue."
                ),
            ));
        }
        if !self.batching_advice_issued
            && self.serial_single_action_streak >= SERIAL_SINGLE_ACTION_THRESHOLD
        {
            self.batching_advice_issued = true;
            return Some((
                ConvergenceGuardKind::BatchingAdvice,
                format!(
                    concat!(
                        "Batching advice: the last {} single reads returned previously delivered evidence. ",
                        "Reuse retained views (show_source on stored rows) where current. ",
                        "Group independent reads of sibling branches, callers and consumers with known targets ",
                        "in one response (one cell) when results fit. Finish the investigation before editing. ",
                        "Keep dependent steps separate and serialize work sharing a build target.",
                    ),
                    self.serial_single_action_streak
                ),
            ));
        }
        None
    }
}
