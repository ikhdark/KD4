//! Schedule diagnostics for the selected representation after the transport handoff.

use std::sync::Arc;

use bytes::Bytes;
use codex_api::ResponsesApiRequest;
use codex_conversation::stable_context::StableContextManifest;
use codex_protocol::models::ResponseItem;
use codex_turn_timing::TurnTimingState;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::warn;

use crate::client_common::Prompt;
use crate::client_common::ResponseAttemptIdentity;
use super::encoding::{
    ensure_measurement_not_cancelled, parse_measurement_fields, parse_measurement_items,
};
use super::logical_input::LogicalInputMeasurementTicket;
use super::{ModelRequestMeasurements, request_setting_digests};

#[derive(Debug)]
pub(in crate::client) struct PostDispatchRequestMeasurements {
    pub(in crate::client) measurements: ModelRequestMeasurements,
    pub(in crate::client) stable_context_manifest: StableContextManifest,
}

/// Which of the four prepared input representations a request dispatched.
///
/// The other three are prepared and discarded, so only this one's aggregate
/// budget drops may be attributed to the request.
#[derive(Clone, Copy, Debug, Default)]
pub(in crate::client) struct SelectedInputRepresentation {
    pub(in crate::client) stable_context_fallback: bool,
    pub(in crate::client) tool_history_fallback: bool,
}

impl SelectedInputRepresentation {
    pub(in crate::client) fn source_input(self, prompt: &Prompt) -> Arc<[ResponseItem]> {
        Arc::clone(match (self.stable_context_fallback, self.tool_history_fallback) {
            (false, false) => &prompt.input,
            (true, false) => &prompt.stable_context_fallback_input,
            (false, true) => &prompt.tool_history_fallback_input,
            (true, true) => &prompt.stable_context_tool_history_fallback_input,
        })
    }

