//! Emits the content-free trace record of a model attempt.

use super::MODEL_ATTEMPT_TRANSPORT;
use super::ModelAttemptTelemetry;
use super::normalized_model_attempt_label;
use super::normalized_model_attempt_model;
use super::super::emission::trace_event;
use super::super::session_telemetry::SessionTelemetry;

impl SessionTelemetry {
    pub(super) fn trace_projection(&self, record: &ModelAttemptTelemetry) -> Option<&str> {
        let model = normalized_model_attempt_model(&self.metadata.model);
        trace_event!(self, labels: (model, normalized_model_attempt_label(&self.metadata.slug)),
            event.name = if record.details_only { "codex.model_attempt_details" } else { "codex.model_attempt" },
            schema_version = 2_u32,
            clock_id = %record.clock_id,
            attempt_started_us = record.attempt_started_us,
            // Origin and relative offsets are each truncated to microseconds.
            clock_uncertainty_us = 2_u64,
            dispatch_boundary = "client_transport_submission",
            turn_id = record.turn_id.as_deref(),
            generation_index = record.generation_index,
            sampling_request_id = %record.sampling_request_id,
            attempt_id = %record.attempt_id,
            retry_index = record.retry_index,
            retry_reason = record.retry_reason.as_str(),
            outcome = record.outcome.as_str(),
            request_kind = record.request_kind.as_str(),
            transport = MODEL_ATTEMPT_TRANSPORT,
            diagnostics_available = record.diagnostics_available,
            connection_reused = record.connection_reused,
            baseline_generation = record.baseline_generation,
            provider_baseline = record.provider_baseline.as_str(),
            previous_response_id_present = record.previous_response_id_present,
            local_projection_policy_active = record.local_projection_policy_active,
            fresh_response_id_established = record.fresh_response_id_established,
            // Provider-supplied ID strings and detailed component attribution remain log-only.
            response_id_present = record.response_id.is_some(),
            wire_request_bytes = record.diagnostics_available.then_some(record.wire_request_bytes),
            logical_request_bytes = record.diagnostics_available.then_some(record.logical_request_bytes),
            input_token_count = record.input_tokens,
            cached_input_token_count = record.cached_input_tokens,
            output_token_count = record.output_tokens,
            reasoning_output_token_count = record.reasoning_output_tokens,
            total_token_count = record.total_tokens,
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
            completed_us = record.completed_us,
        );
        model
    }
}
