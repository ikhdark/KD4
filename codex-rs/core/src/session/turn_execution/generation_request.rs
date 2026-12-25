//! Owns what the next generation is for.

use codex_protocol::protocol::TurnTimingGenerationPurpose;

use super::TurnExecutionControl;
use crate::session::turn_execution::SamplingRequestBaselines;
use crate::session::turn_execution::SamplingRequestSettledState;
use crate::session::turn_execution::SamplingRequestSignalCollector;
use crate::session::turn_execution::SamplingToolOutcome;
use crate::session::turn_execution::StructuredActionClass;
use crate::turn_timing::ContinuationCause;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ContinuationDisposition {
    #[default]
    ModelRequired,
    TerminalCompletionRequired,
    SurfaceExistingResult,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GenerationRequestDisposition {
    pub(crate) purpose: Option<TurnTimingGenerationPurpose>,
    pub(crate) relevant_state_fingerprint: String,
    pub(crate) failure_fingerprint: Option<String>,
    pub(crate) terminal_completion_only: bool,
}

/// What a request is for when no settled outcome chose it.
fn purpose_of_cause(cause: Option<ContinuationCause>) -> TurnTimingGenerationPurpose {
    match cause {
        Some(ContinuationCause::Compaction) => TurnTimingGenerationPurpose::CompactionRecovery,
        Some(ContinuationCause::StopHook) => TurnTimingGenerationPurpose::Repair,
        Some(ContinuationCause::PendingInput) => TurnTimingGenerationPurpose::InitialReasoning,
        Some(ContinuationCause::ToolResult) => TurnTimingGenerationPurpose::ArtifactContinuation,
        Some(ContinuationCause::ServerEndTurnFalse) | None => {
            TurnTimingGenerationPurpose::TerminalCompletionReasoning
        }
    }
}

impl GenerationRequestDisposition {
    pub(in crate::session) fn initial(baselines: &SamplingRequestBaselines) -> Self {
        Self::unsettled(TurnTimingGenerationPurpose::InitialReasoning, baselines)
    }

    pub(in crate::session) fn from_cause(
        cause: Option<ContinuationCause>,
        baselines: &SamplingRequestBaselines,
    ) -> Self {
        Self::unsettled(purpose_of_cause(cause), baselines)
    }

    fn unsettled(purpose: TurnTimingGenerationPurpose, baselines: &SamplingRequestBaselines) -> Self {
        Self {
            purpose: Some(purpose),
            relevant_state_fingerprint: baselines.relevant_state_fingerprint(),
            failure_fingerprint: None,
            terminal_completion_only: false,
        }
    }

    pub(in crate::session) fn repair(
        execution: &TurnExecutionControl,
        mutation_revision: u64,
        tool_exposure_revision: u64,
    ) -> Self {
        Self {
            purpose: Some(TurnTimingGenerationPurpose::Repair),
            relevant_state_fingerprint: execution
                .baselines_with_tool_exposure_revision(mutation_revision, tool_exposure_revision)
                .relevant_state_fingerprint(),
            failure_fingerprint: None,
            terminal_completion_only: false,
        }
    }

    pub(crate) fn require_terminal_completion(mut self) -> Self {
        self.purpose = Some(TurnTimingGenerationPurpose::TerminalCompletionReasoning);
        self.terminal_completion_only = true;
        self
    }

    /// New input or effects turn a delivery-only repair into an ordinary one.
    pub(in crate::session) fn reopen_repair(&mut self) {
        self.terminal_completion_only = false;
        self.purpose = Some(TurnTimingGenerationPurpose::Repair);
    }

    pub(in crate::session) fn rebase_after_compaction(
        mut self,
        relevant_state_fingerprint: String,
    ) -> Self {
        self.purpose = Some(if self.terminal_completion_only {
            TurnTimingGenerationPurpose::TerminalCompletionReasoning
        } else {
            TurnTimingGenerationPurpose::CompactionRecovery
        });
        self.relevant_state_fingerprint = relevant_state_fingerprint;
        self
    }
}

impl SamplingRequestSignalCollector {
    pub(in crate::session::turn_execution) fn generation_purpose(
        &self,
        baselines: &SamplingRequestBaselines,
        settled: &SamplingRequestSettledState,
        has_pending_input: bool,
        deterministic_protocol_fallback: bool,
    ) -> Option<TurnTimingGenerationPurpose> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let observed_failure = state
            .outcomes
            .iter()
            .any(SamplingToolOutcome::is_failure_evidence);
        let observed_new_failure = state
            .outcomes
            .iter()
            .any(|outcome| outcome.is_failure_evidence() && !outcome.failure_diagnosis_reused);
        // Mixed generations use the protocol's conservative precedence. The
        // initial/compaction cases are selected by the caller before this
        // post-tool classifier runs. Commands proven read-only at admission
        // still advance `mutation_revision` for invalidation, not this label.
        // Unknown shell effects also invalidate caches without labeling the
        // following request as implementation or repair.
        if has_pending_input {
            Some(TurnTimingGenerationPurpose::InitialReasoning)
        } else if state.saw_mutation
            || settled.attributed_mutation_revision > baselines.attributed_mutation_revision
            || settled.command_mutation_intent_revision > baselines.command_mutation_intent_revision
        {
            Some(if observed_failure {
                TurnTimingGenerationPurpose::Repair
            } else {
                TurnTimingGenerationPurpose::ImplementationDecision
            })
        } else if state.saw_validation {
            Some(if observed_new_failure {
                TurnTimingGenerationPurpose::FailureDiagnosis
            } else {
                TurnTimingGenerationPurpose::ValidationInterpretation
            })
        } else if state.saw_coordination {
            Some(TurnTimingGenerationPurpose::Coordination)
        } else if state.is_wait_only() {
            Some(TurnTimingGenerationPurpose::Wait)
        } else if observed_new_failure {
            Some(TurnTimingGenerationPurpose::FailureDiagnosis)
        } else if state.saw_artifact_read
            || state.saw_canonical_artifact_requirement
            || state
                .structured_actions
                .values()
                .any(|action| action.class == StructuredActionClass::BroadSource)
        {
            Some(TurnTimingGenerationPurpose::ArtifactContinuation)
        } else if state.registered_count > 0 {
            // Every successful tool result is new model-visible evidence even
            // when it does not fall into a more specific workflow class.
            Some(TurnTimingGenerationPurpose::ArtifactContinuation)
        } else if deterministic_protocol_fallback {
            Some(TurnTimingGenerationPurpose::TerminalCompletionReasoning)
        } else {
            None
        }
    }
}
