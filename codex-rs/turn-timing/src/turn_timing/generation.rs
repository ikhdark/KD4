use std::time::Duration;

use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::TurnTimingAttemptKind;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_protocol::protocol::TurnTimingGenerationDisposition;
use codex_protocol::protocol::TurnTimingGenerationDispositionCounts;
use codex_protocol::protocol::TurnTimingGenerationPurpose;
use codex_protocol::protocol::TurnTimingGenerationPurposeCounts;
use codex_protocol::protocol::TurnTimingGenerationReason;
use codex_protocol::protocol::TurnTimingGenerationReasonCounts;
use codex_protocol::protocol::TurnTimingProgressKind;

use super::{
    ContinuationCause, ConvergenceGuardNotice, MAX_DETERMINISTIC_CONTINUATION_RECEIPTS,
    MAX_MODEL_REQUEST_PROGRESS_KINDS, ModelAttemptGenerationMetadata, TurnTimingState,
    TurnTimingStateInner,
};

/// What starting the current generation changed. A generation that never
/// records a model request (admission refusal, cancellation or another failure
/// before dispatch) did not reach the model, so its start is undone before the
/// next generation or turn completion: generation indices stay contiguous and
/// `logical_generation_count` counts generations that own request rows.
#[derive(Clone, Debug)]
pub(super) struct UndispatchedGeneration {
    index: u32,
    generations_by_reason: TurnTimingGenerationReasonCounts,
    generations_by_purpose: TurnTimingGenerationPurposeCounts,
    generations_by_disposition: TurnTimingGenerationDispositionCounts,
    same_purpose_continuation_count: u32,
    truncation_induced_continuation_count: u32,
    attributable_recovery_generation_count: u32,
    tool_output_truncation_pending_continuation: bool,
    tool_output_recovery_read_pending_continuation: bool,
    continuation_cause: Option<ContinuationCause>,
    current_generation_index: Option<u32>,
    current_generation_reason: TurnTimingGenerationReason,
    current_generation_purpose: Option<TurnTimingGenerationPurpose>,
    current_generation_disposition: TurnTimingGenerationDisposition,
    current_relevant_state_fingerprint: Option<String>,
    current_failure_fingerprint: Option<String>,
    next_attempt_kind: TurnTimingAttemptKind,
}

impl UndispatchedGeneration {
    fn same_purpose_count(&self, purpose: Option<TurnTimingGenerationPurpose>) -> u32 {
        let repeated = self.index > 0 && purpose.is_some() && self.current_generation_purpose == purpose;
        self.same_purpose_continuation_count.saturating_add(u32::from(repeated))
    }
}

impl TurnTimingState {
    pub fn begin_model_generation_with_metadata(
        &self,
        pending: &mut Option<ContinuationCause>,
        session_source: &SessionSource,
        purpose: Option<TurnTimingGenerationPurpose>,
        disposition: TurnTimingGenerationDisposition,
        relevant_state_fingerprint: Option<String>,
    ) {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        // Undo an undispatched previous generation before the counters below
        // (and the Initial-reason test) read or change state.
        state.release_undispatched_generation(sample.time.monotonic_ns, /*emit_retry_transition*/ true);
        let truncation_count_before = state.counters.truncation_induced_continuation_count;
        let recovery_count_before = state.counters.attributable_recovery_generation_count;
        // Without a new cause, a replacement for an undone generation keeps the
        // cause that generation consumed. The legacy profile counted it then.
        let released_cause = state.undispatched_continuation_cause.take();
        let cause = match pending.take() {
            Some(cause) => {
                state.legacy.record_continuation(cause);
                Some(cause)
            }
            None => released_cause,
        };
        self.drain_projection_timing(&mut state);
        let truncated_tool_output = state.tool_output_truncation_pending_continuation;
        state.tool_output_truncation_pending_continuation = false;
        let recovery_read = state.tool_output_recovery_read_pending_continuation;
        state.tool_output_recovery_read_pending_continuation = false;
        if truncated_tool_output && matches!(cause, Some(ContinuationCause::ToolResult)) {
            state.counters.truncation_induced_continuation_count = state
                .counters
                .truncation_induced_continuation_count
                .saturating_add(1);
        }
        if recovery_read && matches!(cause, Some(ContinuationCause::ToolResult)) {
            state.counters.attributable_recovery_generation_count = state
                .counters
                .attributable_recovery_generation_count
                .saturating_add(1);
        }
        let reason = match (cause, session_source) {
            (Some(ContinuationCause::Compaction), _) => TurnTimingGenerationReason::Compaction,
            (_, SessionSource::SubAgent(SubAgentSource::Compact)) => {
                TurnTimingGenerationReason::Compaction
            }
            (_, SessionSource::SubAgent(_)) => TurnTimingGenerationReason::Subagent,
            (Some(ContinuationCause::ToolResult), _) => {
                TurnTimingGenerationReason::ToolContinuation
            }
            (None, _) if state.counters.logical_generation_count == 0 => {
                TurnTimingGenerationReason::Initial
            }
            _ => TurnTimingGenerationReason::Other,
        };
        state.start_generation(
            sample.time.monotonic_ns,
            reason,
            purpose,
            disposition,
            relevant_state_fingerprint,
        );
        if let Some(undo) = state.undispatched_generation.as_mut() {
            undo.truncation_induced_continuation_count = truncation_count_before;
            undo.attributable_recovery_generation_count = recovery_count_before;
            undo.tool_output_truncation_pending_continuation = truncated_tool_output;
            undo.tool_output_recovery_read_pending_continuation = recovery_read;
            undo.continuation_cause = cause;
        }
    }

