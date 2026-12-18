//! Timing, provider receipts and terminal accounting for one physical model attempt.
//! The relay shares the attempt guards so transport failure, delivery and cancellation
//! all finish the same state.

mod delivery;
mod response_relay;
mod terminal;

pub(super) use delivery::ModelStreamDeliveryObserver;
pub(super) use terminal::{ModelAttemptGuard, ModelAttemptState, finish_failed_model_attempt};
pub(super) use response_relay::map_response_stream;

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use codex_api::ResponseCreateWsRequest;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use http::HeaderValue;

use terminal::{
    finish_failed_model_attempt_with_usage, finish_model_attempt_with_usage, resolve_model_attempt,
};

#[derive(Debug, Default, Clone, serde::Serialize)]
struct ProviderPhaseReceipt {
    first_us: u64,
    last_us: u64,
    count: u64,
}

/// Bounded control-event receipts before API-to-core delivery; never server phase durations.
#[derive(Debug, Default, Clone, serde::Serialize)]
struct ProviderObservations {
    version: u32,
    response_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_service_tier: Option<String>,
    /// The accepted completion's own evidence, not an earlier phase or the request.
    /// Null means that completion did not report a tier. Check the conflict flags
    /// before using a reported value; omission means no usable completion evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    completed_response_service_tier: Option<Option<String>>,
    response_service_tier_invalid: bool,
    // Fixed-size per-attempt phase history; overflow isn't complete coverage.
    service_tier_observations: Vec<ProviderTierObservation>,
    service_tier_observations_dropped: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_diagnostics: Option<serde_json::Value>,
    prompt_cache_diagnostics_invalid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_input: Option<serde_json::Value>,
    /// First server-reported timing report for this attempt (`responsesapi.websocket_timing`).
    /// Present only when the provider sent one (runtime metrics requested); never client-derived.
    #[serde(skip_serializing_if = "Option::is_none")]
    server_timing: Option<serde_json::Value>,
    server_timing_events: u64,
    server_timing_invalid: bool,
    created_at: Option<f64>,
    completed_at: Option<f64>,
    invalid: bool,
    safety_buffering_events: u64,
    first_safety_buffering_us: Option<u64>,
    phases: std::collections::BTreeMap<&'static str, ProviderPhaseReceipt>,
    /// Summed arrival spans of paired provider reasoning items (`output_item.added` to
    /// `output_item.done`), for any number of strictly alternating items. Observed at the
    /// client like `phases`; never derived from reasoning tokens. An unpaired or
    /// overlapping boundary sets `reasoning_item_spans_invalid` instead of guessing.
    reasoning_item_span_us: u64,
    reasoning_item_spans_paired: u64,
    reasoning_item_spans_invalid: bool,
    #[serde(skip)]
    reasoning_item_open_us: Option<u64>,
}

