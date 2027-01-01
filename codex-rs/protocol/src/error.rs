use crate::ThreadId;
pub use crate::auth::RefreshTokenFailedError;
pub use crate::auth::RefreshTokenFailedReason;
use crate::protocol::CodexErrorInfo;
use crate::protocol::ErrorEvent;
use crate::protocol::ReplayDisposition;
use codex_async_utils::CancelErr;
use codex_network_types::RetryAfter;
use http::StatusCode;
use serde_json;
use std::io;
use thiserror::Error;

mod response;

pub use response::{
    ConnectionFailedError, IncompleteResponse, ResponseStreamFailed,
    UnexpectedResponseError, UsageLimitReachedError, WebsocketRecoveryReason,
};

pub type Result<T> = std::result::Result<T, CodexErr>;

/// The provider ended a response stream without a terminal event.
pub const STREAM_CLOSED_BEFORE_COMPLETION: &str = "stream closed before response.completed";

fn is_retryable_io_kind(kind: io::ErrorKind) -> bool {
    // Do not replay an unchanged request to repair a local path, permission,
    // or data error. Keep unknown kinds retryable: auth recovery can carry a
    // transient transport error wrapped in io::ErrorKind::Other.
    !matches!(
        kind,
        io::ErrorKind::NotFound
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::AlreadyExists
            | io::ErrorKind::NotADirectory
            | io::ErrorKind::IsADirectory
            | io::ErrorKind::ReadOnlyFilesystem
            | io::ErrorKind::InvalidInput
            | io::ErrorKind::InvalidData
            | io::ErrorKind::Unsupported
    )
}

/// Code of a request that may have arrived, although nothing shows it. KD4 writes its message
/// for the user.
pub const DISPATCH_OUTCOME_UNKNOWN_CODE: &str = "dispatch_outcome_unknown";
/// The same, when the connection was seen to drop while the request was being sent.
pub const DISPATCH_CONNECTION_LOST_CODE: &str = "dispatch_connection_lost";

const CONNECTION_DROPPED: &str = "The connection to the model dropped in the middle of a reply.";

/// An unknown outcome proves nothing about the request, so the user decides about the next one.
const STOPPED_FOR_UNKNOWN_OUTCOME: &str = "KD4 stopped here because the request may already have run. Send “Continue” to go on.";

#[derive(Error, Debug)]
pub enum CodexErr {
    #[error("turn aborted")]
    TurnAborted,