    pub fn begin_model_generation_with_failure_metadata(
        &self,
        pending: &mut Option<ContinuationCause>,
        session_source: &SessionSource,
        purpose: Option<TurnTimingGenerationPurpose>,
        disposition: TurnTimingGenerationDisposition,
        relevant_state_fingerprint: Option<String>,
        failure_fingerprint: Option<String>,
    ) {
        self.begin_model_generation_with_metadata(
            pending,
            session_source,
            purpose,
            disposition,
            relevant_state_fingerprint,
        );
        self.state().current_failure_fingerprint = failure_fingerprint;
    }

    pub fn begin_compaction_generation(&self) {
        self.begin_compaction_generation_with_purpose(
            TurnTimingGenerationPurpose::CompactionRecovery,
        );
    }

    pub fn begin_compaction_repair_generation(&self) {
        self.begin_compaction_generation_with_purpose(TurnTimingGenerationPurpose::Repair);
    }

    fn begin_compaction_generation_with_purpose(&self, purpose: TurnTimingGenerationPurpose) {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        state.start_generation(
            sample.time.monotonic_ns,
            TurnTimingGenerationReason::Compaction,
            Some(purpose),
            TurnTimingGenerationDisposition::DecisionBearing,
            None,
        );
    }

    pub fn current_model_attempt_metadata(&self) -> Option<ModelAttemptGenerationMetadata> {
        let state = self.state();
        let request = state.model_requests.last()?;
        Some(ModelAttemptGenerationMetadata {
            generation_index: request.generation_index,
            generation_purpose: request.generation_purpose,
            disposition: request.disposition,
            relevant_state_fingerprint: request.relevant_state_fingerprint.clone(),
        })
    }

    pub fn record_initial_plan_generation(&self) {
        let mut state = self.state();
        state.counters.planning_generation_count =
            state.counters.planning_generation_count.saturating_add(1);
    }

    pub fn record_plan_revision_generation(&self) {
        let mut state = self.state();
        state.counters.plan_revision_generation_count = state
            .counters
            .plan_revision_generation_count
            .saturating_add(1);
    }

    pub fn record_planning_fixed_point_iteration(&self) {
        let mut state = self.state();
        state.counters.planning_fixed_point_iteration_count = state
            .counters
            .planning_fixed_point_iteration_count
            .saturating_add(1);
    }

    pub fn record_planning_invalidation(&self) {
        let mut state = self.state();
        state.counters.planning_invalidation_count =
            state.counters.planning_invalidation_count.saturating_add(1);
    }

    pub fn record_planning_semantic_effect(&self) {
        let mut state = self.state();
        state.counters.planning_semantic_effect_count = state
            .counters
            .planning_semantic_effect_count
            .saturating_add(1);
    }

    pub fn record_planning_failure(&self) {
        let mut state = self.state();
        state.counters.planning_failure_count =
            state.counters.planning_failure_count.saturating_add(1);
    }

    pub fn record_wait_only_generation(&self) {
        let mut state = self.state();
        state.counters.wait_only_generation_count =
            state.counters.wait_only_generation_count.saturating_add(1);
    }

    pub fn record_internally_drained_waits(&self, count: u32) {
        if count == 0 {
            return;
        }
        let mut state = self.state();
        state.counters.internally_drained_wait_count = state
            .counters
            .internally_drained_wait_count
            .saturating_add(count);
    }

