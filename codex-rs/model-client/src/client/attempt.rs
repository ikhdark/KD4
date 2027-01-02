//! Timing, provider receipts and terminal accounting for one physical model attempt.
//! The relay shares the attempt guards so transport failure, delivery and cancellation
//! all finish the same state.

mod delivery;
mod provider_observations;
mod response_relay;
mod terminal;
mod token_receipts;

pub(super) use delivery::ModelStreamDeliveryObserver;
pub(super) use terminal::{ModelAttemptGuard, ModelAttemptState, finish_failed_model_attempt};
pub(super) use response_relay::map_response_stream;

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use codex_api::ProviderPhase;
use codex_api::ResponseCreateWsRequest;
pub use codex_api::is_service_tier_label;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use http::HeaderValue;

use terminal::finish_with_deferred_diagnostics;
use provider_observations::ProviderObservations;
use provider_observations::RequestServiceTierStatus;
use token_receipts::ModelTokenReceipts;
use token_receipts::TokenReceiptBasis;

#[derive(Debug, Clone)]
enum AttemptIngress {
    Live(codex_api::ResponseIngressTracker),
    Terminal(Box<codex_api::ResponseIngress>),
}

#[derive(Debug, Default)]
struct ModelAttemptOffsets {
    provider_observations: Option<ProviderObservations>,
    ingress: Option<AttemptIngress>,
    dispatch_ready_unix_us: Option<u64>,
    prompt_cache_comparison_response_id: Option<Option<String>>,
    request_model: Option<String>,
    request_reasoning_effort: Option<ReasoningEffortConfig>,
    selected_service_tier: Option<Option<String>>,
    requested_service_tier: Option<String>,
    request_service_tier_status: Option<RequestServiceTierStatus>,
    /// Routing hint sent by the
    /// handshake header of the WebSocket connection that carried this attempt.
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
        offsets.prompt_cache_comparison_response_id = Some(
            request
                .prompt_cache_options
                .as_ref()
                .map(|options| options.comparison_response_id.clone()),
        );
    }

    pub(super) fn record_routing_hint(&self, hint: Option<&HeaderValue>) {
        let mut offsets = self.offsets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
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

    pub(super) fn track_response_ingress(&self, ingress: codex_api::ResponseIngressTracker) {
        let mut offsets = self.offsets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        offsets.ingress = Some(AttemptIngress::Live(ingress));
    }

    pub(super) fn record_provider_observation(
        &self,
        mut observation: codex_api::ProviderObservation,
        phase: Option<ProviderPhase>,
    ) {
        if let Some(count) = observation.output_token_receipts {
            let now_us = self.elapsed_us();
            let mut offsets = self.offsets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let receipts = offsets.token_receipts.get_or_insert_with(|| ModelTokenReceipts {
                version: 1, basis: TokenReceiptBasis::TextLogprobs, ..Default::default()
            });
            receipts.invalid |= receipts.scopes.is_some();
            receipts.record_batch(count, now_us);
            return;
        }
        // Fixed control vocabulary bounds memory; receipt batches above share
        // this existing clock lock without IO, awaits or nested locks.
        let Some(phase) = phase.filter(|phase| *phase != ProviderPhase::OutputTokens) else {
            return;
        };
        let now_us = self.elapsed_us();
        let mut offsets = self.offsets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if observation.scoped_token_receipt_invalid || observation.scoped_token_receipt.is_some() {
            let ModelAttemptOffsets { token_receipts, provider_observations, .. } = &mut *offsets;
            let receipts = token_receipts.get_or_insert_with(|| ModelTokenReceipts {
                version: 1,
                basis: TokenReceiptBasis::Scoped,
                ..Default::default()
            });
            receipts.invalid |= observation.scoped_token_receipt_invalid;
            if let Some(packet) = observation.scoped_token_receipt.as_ref() {
                let expected = provider_observations.as_ref().filter(|evidence| !evidence.invalid)
                    .and_then(|evidence| evidence.response_id.as_deref());
                receipts.record_scoped(packet, expected, phase, &observation, now_us);
            }
        }
        if phase == ProviderPhase::ScopedOutputTokens {
            // An in-progress frame can carry independent tier and token receipts.
            if observation.response_service_tier.is_some() || observation.response_service_tier_invalid {
                offsets.provider_observations.get_or_insert_with(|| ProviderObservations {
                    version: 1, ..Default::default()
                }).record_service_tier(phase, &mut observation, now_us);
            }
            return;
        }
        if phase == ProviderPhase::Completed
            && let Some(receipts) = offsets.token_receipts.as_mut()
            && receipts.scopes.is_none()
        {
            receipts.text_delta_bytes = observation.text_delta_bytes;
            receipts.text_final_bytes = observation.text_final_bytes;
            receipts.text_complete = observation.text_token_receipts_complete && !receipts.invalid
                && receipts.basis == TokenReceiptBasis::TextLogprobs
                && observation.text_delta_bytes > 0
                && observation.text_delta_bytes == observation.text_final_bytes;
            receipts.reported_output_tokens = observation.reported_output_tokens;
            receipts.complete = observation.token_receipts_complete && !receipts.invalid
                && observation.reported_output_tokens == Some(receipts.token_count);
        }
        if let Some(ingress) = observation.ingress_process_us.take() {
            offsets.ingress = Some(AttemptIngress::Terminal(ingress));
        }
        let evidence = offsets.provider_observations.get_or_insert_with(|| ProviderObservations {
            version: 1, ..Default::default()
        });
        evidence.invalid |= observation.invalid_source_fields || now_us == u64::MAX;
        evidence.record_service_tier(phase, &mut observation, now_us);
        if observation.billing.is_some() && !evidence.invalid
            && observation.response_id.as_ref().is_some_and(|id|
                evidence.response_id.as_ref().is_none_or(|previous| previous == id))
        {
            evidence.billing = observation.billing.take();
        }
        // A locally rejected completion can still carry owned diagnostic data,
        // but only an accepted completion can qualify the attempt's output receipts.
        if matches!(phase, ProviderPhase::Completed | ProviderPhase::CompletedRejected) {
            evidence.reasoning_input = observation.reasoning_input;
            evidence.prompt_cache_diagnostics_invalid |= observation.prompt_cache_diagnostics_invalid;
            if let Some(diagnostics) = observation.prompt_cache_diagnostics {
                evidence.prompt_cache_diagnostics_invalid |= evidence.prompt_cache_diagnostics
                    .as_ref().is_some_and(|previous| previous != &diagnostics);
                evidence.prompt_cache_diagnostics.get_or_insert(diagnostics);
            }
        }
        if phase == ProviderPhase::ServerTiming {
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
        match phase {
            ProviderPhase::ReasoningStarted => {
                evidence.reasoning_item_spans_invalid |=
                    evidence.reasoning_item_open_us.replace(now_us).is_some();
            }
            ProviderPhase::ReasoningFinished => match evidence.reasoning_item_open_us.take() {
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
        let phase = evidence.phases.entry(phase.as_str()).or_default();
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
        let unix_us = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .ok().and_then(|time| u64::try_from(time.as_micros()).ok());
        let mut offsets = self
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        finish_queue_span(&mut offsets, now_us);
        if offsets.dispatch_ready_us.is_none() {
            offsets.dispatch_ready_us = Some(now_us);
            offsets.dispatch_ready_unix_us = unix_us;
        }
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
        finish_connection_setup_span(&mut offsets, now_us);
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
            finish_connection_setup_span(&mut offsets, now_us);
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
        if silence.ended_response()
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

fn finish_queue_span(offsets: &mut ModelAttemptOffsets, now_us: u64) {
    if let Some(started_us) = offsets.queue_started_us.take() {
        offsets.queue_us = offsets
            .queue_us
            .saturating_add(now_us.saturating_sub(started_us));
    }
}

fn finish_connection_setup_span(offsets: &mut ModelAttemptOffsets, now_us: u64) {
    if let Some(started_us) = offsets.connection_setup_started_us.take() {
        offsets.connection_setup_us = offsets
            .connection_setup_us
            .saturating_add(now_us.saturating_sub(started_us));
    }
}
