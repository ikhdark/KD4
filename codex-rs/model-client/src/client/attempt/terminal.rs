//! Finalize physical attempts and correlate essential outcomes with deferred diagnostics.

use std::sync::Arc;

use codex_conversation::context::PromptContextMeasurement;
use codex_conversation::stable_context::short_hash;
use codex_otel::ModelAttemptOutcome;
use codex_otel::ModelAttemptProviderBaseline;
use codex_otel::ModelAttemptRequestKind;
use codex_otel::ModelAttemptRetryReason;
use codex_otel::ModelAttemptTelemetry;
use codex_otel::ModelContextComponentTelemetry;
use codex_otel::ModelPromptContextCategoryTelemetry;
use codex_otel::SessionTelemetry;
use codex_protocol::protocol::TokenUsage;
use codex_turn_timing::ModelAttemptGenerationMetadata;
use codex_turn_timing::TurnTimingState;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;
use tracing::warn;

use crate::client::request_measurements::MATCHED_TASK_CACHE_COVERAGE_BASELINE_BPS;
use crate::client::request_measurements::ModelRequestMeasurements;
use crate::client::request_measurements::SelectedInputRepresentation;
use crate::client::request_measurements::SelectedOutputTools;
use crate::client::request_measurements::cache_coverage_below_matched_task_baseline;
use crate::client::request_measurements::selected_tool_schema_breakdown;
use crate::client_common::ResponseAttemptIdentity;
use super::{ModelAttemptClock, ModelAttemptOffsets};

pub(in crate::client) struct ModelAttemptGuard {
    pub(super) turn_timing: Option<Arc<TurnTimingState>>,
    details_only: bool,
    session_telemetry: SessionTelemetry,
    turn_id: Option<String>,
    generation: Option<ModelAttemptGenerationMetadata>,
    sampling_request_id: String,
    attempt_id: String,
    retry_index: u32,
    retry_reason: ModelAttemptRetryReason,
    request_kind: ModelAttemptRequestKind,
    connection_reused: Option<bool>,
    measurements: ModelRequestMeasurements,
    clock: ModelAttemptClock,
    fresh_response_id_established: bool,
    emitted: bool,
    terminal_usage: Option<TokenUsage>,
    response_id: Option<String>,
    pub(super) provider_completed: bool,
    provider_success_recorded: bool,
}

impl ModelAttemptGuard {
    pub(in crate::client) fn diagnostics_only(mut self) -> Self {
        self.details_only = true;
        self
    }

