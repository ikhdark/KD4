//! Per-stream delta delivery and token timing, including partial delivery on drop.

use std::sync::Arc;

use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_turn_timing::TurnTimingState;

use crate::client_common::ResponseAttemptIdentity;
use crate::client_common::ResponseEvent;
use super::{ModelAttemptClock, ModelTokenReceipts, ProviderObservations, RequestServiceTierStatus, TokenReceiptBasis};
use codex_api::ReasoningInputStatus;

const MODEL_STREAM_GAP_BOUNDS_US: [u64; 13] = [
    0, 1_000, 5_000, 10_000, 25_000, 50_000, 100_000,
    250_000, 500_000, 1_000_000, 2_000_000, 5_000_000, 10_000_000,
];

/// Nonempty output-text deltas only, timed at the mapper rather than at UI publication.
#[derive(serde::Serialize)]
struct ModelTextDeltaDelivery {
    first_us: u64,
    last_us: u64,
    count: u64,
    utf8_bytes: u64,
    first_utf8_bytes: u64,
}

/// Constant-space mapper observations: deltas are chunks, never provider tokens.
/// No per-delta mutex, allocation, logging or extra task is introduced.
#[derive(Default, serde::Serialize)]
pub(super) struct ModelStreamDelivery {
    version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_reasoning_effort: Option<ReasoningEffortConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_dialect: Option<&'static str>,
    /// Selection at the transport entry, before projecting it onto the request body.
    /// Null means no selection; omission means the selection was not recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    selected_service_tier: Option<Option<String>>,
    /// Bounded label from the final payload at send entry, not the selection.
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_service_tier: Option<String>,
    /// Absent means send entry was not observed (or the producer predates this receipt).
    #[serde(skip_serializing_if = "Option::is_none")]
    request_service_tier_status: Option<RequestServiceTierStatus>,
    /// Routing came from the WebSocket handshake; absence means no hint was sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    routing_hint_carrier: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    routing_hint: Option<String>,
    /// Null means the projected request carried no comparison; omission means the
    /// projection was not recorded (including captures from older producers).
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_comparison_response_id: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_receipts: Option<ModelTokenReceipts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_observations: Option<ProviderObservations>,
    /// Absent when the response never went quiet long enough to probe the connection.
    #[serde(skip_serializing_if = "Option::is_none")]
    response_silence: Option<codex_api::ResponseSilence>,
    physical_attempt_id: String,
    clock_id: &'static str,
    dispatch_ready_us: Option<u64>,
    completed_us: u64,
    connection_setup_us: u64,
    stream_established_us: Option<u64>,
    websocket_send_duration_us: Option<u64>,
    websocket_first_message_us: Option<u64>,
    first_provider_event_us: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_actionable_output_us: Option<u64>,
    first_output_chunk_us: Option<u64>,
    last_output_chunk_us: Option<u64>,
    output_chunk_count: u64,
    payload_measurement_version: u32,
    output_chunk_utf8_bytes: u64,
    first_output_chunk_utf8_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text_deltas: Option<ModelTextDeltaDelivery>,
    gap_histogram_version: u32,
    gap_histogram_upper_bounds_us: [u64; 13],
    gap_histogram_counts: [u64; 14],
    max_inter_chunk_gap_us: Option<u64>,
    inter_chunk_stall_count: u64,
    inter_chunk_stall_us: u64,
    stall_threshold_us: u64,
    complete: bool,
    pub(super) downstream_backpressured: bool,
    saturated: bool,
}

impl ModelStreamDelivery {
    fn bounded_json(&mut self) -> String {
        let json = self.trim_transformations();
        if json.len() <= TurnTimingState::MAX_MODEL_STREAM_DELIVERY_BYTES {
            return json;
        }
        // Optional provider detail must not suppress the core timing receipt.
        self.provider_observations = None;
        self.complete = false;
        serde_json::to_string(self).unwrap_or_default()
    }