    /// A stream ended before completion or reported a retryable failure.
    /// The error and any server deadline do not establish replay safety.
    #[error("stream disconnected before completion: {0}")]
    Stream(String, Option<RetryAfter>),
    #[error("{}", websocket_rejected_text(.message))]
    WebsocketRejected {
        reason: WebsocketRecoveryReason,
        message: String,
        retry_after: Option<RetryAfter>,
    },
    #[error("{0}")]
    IncompleteResponse(Box<IncompleteResponse>),
    /// The request may have reached the provider, but no terminal outcome was observed.
    #[error("The model request ended without a complete answer: {source}. It may have run, so it was not repeated automatically. Completed work is kept; continue the task to resume.")]
    ResponseDispatchOutcomeUnknown { source: Box<CodexErr> },
    /// Terminal provider accounting is independent of the outcome's retry class.
    #[error("{source}")]
    TerminalResponse {
        source: Box<CodexErr>,
        response_id: Option<String>,
        token_usage: Option<crate::protocol::TokenUsage>,
    },
    #[error("{}", provider_failure_text(.code, .message))]
    ProviderFailure {
        code: Option<String>,
        message: String,
    },
    /// Returned after the request transport has exhausted its retry policy on failures proven to
    /// have happened before dispatch. Outer response-stream loops must not retry this error again.
    #[error("request failed before dispatch after exhausting retries: {0}")]
    PreDispatchRetryExhausted(String),
    /// Returned when a request cannot be constructed. Repeating the same request cannot repair
    /// malformed request data, so outer response-stream loops must not retry this error.
    #[error("request could not be built: {0}")]
    RequestBuild(String),
    #[error(
        "Codex ran out of room in the model's context window. Start a new thread or clear earlier history before retrying."
    )]
    ContextWindowExceeded,
    #[error("no thread with id: {0}")]
    ThreadNotFound(ThreadId),
    /// This update's SQLite metadata committed; retrying the mutation is not recovery.
    #[error("{}", git_compatibility_pending_text(.thread_id, *.intent_id, *.outcome_unknown))]
    GitCompatibilityPending {
        thread_id: ThreadId,
        intent_id: i64,
        outcome_unknown: bool,
    },
    #[error("child instruction recovery is blocked: parent {0} must be loaded before resuming its child (no thread with id: {0})")]
    ResumeParentNotLoaded(ThreadId),
    #[error("agent thread limit reached")]
    AgentLimitReached { max_threads: usize },
    #[error("session configured event was not the first event in the stream")]
    SessionConfiguredNotFirstEvent,
    /// Returned by run_command_stream when the spawned child process timed out (10s).
    #[error("timeout waiting for child process to exit")]
    Timeout,
    #[error("request timed out")]
    RequestTimeout,
    /// Returned by run_command_stream when the user pressed Ctrl-C (SIGINT). Session uses this to
    /// surface a polite FunctionCallOutput back to the model instead of crashing the CLI.
    #[error("interrupted (Ctrl-C)")]
    Interrupted,
    /// Unexpected HTTP status code.
    #[error("{0}")]
    UnexpectedStatus(UnexpectedResponseError),
    /// A permanent access denial for a region where the service is unavailable.
    #[error("{0}")]
    RegionRestricted(UnexpectedResponseError),
    /// Invalid request.
    #[error("{0}")]
    InvalidRequest(String),
    /// A rejected final is recoverable by a later turn, not a fatal session
    /// error or permission for automatic transport retries after repair ends.
    #[error("Final response validation failed: {0}")]
    FinalResponseValidation(serde_json::Value),
    /// Invalid image.
    #[error("The provided image data is invalid. Remove or replace the image and try again.")]
    InvalidImageRequest(),
    #[error("{0}")]
    UsageLimitReached(UsageLimitReachedError),
    #[error("Selected model is at capacity. Please try a different model.")]
    ServerOverloaded {
        retry_after: Option<RetryAfter>,
        /// The provider refused the request without any output or usage, so
        /// repeating it cannot repeat work.
        refused_before_output: bool,
    },
    #[error("{message}")]
    CyberPolicy { message: String },
    #[error("{0}")]
    ResponseStreamFailed(ResponseStreamFailed),
    #[error("{0}")]
    ConnectionFailed(ConnectionFailedError),
    #[error("Quota exceeded. Check your plan and billing details.")]
    QuotaExceeded,
    #[error(
        "To use Codex with your ChatGPT plan, upgrade to Plus: https://chatgpt.com/explore/plus."
    )]
    UsageNotIncluded,
    #[error("We're currently experiencing high demand, which may cause temporary errors.")]
    InternalServerError { retry_after: Option<RetryAfter> },
    /// Agent loop died unexpectedly
    #[error("internal error; agent loop died unexpectedly")]
    InternalAgentDied,
    /// `InternalAgentDied` with its cause known: the runtime ended after its
    /// live event stream closed on incomplete delivery, and `reason` names
    /// that closure. Classified exactly like `InternalAgentDied`.
    #[error("agent runtime ended after its live event stream closed early ({reason}); completed work remains in durable thread history")]
    AgentDeliveryIncomplete { reason: &'static str },
    #[error("unsupported operation: {0}")]
    UnsupportedOperation(String),
    #[error("{0}")]
    RefreshTokenFailed(RefreshTokenFailedError),
    #[error("Fatal error: {0}")]
    Fatal(String),
    // -----------------------------------------------------------------
    // Automatic conversions for common external error types
    // -----------------------------------------------------------------
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    EnvVar(EnvVarError),
}

impl From<CancelErr> for CodexErr {
    fn from(_: CancelErr) -> Self {
        CodexErr::TurnAborted
    }
}