    // These fields are the complete dimensions of one attempt telemetry event;
    // grouping them would only obscure their call-site correspondence.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::client) fn new(
        session_telemetry: SessionTelemetry,
        identity: ResponseAttemptIdentity,
        retry_index: u32,
        retry_reason: ModelAttemptRetryReason,
        request_kind: ModelAttemptRequestKind,
        connection_reused: Option<bool>,
        measurements: ModelRequestMeasurements,
        clock: ModelAttemptClock,
        turn_id: Option<String>,
        generation: Option<ModelAttemptGenerationMetadata>,
    ) -> Self {
        Self {
            turn_timing: None,
            details_only: false,
            session_telemetry,
            turn_id,
            generation,
            sampling_request_id: identity.sampling_request_id,
            attempt_id: identity.physical_attempt_id,
            retry_index,
            retry_reason,
            request_kind,
            connection_reused,
            measurements,
            clock,
            fresh_response_id_established: false,
            emitted: false,
            terminal_usage: None,
            response_id: None,
            provider_completed: false,
            provider_success_recorded: false,
        }
    }

    fn clock(&self) -> ModelAttemptClock {
        self.clock.clone()
    }

    fn response_identity(&self) -> crate::client_common::ResponseAttemptIdentity {
        crate::client_common::ResponseAttemptIdentity {
            sampling_request_id: self.sampling_request_id.clone(),
            physical_attempt_id: self.attempt_id.clone(),
        }
    }

    pub(super) fn mark_fresh_response_id_established(&mut self, response_id: &str) {
        self.fresh_response_id_established = !response_id.is_empty()
            && self.measurements.provider_baseline == ModelAttemptProviderBaseline::FreshFullReplay;
    }

    pub(super) fn observe_terminal_usage(&mut self, response_id: Option<&str>, usage: Option<&TokenUsage>) {
        if self.emitted {
            return;
        }
        self.response_id = response_id.map(str::to_owned);
        self.terminal_usage = usage.cloned();
        if let Some(timing) = self.turn_timing.as_ref() {
            let identity = self.response_identity();
            if let Some(usage) = usage {
                timing.record_model_attempt_token_usage(
                    &self.sampling_request_id,
                    &identity.physical_attempt_id,
                    usage,
                );
            }
            if let Some(response_id) = response_id {
                timing.record_model_response_id(&identity.physical_attempt_id, response_id);
            }
        }
    }

    fn record_terminal_outcome(
        &self,
        outcome: ModelAttemptOutcome,
        physical_identity: &ResponseAttemptIdentity,
    ) {
        if let Some(timing) = &self.turn_timing {
            let outcome = match outcome {
                ModelAttemptOutcome::Success => "success",
                ModelAttemptOutcome::Failed => "failed",
                ModelAttemptOutcome::Cancelled => "cancelled",
            };
            let progress = self.clock.offsets.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                .first_actionable_output_us.is_some();
            timing.record_model_attempt_outcome(
                &physical_identity.physical_attempt_id, outcome, progress, self.terminal_usage.as_ref(),
            );
        }
        if self.provider_completed && let Some(timing) = &self.turn_timing {
            timing.record_provider_terminal(
                &self.sampling_request_id,
                &physical_identity.physical_attempt_id,
            );
        }
    }

    pub(super) fn finish(
        &mut self,
        outcome: ModelAttemptOutcome,
        input_tokens: Option<i64>,
        cached_input_tokens: Option<i64>,
        selected_tools: &SelectedOutputTools,
    ) {
        if self.emitted {
            return;
        }
        self.emitted = true;
        // Consumer abandonment after provider completion is not a failed
        // sampling attempt. Keep the terminal outcome already published.
        let outcome = if self.provider_success_recorded {
            ModelAttemptOutcome::Success
        } else {
            outcome
        };
        self.clock.mark_completed();
        let physical_identity = self.response_identity();
        if !self.provider_success_recorded {
            self.record_terminal_outcome(outcome, &physical_identity);
        }
        let uncached_input_tokens = self
            .terminal_usage
            .as_ref()
            .and_then(TokenUsage::known_non_cached_input);
        if let Some(cache_coverage_bps) = cache_coverage_below_matched_task_baseline(
            self.measurements.matched_task_reuse_eligible() && uncached_input_tokens.is_some(),
            outcome,
            self.measurements
                .expected_reusable_input_tokens(input_tokens),
            cached_input_tokens,
        ) {
            warn!(target: "codex_core::client",
                sampling_request_id = %self.sampling_request_id,
                attempt_id = %physical_identity.physical_attempt_id,
                cache_coverage_bps,
                baseline_bps = MATCHED_TASK_CACHE_COVERAGE_BASELINE_BPS,
                input_tokens,
                cached_input_tokens,
                "matched-task prompt cache coverage fell below baseline"
            );
        }
        let local_prompt_context_categories = compact_prompt_context_categories(
            &self.measurements.prompt_context_categories,
            self.measurements.prompt_context_baseline_compared,
        );
        let tool_result_attribution = serde_json::to_string(&self.measurements.tool_result_attribution)
            .unwrap_or_else(|_| "[]".to_string());
        // The OTEL-only event is deliberately excluded from local SQLite logs.
        // Keep a compact, content-free completion record locally as well, so
        // cache investigations do not depend on offloaded timing snapshots.
        //
        // The per-category byte/token breakdown is included here rather than
        // only in the OTEL attempt event: without it, a local investigation can
        // see that the cached prefix moved but not which context category paid
        // for it. These measurements are counts and domain-separated hashes, so
        // the record stays content-free.
        let diagnostics_available = !self.measurements.prompt_context_categories.is_empty();
        tracing::info!(target: "codex_core::client",
            { event.name = if self.details_only { "codex.model_cache_details" } else { "codex.model_cache" },
            turn_id = self.turn_id.as_deref(),
            sampling_request_id = %self.sampling_request_id,
            physical_attempt_id = %physical_identity.physical_attempt_id,
            transport = "responses_websocket",
            outcome = ?outcome,
            input_representation = self.measurements.selected_representation.map(SelectedInputRepresentation::as_str),
            diagnostics_available,
            prompt_context_categories = %local_prompt_context_categories,
            prompt_token_accounting_basis = "full_logical_prompt",
            prompt_estimate_basis = "byte_div_4_image_budget_v1",
            tool_result_tokenizer_basis = "o200k_base_serialized_item_v1",
            tool_result_billing_basis = "unavailable",
            usage_basis = "provider_reported_request_totals",
            cached_input_basis = "provider_reported_request_subset_not_additive",
            tool_result_attribution = %tool_result_attribution,
            full_prompt_estimated_tokens = diagnostics_available.then_some(self.measurements.full_prompt_estimated_tokens),
            fixed_prefix_reuse_eligible = diagnostics_available.then_some(self.measurements.fixed_prefix_reuse_eligible),
            fixed_prefix_item_count = diagnostics_available.then_some(self.measurements.fixed_prefix_item_count),
            tool_schemas_bytes = diagnostics_available.then_some(self.measurements.tool_schemas_bytes),
            local_reused_bytes = diagnostics_available.then_some(self.measurements.local_reused_bytes),
            local_constructed_bytes = diagnostics_available.then_some(self.measurements.local_constructed_bytes),
            baseline_compared = diagnostics_available.then_some(self.measurements.prompt_context_baseline_compared),
            provider_baseline = ?self.measurements.provider_baseline,
            previous_response_id_present = self.measurements.previous_response_id_present,
            history_items_previous = self.measurements.history_divergence.map(|value| value.items_previous),
            history_prefix_items_reused = self.measurements.history_divergence.map(|value| value.prefix_items_reused),
            history_first_divergent_index = self.measurements.history_divergence.map(|value| value.first_divergent_index),
            changed_request_settings = ?self.measurements.changed_request_settings,
            input_tokens,
            cached_input_tokens,
            uncached_input_tokens,
            response_id = self.response_id.as_deref(),
            provider_completed = self.provider_completed,
            cache_write_input_tokens = self.terminal_usage.as_ref().and_then(TokenUsage::known_cache_write_input),
            output_tokens = self.terminal_usage.as_ref().and_then(TokenUsage::known_output),
            reasoning_output_tokens = self.terminal_usage.as_ref().and_then(TokenUsage::known_reasoning_output),
            total_tokens = self.terminal_usage.as_ref().and_then(TokenUsage::known_total) },
            "model cache diagnostics"
        );
        if !self.session_telemetry.model_attempt_telemetry_enabled() {
            return;
        }
        let offsets = self
            .clock
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let completed_us = offsets
            .completed_us
            .unwrap_or_else(|| self.clock.elapsed_us());
        let fresh_response_id_established =
            outcome == ModelAttemptOutcome::Success && self.fresh_response_id_established;
        let (request_construction_us, queue_us, transport_us) =
            model_attempt_phase_durations(&offsets);
        debug_assert!(attempt_offsets_are_nondecreasing(&offsets, completed_us));
        let connection_setup_us = offsets.connection_setup_us;
        let dispatch_ready_us = offsets.dispatch_ready_us;
        let stream_established_us = offsets.stream_established_us;
        let first_provider_event_us = offsets.first_provider_event_us;
        let first_model_output_us = offsets.first_model_output_us;
        let first_actionable_output_us = offsets.first_actionable_output_us;
        let first_visible_output_us = offsets.first_visible_output_us;
        let stream_delivery_json = offsets.stream_delivery_json.clone();
        drop(offsets);
        let producer_selected_context_tokens = self.measurements.producer_selected_context_tokens();
        let tool_schema_breakdown =
            selected_tool_schema_breakdown(&self.measurements.tool_schema_breakdown, selected_tools);
        let observed_selected_tool_schema_tokens = tool_schema_breakdown
            .iter()
            .filter(|schema| schema.selected_by_model)
            .fold(0_u64, |total, schema| {
                total.saturating_add(schema.approx_tokens)
            });
        let operational_relevance_proxy_tokens = producer_selected_context_tokens
            .saturating_add(observed_selected_tool_schema_tokens)
            .min(self.measurements.logical_prompt_tokens());
        self.session_telemetry
            .model_attempt_completed(&ModelAttemptTelemetry {
                details_only: self.details_only,
                diagnostics_available: !self.measurements.prompt_context_categories.is_empty(),
                clock_id: codex_protocol::timing::process_clock_domain_id().to_string(),
                attempt_started_us: self.clock.started_at_us,
                turn_id: self.turn_id.clone(),
                generation_index: self
                    .generation
                    .as_ref()
                    .map(|metadata| metadata.generation_index),
                generation_purpose: self
                    .generation
                    .as_ref()
                    .and_then(ModelAttemptGenerationMetadata::purpose_label)
                    .map(str::to_string),
                generation_disposition: self
                    .generation
                    .as_ref()
                    .map(ModelAttemptGenerationMetadata::disposition_label)
                    .map(str::to_string),
                relevant_state_fingerprint: self
                    .generation
                    .as_ref()
                    .and_then(|metadata| metadata.relevant_state_fingerprint.clone()),
                sampling_request_id: self.sampling_request_id.clone(),
                attempt_id: physical_identity.physical_attempt_id.clone(),
                retry_index: self.retry_index,
                retry_reason: self.retry_reason,
                outcome,
                request_kind: self.request_kind,
                connection_reused: self.connection_reused,
                baseline_generation: self.measurements.baseline_generation,
                provider_baseline: self.measurements.provider_baseline,
                previous_response_id_present: self.measurements.previous_response_id_present,
                local_projection_policy_active: self.measurements.local_projection_policy_active,
                fresh_response_id_established,
                input_tokens,
                cached_input_tokens,
                uncached_input_tokens,
                response_id: self.response_id.clone(),
                output_tokens: self
                    .terminal_usage
                    .as_ref()
                    .and_then(TokenUsage::known_output),
                reasoning_output_tokens: self
                    .terminal_usage
                    .as_ref()
                    .and_then(TokenUsage::known_reasoning_output),
                total_tokens: self
                    .terminal_usage
                    .as_ref()
                    .and_then(TokenUsage::known_total),
                tool_token_count: self.measurements.tool_token_count,
                wire_request_bytes: self.measurements.wire_request_bytes,
                logical_request_bytes: self.measurements.logical_request_bytes,
                base_instructions_bytes: self.measurements.base_instructions_bytes,
                tool_schemas_bytes: self.measurements.tool_schemas_bytes,
                conversation_history_bytes: self.measurements.conversation_history_bytes,
                current_input_bytes: self.measurements.current_input_bytes,
                repository_context_bytes: self.measurements.repository_context_bytes,
                skills_bytes: self.measurements.skills_bytes,
                other_injected_context_bytes: self.measurements.other_injected_context_bytes,
                envelope_overhead_bytes: self.measurements.envelope_overhead_bytes,
                reconciliation_residual_bytes: self.measurements.reconciliation_residual_bytes,
                prompt_context_categories: self
                    .measurements
                    .prompt_context_categories
                    .iter()
                    .map(|measurement| ModelPromptContextCategoryTelemetry {
                        category: measurement.category.to_string(),
                        serialized_bytes: measurement.serialized_bytes,
                        approx_tokens: measurement.estimated_tokens,
                        sha256: measurement.sha256.clone(),
                        unchanged_from_previous_request: measurement
                            .unchanged_from_previous_request,
                    })
                    .collect(),
                producer_selected_context_tokens,
                producer_selected_context_density_bps: self
                    .measurements
                    .density_bps(producer_selected_context_tokens),
                observed_selected_tool_schema_tokens,
                operational_relevance_proxy_tokens,
                operational_relevance_proxy_density_bps: self
                    .measurements
                    .density_bps(operational_relevance_proxy_tokens),
                tool_schema_breakdown,
                tool_result_attribution: self.measurements.tool_result_attribution.clone(),
                full_prompt_estimated_tokens: self.measurements.full_prompt_estimated_tokens,
                fixed_prefix_reuse_eligible: self.measurements.fixed_prefix_reuse_eligible,
                logical_context_tokens: self.measurements.logical_context_tokens,
                active_component_bytes: self.measurements.active_component_bytes,
                local_constructed_bytes: self.measurements.local_constructed_bytes,
                local_reused_bytes: self.measurements.local_reused_bytes,
                local_component_reuse_count: self.measurements.local_component_reuse_count,
                request_construction_us,
                queue_us,
                connection_setup_us,
                transport_us,
                dispatch_ready_us,
                stream_established_us,
                first_provider_event_us,
                first_model_output_us,
                first_actionable_output_us,
                first_visible_output_us,
                stream_delivery_json,
                completed_us,
            });
        if !self.session_telemetry.model_attempt_logging_enabled() {
            return;
        }
        for receipt in self.measurements.stable_context_manifest.filtering_receipts() {
            tracing::info!(target: "codex_core::client", { event.name = "codex.stable_context.filtering_receipt",
                sampling_request_id = %self.sampling_request_id, attempt_id = %physical_identity.physical_attempt_id,
                kind = receipt.kind.as_str(), semantic_id = %receipt.identity.semantic_id,
                disposition = receipt.disposition.as_str(), active = receipt.active },
                "sampling history filtering disposition (separate from assembled prompt)");
        }
        for component in self.measurements.stable_context_manifest.components() {
            self.session_telemetry
                .model_context_component(&ModelContextComponentTelemetry {
                    sampling_request_id: self.sampling_request_id.clone(),
                    attempt_id: physical_identity.physical_attempt_id.clone(),
                    retry_index: self.retry_index,
                    kind: component.kind.as_str().to_string(),
                    contract_version: component.identity.contract_version,
                    semantic_id: component.identity.semantic_id.clone(),
                    content_hash: short_hash(&component.identity.content_hash),
                    serialized_bytes: component.identity.serialized_bytes,
                    approx_tokens: component.identity.approx_tokens,
                    active: component.active,
                    disposition: component.disposition.as_str().to_string(),
                    local_reused: component.local_reused,
                    baseline_generation: self.measurements.baseline_generation,
                    provider_baseline: self.measurements.provider_baseline,
                    previous_response_id_present: self.measurements.previous_response_id_present,
                    local_projection_policy_active: self
                        .measurements
                        .local_projection_policy_active,
                    fresh_response_id_established,
                });
        }
    }
}

