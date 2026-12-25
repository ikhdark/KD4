//! Response transport, provider and quota failures and their user-facing messages.

mod unexpected_status;
mod usage_limit;

use codex_network_types::RetryAfter;
use http::StatusCode;
use thiserror::Error;

pub use unexpected_status::UnexpectedResponseError;
pub use usage_limit::UsageLimitReachedError;

/// Provider-declared termination, distinct from a lost transport. The turn owner
/// must not replay an unchanged request or treat partial output as completion.
#[derive(Debug, Error)]
#[error("Incomplete response {response_id:?}, reason: {reason}")]
pub struct IncompleteResponse {
    pub response_id: Option<String>,
    pub reason: String,
    pub token_usage: Option<crate::protocol::TokenUsage>,
}

#[derive(Debug)]
pub struct ConnectionFailedError {
    pub message: String,
    pub status: Option<StatusCode>,
}

impl std::fmt::Display for ConnectionFailedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Connection failed: {}", self.message)
    }
}

/// A provider rejection or local before-write refusal proves no sampling was accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebsocketRecoveryReason {
    PreviousResponseNotFound,
    ConnectionLimitReached,
    ConnectionClosedBeforeDispatch,
    /// Close 1009 before any text proves a transport-size rejection, not accepted sampling.
    MessageTooLarge,
}

#[derive(Debug, Default)]
pub struct ResponseStreamFailed {
    pub message: String,
    pub status: Option<StatusCode>,
    pub request_id: Option<String>,
    /// The provider went silent beyond the idle or model-progress deadline.
    /// Silence provides no evidence that a dispatched request can be retried.
    pub idle_timeout: bool,
    /// The close code invites another connection. This describes the socket,
    /// not whether the model request was accepted or is safe to repeat.
    pub reconnectable_close: bool,
    /// Post-dispatch interruption identified by the response transport, not by
    /// parsing an error message or inferring that replay is safe.
    pub connection_interrupted: bool,
    /// RFC 6455 connection close code (1005 when the frame carried none).
    pub close_code: Option<u16>,
}

impl std::fmt::Display for ResponseStreamFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Error while reading the server response: {}{}",
            self.message,
            self.request_id
                .as_ref()
                .map(|id| format!(", request id: {id}"))
                .unwrap_or_default()
        )
    }
}

#[derive(Debug)]
pub struct RetryLimitReachedError {
    pub retry_after: Option<RetryAfter>,
    pub status: StatusCode,
    pub request_id: Option<String>,
}

impl std::fmt::Display for RetryLimitReachedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "exceeded retry limit, last status: {}{}",
            self.status,
            self.request_id
                .as_ref()
                .map(|id| format!(", request id: {id}"))
                .unwrap_or_default()
        )
    }
}