    fn trim_transformations(&mut self) -> String {
        let json = serde_json::to_string(self).unwrap_or_default();
        let limit = TurnTimingState::MAX_MODEL_STREAM_DELIVERY_BYTES;
        if json.len() <= limit {
            return json;
        }
        let Some(transformations) = self
            .provider_observations
            .as_mut()
            .and_then(|observations| observations.reasoning_input.as_mut())
            .and_then(|input| input.get_mut("transformations"))
            .and_then(serde_json::Value::as_object_mut)
        else {
            return json;
        };

        // Keep the attempt timing and other receipts. Trim only the suffix of
        // the optional transformations, accounting for the delimiter and the
        // change from "reported" to "truncated" in the compact wire encoding.
        let status = transformations.get("status").and_then(serde_json::Value::as_str)
            .and_then(ReasoningInputStatus::from_wire);
        let truncated = ReasoningInputStatus::Truncated.as_str();
        let mut excess = json.len() - limit + match status {
            Some(ReasoningInputStatus::Reported) => {
                truncated.len().saturating_sub(ReasoningInputStatus::Reported.as_str().len())
            }
            _ => 0,
        };
        let Some(items) = transformations.get_mut("items").and_then(serde_json::Value::as_array_mut)
        else {
            return json;
        };
        if items.is_empty() {
            return json;
        }
        let mut keep = items.len();
        for (index, item) in items.iter().enumerate().rev() {
            let Ok(encoded) = serde_json::to_string(item) else {
                return json;
            };
            excess = excess.saturating_sub(encoded.len() + usize::from(index > 0));
            keep = index;
            if excess == 0 {
                break;
            }
        }
        items.truncate(keep);
        if let Some(status) = transformations.get_mut("status") {
            *status = serde_json::Value::String(truncated.into());
        }
        serde_json::to_string(self).unwrap_or(json)
    }
}

pub(in crate::client) struct ModelStreamDeliveryObserver {
    identity: Option<ResponseAttemptIdentity>,
    clock: Option<ModelAttemptClock>,
    turn_timing: Option<Arc<TurnTimingState>>,
    pub(super) summary: ModelStreamDelivery,
    pub(in crate::client) awaiting_stream: bool,
    published: bool,
}

impl ModelStreamDeliveryObserver {
    pub(in crate::client) fn new(
        identity: Option<ResponseAttemptIdentity>,
        clock: Option<ModelAttemptClock>,
        turn_timing: Option<Arc<TurnTimingState>>,
    ) -> Self {
        Self {
            identity,
            clock,
            turn_timing,
            summary: ModelStreamDelivery {
                version: 1,
                clock_id: codex_protocol::timing::process_clock_domain_id(),
                stall_threshold_us: 1_000_000,
                payload_measurement_version: 1,
                gap_histogram_version: 1,
                gap_histogram_upper_bounds_us: MODEL_STREAM_GAP_BOUNDS_US,
                ..Default::default()
            },
            awaiting_stream: false,
            published: false,
        }
    }

    pub(super) fn observe(&mut self, event: &ResponseEvent) {
        let delta = match event {
            ResponseEvent::OutputTextDelta(delta)
            | ResponseEvent::ReasoningSummaryDelta { delta, .. }
            | ResponseEvent::ReasoningContentDelta { delta, .. }
            | ResponseEvent::ToolCallInputDelta { delta, .. } => delta,
            // Done/items can repeat previously delivered content. Do not count
            // them as another generated chunk or invent a token count.
            _ => return,
        };
        let Some(clock) = self.clock.as_ref().filter(|_| !delta.is_empty()) else {
            return;
        };
        let now_us = clock.elapsed_us();
        let payload_bytes = u64::try_from(delta.len()).unwrap_or(u64::MAX);
        let summary = &mut self.summary;
        if matches!(event, ResponseEvent::OutputTextDelta(_)) {
            let text = summary.text_deltas.get_or_insert(ModelTextDeltaDelivery {
                first_us: now_us,
                last_us: now_us,
                count: 0,
                utf8_bytes: 0,
                first_utf8_bytes: payload_bytes,
            });
            text.last_us = now_us;
            text.count = text.count.saturating_add(1);
            text.utf8_bytes = text.utf8_bytes.saturating_add(payload_bytes);
            // The mixed-stream counters below include these deltas, so their
            // saturation flag also covers the text-only counters.
        }
        if let Some(previous) = summary.last_output_chunk_us {
            let gap = now_us.saturating_sub(previous);
            let bucket = MODEL_STREAM_GAP_BOUNDS_US.partition_point(|bound| gap > *bound);
            summary.gap_histogram_counts[bucket] = summary.gap_histogram_counts[bucket].saturating_add(1);
            summary.saturated |= summary.gap_histogram_counts[bucket] == u64::MAX;
            summary.max_inter_chunk_gap_us =
                Some(summary.max_inter_chunk_gap_us.unwrap_or(0).max(gap));
            if gap >= summary.stall_threshold_us {
                summary.inter_chunk_stall_count = summary.inter_chunk_stall_count.saturating_add(1);
                summary.inter_chunk_stall_us = summary.inter_chunk_stall_us.saturating_add(gap);
            }
        }
        summary.first_output_chunk_us.get_or_insert(now_us);
        summary.first_output_chunk_utf8_bytes.get_or_insert(payload_bytes);
        summary.output_chunk_utf8_bytes = summary.output_chunk_utf8_bytes.saturating_add(payload_bytes);
        summary.last_output_chunk_us = Some(now_us);
        summary.output_chunk_count = summary.output_chunk_count.saturating_add(1);
        summary.saturated |= now_us == u64::MAX
            || payload_bytes == u64::MAX
            || summary.output_chunk_utf8_bytes == u64::MAX
            || summary.output_chunk_count == u64::MAX
            || summary.inter_chunk_stall_count == u64::MAX
            || summary.inter_chunk_stall_us == u64::MAX;
    }

