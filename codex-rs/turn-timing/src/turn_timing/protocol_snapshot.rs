//! Snapshot to wire projection.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use codex_protocol::protocol::TurnTiming;
use codex_protocol::protocol::TurnTimingCounters;
use codex_protocol::protocol::TurnTimingGenerationPurpose;
use codex_protocol::protocol::TurnTimingModelRequest;
use codex_protocol::timing::prompt_token_residual;

mod durations;
pub(super) mod generation_diagnostics;
mod measurement_evidence;
mod milestones;

use generation_diagnostics::{
    diagnostic_latency_aggregate, diagnostic_token_aggregate, generation_owner_count,
    purpose_aggregates, unique_generation_failure_signature_count,
    wait_generations_with_same_revision_count,
};
use super::ModelRequestTiming;
use super::ModelRequestTimingFields;
use super::TurnTimingSnapshot;
use super::dependency;
use super::duration_from_nanos;
use super::clock::NANOS_PER_MILLISECOND;
use durations::duration_totals;
use milestones::milestone_rows;

impl TurnTimingSnapshot {
    pub fn inclusive_duration(&self) -> Option<Duration> {
        self.profile
            .started
            .then(|| duration_from_nanos(self.profile.inclusive_duration_ns))
    }

    pub fn protocol_timing(&self) -> TurnTiming {
        self.protocol_timing_with_checkpoint(None)
    }