    pub fn record_owner_drained_continuation(&self) {
        let mut state = self.state();
        state.counters.owner_drained_continuation_count = state
            .counters
            .owner_drained_continuation_count
            .saturating_add(1);
    }

    pub fn record_executed_validation_duration(&self, duration: Duration) {
        self.record_validation_exit(None, duration, None);
    }

    pub fn record_validation_exit(&self, call: Option<&str>, duration: Duration, exit: Option<i32>) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            return;
        }
        let duration_ns = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        state.measurements.operations.validation(call, duration_ns, exit);
        state.counters.executed_validation_count =
            state.counters.executed_validation_count.saturating_add(1);
        state.counters.executed_validation_duration_ns = state
            .counters
            .executed_validation_duration_ns
            .saturating_add(duration_ns);
    }

    pub fn record_ready_startup_prewarm(&self) {
        let mut state = self.state();
        state.counters.ready_startup_prewarm_count =
            state.counters.ready_startup_prewarm_count.saturating_add(1);
    }

    pub fn record_generation_outcome(
        &self,
        progress_kinds: Vec<TurnTimingProgressKind>,
        structured_action_fingerprint: Option<String>,
        known_empty_actions: bool,
        unchanged_relevant_state: bool,
    ) {
        let mut state = self.state();
        let Some(generation_index) = state.current_generation_index else {
            return;
        };
        let mut terminal_interpretation = false;
        if let Some(index) = state.model_requests.iter().position(|request| {
            request.generation_index == generation_index
                && request.generation_owner
        }) {
            let (previous, current) = state.model_requests.split_at_mut(index);
            let request = &mut current[0];
            if request.is_continuation
                && let Some(previous) = previous.iter_mut().rev().find(|previous| {
                    previous.generation_owner
                        && previous.generation_index.checked_add(1) == Some(generation_index)
                })
            {
                previous.next_structured_action_changed = previous
                    .structured_action_fingerprint
                    .as_ref()
                    .zip(structured_action_fingerprint.as_ref())
                    .is_none_or(|(previous, current)| previous != current);
            }
            request.progress_kinds = progress_kinds
                .into_iter()
                .take(MAX_MODEL_REQUEST_PROGRESS_KINDS)
                .collect();
            // Older providers omit phase. A visible, text-only generation is
            // communication progress, but a preamble before an action is not
            // sufficient to classify that action as final publication.
            request.final_answer_emitted |= request.unphased_message_emitted
                && request.model_emitted_tool_call_count == 0
                && known_empty_actions;
            request.structured_action_fingerprint = structured_action_fingerprint;
            // The next continuation has not been observed yet. Do not count a
            // terminal, interrupted, or unclassified request as a proven repeat.
            request.next_structured_action_changed = true;
            // Publishing a final answer or blocker changes the communication
            // state even when it performs no further tool or repository work.
            request.unchanged_relevant_state =
                unchanged_relevant_state && !request.final_answer_emitted;
            terminal_interpretation = request.final_answer_emitted
                && request.model_emitted_tool_call_count == 0
                && request.generation_purpose
                    == Some(TurnTimingGenerationPurpose::ArtifactContinuation);
        }
        if terminal_interpretation {
            // Classify observed terminal communication, not a predicted purpose.
            // A preamble or a generation that also calls tools is not terminal.
            for request in &mut state.model_requests {
                if request.generation_index == generation_index {
                    request.generation_purpose =
                        Some(TurnTimingGenerationPurpose::TerminalCompletionReasoning);
                }
            }
            state.counters.generations_by_purpose.artifact_continuation = state
                .counters
                .generations_by_purpose
                .artifact_continuation
                .saturating_sub(1);
            state
                .counters
                .generations_by_purpose
                .terminal_completion_reasoning = state
                .counters
                .generations_by_purpose
                .terminal_completion_reasoning
                .saturating_add(1);
            state.current_generation_purpose =
                Some(TurnTimingGenerationPurpose::TerminalCompletionReasoning);
            // Replace the provisional adjacency, even if the previous row was evicted.
            if let Some(before) = &state.undispatched_generation {
                state.counters.same_purpose_continuation_count =
                    before.same_purpose_count(state.current_generation_purpose);
            }
        }
    }

    /// Records that this generation's turn ended by surfacing an existing tool
    /// result as its final answer. That publication is communication progress,
    /// even though the generation itself emitted no final-answer message.
    pub fn record_surfaced_final_answer(&self) {
        let mut state = self.state();
        let Some(generation_index) = state.current_generation_index else {
            return;
        };
        if let Some(request) = state.model_requests.iter_mut().find(|request| {
            request.generation_index == generation_index
                && request.generation_owner
        }) {
            request.final_answer_emitted = true;
            request.unchanged_relevant_state = false;
        }
    }

    pub fn record_accepted_deterministic_continuation_receipts(
        &self,
        accepted_receipts: &[TurnTimingDeterministicContinuationReceipt],
    ) {
        let mut state = self.state();
        for receipt in accepted_receipts {
            if receipt.suppressed_continuation_count == 0
                || receipt.resource_identity_hash.is_empty()
                || receipt.state_revision.is_empty()
                || receipt.action_bounds_hash.is_empty()
            {
                continue;
            }
            state.counters.suppressed_deterministic_continuation_count = state
                .counters
                .suppressed_deterministic_continuation_count
                .saturating_add(receipt.suppressed_continuation_count);
            let Some(identity) = receipt.runtime_identity() else {
                continue;
            };
            if let Some(existing) = state.deterministic_continuation_receipts.get_mut(&identity) {
                existing.suppressed_continuation_count = existing
                    .suppressed_continuation_count
                    .saturating_add(receipt.suppressed_continuation_count);
                continue;
            }
            if state.deterministic_continuation_receipts.len()
                >= MAX_DETERMINISTIC_CONTINUATION_RECEIPTS
            {
                state.deterministic_continuation_receipt_overflow = state
                    .deterministic_continuation_receipt_overflow
                    .saturating_add(1);
                continue;
            }
            state
                .deterministic_continuation_receipts
                .insert(identity, receipt.clone());
        }
    }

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

