use crate::rate_limits::RateLimitError;
use codex_http_client::TransportError;
use codex_http_client::RetryAfter;
use codex_protocol::error::provider_failure_text;
use codex_protocol::error::websocket_rejected_text;
use thiserror::Error;


#[derive(Debug, Error)]
pub enum ApiError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("stream error: {0}")]
    Stream(String),
    /// A dispatched response lost its WebSocket or exceeded its progress deadline.
    /// This does not establish whether the request is safe to replay.
    #[error("stream error: {0}")]
    WebsocketStreamInterrupted(String),
    /// WebSocket establishment failed before any model request was dispatched.
    #[error("websocket connection failed: {0}")]
    WebsocketConnect(String),
    #[error("{message}")]
    WebsocketClosed { code: Option<u16>, message: String },
    #[error("{0}")]
    IncompleteResponse(Box<codex_protocol::error::IncompleteResponse>),
    #[error("{source}")]
    TerminalResponse {
        source: Box<ApiError>,
        response_id: Option<String>,
        token_usage: Option<codex_protocol::protocol::TokenUsage>,
    },
    #[error("{}", provider_failure_text(.code, .message))]
    ProviderFailure {
        code: Option<String>,
        message: String,
    },
    #[error("context window exceeded")]
    ContextWindowExceeded,
    #[error("quota exceeded")]
    QuotaExceeded,
    #[error("usage not included")]
    UsageNotIncluded,
    #[error("retryable error: {message}")]
    Retryable {
        message: String,
        delay: Option<RetryAfter>,
    },
    #[error("{}", websocket_rejected_text(.message))]
    WebsocketRejected {
        reason: codex_protocol::error::WebsocketRecoveryReason,
        message: String,
        delay: Option<RetryAfter>,
    },
    #[error("rate limit: {0}")]
    RateLimit(String),
    #[error("invalid request: {message}")]
    InvalidRequest { message: String },
    /// One of the images of the request cannot be used. The provider does not say which.
    #[error("invalid image")]
    InvalidImage,
    #[error("cyber policy: {message}")]
    CyberPolicy { message: String },
    #[error("server overloaded")]
    ServerOverloaded { retry_after: Option<RetryAfter> },
}

/// The provider kept the socket open without progress until the deadline.
pub(crate) const MODEL_PROGRESS_TIMEOUT: &str = "model progress timeout waiting for websocket";
const WEBSOCKET_IDLE_TIMEOUT_PREFIX: &str = "idle timeout waiting for websocket after ";
const WEBSOCKET_IDLE_TIMEOUT_UNIT: &str = "ms";

pub(crate) fn websocket_idle_timeout(idle: std::time::Duration) -> String {
    format!(
        "{WEBSOCKET_IDLE_TIMEOUT_PREFIX}{}{WEBSOCKET_IDLE_TIMEOUT_UNIT}",
        idle.as_millis()
    )
}

impl ApiError {
    pub const DISPATCH_OUTCOME_UNKNOWN_CODE: &str = codex_protocol::error::DISPATCH_OUTCOME_UNKNOWN_CODE;
    pub const DISPATCH_CONNECTION_LOST_CODE: &str = codex_protocol::error::DISPATCH_CONNECTION_LOST_CODE;
    pub const SEARCH_DEADLINE_CODE: &str = "search_deadline_exceeded";
    pub const SEARCH_DECODE_DEADLINE_CODE: &str = "search_response_decode_deadline_exceeded";

    pub(crate) fn dispatch_connection_lost() -> Self {
        Self::ProviderFailure {
            code: Some(Self::DISPATCH_CONNECTION_LOST_CODE.into()),
            message: "The connection to the model dropped while the request was being sent.".into(),
        }
    }

    /// Whether the peer's close only ends the connection. Any other code is the server's own
    /// statement about the request or about itself.
    pub(crate) fn close_loses_connection(code: Option<u16>) -> bool {
        matches!(code, None | Some(1000 | 1001 | 1012 | 1013))
    }

    pub(crate) fn dispatch_outcome_unknown(message: String) -> Self {
        Self::ProviderFailure {
            code: Some(Self::DISPATCH_OUTCOME_UNKNOWN_CODE.into()),
            message,
        }
    }

    /// A complete frame violated the provider protocol; replay is not recovery.
    pub fn invalid_response(message: impl Into<String>) -> Self {
        Self::ProviderFailure {
            code: Some("invalid_response".to_string()),
            message: message.into(),
        }
    }
}

/// True when a stream-error message reports provider silence.
/// Post-dispatch stalls count against the generation retry budget.
pub fn is_stream_idle_timeout_message(message: &str) -> bool {
    // Match the producer's complete envelope, never quoted provider text such
    // as a policy-close reason that happens to mention a timeout.
    message == MODEL_PROGRESS_TIMEOUT
        || message
            .strip_prefix(WEBSOCKET_IDLE_TIMEOUT_PREFIX)
            .and_then(|duration| duration.strip_suffix(WEBSOCKET_IDLE_TIMEOUT_UNIT))
            .is_some_and(|duration| {
                !duration.is_empty() && duration.bytes().all(|byte| byte.is_ascii_digit())
            })
}

impl From<RateLimitError> for ApiError {
    fn from(err: RateLimitError) -> Self {
        Self::RateLimit(err.to_string())
    }
}