    pub(super) fn protocol_timing_with_checkpoint(
        &self,
        prior_requests: Option<&HashSet<*const ModelRequestTimingFields>>,
    ) -> TurnTiming {
        let profile = &self.profile;
        let mut saturation_count = profile.counters.saturation_count;

        let inclusive_duration_ns = public_ns(profile.inclusive_duration_ns, &mut saturation_count);
        let inclusive_duration_ms = public_ms(profile.inclusive_duration_ns, &mut saturation_count);
        let machine_duration_ns = public_ns(profile.machine_duration_ns, &mut saturation_count);
        let machine_duration_ms = public_ms(profile.machine_duration_ns, &mut saturation_count);
        let (exclusive, unions, local) = duration_totals(profile, &mut saturation_count);
        let (milestones, pre_first_model_output) = milestone_rows(profile, &mut saturation_count);
        let model_requests: Vec<TurnTimingModelRequest> = profile
            .model_requests
            .iter()
            .filter(|request| prior_requests.is_none_or(|prior|
                !prior.contains(&Arc::as_ptr(&request.0))))
            .map(|request| request.protocol_model_request(&mut saturation_count))
            .collect();
        // A different next command is not itself external or causal progress.
        // Keep action-change telemetry, but do not let it hide unchanged state.
        let observational_nonprogress_tokens = diagnostic_token_aggregate(
            &profile.model_requests,
            |request| request.progress_kinds.is_empty() && request.unchanged_relevant_state,
            profile.model_request_history_truncated,
        );
        let observational_nonprogress_latency = diagnostic_latency_aggregate(
            &profile.model_requests,
            |request| request.progress_kinds.is_empty() && request.unchanged_relevant_state,
            &mut saturation_count,
        );
        let purpose_aggregates = purpose_aggregates(
            &profile.model_requests,
            &mut saturation_count,
            profile.model_request_history_truncated,
        );
        let wait_generations_with_same_revision_count =
            wait_generations_with_same_revision_count(&profile.model_requests);
        let failure_diagnosis_count = generation_owner_count(
            &profile.model_requests,
            TurnTimingGenerationPurpose::FailureDiagnosis,
        );
        let failure_signature_count = unique_generation_failure_signature_count(
            &profile.model_requests,
            TurnTimingGenerationPurpose::FailureDiagnosis,
        );
        let profile_valid =
            profile.profile_valid && saturation_count == profile.counters.saturation_count;
        let counters = TurnTimingCounters {
            logical_generation_count: profile.counters.logical_generation_count,
            generations_by_reason: profile.counters.generations_by_reason.clone(),
            generations_by_purpose: profile.counters.generations_by_purpose.clone(),
            generations_by_disposition: profile.counters.generations_by_disposition.clone(),
            suppressed_deterministic_continuation_count: profile
                .counters
                .suppressed_deterministic_continuation_count,
            residual_deterministic_generation_count: profile
                .counters
                .residual_deterministic_generation_count,
            owner_drained_continuation_count: profile.counters.owner_drained_continuation_count,
            executed_validation_count: profile.counters.executed_validation_count,
            executed_validation_duration_ns: profile.counters.executed_validation_duration_ns,
            ready_startup_prewarm_count: profile.counters.ready_startup_prewarm_count,
            purpose_aggregates,
            same_purpose_continuation_count: profile.counters.same_purpose_continuation_count,
            wait_generations_with_same_revision_count,
            planning_generation_count: profile.counters.planning_generation_count,
            plan_revision_generation_count: profile.counters.plan_revision_generation_count,
            planning_fixed_point_iteration_count: profile
                .counters
                .planning_fixed_point_iteration_count,
            planning_invalidation_count: profile.counters.planning_invalidation_count,
            planning_semantic_effect_count: profile.counters.planning_semantic_effect_count,
            planning_failure_count: profile.counters.planning_failure_count,
            failure_signature_count,
            failure_diagnosis_count,
            attempts_by_kind: profile.counters.attempts_by_kind.clone(),
            model_request_detail_eviction_count: profile
                .counters
                .model_request_detail_eviction_count,
            physical_attempt_detail_eviction_count: profile
                .counters
                .physical_attempt_detail_eviction_count,
            model_request_count: profile.counters.model_request_count,
            model_retry_count: profile.counters.model_retry_count,
            tool_call_count: profile.counters.tool_call_count,
            approval_wait_count: profile.counters.approval_wait_count,
            permission_wait_count: profile.counters.permission_wait_count,
            user_input_wait_count: profile.counters.user_input_wait_count,
            mcp_elicitation_wait_count: profile.counters.mcp_elicitation_wait_count,
            wait_only_generation_count: profile.counters.wait_only_generation_count,
            internally_drained_wait_count: profile.counters.internally_drained_wait_count,
            no_progress_directive_count: profile.counters.no_progress_directive_count,
            proven_loop_activation_count: profile.counters.proven_loop_activation_count,
            progress_assessment_count: profile.counters.progress_assessment_count,
            batching_advice_count: profile.counters.batching_advice_count,
            wait_advice_count: profile.counters.wait_advice_count,
            tool_router_reuse_count: profile.counters.tool_router_reuse_count,
            tool_router_rebuild_count: profile.counters.tool_router_rebuild_count,
            projection_source_dependencies_reuse_count: profile
                .counters
                .projection_source_dependencies_reuse_count,
            projection_source_dependencies_fallback_count: profile
                .counters
                .projection_source_dependencies_fallback_count,
            tool_output_truncation_count: profile.counters.tool_output_truncation_count,
            tool_output_projected_token_count: profile.counters.tool_output_projected_token_count,
            tool_output_artifact_reread_count: profile.counters.tool_output_artifact_reread_count,
            tool_output_canonical_byte_count: profile.counters.tool_output_canonical_byte_count,
            tool_output_canonical_token_count: profile.counters.tool_output_canonical_token_count,
            tool_output_model_byte_count: profile.counters.tool_output_model_byte_count,
            tool_output_model_token_count: profile.counters.tool_output_model_token_count,
            tool_output_artifact_creation_count: profile
                .counters
                .tool_output_artifact_creation_count,
            tool_output_artifact_reuse_count: profile.counters.tool_output_artifact_reuse_count,
            tool_output_projection_truncation_count: profile
                .counters
                .tool_output_projection_truncation_count,
            tool_output_omitted_section_count: profile.counters.tool_output_omitted_section_count,
            tool_output_recovery_call_count: profile.counters.tool_output_recovery_call_count,
            tool_output_in_cell_recovery_call_count: profile
                .counters
                .tool_output_in_cell_recovery_call_count,
            tool_output_recovery_retruncation_count: profile
                .counters
                .tool_output_recovery_retruncation_count,
            attributable_recovery_generation_count: profile
                .counters
                .attributable_recovery_generation_count,
            truncation_induced_continuation_count: profile
                .counters
                .truncation_induced_continuation_count,
            invalid_transition_count: profile.counters.invalid_transition_count,
            clock_regression_count: profile.counters.clock_regression_count,
            saturation_count,
        };

        let (measurement_evidence, recovery_telemetry) =
            self.measurement_packet(profile, &model_requests, &counters);
        let mut timing = TurnTiming {
            stop_cause: None,
            activity_timeline: Some(self.activity_timeline.clone()),
            dependency_graph: None,
            final_answer: None,
            completion_assessment: None,
            credit_delta: self.credit_delta.clone(),
            measurement_evidence,
            recovery_telemetry,
            // A live checkpoint deliberately clones no performance inventory.
            // Do not publish its default capture as a measured empty inventory.
            performance_observations: prior_requests
                .is_none()
                .then(|| profile.measurements.performance.snapshot(&self.activity_timeline)),
            schema_version: profile.schema_version,
            profile_valid,
            classification_complete: profile.classification_complete,
            started_at_unix_ms: self.started_at_unix_ms,
            completed_at_unix_ms: self.completed_at_unix_ms,
            inclusive_duration_ns,
            inclusive_duration_ms,
            machine_duration_ns,
            machine_duration_ms,
            exclusive,
            unions,
            local,
            milestones,
            counters,
            model_requests,
            model_request_history_truncated: Some(profile.model_request_history_truncated),
            terminal_publication_duration_excluded: Some(true),
            tool_calls: profile.tool_calls.clone(),
            tool_call_details_artifact_id: None,
            tool_call_timing_overflow: profile.tool_call_timing_overflow,
            tool_closure: profile.tool_closure.clone(),
            observational_nonprogress_tokens,
            observational_nonprogress_latency,
            deterministic_continuation_receipts: profile
                .deterministic_continuation_receipts
                .clone(),
            deterministic_continuation_receipt_overflow: profile
                .deterministic_continuation_receipt_overflow,
            pre_first_model_output,
        };
        timing.dependency_graph = dependency::snapshot(&timing);
        timing
    }

}