impl CodexErr {
    pub fn terminal_usage(&self) -> Option<&Option<crate::protocol::TokenUsage>> {
        match self {
            Self::IncompleteResponse(response) => Some(&response.token_usage),
            Self::TerminalResponse { token_usage, .. } => Some(token_usage),
            _ => None,
        }
    }

    pub fn terminal_response_id(&self) -> Option<&str> {
        match self {
            Self::IncompleteResponse(response) => response.response_id.as_deref(),
            Self::TerminalResponse { response_id, .. } => response_id.as_deref(),
            _ => None,
        }
    }

    /// The request may have reached the provider, so nothing may send it again by itself.
    pub fn is_outcome_unknown(&self) -> bool {
        matches!(self, Self::ResponseDispatchOutcomeUnknown { .. })
    }

    /// Whether the response endpoint observed a post-dispatch transport
    /// interruption. Call on stream errors before unwrapping terminal accounting;
    /// a provider terminal result never authorizes continuation or replay.
    pub fn is_response_connection_interrupted(&self) -> bool {
        matches!(self, Self::ResponseStreamFailed(error) if error.connection_interrupted)
    }

    /// Whether the connection to the model was lost. Silence is not a lost connection, and
    /// an error that the provider reported did arrive.
    pub fn is_connection_lost(&self) -> bool {
        match self {
            Self::ResponseStreamFailed(error) => error.connection_interrupted && !error.idle_timeout,
            Self::ProviderFailure { code, .. } => code.as_deref() == Some(DISPATCH_CONNECTION_LOST_CODE),
            Self::ResponseDispatchOutcomeUnknown { source } => source.is_connection_lost(),
            _ => false,
        }
    }

    /// Call only after observing terminal accounting, before outcome dispatch.
    pub fn into_response_error(self) -> Self {
        match self {
            Self::TerminalResponse { source, .. } => source.into_response_error(),
            other => other,
        }
    }

    /// The provider had no capacity and did no work, so the request may be sent again.
    pub fn is_overload_refusal(&self) -> bool {
        match self {
            Self::TerminalResponse { source, .. } => source.is_overload_refusal(),
            Self::ServerOverloaded { refused_before_output, .. } => *refused_before_output,
            _ => false,
        }
    }

    pub fn retry_after(&self) -> Option<RetryAfter> {
        match self {
            Self::TerminalResponse { source, .. } => source.retry_after(),
            Self::Stream(_, advice)
            | Self::WebsocketRejected { retry_after: advice, .. }
            | Self::ServerOverloaded {
                retry_after: advice,
                ..
            }
            | Self::InternalServerError {
                retry_after: advice,
            } => *advice,
            Self::UnexpectedStatus(error) | Self::RegionRestricted(error) => error.retry_after,
            _ => None,
        }
    }