/// Renders the per-category breakdown for the local cache-diagnostics event.
///
/// Only categories that contributed bytes are listed, so an ordinary request
/// does not carry fourteen zeroed entries. `changed` reports the comparison
/// against the preceding request, which is what identifies the category that
/// invalidated a cached prefix; it is omitted when no baseline existed. Values
/// are counts and the category's domain-separated hash, never prompt text.
fn compact_prompt_context_categories(
    measurements: &[PromptContextMeasurement],
    baseline_compared: bool,
) -> String {
    let entries = measurements
        .iter()
        .filter(|measurement| measurement.serialized_bytes > 0)
        .map(|measurement| {
            serde_json::json!({
                "category": measurement.category,
                "bytes": measurement.serialized_bytes,
                "tokens": measurement.estimated_tokens,
                "sha256": measurement.sha256,
                // Absent rather than `true` on the first request of a session:
                // with no predecessor every category is trivially "changed",
                // which would otherwise read as cache churn.
                "changed": baseline_compared
                    .then_some(!measurement.unchanged_from_previous_request),
            })
        })
        .collect::<Vec<_>>();
    serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string())
}

fn model_attempt_phase_durations(offsets: &ModelAttemptOffsets) -> (u64, u64, Option<u64>) {
    let local_end = offsets
        .dispatch_ready_us
        .or(offsets.completed_us)
        .unwrap_or_default();
    let queue_us = offsets.queue_us.min(local_end);
    let request_construction_us = local_end
        .saturating_sub(queue_us)
        .saturating_sub(offsets.connection_setup_us);
    let transport_us = offsets
        .stream_established_us
        .zip(offsets.dispatch_ready_us)
        .map(|(established_us, dispatched_us)| {
            offsets
                .connection_setup_us
                .saturating_add(established_us.saturating_sub(dispatched_us))
        });
    (request_construction_us, queue_us, transport_us)
}

