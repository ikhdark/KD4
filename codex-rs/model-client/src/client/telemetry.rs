//! WebSocket connection and response telemetry, including preconnect observations.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use codex_api::ApiError;
use codex_api::ResponsesApiRequest;
use codex_api::TransportError;
use codex_api::WebsocketTelemetry;
use codex_feedback::FeedbackRequestTags;
use codex_feedback::emit_feedback_request_tags_with_auth_env;
use codex_login::auth_env_telemetry::AuthEnvTelemetry;
use codex_otel::SessionTelemetry;
use codex_response_debug_context::extract_response_debug_context_from_api_error;
use codex_response_debug_context::telemetry_api_error_message;
use codex_turn_timing::TurnTimingState;
use tokio_tungstenite::tungstenite::Error;
use tokio_tungstenite::tungstenite::Message;

use crate::client_common::ResponseAttemptIdentity;
use super::attempt::ModelAttemptClock;
use super::auth_recovery::AuthRequestTelemetryContext;
use super::{ModelClientSession, RESPONSES_ENDPOINT, WebsocketSession, new_sampling_request_id};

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

/// Retained on the successfully established socket, not on a sampling request.
#[derive(Debug, Default)]
pub(super) struct PreconnectedWebsocketTiming {
    pub(super) intervals: Vec<codex_http_client::TransportIntervalObservation>,
    pub(super) actual_count: u32,
    pub(super) observer_health: Option<Arc<codex_http_client::TransportObserverHealth>>,
}

impl PreconnectedWebsocketTiming {
    const LIMIT: usize = 32;

    pub(super) fn observe(&mut self, interval: codex_http_client::TransportIntervalObservation) {
        self.actual_count = self.actual_count.saturating_add(1);
        if self.intervals.len() < Self::LIMIT {
            self.intervals.push(interval);
        }
    }