impl TurnTimingStateInner {
    pub(super) fn start_generation(
        &mut self,
        now_ns: u128,
        reason: TurnTimingGenerationReason,
        purpose: Option<TurnTimingGenerationPurpose>,
        disposition: TurnTimingGenerationDisposition,
        relevant_state_fingerprint: Option<String>,
    ) {
        self.release_undispatched_generation(now_ns, /*emit_retry_transition*/ true);
        let undo = UndispatchedGeneration {
            index: self.counters.logical_generation_count,
            generations_by_reason: self.counters.generations_by_reason.clone(),
            generations_by_purpose: self.counters.generations_by_purpose.clone(),
            generations_by_disposition: self.counters.generations_by_disposition.clone(),
            same_purpose_continuation_count: self.counters.same_purpose_continuation_count,
            truncation_induced_continuation_count: self
                .counters
                .truncation_induced_continuation_count,
            attributable_recovery_generation_count: self
                .counters
                .attributable_recovery_generation_count,
            tool_output_truncation_pending_continuation: false,
            tool_output_recovery_read_pending_continuation: false,
            continuation_cause: None,
            current_generation_index: self.current_generation_index,
            current_generation_reason: self.current_generation_reason,
            current_generation_purpose: self.current_generation_purpose,
            current_generation_disposition: self.current_generation_disposition,
            current_relevant_state_fingerprint: self.current_relevant_state_fingerprint.clone(),
            current_failure_fingerprint: self.current_failure_fingerprint.clone(),
            next_attempt_kind: self.next_attempt_kind,
        };
        let generation_index = self.counters.logical_generation_count;
        self.counters.logical_generation_count =
            self.counters.logical_generation_count.saturating_add(1);
        let count = match reason {
            TurnTimingGenerationReason::Initial => &mut self.counters.generations_by_reason.initial,
            TurnTimingGenerationReason::ToolContinuation => {
                &mut self.counters.generations_by_reason.tool_continuation
            }
            TurnTimingGenerationReason::Compaction => {
                &mut self.counters.generations_by_reason.compaction
            }
            TurnTimingGenerationReason::Subagent => {
                &mut self.counters.generations_by_reason.subagent
            }
            TurnTimingGenerationReason::Other => {
                &mut self.counters.generations_by_reason.other
            }
        };
        *count = count.saturating_add(1);
        if let Some(purpose) = purpose {
            let purpose_count = match purpose {
                TurnTimingGenerationPurpose::InitialReasoning => {
                    &mut self.counters.generations_by_purpose.initial_reasoning
                }
                TurnTimingGenerationPurpose::ImplementationDecision => {
                    &mut self.counters.generations_by_purpose.implementation_decision
                }
                TurnTimingGenerationPurpose::Wait => &mut self.counters.generations_by_purpose.wait,
                TurnTimingGenerationPurpose::FailureDiagnosis => {
                    &mut self.counters.generations_by_purpose.failure_diagnosis
                }
                TurnTimingGenerationPurpose::ValidationInterpretation => {
                    &mut self
                        .counters
                        .generations_by_purpose
                        .validation_interpretation
                }
                TurnTimingGenerationPurpose::Repair => {
                    &mut self.counters.generations_by_purpose.repair
                }
                TurnTimingGenerationPurpose::Coordination => {
                    &mut self.counters.generations_by_purpose.coordination
                }
                TurnTimingGenerationPurpose::ArtifactContinuation => {
                    &mut self.counters.generations_by_purpose.artifact_continuation
                }
                TurnTimingGenerationPurpose::CompactionRecovery => {
                    &mut self.counters.generations_by_purpose.compaction_recovery
                }
                TurnTimingGenerationPurpose::TerminalCompletionReasoning => {
                    &mut self
                        .counters
                        .generations_by_purpose
                        .terminal_completion_reasoning
                }
            };
            *purpose_count = purpose_count.saturating_add(1);
        }
        match disposition {
            TurnTimingGenerationDisposition::Unknown => {
                self.counters.generations_by_disposition.unknown = self
                    .counters
                    .generations_by_disposition
                    .unknown
                    .saturating_add(1);
            }
            TurnTimingGenerationDisposition::DecisionBearing => {
                self.counters.generations_by_disposition.decision_bearing = self
                    .counters
                    .generations_by_disposition
                    .decision_bearing
                    .saturating_add(1);
            }
            TurnTimingGenerationDisposition::Deterministic => {
                self.counters.generations_by_disposition.deterministic = self
                    .counters
                    .generations_by_disposition
                    .deterministic
                    .saturating_add(1);
            }
        }
        self.counters.same_purpose_continuation_count = undo.same_purpose_count(purpose);
        self.current_generation_index = Some(generation_index);
        self.current_generation_reason = reason;
        self.current_generation_purpose = purpose;
        self.current_generation_disposition = disposition;
        self.current_relevant_state_fingerprint = relevant_state_fingerprint;
        self.current_failure_fingerprint = None;
        self.next_attempt_kind = TurnTimingAttemptKind::Primary;
        self.undispatched_generation = Some(undo);
    }