    pub(in crate::client) fn publish(&mut self, complete: bool) {
        if self.published {
            return;
        }
        let (Some(identity), Some(clock)) = (&self.identity, &self.clock) else {
            return;
        };
        let offsets = clock
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.awaiting_stream && offsets.dispatch_ready_us.is_none() {
            // Without a stream, do not manufacture a receipt for an unsent request.
            return;
        }
        self.published = true;
        self.summary.complete = complete;
        self.summary.dispatch_ready_us = offsets.dispatch_ready_us;
        self.summary.completed_us = offsets.completed_us.unwrap_or_else(|| clock.elapsed_us());
        self.summary.connection_setup_us = offsets.connection_setup_us;
        self.summary.stream_established_us = offsets.stream_established_us;
        self.summary.websocket_send_duration_us = offsets.websocket_send_duration_us;
        self.summary.websocket_first_message_us = offsets.websocket_first_message_us;
        self.summary.first_provider_event_us = offsets.first_provider_event_us;
        self.summary.first_actionable_output_us = offsets.first_actionable_output_us;
        self.summary.provider_observations = offsets.provider_observations.clone();
        self.summary.response_silence = offsets.response_silence.clone();
        self.summary.request_model = offsets.request_model.clone();
        self.summary.request_dialect = offsets.request_dialect;
        self.summary.selected_service_tier = offsets.selected_service_tier.clone();
        if offsets.dispatch_ready_us.is_some() {
            self.summary.request_reasoning_effort = offsets.request_reasoning_effort.clone();
            self.summary.requested_service_tier = offsets.requested_service_tier.clone();
            self.summary.request_service_tier_status = offsets.request_service_tier_status;
        }
        self.summary.prompt_cache_comparison_response_id = offsets.prompt_cache_comparison_response_id.clone();
        self.summary.routing_hint_carrier = offsets.routing_hint_carrier;
        self.summary.routing_hint = offsets.routing_hint.clone();
        self.summary.token_receipts = offsets.token_receipts.clone().map(|mut receipts| {
            receipts.complete &= complete;
            receipts.text_complete &= complete;
            receipts
        });
        drop(offsets);
        self.summary.physical_attempt_id = identity.physical_attempt_id.clone();
        let first_token_process_us = self.summary.token_receipts.as_ref().and_then(|receipts| {
            if !receipts.complete || receipts.invalid || !self.summary.complete
                || self.summary.saturated || receipts.token_count == 0
                || (receipts.basis == TokenReceiptBasis::TextLogprobs && !receipts.text_complete)
            {
                return None;
            }
            let first = receipts.first_token_us?;
            let last = receipts.last_token_us?;
            let dispatch = self.summary.dispatch_ready_us?;
            if dispatch > first || first > last || last > self.summary.completed_us {
                return None;
            }
            clock.started_at_us.checked_add(first)
        });
        let json = self.summary.bounded_json();
        clock.offsets.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stream_delivery_json = Some(json.clone());
        // Never hold the clock mutex while acquiring turn state. This reuses
        // bounded physical-attempt retention and checkpoint persistence.
        if let Some(timing) = self.turn_timing.as_ref() {
            timing.record_model_stream_delivery(
                &identity.sampling_request_id,
                &self.summary.physical_attempt_id,
                &json,
                first_token_process_us,
            );
        }
        tracing::info!(target: "codex_core::client",
            { event.name = "codex.model_stream_delivery",
            sampling_request_id = %identity.sampling_request_id,
            attempt_id = %identity.physical_attempt_id,
            clock_id = codex_protocol::timing::process_clock_domain_id(),
            stream_delivery_json = %json },
            "content-free model stream delivery summary"
        );
    }
}

impl Drop for ModelStreamDeliveryObserver {
    fn drop(&mut self) {
        // Cancellation, dropped consumers and early transport exits preserve
        // observed partial evidence rather than asserting a complete stream.
        self.publish(false);
    }
}