    pub(super) fn into_diagnostics(self) -> serde_json::Value {
        use codex_protocol::timing::process_monotonic_ns_at;
        let intervals = self
            .intervals
            .into_iter()
            .filter_map(|interval| {
                let start = u64::try_from(process_monotonic_ns_at(interval.started_at)?).ok()?;
                let end = u64::try_from(process_monotonic_ns_at(interval.completed_at)?).ok()?;
                Some(serde_json::json!({
                    "phase": interval.phase,
                    "provenance": interval.provenance,
                    "outcome": interval.outcome,
                    "startedAtNs": start,
                    "completedAtNs": end,
                    "durationNs": end.checked_sub(start)?,
                }))
            })
            .collect::<Vec<_>>();
        serde_json::json!({
            "clockDomainId": codex_protocol::timing::process_clock_domain_id(),
            "actualCount": self.actual_count,
            "retentionComplete": intervals.len() == self.actual_count as usize,
            "observerHealth": self.observer_health.as_deref()
                .map(codex_http_client::transport_observer_health_diagnostics),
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
    pub(super) fn foreground_dial_observers(
        &self,
        attempt_identity: Option<&ResponseAttemptIdentity>,
    ) -> (
        Option<codex_http_client::TransportIntervalObserver>,
        Option<Arc<codex_http_client::TransportObserverHealth>>,
    ) {
        // This scope only observes the foreground dial. Inherited, prewarmed
        // and speculative transports must not be charged to this request.
        let dial_observer = self
            .turn_timing
            .as_ref()
            .map(Arc::downgrade)
            .zip(attempt_identity.cloned())
            .map(|(timing, identity)| {
                Arc::new(move |observation: codex_http_client::TransportIntervalObservation| {
                    if let Some(timing) = timing.upgrade() {
                        if observation.phase == "websocket_warm_transport_acquire" {
                            // Acquiring an established lower transport is not a DNS,
                            // TCP, or TLS interval. The WebSocket upgrade still follows.
                            timing.record_transport_phase(
                                (&identity.sampling_request_id, &identity.physical_attempt_id),
                                observation.phase,
                                observation.completed_at.checked_duration_since(observation.started_at),
                                None,
                                observation.provenance,
                                None,
                            );
                            return;
                        }
                        timing.record_transport_interval(
                            (&identity.sampling_request_id, &identity.physical_attempt_id),
                            observation.phase,
                            (observation.started_at, observation.completed_at),
                            observation.wire_bytes,
                            (observation.provenance, observation.outcome),
                            (observation.connection_id, observation.connection_scoped),
                        );
                    }
                }) as codex_http_client::TransportIntervalObserver
            });
        let dial_health = self.turn_timing.as_ref().zip(attempt_identity)
            .map(|(timing, identity)| {
                let health = Arc::new(codex_http_client::TransportObserverHealth::default());
                timing.record_transport_observer_health(
                    (&identity.sampling_request_id, &identity.physical_attempt_id),
                    Arc::clone(&health),
                );
                health
            });
        (dial_observer, dial_health)
    }

    /// Builds telemetry for the Responses API WebSocket transport.
    pub(super) fn build_websocket_telemetry(
        session_telemetry: &SessionTelemetry,
        auth_context: AuthRequestTelemetryContext,
        auth_env_telemetry: AuthEnvTelemetry,
    ) -> Arc<dyn WebsocketTelemetry> {
        let telemetry = Arc::new(ApiTelemetry::new(
            session_telemetry.clone(),
            auth_context,
            auth_env_telemetry,
        ));
        let websocket_telemetry: Arc<dyn WebsocketTelemetry> = telemetry;
        websocket_telemetry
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
    first_response_event: AtomicBool,
    websocket_poll_count: AtomicU64,
    session_telemetry: SessionTelemetry,
    auth_context: AuthRequestTelemetryContext,
    auth_env_telemetry: AuthEnvTelemetry,
    pub(super) logical_request_id: String,
}

impl ApiTelemetry {
    pub(super) fn new(
        session_telemetry: SessionTelemetry,
        auth_context: AuthRequestTelemetryContext,
        auth_env_telemetry: AuthEnvTelemetry,
    ) -> Self {
        Self {
            websocket_response: None,
            websocket_response_timing: None,
            first_response_event: AtomicBool::new(false),
            websocket_poll_count: AtomicU64::new(0),
            session_telemetry,
            auth_context,
            auth_env_telemetry,
            logical_request_id: new_sampling_request_id(),
        }
    }
}

impl WebsocketTelemetry for ApiTelemetry {
    fn on_provider_observation(&self, observation: codex_api::ProviderObservation) {
        if let Some((_, clock)) = &self.websocket_response {
            // Admitted control frames need not produce a relayed ResponseEvent.
            // Do not treat replayable item observations as fresh ingress.
            if matches!(observation.phase,
                "queued" | "in_progress" | "scoped_output_tokens" | "server_timing" | "failed" | "incomplete"
            ) {
                self.on_response_event();
            }
            clock.record_provider_observation(observation);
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
                    Some(duration),
                    None,
                    "responses_websocket_send",
                    None,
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
        let status = error.and_then(api_error_http_status);
        let debug = error
            .map(extract_response_debug_context_from_api_error)
            .unwrap_or_default();
        self.session_telemetry.record_websocket_request(
            duration,
            error_message.as_deref(),
            connection_reused,
        );
        emit_feedback_request_tags_with_auth_env(
            &FeedbackRequestTags {
                endpoint: RESPONSES_ENDPOINT,
                auth_header_attached: self.auth_context.auth_header_attached,
                auth_header_name: self.auth_context.auth_header_name,
                auth_mode: self.auth_context.auth_mode,
                auth_retry_after_unauthorized: Some(self.auth_context.retry_after_unauthorized),
                auth_recovery_mode: self.auth_context.recovery_mode,
                auth_recovery_phase: self.auth_context.recovery_phase,
                auth_connection_reused: Some(connection_reused),
                auth_request_id: debug.request_id.as_deref(),
                auth_cf_ray: debug.cf_ray.as_deref(),
                auth_error: debug.auth_error.as_deref(),
                auth_error_code: debug.auth_error_code.as_deref(),
                auth_recovery_followup_success: self
                    .auth_context
                    .retry_after_unauthorized
                    .then_some(error.is_none()),
                auth_recovery_followup_status: self
                    .auth_context
                    .retry_after_unauthorized
                    .then_some(status)
                    .flatten(),
            },
            &self.auth_env_telemetry,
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
        self.session_telemetry
            .record_websocket_event_with_transport(
                result,
                duration,
                Some(&self.logical_request_id),
            );
    }
}