    /// Undo the current generation's start when it never recorded a model
    /// request. Before its index is reused, close its pending retry as not
    /// executed so a replacement cannot inherit it. A generation with a
    /// request row (any attempt kind) is kept. The legacy profile still counts
    /// the continuation decision, and the consumed cause is kept for the replacement.
    pub(super) fn release_undispatched_generation(&mut self, now_ns: u128, emit_retry_transition: bool) {
        let Some(undo) = self.undispatched_generation.take() else {
            return;
        };
        if self.completed_snapshot.is_some()
            || self.current_generation_index != Some(undo.index)
            || self.counters.logical_generation_count != undo.index.saturating_add(1)
            || self
                .model_requests
                .last()
                .is_some_and(|request| request.generation_index == undo.index)
        {
            return;
        }
        self.retry_decisions
            .finish_undispatched_generation(now_ns, undo.index, emit_retry_transition);
        // A compaction generation consumes no cause; keep one already released.
        self.undispatched_continuation_cause = undo
            .continuation_cause
            .or(self.undispatched_continuation_cause);
        self.counters.logical_generation_count = undo.index;
        self.counters.generations_by_reason = undo.generations_by_reason;
        self.counters.generations_by_purpose = undo.generations_by_purpose;
        self.counters.generations_by_disposition = undo.generations_by_disposition;
        self.counters.same_purpose_continuation_count = undo.same_purpose_continuation_count;
        self.counters.truncation_induced_continuation_count =
            undo.truncation_induced_continuation_count;
        self.counters.attributable_recovery_generation_count =
            undo.attributable_recovery_generation_count;
        self.tool_output_truncation_pending_continuation |=
            undo.tool_output_truncation_pending_continuation;
        self.tool_output_recovery_read_pending_continuation |=
            undo.tool_output_recovery_read_pending_continuation;
        self.current_generation_index = undo.current_generation_index;
        self.current_generation_reason = undo.current_generation_reason;
        self.current_generation_purpose = undo.current_generation_purpose;
        self.current_generation_disposition = undo.current_generation_disposition;
        self.current_relevant_state_fingerprint = undo.current_relevant_state_fingerprint;
        self.current_failure_fingerprint = undo.current_failure_fingerprint;
        self.next_attempt_kind = undo.next_attempt_kind;
    }
}
