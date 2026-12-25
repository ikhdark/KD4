//! Owns the per-component stable context records.

use codex_conversation::stable_context::short_hash;
use codex_otel::ModelContextComponentTelemetry;

use crate::client_common::ResponseAttemptIdentity;
use super::ModelAttemptGuard;

impl ModelAttemptGuard {
    pub(super) fn log_context_components(
        &mut self,
        physical_identity: ResponseAttemptIdentity,
        fresh_response_id_established: bool,
    ) {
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
