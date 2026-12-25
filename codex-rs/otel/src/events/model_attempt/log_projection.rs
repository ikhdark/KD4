//! Emits the detailed log record of a model attempt.

use codex_protocol::timing::prompt_token_residual;

use super::MODEL_ATTEMPT_TRANSPORT;
use super::ModelAttemptTelemetry;
use super::normalized_model_attempt_label;
use super::super::session_telemetry::SessionTelemetry;

impl SessionTelemetry {
    pub(super) fn log_projection(&self, record: &ModelAttemptTelemetry, model: Option<&str>) {
        let prompt_context_categories = super::super::model_attempt_detail::serialize(
            record,
            "prompt_context_categories",
            &record.prompt_context_categories,
        );
        let tool_schema_breakdown = super::super::model_attempt_detail::serialize(
            record,
            "tool_schema_breakdown",
            &record.tool_schema_breakdown,
        );
        let tool_result_attribution = super::super::model_attempt_detail::serialize(
            record,
            "tool_result_attribution",
            &record.tool_result_attribution,
        );
        let available = record.diagnostics_available;
        let prompt_category_estimated_tokens = record
            .prompt_context_categories
            .iter()
            .fold(0_u64, |total, category| {
                total.saturating_add(category.approx_tokens)
            });
        let local_prompt_reconciliation_residual = prompt_token_residual(
            record.full_prompt_estimated_tokens,
            prompt_category_estimated_tokens,
        );
        let provider_prompt_reconciliation_residual = record.input_tokens.map(|input_tokens| {
            prompt_token_residual(input_tokens, prompt_category_estimated_tokens)
        });
        let provider = self
            .metadata
            .service_name
            .as_deref()
            .and_then(normalized_model_attempt_label);
        tracing::event!(
                target: crate::targets::OTEL_LOG_ONLY_TARGET,
                tracing::Level::INFO,
                event.name = if record.details_only { "codex.model_attempt_details" } else { "codex.model_attempt" },
                schema_version = 2_u32,
                diagnostics_available = record.diagnostics_available,
                clock_id = %record.clock_id,
                attempt_started_us = record.attempt_started_us,
                clock_uncertainty_us = 2_u64,
                dispatch_boundary = "client_transport_submission",
                turn_id = record.turn_id.as_deref(),
                generation_index = record.generation_index,
                generation_purpose = record.generation_purpose.as_deref(),
                generation_disposition = record.generation_disposition.as_deref(),
                relevant_state_fingerprint = record.relevant_state_fingerprint.as_deref(),
                sampling_request_id = %record.sampling_request_id,
                attempt_id = %record.attempt_id,
                retry_index = record.retry_index,
                retry_reason = record.retry_reason.as_str(),
                outcome = record.outcome.as_str(),
                request_kind = record.request_kind.as_str(),
                transport = MODEL_ATTEMPT_TRANSPORT,
                connection_reused = record.connection_reused,
                baseline_generation = record.baseline_generation,
                provider_baseline = record.provider_baseline.as_str(),
                previous_response_id_present = record.previous_response_id_present,
                local_projection_policy_active = record.local_projection_policy_active,
                fresh_response_id_established = record.fresh_response_id_established,
                provider = provider,
                model = model,
                input_token_count = record.input_tokens,
                cached_input_token_count = record.cached_input_tokens,
                uncached_input_token_count = record.uncached_input_tokens,
                response_id = record.response_id.as_deref(),
                output_token_count = record.output_tokens,
                reasoning_output_token_count = record.reasoning_output_tokens,
                total_token_count = record.total_tokens,
                tool_token_count = available.then_some(record.tool_token_count),
                wire_request_bytes = available.then_some(record.wire_request_bytes),
                logical_request_bytes = available.then_some(record.logical_request_bytes),
                base_instructions_bytes = available.then_some(record.base_instructions_bytes),
                tool_schemas_bytes = available.then_some(record.tool_schemas_bytes),
                conversation_history_bytes = available.then_some(record.conversation_history_bytes),
                current_input_bytes = available.then_some(record.current_input_bytes),
                repository_context_bytes = available.then_some(record.repository_context_bytes),
                other_injected_context_bytes = available.then_some(record.other_injected_context_bytes),
                envelope_overhead_bytes = available.then_some(record.envelope_overhead_bytes),
                reconciliation_residual_bytes = available.then_some(record.reconciliation_residual_bytes),
                prompt_token_accounting_basis = "full_logical_prompt",
                prompt_estimate_basis = "byte_div_4_image_budget_v1",
                tool_result_tokenizer_basis = "o200k_base_serialized_item_v1",
                tool_result_billing_basis = "unavailable",
                usage_basis = "provider_reported_request_totals",
                cached_input_basis = "provider_reported_request_subset_not_additive",
                tool_result_attribution = tool_result_attribution.inline.as_deref(),
                tool_result_attribution_chunks = tool_result_attribution.chunks,
                tool_result_attribution_items = tool_result_attribution.items,
                prompt_context_categories = prompt_context_categories.inline.as_deref(),
                prompt_context_categories_chunks = prompt_context_categories.chunks,
                prompt_context_categories_items = prompt_context_categories.items,
                prompt_category_estimated_tokens = available.then_some(prompt_category_estimated_tokens),
                relevance_proxy_basis = "producer_selected_context_plus_observed_tool_calls",
                producer_selected_context_tokens = available.then_some(record.producer_selected_context_tokens),
                producer_selected_context_density_bps = available.then_some(record.producer_selected_context_density_bps),
                observed_selected_tool_schema_tokens = available.then_some(record.observed_selected_tool_schema_tokens),
                operational_relevance_proxy_tokens = available.then_some(record.operational_relevance_proxy_tokens),
                operational_relevance_proxy_density_bps = available.then_some(record.operational_relevance_proxy_density_bps),
                tool_schema_breakdown = tool_schema_breakdown.inline.as_deref(),
                tool_schema_breakdown_chunks = tool_schema_breakdown.chunks,
                tool_schema_breakdown_items = tool_schema_breakdown.items,
                full_prompt_estimated_tokens = available.then_some(record.full_prompt_estimated_tokens),
                local_prompt_reconciliation_residual = available.then_some(local_prompt_reconciliation_residual),
                provider_prompt_reconciliation_residual = available.then_some(provider_prompt_reconciliation_residual).flatten(),
                fixed_prefix_reuse_eligible = available.then_some(record.fixed_prefix_reuse_eligible),
                logical_context_tokens = available.then_some(record.logical_context_tokens),
                active_component_bytes = available.then_some(record.active_component_bytes),
                local_constructed_bytes = available.then_some(record.local_constructed_bytes),
                local_reused_bytes = available.then_some(record.local_reused_bytes),
                local_component_reuse_count = available.then_some(record.local_component_reuse_count),
                request_construction_us = record.request_construction_us,
                queue_us = record.queue_us,
                connection_setup_us = record.connection_setup_us,
                transport_us = record.transport_us,
                dispatch_ready_us = record.dispatch_ready_us,
                stream_established_us = record.stream_established_us,
                first_provider_event_us = record.first_provider_event_us,
                first_model_output_us = record.first_model_output_us,
                first_actionable_output_us = record.first_actionable_output_us,
                first_visible_output_us = record.first_visible_output_us,
                stream_delivery_json = record.stream_delivery_json.as_deref(),
                completed_us = record.completed_us,
        );
    }
}
