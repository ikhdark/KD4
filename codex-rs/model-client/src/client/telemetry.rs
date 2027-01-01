//! WebSocket connection and response telemetry, including preconnect observations.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use codex_api::ApiError;
use codex_api::DialInterval;
use codex_api::DialObserver;
use codex_api::DialPhase;
use codex_api::ProviderPhase;
use codex_api::ResponsesApiRequest;
use codex_api::TransportError;
use codex_api::WebsocketTelemetry;
use codex_otel::SessionTelemetry;
use codex_api::telemetry_api_error_message;
use codex_turn_timing::TurnTimingState;
use tokio_tungstenite::tungstenite::Error;
use tokio_tungstenite::tungstenite::Message;

use crate::client_common::ResponseAttemptIdentity;
use super::attempt::ModelAttemptClock;
use super::{ModelClientSession, StdMutex, WebsocketSession, new_sampling_request_id};

pub(super) fn session_telemetry_for_request(
    session_telemetry: &SessionTelemetry,
    request: &ResponsesApiRequest,
) -> SessionTelemetry {
    session_telemetry.clone().with_inference_request(
        request
            .reasoning
            .as_ref()
            .and_then(|reasoning| reasoning.effort.as_ref()),
    )
}

/// The dial phases of a socket that was connected before a request needed it.
/// They stay with the socket until the first request that uses it.
#[derive(Debug)]
pub(super) struct PreconnectedWebsocketTiming(Vec<DialInterval>);

impl PreconnectedWebsocketTiming {
    pub(super) async fn observe<F: Future>(dial: F) -> (F::Output, Self) {
        // The process clock must run before the first phase starts, even when
        // a startup dial precedes the first turn.
        let _ = codex_protocol::timing::process_clock_domain_id();
        let phases = Arc::new(StdMutex::new(Vec::new()));
        let observed = Arc::clone(&phases);
        let observer: DialObserver = Arc::new(move |interval| {
            observed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(interval);
        });
        let output = codex_api::observe_dial(observer, dial).await;
        let phases = std::mem::take(
            &mut *phases.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        (output, Self(phases))
    }

    fn into_diagnostics(self) -> serde_json::Value {
        use codex_protocol::timing::process_monotonic_ns_at;
        let intervals = self
            .0
            .into_iter()
            .filter_map(|interval| {
                let start = u64::try_from(process_monotonic_ns_at(interval.started_at)?).ok()?;
                let end = u64::try_from(process_monotonic_ns_at(interval.completed_at)?).ok()?;
                Some(serde_json::json!({
                    "phase": interval.phase.as_str(),
                    "provenance": interval.phase.provenance(),
                    "outcome": interval.outcome.as_str(),
                    "startedAtNs": start,
                    "completedAtNs": end,
                    "durationNs": end.checked_sub(start)?,
                }))
            })
            .collect::<Vec<_>>();
        serde_json::json!({
            "clockDomainId": codex_protocol::timing::process_clock_domain_id(),
            "intervals": intervals,
        })
    }
}

impl WebsocketSession {
    pub(super) fn record_foreground_connection(
        &mut self,
        timing: &TurnTimingState,
        identity: &ResponseAttemptIdentity,
        connection_started: Instant,
        had_connection: bool,
        connected: bool,
    ) {
        let kind = if connected {
            if self.connection_reused() { "reuse" }
            else if had_connection { "reconnect" } else { "websocketEstablish" }
        } else { "connectFailure" };
        let connection = self.diagnostic_connection_id.clone()
            .unwrap_or_else(|| format!("setup:{}", identity.physical_attempt_id));
        let preconnect = if connected {
            self.preconnected_timing.take()
                .map(PreconnectedWebsocketTiming::into_diagnostics)
        } else {
            None
        };
        timing.record_connection_observation(&identity.sampling_request_id,
            &identity.physical_attempt_id, &connection, kind, connection_started, preconnect);
    }
}

impl ModelClientSession {
    /// Observes only the dial that this attempt waits for. Inherited, prewarmed
    /// and speculative transports must not be charged to this request.
    pub(super) fn foreground_dial_observer(
        &self,
        attempt_identity: &ResponseAttemptIdentity,
    ) -> Option<DialObserver> {
        let timing = Arc::downgrade(self.turn_timing.as_ref()?);
        let identity = attempt_identity.clone();
        Some(Arc::new(move |interval: DialInterval| {
            let Some(timing) = timing.upgrade() else { return };
            let identity = (identity.sampling_request_id.as_str(), identity.physical_attempt_id.as_str());
            if interval.phase == DialPhase::WarmAcquire {
                // Acquiring an established lower transport is not a DNS,
                // TCP, or TLS interval. The WebSocket upgrade still follows.
                timing.record_transport_phase(
                    identity,
                    interval.phase.as_str(),
                    interval.completed_at.saturating_duration_since(interval.started_at),
                    interval.phase.provenance(),
                );
            } else {
                timing.record_dial_interval(identity, &interval);
            }
        }))
    }