    pub(in crate::client) fn as_str(self) -> &'static str {
        match (self.stable_context_fallback, self.tool_history_fallback) {
            (false, false) => "projected",
            (true, false) => "stable_context_fallback",
            (false, true) => "tool_history_fallback",
            (true, true) => "stable_context_tool_history_fallback",
        }
    }

    /// A fallback build replaced the logical input, so provenance has to be
    /// recomputed from the items that were actually sent.
    pub(super) fn is_reprojected(self) -> bool {
        self.stable_context_fallback || self.tool_history_fallback
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::client) fn measure_responses_request_after_dispatch(
    request: ResponsesApiRequest,
    prompt: Prompt,
    selected_representation: SelectedInputRepresentation,
    cancellation: CancellationToken,
    logical_request_bytes: Option<u64>,
    encoded_request: Option<Bytes>,
    payload_timing: Option<(Arc<TurnTimingState>, ResponseAttemptIdentity)>,
    logical_context_hash: Option<(crate::client::logical_context_hash::LogicalContextHashMeasurement, ResponseAttemptIdentity)>,
    logical_input_measurements: LogicalInputMeasurementTicket,
    diagnostic_permit: Arc<tokio::sync::OwnedSemaphorePermit>,
) -> tokio::task::JoinHandle<PostDispatchRequestMeasurements> {
    let input_reprojected = selected_representation.is_reprojected();
    tokio::spawn(async move {
        let fallback_stable_context_manifest = if input_reprojected {
            StableContextManifest::default()
        } else {
            prompt.stable_context_manifest.clone()
        };
        let blocking_cancellation = cancellation.clone();
        let span = tracing::Span::current();
        let result = tokio::task::spawn_blocking(move || {
            let _permit = diagnostic_permit;
            let _span = span.enter();
            // This runs under the request's diagnostic permit, after stream
            // open, and never holds the sampling admission or recovery path.
            if let (Some((hash, identity)), Some((timing, _))) =
                (logical_context_hash, payload_timing.as_ref())
            {
                hash.measure_and_publish(&request, &blocking_cancellation, timing, &identity);
            }
            let encoded_fields = encoded_request.as_deref()
                .and_then(|bytes| parse_measurement_fields(bytes, Some(&blocking_cancellation)).ok());
            let input_items = encoded_fields.as_ref()
                .and_then(|fields| fields.get("input"))
                .and_then(|raw| parse_measurement_items(
                    raw, Some(&blocking_cancellation),
                ).ok());
            if !blocking_cancellation.is_cancelled()
                && let Some((timing, identity)) = payload_timing.as_ref()
                && let Some(fields) = encoded_fields.as_ref()
            {
                timing.record_model_request_section_slices(
                    &identity.sampling_request_id,
                    &identity.physical_attempt_id,
                    fields,
                    input_items.as_deref(),
                    &|| blocking_cancellation.is_cancelled(),
                );
            }
            // A previous response ID denotes a WS suffix, not the full logical
            // input. Its envelope settings are still useful and need no reparse.
            let full_encoded_fields = encoded_fields.as_ref().filter(|fields| {
                fields.get("previous_response_id").is_none_or(|value| *value == b"null")
            });
            let mut measured_full_encoded_input = false;
            let measurements = (|| {
                ensure_measurement_not_cancelled(Some(&blocking_cancellation))?;
                let provenance = if input_reprojected {
                    prompt
                        .prompt_provenance
                        .for_reprojected_items(&prompt.input, &request.input.iter().collect::<Vec<_>>())
                } else if let Some(positions) = request.input.logical_positions() {
                    // The Responses Lite envelope can carry hoisted history items.
                    prompt
                        .prompt_provenance
                        .for_sent_order(&request.input.iter().collect::<Vec<_>>(), &positions)
                } else {
                    prompt.prompt_provenance.clone()
                };
                let wire_request_bytes = encoded_request.as_ref().map_or(0, |encoded| {
                    u64::try_from(encoded.len()).unwrap_or(u64::MAX)
                });
                let mut measurements = match (full_encoded_fields, input_items.as_deref()) {
                    (Some(fields), Some(items)) => {
                        ModelRequestMeasurements::for_responses_request_from_encoded_cancellable(
                            &request,
                            &provenance,
                            &prompt.base_instructions,
                            Some(&blocking_cancellation),
                            fields,
                            items,
                            logical_request_bytes.unwrap_or(wire_request_bytes),
                        )
                        .inspect(|_| {
                            measured_full_encoded_input = true;
                        })
                        .or_else(|err| {
                            // An interruption is not an encoded input mismatch.
                            if err.io_error_kind() == Some(std::io::ErrorKind::Interrupted) {
                                return Err(err);
                            }
                            ModelRequestMeasurements::for_responses_request_cancellable(
                                &request,
                                &provenance,
                                &prompt.base_instructions,
                                Some(&blocking_cancellation),
                                logical_request_bytes,
                                &logical_input_measurements,
                            )
                        })?
                    }
                    _ => ModelRequestMeasurements::for_responses_request_cancellable(
                        &request,
                        &provenance,
                        &prompt.base_instructions,
                        Some(&blocking_cancellation),
                        logical_request_bytes,
                        &logical_input_measurements,
                    )?,
                };
                measurements.wire_request_bytes = wire_request_bytes;
                // Incremental transport bodies still carry their settings.
                measurements.request_setting_digests = encoded_fields
                    .as_ref()
                    .map(|fields| request_setting_digests(fields, &blocking_cancellation))
                    .transpose()?;
                ensure_measurement_not_cancelled(Some(&blocking_cancellation))?;
                Ok::<_, serde_json::Error>(measurements)
            })();
            if !blocking_cancellation.is_cancelled()
                && let (Ok(measured), Some((timing, identity))) =
                    (&measurements, payload_timing.as_ref())
            {
                // Persist only the missing request/representation links. Reuse
                // the existing per-inclusion hashes; do not serialize, hash or
                // tokenize the old tool results a second time.
                let outputs = measured.tool_result_attribution.iter().take(1024).map(|output| {
                    serde_json::json!({"call_id_sha256":output.call_id_sha256,
                        "representation_sha256":output.representation_sha256,
                        "serialized_bytes":output.serialized_bytes})
                }).collect();
                timing.record_model_output_exposures(&identity.sampling_request_id,
                    &identity.physical_attempt_id, outputs, measured.tool_result_attribution.len() <= 1024);
            }
            let stable_context_manifest = if input_reprojected {
                StableContextManifest::default()
            } else if measurements.is_ok() && !blocking_cancellation.is_cancelled() {
                // The shared deferred manifest accepts only the original
                // full prompt input. Reuse the borrowed array where exact.
                let serialized_input = full_encoded_fields
                    .filter(|_| {
                        measured_full_encoded_input
                            && request.input.iter().eq(prompt.input.iter())
                    })
                    .and_then(|fields| fields.get("input"));
                match serialized_input {
                    Some(encoded) => prompt.measured_stable_context_manifest_from_serialized_input(
                        encoded,
                    ),
                    None => prompt.measured_stable_context_manifest(),
                }
            } else {
                prompt.stable_context_manifest
            };
            (measurements, stable_context_manifest)
        })
        .await;
        let mut result = match result {
            Ok((Ok(measurements), stable_context_manifest)) => PostDispatchRequestMeasurements {
                measurements,
                stable_context_manifest,
            },
            Ok((Err(err), stable_context_manifest)) => {
                warn!(target: "codex_core::client", error = %err, "model request diagnostics were unavailable after dispatch");
                PostDispatchRequestMeasurements {
                    measurements: ModelRequestMeasurements::default(),
                    stable_context_manifest,
                }
            }
            Err(err) => {
                warn!(target: "codex_core::client", error = %err, "model request diagnostics task failed after dispatch");
                PostDispatchRequestMeasurements {
                    measurements: ModelRequestMeasurements::default(),
                    stable_context_manifest: fallback_stable_context_manifest,
                }
            }
        };
        result.measurements.selected_representation = Some(selected_representation);
        result
    }.in_current_span())
}
