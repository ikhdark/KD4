//! Owns what an observer of one HTTP operation is told.

use crate::error::TransportError;
use http::StatusCode;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportPhase {
    EndpointResolution,
    ProxyResolution,
    ClientPoolSelection,
    DnsLookup,
    TcpConnect,
    TlsHandshake,
    ConnectionReuse,
    RequestUpload,
    ResponseHeaders,
}

impl TransportPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EndpointResolution => "endpoint_resolution",
            Self::ProxyResolution => "proxy_resolution",
            Self::ClientPoolSelection => "client_pool_selection",
            Self::DnsLookup => "dns_lookup",
            Self::TcpConnect => "tcp_connect",
            Self::TlsHandshake => "tls_handshake",
            Self::ConnectionReuse => "connection_reuse",
            Self::RequestUpload => "request_upload",
            Self::ResponseHeaders => "response_headers",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransportPhaseObservation {
    pub phase: TransportPhase,
    pub duration: Option<Duration>,
    pub wire_bytes: Option<u64>,
    pub provenance: &'static str,
    pub unavailable_reason: Option<&'static str>,
}

/// A snapshot from the transport retry-loop owner, not a physical dispatch count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryBudget {
    pub max_attempts: u128,
    pub attempts_started: u128,
    pub attempts_remaining: u128,
}

/// API-specific request telemetry.
pub trait RequestTelemetry: Send + Sync {
    /// The transport retry-loop owner's budget, including its initial attempt.
    /// No elapsed deadline is configured here; an outer deadline is unknown.
    /// Started invocations are not proof of physical dispatch or agent attempts.
    fn on_retry_budget(&self, _budget: RetryBudget) {}

    /// A retry policy decision, not proof another request was sent. Observers
    /// must not persist raw errors: bodies, headers and URLs may contain secrets.
    fn on_retry_scheduled(&self, _attempt: u64, _error: &TransportError, _delay: Duration) {}

    /// Actual wait, including an interrupted wait. `completed` does not imply dispatch.
    fn on_retry_wait_finished(&self, _attempt: u64, _duration: Duration, _completed: bool) {}

    /// Authentication/preparation finished; the client is handing the request
    /// to its transport. This is not proof of network or provider receipt.
    fn on_request_dispatched(&self) {}

    /// The zero-based retry-loop attempt that actually reached transport entry.
    /// Authentication-only failures do not call this. The default preserves
    /// existing observers that do not need physical retry identity.
    fn on_request_dispatched_attempt(&self, _attempt: u64) {
        self.on_request_dispatched();
    }

    /// The polled attempt was abandoned before headers/error were returned.
    /// No response status or provider usage is implied.
    fn on_request_cancelled(&self, attempt: u64, duration: Duration) {
        self.on_request(
            attempt,
            None,
            Some(&TransportError::Network("request cancelled".into())),
            duration,
        );
    }

    /// Called with truthful per-stage observations. Phases hidden inside the
    /// HTTP implementation are reported as unavailable instead of receiving a
    /// fabricated duration or reuse result.
    fn on_transport_phase(&self, _attempt: u64, _observation: TransportPhaseObservation) {}

    /// Only connector/socket-sourced endpoints; the opaque default driver
    /// emits no intervals rather than deriving them from application waits.
    fn on_transport_interval(&self, _attempt: u64,
        _observation: crate::transport::TransportIntervalObservation) {}

    /// Registers an independent delivery window before transport entry.
    /// Retaining the handle does not keep the interval observer itself alive.
    fn on_transport_observer_health(
        &self,
        _attempt: u64,
        _health: &std::sync::Arc<crate::transport::TransportObserverHealth>,
    ) {}

    /// Enriches an existing phase callback, not an additional telemetry event.
    fn on_transport_phase_with_timing(
        &self,
        attempt: u64,
        observation: TransportPhaseObservation,
        _timing: &crate::transport::TransportTiming,
        _headers: Option<&http::HeaderMap>,
    ) {
        self.on_transport_phase(attempt, observation);
    }

    /// Called once for each operation attempt.
    ///
    /// `attempt` is zero-based. The callback can observe failures before any
    /// bytes are sent, such as an authentication failure.
    fn on_request(
        &self,
        attempt: u64,
        status: Option<StatusCode>,
        error: Option<&TransportError>,
        duration: Duration,
    );
}