    /// Builds telemetry for the Responses API WebSocket transport.
    pub(super) fn build_websocket_telemetry(
        session_telemetry: &SessionTelemetry,
    ) -> Arc<dyn WebsocketTelemetry> {
        Arc::new(ApiTelemetry::new(session_telemetry.clone()))
    }
}

pub(super) fn api_error_http_status(error: &ApiError) -> Option<u16> {
    match error {
        ApiError::Transport(TransportError::Http { status, .. }) => Some(status.as_u16()),
        _ => None,
    }
}

pub(super) struct ApiTelemetry {
    pub(super) websocket_response: Option<(ResponseAttemptIdentity, ModelAttemptClock)>,
    pub(super) websocket_response_timing: Option<std::sync::Weak<TurnTimingState>>,
    pub(super) possibly_sent: Option<Arc<AtomicBool>>,
    first_response_event: AtomicBool,
    websocket_poll_count: AtomicU64,
    session_telemetry: SessionTelemetry,
    pub(super) logical_request_id: String,
}

impl ApiTelemetry {
    pub(super) fn new(session_telemetry: SessionTelemetry) -> Self {
        Self {
            websocket_response: None,
            websocket_response_timing: None,
            possibly_sent: None,
            first_response_event: AtomicBool::new(false),
            websocket_poll_count: AtomicU64::new(0),
            session_telemetry,
            logical_request_id: new_sampling_request_id(),
        }
    }
}

impl WebsocketTelemetry for ApiTelemetry {
    fn on_response_ingress(&self, ingress: codex_api::ResponseIngressTracker) {
        if let Some((_, clock)) = &self.websocket_response {
            clock.track_response_ingress(ingress);
        }
    }

    fn on_provider_observation(&self, observation: codex_api::ProviderObservation) {
        if let Some((_, clock)) = &self.websocket_response {
            // Admitted control frames need not produce a relayed ResponseEvent.
            // Do not treat replayable item observations as fresh ingress.
            let phase = ProviderPhase::from_wire(observation.phase);
            if matches!(phase, Some(
                ProviderPhase::Queued | ProviderPhase::InProgress | ProviderPhase::ScopedOutputTokens
                | ProviderPhase::ServerTiming | ProviderPhase::Failed | ProviderPhase::Incomplete
            )) {
                self.on_response_event();
            }
            clock.record_provider_observation(observation, phase);
        }
    }

    fn on_response_event(&self) {
        if let Some((_, clock)) = &self.websocket_response
            && !self.first_response_event.swap(true, Ordering::Relaxed)
        {
            clock.mark_first_provider_event();
        }
    }

    fn on_response_created(&self) {
        if let Some((identity, _)) = &self.websocket_response
            && let Some(timing) = self
                .websocket_response_timing
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
        {
            timing.record_retry_source_response_created(identity);
        }
    }

    fn on_response_silence(&self, silence: codex_api::ResponseSilence) {
        let Some((identity, clock)) = &self.websocket_response else {
            return;
        };
        tracing::info!(target: "codex_core::client",
            { event.name = "codex.response_silence",
            connection_id = %self.logical_request_id,
            sampling_request_id = %identity.sampling_request_id,
            physical_attempt_id = %identity.physical_attempt_id,
            attribution = silence.attribution,
            reason = silence.reason,
            response_silence_json = %serde_json::to_string(&silence).unwrap_or_default() },
            "quiet websocket response observation"
        );
        clock.record_response_silence(silence);
    }

    fn logical_transport_id(&self) -> Option<&str> {
        Some(&self.logical_request_id)
    }