impl Drop for ModelAttemptGuard {
    fn drop(&mut self) {
        self.finish(ModelAttemptOutcome::Cancelled, None, None, &SelectedOutputTools::default());
    }
}

pub(in crate::client) struct ModelAttemptState {
    pub(super) essential: Box<ModelAttemptGuard>,
    turn_timing: Option<Arc<TurnTimingState>>,
    identity: ResponseAttemptIdentity,
    clock: ModelAttemptClock,
    task: AbortOnDropHandle<ModelAttemptGuard>,
    measurement_cancellation: CancellationToken,
}

impl Drop for ModelAttemptState {
    fn drop(&mut self) {
        self.measurement_cancellation.cancel();
        if !self.task.is_finished()
            && let Some(timing) = &self.turn_timing
        {
            timing.record_model_request_diagnostics_unavailable(
                &self.identity.sampling_request_id,
                &self.identity.physical_attempt_id,
            );
        }
    }
}

impl ModelAttemptState {
    pub(super) fn observe_response_queue<E>(
        &self,
        receiver: &mut codex_api::response_event_channel::ResponseEventReceiver<E>,
        stage: &'static str,
    ) {
        let guard = self.essential.as_ref();
        if let Some(timing) = guard.turn_timing.as_ref() {
            let timing = Arc::clone(timing);
            let identity = self.response_identity();
            receiver.observe_timing(move |observation| {
                timing.record_response_queue_timing(
                    &identity.sampling_request_id,
                    &identity.physical_attempt_id,
                    stage,
                    observation,
                );
            });
        }
    }

