//! Owns what an observer of one HTTP operation is told.

use crate::error::TransportError;
use http::StatusCode;
use std::time::Duration;

/// API-specific request telemetry. `attempt` counts from zero.
///
/// Observers must not persist raw errors: bodies, headers and URLs may contain
/// secrets.
pub trait RequestTelemetry: Send + Sync {
    /// Called once for each finished attempt. It can observe failures before
    /// any bytes are sent, such as an authentication failure.
    fn on_request(
        &self,
        attempt: u64,
        status: Option<StatusCode>,
        error: Option<&TransportError>,
        duration: Duration,
    );

    /// The attempt was abandoned before headers or an error were returned.
    /// No response status or provider usage is implied.
    fn on_request_cancelled(&self, attempt: u64, duration: Duration);
}