    fn on_ws_request_not_sent(&self) {
        if let Some(possibly_sent) = &self.possibly_sent {
            possibly_sent.store(false, Ordering::Release);
        }
        if let Some((identity, _)) = &self.websocket_response
            && let Some(timing) = self.websocket_response_timing.as_ref().and_then(std::sync::Weak::upgrade)
        {
            timing.exclude_proven_unsent_model_usage(identity);
        }
    }

    fn on_ws_request(&self, duration: Duration, error: Option<&ApiError>, connection_reused: bool) {
        if let Some((identity, clock)) = &self.websocket_response {
            clock.record_websocket_send(duration);
            if let Some(timing) = self
                .websocket_response_timing
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
            {
                // This is the Responses send wait, including the pump and sink,
                // not an isolated wire upload or provider acknowledgement.
                timing.record_transport_phase(
                    (&identity.sampling_request_id, &identity.physical_attempt_id),
                    "websocket_send_wait",
                    duration,
                    "responses_websocket_send",
                );
            }
        }
        self.session_telemetry.record_model_transport_identity(
            &self.logical_request_id,
            self.websocket_response
                .as_ref()
                .map(|(identity, _)| identity.sampling_request_id.as_str()),
            self.websocket_response
                .as_ref()
                .map(|(identity, _)| identity.physical_attempt_id.as_str()),
            if self.websocket_response.is_some() {
                "model_request"
            } else {
                "connection_or_warmup"
            },
            Some(duration),
        );
        tracing::info!(target: "codex_core::client",
            { event.name = "codex.websocket_transport",
            logical_request_id = %self.logical_request_id,
            sampling_request_id = self.websocket_response.as_ref().map(|(identity, _)| identity.sampling_request_id.as_str()),
            physical_attempt_id = self.websocket_response.as_ref().map(|(identity, _)| identity.physical_attempt_id.as_str()),
            connection_reused,
            duration_us = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX),
            failed = error.is_some() },
            "websocket request observation"
        );
        let error_message = error.map(telemetry_api_error_message);
        self.session_telemetry.record_websocket_request(
            duration,
            error_message.as_deref(),
            connection_reused,
        );
    }

    fn on_ws_event(
        &self,
        result: &std::result::Result<Option<std::result::Result<Message, Error>>, ApiError>,
        duration: Duration,
    ) {
        self.on_ws_event_with_ingress(result, duration, None);
    }

    fn on_ws_event_with_ingress(
        &self,
        result: &std::result::Result<Option<std::result::Result<Message, Error>>, ApiError>,
        duration: Duration,
        raw_ingress_residence: Option<Duration>,
    ) {
        if let Some((_, clock)) = &self.websocket_response
            && (matches!(result, Ok(Some(Ok(Message::Text(text)))) if !text.is_empty())
                || matches!(result, Ok(Some(Ok(Message::Binary(bytes)))) if !bytes.is_empty()))
        {
            clock.mark_websocket_first_message();
        }
        if let Some((identity, _)) = &self.websocket_response
            && {
                let ordinal = self.websocket_poll_count.fetch_add(1, Ordering::Relaxed);
                // Keep first, termination and error polls. Successful routine
                // polls are sampled; the exact kind metrics and provider
                // timing receipts below still observe every event.
                ordinal.is_multiple_of(64)
                    || !matches!(result, Ok(Some(Ok(message))) if !message.is_close())
            }
        {
            self.session_telemetry.record_model_transport_identity(
                &self.logical_request_id,
                Some(&identity.sampling_request_id),
                Some(&identity.physical_attempt_id),
                "model_response_poll",
                Some(duration),
            );
            tracing::info!(target: "codex_core::client",
                { event.name = "codex.websocket_response_poll",
                connection_id = %self.logical_request_id,
                sampling_request_id = %identity.sampling_request_id,
                physical_attempt_id = %identity.physical_attempt_id,
                duration_us = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX),
                raw_ingress_residence_us = raw_ingress_residence.map(|value| u64::try_from(value.as_micros()).unwrap_or(u64::MAX)) },
                "websocket response observation"
            );
        }
        self.on_ws_connection_event(result, duration);
    }

    fn on_ws_connection_event(
        &self,
        result: &Result<Option<Result<Message, Error>>, ApiError>,
        duration: Duration,
    ) {
        self.session_telemetry
            .record_websocket_event_with_transport(
                result,
                duration,
                Some(&self.logical_request_id),
            );
    }
}