    /// Prefer the original HTTP deadline over later provider-body advice.
    pub fn with_retry_after(mut self, advice: Option<RetryAfter>) -> Self {
        if let Self::TerminalResponse {
            source,
            response_id,
            token_usage,
        } = self
        {
            return Self::TerminalResponse {
                source: Box::new(source.with_retry_after(advice)),
                response_id,
                token_usage,
            };
        }
        let slot = match &mut self {
            Self::Stream(_, slot)
            | Self::WebsocketRejected { retry_after: slot, .. }
            | Self::ServerOverloaded { retry_after: slot, .. }
            | Self::InternalServerError { retry_after: slot } => slot,
            Self::UnexpectedStatus(error) | Self::RegionRestricted(error) => &mut error.retry_after,
            _ => return self,
        };
        *slot = advice.or(*slot);
        self
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            Self::TerminalResponse { .. } | Self::ResponseDispatchOutcomeUnknown { .. } => false,
            Self::WebsocketRejected { reason, .. } => {
                *reason != WebsocketRecoveryReason::MessageTooLarge
            }
            CodexErr::TurnAborted
            | CodexErr::Interrupted
            | CodexErr::EnvVar(_)
            | CodexErr::Fatal(_)
            | CodexErr::PreDispatchRetryExhausted(_)
            | CodexErr::RequestBuild(_)
            | CodexErr::RegionRestricted(_)
            | CodexErr::UsageNotIncluded
            | CodexErr::QuotaExceeded
            | CodexErr::InvalidImageRequest()
            | CodexErr::InvalidRequest(_)
            | CodexErr::FinalResponseValidation(_)
            | CodexErr::IncompleteResponse(_)
            | CodexErr::ProviderFailure { .. }
            | CodexErr::RefreshTokenFailed(_)
            | CodexErr::UnsupportedOperation(_)
            | CodexErr::ContextWindowExceeded
            | CodexErr::ThreadNotFound(_)
            | CodexErr::GitCompatibilityPending { .. }
            | CodexErr::ResumeParentNotLoaded(_)
            | CodexErr::AgentLimitReached { .. }
            | CodexErr::SessionConfiguredNotFirstEvent
            | CodexErr::UsageLimitReached(_)
            | CodexErr::CyberPolicy { .. } => false,
            CodexErr::UnexpectedStatus(error) => {
                let status = error.status;
                // An unsupported protocol or endpoint is not a transient outage.
                status == StatusCode::TOO_MANY_REQUESTS
                    || (status.is_server_error()
                        && !matches!(
                            status,
                            StatusCode::NOT_IMPLEMENTED | StatusCode::HTTP_VERSION_NOT_SUPPORTED
                        ))
            }
            CodexErr::Io(error) => is_retryable_io_kind(error.kind()),
            CodexErr::Json(error) => error.io_error_kind().is_some_and(is_retryable_io_kind),
            CodexErr::Stream(..)
            | CodexErr::Timeout
            | CodexErr::RequestTimeout
            | CodexErr::ResponseStreamFailed(_)
            | CodexErr::ConnectionFailed(_)
            // Capacity failures use the turn owner's bounded, cancellable
            // backoff instead of immediately ending the turn and its agents.
            | CodexErr::ServerOverloaded { .. }
            | CodexErr::InternalServerError { .. }
            | CodexErr::InternalAgentDied
            | CodexErr::AgentDeliveryIncomplete { .. } => true,
        }
    }

    /// Translate core error to client-facing protocol error.
    pub fn to_codex_protocol_error(&self) -> CodexErrorInfo {
        match self {
            Self::TerminalResponse { source, .. }
            | Self::ResponseDispatchOutcomeUnknown { source } => source.to_codex_protocol_error(),
            CodexErr::ContextWindowExceeded => CodexErrorInfo::ContextWindowExceeded,
            CodexErr::UsageLimitReached(_)
            | CodexErr::QuotaExceeded
            | CodexErr::UsageNotIncluded => CodexErrorInfo::UsageLimitExceeded,
            CodexErr::ServerOverloaded { .. } => CodexErrorInfo::ServerOverloaded,
            CodexErr::CyberPolicy { .. } => CodexErrorInfo::CyberPolicy,
            // Throttling is retryable, so it reaches a client only after the
            // turn owner spent its retry budget on it.
            CodexErr::UnexpectedStatus(error) if error.status == StatusCode::TOO_MANY_REQUESTS => {
                CodexErrorInfo::ResponseTooManyFailedAttempts {
                    http_status_code: self.http_status_code_value(),
                }
            }
            CodexErr::ConnectionFailed(_) => CodexErrorInfo::HttpConnectionFailed {
                http_status_code: self.http_status_code_value(),
            },
            CodexErr::ResponseStreamFailed(_) => CodexErrorInfo::ResponseStreamConnectionFailed {
                http_status_code: self.http_status_code_value(),
            },
            CodexErr::RefreshTokenFailed(_) => CodexErrorInfo::Unauthorized,
            CodexErr::SessionConfiguredNotFirstEvent
            | CodexErr::InternalServerError { .. }
            | CodexErr::InternalAgentDied
            | CodexErr::AgentDeliveryIncomplete { .. } => CodexErrorInfo::InternalServerError,
            CodexErr::UnsupportedOperation(_)
            | CodexErr::InvalidRequest(_)
            | CodexErr::InvalidImageRequest()
            | CodexErr::ThreadNotFound(_)
            | CodexErr::ResumeParentNotLoaded(_)
            | CodexErr::AgentLimitReached { .. } => CodexErrorInfo::BadRequest,
            _ => CodexErrorInfo::Other,
        }
    }

    /// Transport diagnostics are not replay advice. Only an explicit stop
    /// survives the projection; absence does not authorize a new request.
    fn replay_disposition(&self) -> Option<ReplayDisposition> {
        match self {
            Self::ResponseDispatchOutcomeUnknown { .. } => {
                Some(ReplayDisposition::DoNotReplayOutcomeUnknown)
            }
            Self::TerminalResponse { source, .. } => source.replay_disposition(),
            _ => None,
        }
    }

    pub fn to_error_event(&self, message_prefix: Option<String>) -> ErrorEvent {
        let error_message = self.client_message();
        let message: String = match message_prefix {
            Some(prefix) => format!("{prefix}: {error_message}"),
            None => error_message,
        };
        ErrorEvent {
            message,
            codex_error_info: Some(self.to_codex_protocol_error()),
            replay_disposition: self.replay_disposition(),
        }
    }

    /// What a person reads. Logs keep the transport detail of the error itself.
    fn client_message(&self) -> String {
        match self {
            Self::ResponseDispatchOutcomeUnknown { source } => {
                let cause = match source.as_ref() {
                    // No provider reported these, so their text needs no such label.
                    Self::ProviderFailure { code: Some(code), message }
                        if [DISPATCH_OUTCOME_UNKNOWN_CODE, DISPATCH_CONNECTION_LOST_CODE]
                            .contains(&code.as_str()) => message.clone(),
                    source if source.is_connection_lost() => CONNECTION_DROPPED.to_owned(),
                    source => source.client_message(),
                };
                let stop = if cause.ends_with(['.', '!', '?']) { "" } else { "." };
                format!("{cause}{stop} {STOPPED_FOR_UNKNOWN_OUTCOME}")
            }
            Self::TerminalResponse { source, .. } => source.client_message(),
            _ => self.to_string(),
        }
    }

    pub fn http_status_code_value(&self) -> Option<u16> {
        if let Self::TerminalResponse { source, .. } | Self::ResponseDispatchOutcomeUnknown { source } = self {
            return source.http_status_code_value();
        }
        let http_status_code = match self {
            // The API bridge reserves this variant for a provider HTTP 500.
            CodexErr::InternalServerError { .. } => Some(StatusCode::INTERNAL_SERVER_ERROR),
            CodexErr::UnexpectedStatus(err) | CodexErr::RegionRestricted(err) => Some(err.status),
            CodexErr::ConnectionFailed(err) => err.status,
            _ => None,
        };
        http_status_code.as_ref().map(StatusCode::as_u16)
    }
}

#[derive(Debug)]
pub struct EnvVarError {
    /// Name of the environment variable that is missing.
    pub var: String,
    /// Optional instructions to help the user get a valid value for the
    /// variable and set it.
    pub instructions: Option<String>,
}

impl std::fmt::Display for EnvVarError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Missing environment variable: `{}`.", self.var)?;
        if let Some(instructions) = &self.instructions {
            write!(f, " {instructions}")?;
        }
        Ok(())
    }
}

/// Text of a coded failure that the provider reported.
pub fn provider_failure_text(code: &Option<String>, message: &str) -> String {
    format!("provider error {code:?}: {message}")
}

/// Text of a request that the provider refused over the WebSocket.
pub fn websocket_rejected_text(message: &str) -> String {
    format!("websocket request rejected: {message}")
}

/// Text of a metadata update that committed before its Git compatibility projection.
pub fn git_compatibility_pending_text(
    thread_id: &ThreadId,
    intent_id: i64,
    outcome_unknown: bool,
) -> String {
    format!("metadata committed for thread {thread_id}; Git compatibility intent {intent_id} is pending (projection outcome unknown: {outcome_unknown})")
}