impl ProviderObservations {
    fn record_service_tier(&mut self, observation: &mut codex_api::ProviderObservation, now_us: u64) {
        let phase = match observation.phase {
            "scoped_output_tokens" => "in_progress",
            phase => phase,
        };
        let id = observation.response_id.as_deref();
        let invalid = observation.response_service_tier_invalid
            || observation.invalid_source_fields
            || now_us == u64::MAX
            || id.is_none()
            || self.response_id.as_deref().is_some_and(|previous| Some(previous) != id);
        let tier = observation.response_service_tier.take();
        if phase == "completed" && !invalid {
            self.completed_response_service_tier = Some(tier.clone());
        }
        if tier.is_none() && !observation.response_service_tier_invalid {
            return;
        }

        self.response_service_tier_invalid |= invalid
            || self.service_tier_observations.iter().any(|previous| {
                previous.service_tier.as_deref().zip(tier.as_deref())
                    .is_some_and(|(earlier, current)| {
                        earlier != current
                            && (previous.phase == phase
                                || (earlier != "auto" && current != "auto"))
                    })
            });
        if !self.response_service_tier_invalid
            && let Some(tier) = tier.as_ref()
            && (phase == "completed" || self.response_service_tier.is_none())
        {
            self.response_service_tier = Some(tier.clone());
        }
        if self.service_tier_observations.len() < 16 {
            self.service_tier_observations.push(ProviderTierObservation {
                phase,
                at_us: now_us,
                response_id: observation.response_id.clone(),
                service_tier: tier,
                invalid,
            });
        } else {
            // Dropped detail precludes a qualified completed tier; it
            // does not turn a consistent raw label into a conflict.
            self.service_tier_observations_dropped =
                self.service_tier_observations_dropped.saturating_add(1);
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
struct ProviderTierObservation {
    phase: &'static str,
    at_us: u64,
    response_id: Option<String>,
    service_tier: Option<String>,
    invalid: bool,
}

pub fn is_service_tier_label(tier: &str) -> bool {
    !tier.is_empty()
        && tier.len() <= 64
        && tier.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum RequestServiceTierStatus {
    Present,
    Omitted,
    Redacted,
}

#[derive(Debug, Default)]
struct ModelAttemptOffsets {
    provider_observations: Option<ProviderObservations>,
    prompt_cache_comparison_response_id: Option<Option<String>>,
    request_model: Option<String>,
    request_reasoning_effort: Option<ReasoningEffortConfig>,
    request_dialect: Option<&'static str>,
    selected_service_tier: Option<Option<String>>,
    requested_service_tier: Option<String>,
    request_service_tier_status: Option<RequestServiceTierStatus>,
    /// Routing hint sent by the
    /// handshake header of the WebSocket connection that carried this attempt.
    routing_hint_carrier: Option<&'static str>,
    routing_hint: Option<String>,
    token_receipts: Option<ModelTokenReceipts>,
    response_silence: Option<codex_api::ResponseSilence>,
    stream_delivery_json: Option<String>,
    queue_started_us: Option<u64>,
    queue_us: u64,
    connection_setup_started_us: Option<u64>,
    connection_setup_us: u64,
    dispatch_ready_us: Option<u64>,
    stream_established_us: Option<u64>,
    // Application socket-send duration and first delivered WebSocket message;
    // neither is a kernel upload/ACK or provider-processing measurement.
    websocket_send_duration_us: Option<u64>,
    websocket_first_message_us: Option<u64>,
    first_provider_event_us: Option<u64>,
    first_model_output_us: Option<u64>,
    first_actionable_output_us: Option<u64>,
    completed_us: Option<u64>,
    /// Candidate arrival in the internal relay, before session visibility
    /// filtering. Core publication is recorded separately after acceptance.
    first_visible_output_us: Option<u64>,
}

#[derive(Debug, Clone)]
pub(super) struct ModelAttemptClock {
    started: Instant,
    started_at_us: u64,
    websocket_first_message_seen: Arc<AtomicBool>,
    offsets: Arc<StdMutex<ModelAttemptOffsets>>,
}

impl ModelAttemptClock {
    pub(super) fn record_request_projection(
        &self,
        request: &ResponseCreateWsRequest,
        selected_service_tier: Option<&str>,
    ) {
        let mut offsets = self.offsets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        offsets.request_model = Some(request.model.clone());
        // Observe the bounded effort on the outgoing payload, not the
        // configured preference. Custom provider strings are not telemetry.
        offsets.request_reasoning_effort = request.reasoning.as_ref()
            .and_then(|reasoning| reasoning.effort.as_ref())
            .filter(|effort| !matches!(effort, ReasoningEffortConfig::Custom(_)))
            .cloned();
        offsets.selected_service_tier = match selected_service_tier {
            None => Some(None),
            Some(tier) if is_service_tier_label(tier) => Some(Some(tier.to_owned())),
            Some(_) => None,
        };
        match request.service_tier.as_deref() {
            None => offsets.request_service_tier_status = Some(RequestServiceTierStatus::Omitted),
            Some(tier) if is_service_tier_label(tier) => {
                offsets.request_service_tier_status = Some(RequestServiceTierStatus::Present);
                offsets.requested_service_tier = Some(tier.to_owned());
            }
            Some(_) => offsets.request_service_tier_status = Some(RequestServiceTierStatus::Redacted),
        }
        offsets.request_dialect = Some("responses_lite");
        offsets.prompt_cache_comparison_response_id = Some(
            request
                .prompt_cache_options
                .as_ref()
                .map(|options| options.comparison_response_id.clone()),
        );
    }

    /// `carrier` names who sent the hint; `None` means that carrier sent no hint.
    pub(super) fn record_routing_hint(&self, carrier: &'static str, hint: Option<&HeaderValue>) {
        let mut offsets = self.offsets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        offsets.routing_hint_carrier = Some(carrier);
        offsets.routing_hint = hint
            .and_then(|value| value.to_str().ok())
            .map(|value| match value.split_once(';') {
                Some((_, suffix))
                    if suffix.strip_prefix("tier=").is_some_and(is_service_tier_label) => value,
                Some((model, _)) => model,
                None => value,
            })
            .filter(|value| value.len() <= 256)
            .map(str::to_owned);
    }

    pub(super) fn record_provider_observation(
        &self,
        mut observation: codex_api::ProviderObservation,
    ) {
        if let Some(count) = observation.output_token_receipts {
            let now_us = self.elapsed_us();
            let mut offsets = self.offsets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let receipts = offsets.token_receipts.get_or_insert_with(|| ModelTokenReceipts {
                version: 1, basis: "provider_output_text_logprobs", ..Default::default()
            });
            receipts.invalid |= receipts.scopes.is_some();
            receipts.record_batch(count, now_us);
            return;
        }
        // Fixed control vocabulary bounds memory; receipt batches above share
        // this existing clock lock without IO, awaits or nested locks.
        if !matches!(observation.phase, "created" | "queued" | "in_progress" | "completed"
            | "completed_rejected" | "failed" | "incomplete" | "reasoning_started"
            | "reasoning_finished" | "safety_buffering" | "scoped_output_tokens" | "server_timing") {
            return;
        }
        let now_us = self.elapsed_us();
        let mut offsets = self.offsets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if observation.scoped_token_receipt_invalid {
            let receipts = offsets.token_receipts.get_or_insert_with(|| ModelTokenReceipts {
                version: 1,
                basis: "provider_scoped_token_receipts_v1",
                ..Default::default()
            });
            receipts.invalid = true;
        }
        if let Some(packet) = observation.scoped_token_receipt.as_ref() {
            let expected = offsets.provider_observations.as_ref().filter(|evidence| !evidence.invalid)
                .and_then(|evidence| evidence.response_id.clone());
            let receipts = offsets.token_receipts.get_or_insert_with(|| ModelTokenReceipts {
                version: 1, basis: "provider_scoped_token_receipts_v1", ..Default::default()
            });
            receipts.record_scoped(packet, expected.as_deref(), &observation, now_us);
        }
        if observation.phase == "scoped_output_tokens" {
            // An in-progress frame can carry independent tier and token receipts.
            if observation.response_service_tier.is_some() || observation.response_service_tier_invalid {
                offsets.provider_observations.get_or_insert_with(|| ProviderObservations {
                    version: 1, ..Default::default()
                }).record_service_tier(&mut observation, now_us);
            }
            return;
        }
        if observation.phase == "completed"
            && let Some(receipts) = offsets.token_receipts.as_mut()
            && receipts.scopes.is_none()
        {
            receipts.text_delta_bytes = observation.text_delta_bytes;
            receipts.text_final_bytes = observation.text_final_bytes;
            receipts.text_complete = observation.text_token_receipts_complete && !receipts.invalid
                && receipts.basis == "provider_output_text_logprobs"
                && observation.text_delta_bytes > 0
                && observation.text_delta_bytes == observation.text_final_bytes;
            receipts.reported_output_tokens = observation.reported_output_tokens;
            receipts.complete = observation.token_receipts_complete && !receipts.invalid
                && observation.reported_output_tokens == Some(receipts.token_count);
        }
        let evidence = offsets.provider_observations.get_or_insert_with(|| ProviderObservations {
            version: 1, ..Default::default()
        });
        evidence.invalid |= observation.invalid_source_fields || now_us == u64::MAX;
        evidence.record_service_tier(&mut observation, now_us);
        // A locally rejected completion can still carry owned diagnostic data,
        // but only an accepted completion can qualify the attempt's output receipts.
        if matches!(observation.phase, "completed" | "completed_rejected") {
            evidence.reasoning_input = observation.reasoning_input;
            evidence.prompt_cache_diagnostics_invalid |= observation.prompt_cache_diagnostics_invalid;
            if let Some(diagnostics) = observation.prompt_cache_diagnostics {
                evidence.prompt_cache_diagnostics_invalid |= evidence.prompt_cache_diagnostics
                    .as_ref().is_some_and(|previous| previous != &diagnostics);
                evidence.prompt_cache_diagnostics.get_or_insert(diagnostics);
            }
        }
        if observation.phase == "server_timing" {
            evidence.server_timing_events = evidence.server_timing_events.saturating_add(1);
            evidence.server_timing_invalid |= observation.server_timing_invalid;
            if let Some(timing) = observation.server_timing {
                // Keep the first report; a differing repeat is explicit, never merged.
                evidence.server_timing_invalid |= evidence.server_timing
                    .as_ref().is_some_and(|previous| previous != &timing);
                evidence.server_timing.get_or_insert(timing);
            }
        }
        if let Some(id) = observation.response_id {
            if let Some(previous) = &evidence.response_id {
                evidence.invalid |= previous != &id;
            } else {
                evidence.response_id = Some(id);
            }
        }
        for (target, value) in [(&mut evidence.created_at, observation.created_at),
                               (&mut evidence.completed_at, observation.completed_at)] {
            if let Some(value) = value {
                evidence.invalid |= target.is_some_and(|previous| previous != value);
                target.get_or_insert(value);
            }
        }
        if observation.safety_buffering {
            evidence.safety_buffering_events = evidence.safety_buffering_events.saturating_add(1);
            evidence.first_safety_buffering_us.get_or_insert(now_us);
            evidence.invalid |= evidence.safety_buffering_events == u64::MAX;
        }
        match observation.phase {
            "reasoning_started" => {
                evidence.reasoning_item_spans_invalid |=
                    evidence.reasoning_item_open_us.replace(now_us).is_some();
            }
            "reasoning_finished" => match evidence.reasoning_item_open_us.take() {
                Some(started) if started <= now_us => {
                    evidence.reasoning_item_span_us =
                        evidence.reasoning_item_span_us.saturating_add(now_us - started);
                    evidence.reasoning_item_spans_paired =
                        evidence.reasoning_item_spans_paired.saturating_add(1);
                }
                _ => evidence.reasoning_item_spans_invalid = true,
            },
            _ => {}
        }
        let phase = evidence.phases.entry(observation.phase).or_default();
        if phase.count == 0 {
            phase.first_us = now_us;
        }
        phase.last_us = now_us;
        phase.count = phase.count.saturating_add(1);
        evidence.invalid |= phase.count == u64::MAX;
    }

    pub(super) fn new() -> Self {
        // Initialize the process origin before capturing the shared attempt instant.
        let _ = codex_protocol::timing::process_clock_domain_id();
        let started = Instant::now();
        Self {
            started_at_us: u64::try_from(
                codex_protocol::timing::process_monotonic_ns_at(started)
                    .map(|ns| ns / 1_000)
                    .unwrap_or(u128::MAX),
            )
            .unwrap_or(u64::MAX),
            websocket_first_message_seen: Arc::new(AtomicBool::new(false)),
            started,
            offsets: Arc::new(StdMutex::new(ModelAttemptOffsets::default())),
        }
    }

    fn elapsed_us(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    pub(super) fn mark_dispatch_ready(&self) {
        let now_us = self.elapsed_us();
        let mut offsets = self
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        finish_queue_span(&mut offsets, now_us);
        offsets.dispatch_ready_us.get_or_insert(now_us);
    }

    pub(super) fn mark_queue_started(&self) {
        let now_us = self.elapsed_us();
        self.offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .queue_started_us
            .get_or_insert(now_us);
    }

    pub(super) fn mark_queue_finished(&self) {
        let now_us = self.elapsed_us();
        let mut offsets = self
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        finish_queue_span(&mut offsets, now_us);
    }

    pub(super) fn mark_connection_setup_started(&self) {
        let now_us = self.elapsed_us();
        self.offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .connection_setup_started_us
            .get_or_insert(now_us);
    }

    pub(super) fn mark_connection_setup_finished(&self) {
        let now_us = self.elapsed_us();
        let mut offsets = self
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(started_us) = offsets.connection_setup_started_us.take() {
            offsets.connection_setup_us = offsets
                .connection_setup_us
                .saturating_add(now_us.saturating_sub(started_us));
        }
    }

    pub(super) fn mark_stream_established(&self) {
        self.offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stream_established_us
            .get_or_insert_with(|| self.elapsed_us());
    }

    pub(super) fn mark_completed(&self) {
        let now_us = self.elapsed_us();
        let mut offsets = self
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if offsets.completed_us.is_none() {
            finish_queue_span(&mut offsets, now_us);
            if let Some(started) = offsets.connection_setup_started_us.take() {
                offsets.connection_setup_us = offsets
                    .connection_setup_us
                    .saturating_add(now_us.saturating_sub(started));
            }
            offsets.completed_us = Some(now_us);
        }
    }

    pub(super) fn record_websocket_send(&self, duration: Duration) {
        self.offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .websocket_send_duration_us = Some(u64::try_from(duration.as_micros()).unwrap_or(u64::MAX));
    }

    /// Keeps the silence that ended the response, otherwise the longest one.
    pub(super) fn record_response_silence(&self, silence: codex_api::ResponseSilence) {
        let mut offsets = self.offsets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if silence.state == "ended_response"
            || offsets.response_silence.as_ref().is_none_or(|kept| silence.silence_us >= kept.silence_us)
        {
            offsets.response_silence = Some(silence);
        }
    }

    pub(super) fn mark_websocket_first_message(&self) {
        if self.websocket_first_message_seen.swap(true, Ordering::Relaxed) {
            return;
        }
        let now_us = self.elapsed_us();
        self.offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .websocket_first_message_us
            .get_or_insert(now_us);
    }

    pub(super) fn mark_first_provider_event(&self) {
        let now_us = self.elapsed_us();
        let mut offsets = self
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A decoded event proves the stream exists. Keep establishment ordered before ingress.
        offsets.stream_established_us.get_or_insert(now_us);
        offsets.first_provider_event_us.get_or_insert(now_us);
    }

    fn mark_first_model_output(&self) {
        self.offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .first_model_output_us
            .get_or_insert_with(|| self.elapsed_us());
    }

    fn mark_first_actionable_output(&self) {
        self.offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .first_actionable_output_us
            .get_or_insert_with(|| self.elapsed_us());
    }

    fn mark_first_visible_output(&self) {
        self.offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .first_visible_output_us
            .get_or_insert_with(|| self.elapsed_us());
    }
}

/// Complete, provider-identified token receipts, aggregated without token content.
/// Tokens in one provider batch share the same client receipt timestamp.
#[derive(Debug, Default, Clone, serde::Serialize)]
struct ModelTokenReceipts {
    version: u32,
    basis: &'static str,
    token_count: u64,
    first_token_us: Option<u64>,
    last_token_us: Option<u64>,
    max_inter_token_gap_us: Option<u64>,
    inter_token_stall_count: u64,
    inter_token_stall_us: u64,
    reported_output_tokens: Option<u64>,
    complete: bool,
    text_complete: bool,
    text_delta_bytes: u64,
    text_final_bytes: u64,
    invalid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    scopes: Option<ModelTokenScopes>,
}

#[derive(Debug, Default, Clone, serde::Serialize)]
struct ModelTokenScopes {
    response_id: String,
    evidence_ref: String,
    next_sequence: u64,
    counts: [u64; 3],
    reported_counts: Option<[u64; 3]>,
    reported_reasoning_tokens: Option<u64>,
}

impl ModelTokenReceipts {
    fn record_batch(&mut self, count: u64, now_us: u64) {
        if let Some(previous) = self.last_token_us {
            self.invalid |= now_us < previous;
            let gap = now_us.saturating_sub(previous);
            self.max_inter_token_gap_us = Some(self.max_inter_token_gap_us.unwrap_or(0).max(gap));
            if gap >= 1_000_000 {
                self.inter_token_stall_count = self.inter_token_stall_count.saturating_add(1);
                self.inter_token_stall_us = self.inter_token_stall_us.saturating_add(gap);
            }
        }
        self.token_count = self.token_count.saturating_add(count);
        self.first_token_us.get_or_insert(now_us);
        self.last_token_us = Some(now_us);
        if self.token_count > 1 {
            self.max_inter_token_gap_us.get_or_insert(0);
        }
        let ceiling = if self.basis == "provider_scoped_token_receipts_v1" {
            codex_api::MAX_SCOPED_RECEIPT_OUTPUT_TOKENS
        } else {
            262_144
        };
        self.invalid |= count == 0 || self.token_count > ceiling
            || now_us == u64::MAX || self.inter_token_stall_us == u64::MAX;
    }

    fn record_scoped(&mut self, packet: &serde_json::Value, expected: Option<&str>,
                     observation: &codex_api::ProviderObservation, now_us: u64) {
        self.invalid |= self.basis != "provider_scoped_token_receipts_v1" || self.complete;
        let identity = packet.get("response_id").and_then(serde_json::Value::as_str);
        let reference = packet.get("evidence_ref").and_then(serde_json::Value::as_str);
        let scope = packet.get("scope").and_then(serde_json::Value::as_str);
        let count = packet.get("token_count").and_then(serde_json::Value::as_u64);
        let sequence = packet.get("sequence").and_then(serde_json::Value::as_u64);
        let scopes = self.scopes.get_or_insert_with(ModelTokenScopes::default);
        self.invalid |= packet.get("version").and_then(serde_json::Value::as_u64) != Some(1)
            || expected.is_none() || identity != expected || observation.response_id.as_deref() != expected
            || !reference.is_some_and(|value| !value.trim().is_empty() && value.len() <= 256)
            || sequence != Some(scopes.next_sequence) || scopes.next_sequence > codex_api::MAX_SCOPED_RECEIPT_OUTPUT_TOKENS;
        if self.invalid {
            return;
        }
        let identity = identity.unwrap_or_default();
        let reference = reference.unwrap_or_default();
        if scopes.next_sequence == 0 {
            scopes.response_id = identity.to_owned();
            scopes.evidence_ref = reference.to_owned();
        }
        self.invalid |= scopes.response_id != identity || scopes.evidence_ref != reference;
        scopes.next_sequence = scopes.next_sequence.saturating_add(1);
        if scope == Some("complete") {
            let reported = packet.get("scope_counts").cloned()
                .and_then(|value| serde_json::from_value::<[u64; 3]>(value).ok());
            scopes.reported_counts = reported;
            scopes.reported_reasoning_tokens = observation.reported_reasoning_tokens;
            self.reported_output_tokens = observation.reported_output_tokens;
            self.complete = !self.invalid && observation.phase == "completed" && count == Some(0)
                && reported == Some(scopes.counts)
                && scopes.reported_reasoning_tokens == Some(scopes.counts[1])
                && self.reported_output_tokens == Some(self.token_count)
                && scopes.counts.iter().copied().sum::<u64>() == self.token_count;
            self.invalid |= !self.complete;
            return;
        }
        let index = match scope {
            Some("text") => 0, Some("reasoning") => 1, Some("tool") => 2,
            _ => { self.invalid = true; return; }
        };
        if observation.phase != "scoped_output_tokens"
            || !count.is_some_and(|value| (1..=codex_api::MAX_SCOPED_RECEIPT_OUTPUT_TOKENS).contains(&value))
        {
            self.invalid = true;
            return;
        }
        let count = count.unwrap_or_default();
        scopes.counts[index] = scopes.counts[index].saturating_add(count);
        self.record_batch(count, now_us);
    }
}

fn finish_queue_span(offsets: &mut ModelAttemptOffsets, now_us: u64) {
    if let Some(started_us) = offsets.queue_started_us.take() {
        offsets.queue_us = offsets
            .queue_us
            .saturating_add(now_us.saturating_sub(started_us));
    }
}
