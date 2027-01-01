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

/// Consecutive wait-only continuations without new information before wait advice.
const UNPRODUCTIVE_WAIT_THRESHOLD: u32 = 2;

/// Tool rounds on one step without any plan change before its review. In recorded sessions steps
/// finish in a median of 16; the few that pass 40 hold half of all rounds.
const STEP_REVIEW_ROUNDS: u32 = 40;

// The first words name the notice in recorded sessions.
const WAIT_ADVICE: &str = "Wait advice:";
const WAIT_ADVICE_CALLS: &str = "Use a longer wait: await_command collects the end; manage_process/interact with empty chars and wait_for_output:true returns on the next output or exit.";
const PROGRESS_ASSESSMENT: &str = "Progress assessment:";
const PROGRESS_ASSESSMENT_STEP: &str = "Use evidence already established. If material evidence is missing, take a concrete authorized action to recover it and continue independent work. Report a gap as blocked only when no authorized route remains. This is not a limit.";
const STEP_REVIEW: &str = "Plan review:";
const STEP_REVIEW_CHOICES: &str = concat!(
    "If it covers several pieces of work, break it down along with your next tool call: update_plan add, with this index as under, finished parts as completed and what is left as pending. ",
    "If it cannot go on, set it blocked with the reason and take a step that can. ",
    "If neither is the case, continue; this is not a limit.",
);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConvergenceGuardKind {
    ProgressAssessment,
    WaitAdvice,
    StepReview,
}

impl ConvergenceGuardKind {
    /// The steering kind this notice is recorded under.
    pub(crate) fn steering_kind(self) -> &'static str {
        match self {
            Self::ProgressAssessment => "progress_assessment",
            Self::WaitAdvice => "wait_advice",
            Self::StepReview => "step_review",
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
}

impl TurnExecutionControl {
    /// Updates the cross-continuation streaks. Real progress re-arms the
    /// assessment; a tool-free continuation is a protocol signal, not a cycle.
    pub(super) fn record_continuation_progress(&mut self, observation: ContinuationProgressObservation) {
        if observation.calls == 0 && !observation.progressed {
            return;
        }
        if observation.calls != 0
            && let Some(kind) = self.guard_notice_pending.take()
        {
            let changed = match kind {
                ConvergenceGuardKind::ProgressAssessment => observation.progressed,
                ConvergenceGuardKind::WaitAdvice => !observation.quiet_process_wait,
                // The settlement before this one restarted the count if the plan changed.
                ConvergenceGuardKind::StepReview => self.step_rounds == 0,
            };
            self.guard_notice_outcome = Some((kind, changed));
        }
        if observation.calls != 0 {
            self.step_rounds = self.step_rounds.saturating_add(1);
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
                    "{WAIT_ADVICE} the last {} polls returned nothing new. {WAIT_ADVICE_CALLS}",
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
                    "{PROGRESS_ASSESSMENT} no new evidence, edit or check result in the last {since_assessment} tool rounds ({sources} source reads or searches). {PROGRESS_ASSESSMENT_STEP}"
                ),
            ));
        }
        self.take_step_review()
    }

    /// Ask once per step whether a long one should be broken down or reported as blocked.
    fn take_step_review(&mut self) -> Option<(ConvergenceGuardKind, String)> {
        let rounds = self.step_rounds;
        let (index, id, text) = self.plan.as_ref()
            .filter(|_| rounds >= STEP_REVIEW_ROUNDS)?
            .active_step.as_ref()?;
        self.reviewed_steps.insert(id.clone()).then(|| (
            ConvergenceGuardKind::StepReview,
            format!("{STEP_REVIEW} step {index} {text} has been in progress for {rounds} tool rounds without a plan change. {STEP_REVIEW_CHOICES}"),
        ))
    }
}