    // Only the post-dispatch diagnostic task may wait here, not transport,
    // stream relay or capture. The measurement worker releases the permit
    // before ordered comparison, which may itself need another measurement.
    // Each permit is one CPU-bound blocking job. The bound follows the machine
    // and leaves the two dispatch-serialization slots a core each, so a burst
    // of diagnostics queues here instead of time-slicing against the request
    // another agent is waiting to send. Every diagnostic still runs.
    pub(in crate::client) async fn acquire_diagnostic_permit() -> Arc<tokio::sync::OwnedSemaphorePermit> {
        const MAX_DIAGNOSTIC_JOBS: usize = 32;
        const DISPATCH_SERIALIZATION_SLOTS: usize = 2;
        static DIAGNOSTICS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
            std::sync::LazyLock::new(|| {
                // Unknown parallelism keeps the fixed bound.
                let jobs = std::thread::available_parallelism().map_or(
                    MAX_DIAGNOSTIC_JOBS,
                    |cores| {
                        cores
                            .get()
                            .saturating_sub(DISPATCH_SERIALIZATION_SLOTS)
                            .clamp(1, MAX_DIAGNOSTIC_JOBS)
                    },
                );
                Arc::new(tokio::sync::Semaphore::new(jobs))
            });
        Arc::new(
            Arc::clone(&DIAGNOSTICS)
                .acquire_owned()
                .await
                .unwrap_or_else(|_| unreachable!("model request diagnostics semaphore is never closed")),
        )
    }