impl ModelRequestTiming {
    pub(super) fn protocol_model_request(
        &self,
        saturation_count: &mut u32,
    ) -> TurnTimingModelRequest {
        let request = self;
        let request_token_categories =
            request.request_token_categories.as_ref().map(|categories| {
                let mut categories = categories.clone();
                let diagnostic_usage = request
                    .diagnostics_owner_attempt_id
                    .as_ref()
                    .and_then(|id| request.token_usage_by_attempt.get(id).map(|usage| &usage.receipt))
                    .or_else(|| {
                        (request.token_usage_by_attempt.is_empty()
                            && request.physical_attempt_ids.len() <= 1)
                            .then_some(request.token_usage.as_ref())
                            .flatten()
                    });
                if let Some(usage) = diagnostic_usage
                    && usage.coverage.as_ref().is_some_and(|coverage| {
                        !coverage.saturated && coverage.input_tokens == coverage.receipts
                    })
                {
                    categories.provider_input_tokens = Some(usage.input_tokens);
                    categories.provider_reconciliation_residual = Some(prompt_token_residual(
                        usage.input_tokens,
                        categories.logical_total,
                    ));
                }
                categories
            });
        TurnTimingModelRequest {
            logical_context_sha256: request.logical_context_sha256.clone(),
            stream_delivery_by_attempt: request.stream_delivery_by_attempt.clone(),
            response_queue_timing_by_attempt: request
                .response_queue_timing_by_attempt
                .clone(),
            setup_phase_ns: request
                .setup_phases
                .as_ref()
                .map_or_else(BTreeMap::new, |phases| {
                    phases.protocol_phases(saturation_count)
                }),
            request_sha256_by_attempt: request.request_sha256_by_attempt.clone(),
            request_section_sha256_by_attempt: request
                .request_section_sha256_by_attempt
                .clone(),
            response_id_by_attempt: request.response_id_by_attempt.clone(),
            generation_index: request.generation_index,
            generation_reason: request.generation_reason,
            generation_purpose: request.generation_purpose,
            disposition: request.disposition,
            relevant_state_fingerprint: request.relevant_state_fingerprint.clone(),
            sampling_request_id: request.sampling_request_id.clone(),
            physical_attempt_ids: request.physical_attempt_ids.clone(),
            progress_kinds: request.progress_kinds.clone(),
            next_structured_action_changed: Some(request.next_structured_action_changed),
            unchanged_relevant_state: request.unchanged_relevant_state,
            attempt_kind: request.attempt_kind,
            is_continuation: request.is_continuation,
            model_stream_wait_ns: public_ns(
                request.model_stream_wait_ns,
                saturation_count,
            ),
            decision_latency_ns: request
                .decision_latency_ns()
                .map(|value| public_ns(value, saturation_count)),
            tool_call_count: request.tool_call_count,
            model_emitted_tool_call_count: request.model_emitted_tool_call_count,
            executor_admitted_tool_call_count: request.executor_admitted_tool_call_count,
            executor_max_concurrent_tool_calls: request.executor_max_concurrent_tool_calls,
            tool_active_union_ns: public_ns(
                request.tool_active_union_ns,
                saturation_count,
            ),
            output_tokens: request.output_tokens,
            reasoning_output_tokens: request.reasoning_output_tokens,
            token_usage_by_attempt: request.token_usage_by_attempt.iter()
                .map(|(id, usage)| (id.clone(), usage.receipt.clone())).collect(),
            token_usage_physical_attempt_id: request.token_usage_physical_attempt_id.clone(),
            token_usage: request.token_usage.clone(),
            request_token_categories,
            request_diagnostics_status: request.request_diagnostics_status,
            fixed_prefix_reuse_eligible: request.fixed_prefix_reuse_eligible,
            prompt_cache_key_fingerprint: request.prompt_cache_key_fingerprint.clone(),
            dispatch_ms: request
                .dispatch_ns
                .map(|value| public_ms(value, saturation_count)),
            first_model_output_ms: request
                .first_model_output_ns
                .map(|value| public_ms(value, saturation_count)),
            first_actionable_output_ms: request
                .first_actionable_output_ns
                .map(|value| public_ms(value, saturation_count)),
            completed_ms: request
                .completed_ns
                .map(|value| public_ms(value, saturation_count)),
        }
    }
}

pub(super) fn public_ns(nanos: u128, saturation_count: &mut u32) -> u64 {
    match u64::try_from(nanos) {
        Ok(nanos) => nanos,
        Err(_) => {
            *saturation_count = saturation_count.saturating_add(1);
            u64::MAX
        }
    }
}

pub(super) fn public_ms(nanos: u128, saturation_count: &mut u32) -> u64 {
    public_ns(nanos / NANOS_PER_MILLISECOND, saturation_count)
}
