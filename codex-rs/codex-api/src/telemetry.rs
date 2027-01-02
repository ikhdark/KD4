//! The WebSocket telemetry interface.

mod http_attempts;

use crate::endpoint::ResponseSilence;
use crate::error::ApiError;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Error;
use tokio_tungstenite::tungstenite::Message;
pub(crate) use http_attempts::run_with_request_telemetry;
pub(crate) use http_attempts::run_with_request_telemetry_non_idempotent;

/// Content-free, admitted provider control event. Receipt time is NOT server execution time.
#[derive(Debug)]
pub struct ProviderObservation {
    pub phase: &'static str,
    pub response_id: Option<String>,
    /// Provider-reported label for this event, not a dispatch or billing fact.
    pub response_service_tier: Option<String>,
    pub response_service_tier_invalid: bool,
    /// Bounded provider-reported comparison outcome, never inferred from usage.
    pub prompt_cache_diagnostics: Option<serde_json::Value>,
    pub prompt_cache_diagnostics_invalid: bool,
    /// Bounded input eligibility observation from an admitted terminal response.
    pub reasoning_input: Option<serde_json::Value>,
    /// Allowlisted numeric usage fields, never a computed subscription charge.
    pub billing: Option<serde_json::Value>,
    /// Bounded server-reported timing (`server_timing` phase only); never client-measured.
    pub server_timing: Option<serde_json::Value>,
    pub server_timing_invalid: bool,
    /// Client socket timestamps, finalized only on an admitted terminal frame.
    pub ingress_process_us: Option<Box<crate::ResponseIngress>>,
    pub created_at: Option<f64>,
    pub completed_at: Option<f64>,
    pub safety_buffering: bool,
    pub invalid_source_fields: bool,
    /// Provider-identified tokens in one admitted output-text delta. Never chunks.
    pub output_token_receipts: Option<u64>,
    pub token_receipts_complete: bool,
    pub reported_output_tokens: Option<u64>,
    /// Optional provider extension; bounded, content-free receipts, not token estimates.
    pub scoped_token_receipt: Option<serde_json::Value>,
    /// A receipt was present but did not pass validation; no raw data is retained.
    pub scoped_token_receipt_invalid: bool,
    pub reported_reasoning_tokens: Option<u64>,
    pub text_token_receipts_complete: bool,
    pub text_delta_bytes: u64,
    pub text_final_bytes: u64,
}

/// Telemetry for Responses WebSocket transport.
pub trait WebsocketTelemetry: Send + Sync {
    /// Published before reading the first frame, even if no terminal frame follows.
    fn on_response_ingress(&self, _ingress: crate::ResponseIngressTracker) {}

    fn on_provider_observation(&self, _observation: ProviderObservation) {}

    /// Fresh parsed response evidence; never called for replayed handshake metadata.
    fn on_response_event(&self) {}

    /// A lifecycle-admitted response.created with a valid nested response ID.
    /// Called by the owning request stream before relaying the frame's events.
    fn on_response_created(&self) {}

    /// A response went quiet long enough to probe the connection, or timed out. Reports of the
    /// same silence grow until it recovers or ends the response.
    fn on_response_silence(&self, _silence: ResponseSilence) {}

    /// Stable local connection correlation, not a provider receipt or credential.
    fn logical_transport_id(&self) -> Option<&str> {
        None
    }

    /// Only when the pump or admission owner proves that no request was sent.
    /// The send wait, cancellation or a missing acknowledgement alone is not proof.
    fn on_ws_request_not_sent(&self) {}

    fn on_ws_request(&self, duration: Duration, error: Option<&ApiError>, connection_reused: bool);

    /// Connection metrics only. Pre-write data goes here instead of a response poll.
    fn on_ws_connection_event(
        &self,
        _result: &Result<Option<Result<Message, Error>>, ApiError>,
        _duration: Duration,
    ) {
    }

    fn on_ws_event(
        &self,
        result: &Result<Option<Result<Message, Error>>, ApiError>,
        duration: Duration,
    );

    /// Raw carrier receipt-to-dequeue time (including a wait for staging space),
    /// not a server timing or a decoded-event delivery delay.
    fn on_ws_event_with_ingress(
        &self,
        result: &Result<Option<Result<Message, Error>>, ApiError>,
        poll_duration: Duration,
        _raw_ingress_residence: Option<Duration>,
    ) {
        self.on_ws_event(result, poll_duration);
    }
}