    pub(in crate::client) fn pending(
        mut essential: ModelAttemptGuard,
        task: tokio::task::JoinHandle<ModelAttemptGuard>,
        measurement_cancellation: CancellationToken,
        turn_timing: Option<Arc<TurnTimingState>>,
    ) -> Self {
        essential.turn_timing = turn_timing.clone();
        Self {
            identity: essential.response_identity(),
            clock: essential.clock(),
            essential: Box::new(essential),
            turn_timing,
            task: AbortOnDropHandle::new(task),
            measurement_cancellation,
        }
    }

    pub(in crate::client) fn response_identity(&self) -> ResponseAttemptIdentity {
        self.identity.clone()
    }

    pub(super) fn clock(&self) -> ModelAttemptClock {
        self.clock.clone()
    }

    async fn resolve(mut self) -> Option<ModelAttemptGuard> {
        match (&mut self.task).await {
            Ok(mut attempt) => {
                attempt.details_only = true;
                attempt.provider_completed = self.essential.provider_completed;
                attempt.provider_success_recorded = self.essential.provider_success_recorded;
                Some(attempt)
            }
            Err(err) => {
                warn!(target: "codex_core::client", error = %err, "model attempt diagnostics task failed after dispatch");
                if let Some(timing) = self.turn_timing.as_ref() {
                    timing.record_model_request_diagnostics_unavailable(
                        &self.identity.sampling_request_id,
                        &self.identity.physical_attempt_id,
                    );
                }
                None
            }
        }
    }

    pub(super) fn record_success_before_relay(&mut self, response_id: &str, usage: Option<&TokenUsage>) {
        let guard = self.essential.as_mut();
        guard.provider_completed = true;
        guard.observe_terminal_usage(Some(response_id), usage);
        guard.record_terminal_outcome(ModelAttemptOutcome::Success, &guard.response_identity());
        guard.provider_success_recorded = true;
    }

    pub(super) fn finish_essential(
        &mut self,
        outcome: ModelAttemptOutcome,
        response_id: Option<&str>,
        usage: Option<&TokenUsage>,
        selected_tools: &SelectedOutputTools,
    ) {
        let guard = self.essential.as_mut();
        if !guard.provider_success_recorded {
            guard.observe_terminal_usage(response_id, usage);
        }
        guard.finish(
            outcome,
            usage.and_then(TokenUsage::known_input),
            usage.and_then(TokenUsage::known_cached_input),
            selected_tools,
        );
    }
}

pub(super) async fn resolve_model_attempt(
    attempt: &mut Option<ModelAttemptState>,
) -> Option<ModelAttemptGuard> {
    attempt.take()?.resolve().await
}

pub(in crate::client) fn finish_failed_model_attempt(
    attempt: &mut Option<ModelAttemptState>,
    selected_tools: SelectedOutputTools,
) {
    finish_failed_model_attempt_with_usage(attempt, selected_tools, None, None);
}

pub(super) fn finish_failed_model_attempt_with_usage(
    attempt: &mut Option<ModelAttemptState>,
    selected_tools: SelectedOutputTools,
    response_id: Option<String>,
    usage: Option<TokenUsage>,
) {
    finish_model_attempt_with_usage(
        attempt,
        selected_tools,
        response_id,
        usage,
        ModelAttemptOutcome::Failed,
    );
}

pub(super) fn finish_model_attempt_with_usage(
    attempt: &mut Option<ModelAttemptState>,
    selected_tools: SelectedOutputTools,
    response_id: Option<String>,
    usage: Option<TokenUsage>,
    outcome: ModelAttemptOutcome,
) {
    if let Some(mut attempt) = attempt.take() {
        attempt.clock().mark_completed();
        attempt.finish_essential(
            outcome,
            response_id.as_deref(),
            usage.as_ref(),
            &selected_tools,
        );
        // Diagnostics own their lifetime, but never delay transport recovery.
        tokio::spawn(
            async move {
                if let Some(mut attempt) = attempt.resolve().await {
                    attempt.observe_terminal_usage(response_id.as_deref(), usage.as_ref());
                    attempt.finish(
                        outcome,
                        usage.as_ref().and_then(TokenUsage::known_input),
                        usage.as_ref().and_then(TokenUsage::known_cached_input),
                        &selected_tools,
                    );
                }
            }
            .in_current_span(),
        );
    }
}

fn attempt_offsets_are_nondecreasing(offsets: &ModelAttemptOffsets, completed_us: u64) -> bool {
    let mut previous = 0;
    for offset in [
        offsets.dispatch_ready_us,
        offsets.stream_established_us,
        offsets.first_provider_event_us,
        offsets.first_model_output_us,
        offsets.first_visible_output_us,
        Some(completed_us),
    ]
    .into_iter()
    .flatten()
    {
        if offset < previous {
            return false;
        }
        previous = offset;
    }
    offsets.first_actionable_output_us.is_none_or(|offset| {
        offsets
            .dispatch_ready_us
            .is_none_or(|dispatch| offset >= dispatch)
            && offset <= completed_us
    })
}
