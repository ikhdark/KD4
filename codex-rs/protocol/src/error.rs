use crate::ThreadId;
use crate::auth::KnownPlan;
use crate::auth::PlanType;
pub use crate::auth::RefreshTokenFailedError;
pub use crate::auth::RefreshTokenFailedReason;
use crate::exec_output::ExecToolCallOutput;
use crate::network_policy::NetworkPolicyDecisionPayload;
use crate::protocol::CodexErrorInfo;
use crate::protocol::ErrorEvent;
use crate::protocol::RateLimitReachedType;
use crate::protocol::RateLimitSnapshot;
use chrono::DateTime;
use chrono::Datelike;
use chrono::Local;
use chrono::Utc;
use codex_async_utils::CancelErr;
use codex_network_types::RetryAfter;
use http::StatusCode;
use serde::de::DeserializeSeed;
use serde::de::MapAccess;
use serde::de::SeqAccess;
use serde::de::Visitor;
use serde_json;
use std::io;
use thiserror::Error;
use tokio::task::JoinError;

pub type Result<T> = std::result::Result<T, CodexErr>;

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

/// Limit UI error messages to a reasonable size while keeping useful context.
const ERROR_MESSAGE_UI_MAX_BYTES: usize = 2 * 1024;

#[derive(Error, Debug)]
pub enum SandboxErr {
    /// Error from sandbox execution
    #[error(
        "sandbox denied exec error, exit code: {}, output: {}",
        .output.exit_code, bounded_exec_output(.output)
    )]
    Denied {
        output: Box<ExecToolCallOutput>,
        network_policy_decision: Option<NetworkPolicyDecisionPayload>,
    },

    /// Command timed out
    #[error("command timed out")]
    Timeout { output: Box<ExecToolCallOutput> },

    /// Command was killed by a signal
    #[error("command was killed by a signal")]
    Signal(i32),
}

#[derive(Error, Debug)]
pub enum CodexErr {
    #[error("turn aborted")]
    TurnAborted,

    /// Returned by ResponsesClient when the SSE stream disconnects or errors out **after** the HTTP
    /// handshake has succeeded but **before** it finished emitting `response.completed`.
    ///
    /// The Session loop treats this as a transient error and will automatically retry the turn.
    ///
    /// Optionally includes the original server deadline before retrying the turn.
    #[error("stream disconnected before completion: {0}")]
    Stream(String, Option<RetryAfter>),
    #[error("websocket request rejected: {message}")]
    WebsocketRejected {
        reason: WebsocketRecoveryReason,
        message: String,
        retry_after: Option<RetryAfter>,
    },
    #[error("{0}")]
    IncompleteResponse(Box<IncompleteResponse>),
    /// Terminal provider accounting is independent of the outcome's retry class.
    #[error("{source}")]
    TerminalResponse {
        source: Box<CodexErr>,
        response_id: Option<String>,
        token_usage: Option<crate::protocol::TokenUsage>,
    },
    #[error("provider error {code:?}: {message}")]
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
    /// The prepared MCP surface no longer belongs to the current auth scope.
    /// The sampling owner must recapture the step and rebuild advertised tools;
    /// replaying the unchanged prompt cannot repair this pre-dispatch refusal.
    #[error("MCP authentication changed while preparing tools")]
    McpAuthScopeChanged,
    #[error(
        "Codex ran out of room in the model's context window. Start a new thread or clear earlier history before retrying."
    )]
    ContextWindowExceeded,
    #[error("no thread with id: {0}")]
    ThreadNotFound(ThreadId),
    /// This update's SQLite metadata committed; retrying the mutation is not recovery.
    #[error("metadata committed for thread {thread_id}; Git compatibility intent {intent_id} is pending (projection outcome unknown: {outcome_unknown})")]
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
    /// Returned by run_command_stream when the child could not be spawned (its stdout/stderr pipes
    /// could not be captured). Analogous to the previous `CodexError::Spawn` variant.
    #[error("spawn failed: child stdout/stderr not captured")]
    Spawn,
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
    ServerOverloaded { retry_after: Option<RetryAfter> },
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
    /// Retry limit exceeded.
    #[error("{0}")]
    RetryLimit(RetryLimitReachedError),
    /// Agent loop died unexpectedly
    #[error("internal error; agent loop died unexpectedly")]
    InternalAgentDied,
    /// Sandbox error
    #[error("sandbox error: {0}")]
    Sandbox(#[from] SandboxErr),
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
    #[error(transparent)]
    TokioJoin(#[from] JoinError),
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

    /// Call only after observing terminal accounting, before outcome dispatch.
    pub fn into_response_error(self) -> Self {
        match self {
            Self::TerminalResponse { source, .. } => source.into_response_error(),
            other => other,
        }
    }

    /// A peer size rejection before any text can only recover on HTTP, not another socket.
    pub fn requires_http_fallback(&self) -> bool {
        matches!(self, Self::WebsocketRejected {
            reason: WebsocketRecoveryReason::MessageTooLarge,
            ..
        })
    }

    pub fn retry_after(&self) -> Option<RetryAfter> {
        match self {
            Self::TerminalResponse { source, .. } => source.retry_after(),
            Self::Stream(_, advice)
            | Self::WebsocketRejected { retry_after: advice, .. }
            | Self::ServerOverloaded {
                retry_after: advice,
            }
            | Self::InternalServerError {
                retry_after: advice,
            } => *advice,
            Self::UnexpectedStatus(error) | Self::RegionRestricted(error) => error.retry_after,
            Self::RetryLimit(error) => error.retry_after,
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
            | Self::ServerOverloaded { retry_after: slot }
            | Self::InternalServerError { retry_after: slot } => slot,
            Self::UnexpectedStatus(error) | Self::RegionRestricted(error) => &mut error.retry_after,
            Self::RetryLimit(error) => &mut error.retry_after,
            _ => return self,
        };
        *slot = advice.or(*slot);
        self
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            Self::TerminalResponse { source, .. } => source.is_retryable(),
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
            | CodexErr::Sandbox(_)
            | CodexErr::RetryLimit(_)
            | CodexErr::ContextWindowExceeded
            | CodexErr::ThreadNotFound(_)
            | CodexErr::GitCompatibilityPending { .. }
            | CodexErr::ResumeParentNotLoaded(_)
            | CodexErr::AgentLimitReached { .. }
            | CodexErr::Spawn
            | CodexErr::SessionConfiguredNotFirstEvent
            | CodexErr::UsageLimitReached(_)
            | CodexErr::CyberPolicy { .. }
            | CodexErr::TokioJoin(_) => false,
            CodexErr::UnexpectedStatus(error) => {
                let status = error.status;
                // These statuses report an unsupported request or protocol, not
                // temporary service failure. An upgrade rejection can still
                // recover through the bounded WebSocket-to-HTTP fallback.
                let unsupported = matches!(
                    status,
                    StatusCode::NOT_IMPLEMENTED | StatusCode::HTTP_VERSION_NOT_SUPPORTED
                );
                let websocket_upgrade = error.url.as_deref().is_some_and(|url| {
                    url.starts_with("ws://") || url.starts_with("wss://")
                });
                status == StatusCode::TOO_MANY_REQUESTS
                    || (status.is_server_error() && (!unsupported || websocket_upgrade))
            }
            CodexErr::Io(error) => is_retryable_io_kind(error.kind()),
            CodexErr::Json(error) => error.io_error_kind().is_some_and(is_retryable_io_kind),
            CodexErr::Stream(..)
            | CodexErr::McpAuthScopeChanged
            | CodexErr::WebsocketRejected { .. }
            | CodexErr::Timeout
            | CodexErr::RequestTimeout
            | CodexErr::ResponseStreamFailed(_)
            | CodexErr::ConnectionFailed(_)
            // Capacity failures use the turn owner's bounded, cancellable
            // backoff instead of immediately ending the turn and its agents.
            | CodexErr::ServerOverloaded { .. }
            | CodexErr::InternalServerError { .. }
            | CodexErr::InternalAgentDied => true,
        }
    }

    /// Minimal shim so that existing `e.downcast_ref::<CodexErr>()` checks continue to compile
    /// after replacing `anyhow::Error` in the return signature. This mirrors the behavior of
    /// `anyhow::Error::downcast_ref` but works directly on our concrete enum.
    pub fn downcast_ref<T: std::any::Any>(&self) -> Option<&T> {
        (self as &dyn std::any::Any).downcast_ref::<T>()
    }

    /// Translate core error to client-facing protocol error.
    pub fn to_codex_protocol_error(&self) -> CodexErrorInfo {
        match self {
            Self::TerminalResponse { source, .. } => source.to_codex_protocol_error(),
            CodexErr::ContextWindowExceeded => CodexErrorInfo::ContextWindowExceeded,
            CodexErr::UsageLimitReached(_)
            | CodexErr::QuotaExceeded
            | CodexErr::UsageNotIncluded => CodexErrorInfo::UsageLimitExceeded,
            CodexErr::ServerOverloaded { .. } => CodexErrorInfo::ServerOverloaded,
            CodexErr::CyberPolicy { .. } => CodexErrorInfo::CyberPolicy,
            CodexErr::RetryLimit(_) => CodexErrorInfo::ResponseTooManyFailedAttempts {
                http_status_code: self.http_status_code_value(),
            },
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
            | CodexErr::InternalAgentDied => CodexErrorInfo::InternalServerError,
            CodexErr::UnsupportedOperation(_)
            | CodexErr::InvalidRequest(_)
            | CodexErr::InvalidImageRequest()
            | CodexErr::ThreadNotFound(_)
            | CodexErr::ResumeParentNotLoaded(_)
            | CodexErr::AgentLimitReached { .. } => CodexErrorInfo::BadRequest,
            CodexErr::Sandbox(_) => CodexErrorInfo::SandboxError,
            _ => CodexErrorInfo::Other,
        }
    }

    pub fn to_error_event(&self, message_prefix: Option<String>) -> ErrorEvent {
        let error_message = self.to_string();
        let message: String = match message_prefix {
            Some(prefix) => format!("{prefix}: {error_message}"),
            None => error_message,
        };
        ErrorEvent {
            message,
            codex_error_info: Some(self.to_codex_protocol_error()),
        }
    }

    pub fn http_status_code_value(&self) -> Option<u16> {
        if let Self::TerminalResponse { source, .. } = self {
            return source.http_status_code_value();
        }
        let http_status_code = match self {
            // The API bridge reserves this variant for a provider HTTP 500.
            CodexErr::InternalServerError { .. } => Some(StatusCode::INTERNAL_SERVER_ERROR),
            CodexErr::RetryLimit(err) => Some(err.status),
            CodexErr::UnexpectedStatus(err) | CodexErr::RegionRestricted(err) => Some(err.status),
            CodexErr::ConnectionFailed(err) => err.status,
            CodexErr::ResponseStreamFailed(err) => err.status,
            _ => None,
        };
        http_status_code.as_ref().map(StatusCode::as_u16)
    }
}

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
    /// The provider went silent (an idle or model-progress timeout) rather
    /// than the stream breaking. Classification only: a post-dispatch stall is
    /// not evidence of an offline connection, so retry routing charges it to
    /// the bounded provider retry budget. Connection-recovery waits apply only
    /// to `ConnectionFailed`.
    pub idle_timeout: bool,
    /// The provider closed the stream with a code that invites another
    /// connection (load shedding, a node restart) rather than rejecting this
    /// request. Retry routing rebuilds the transport once before abandoning it,
    /// so one such close cannot degrade the rest of the session.
    pub reconnectable_close: bool,
    /// RFC 6455 connection close code when the provider sent a close frame
    /// (1005 when that frame carried no code). Retry routing keeps using
    /// `reconnectable_close`; only the reconnect delay distinguishes a normal
    /// or going-away close (1000/1001) from a restart or overload close.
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
pub struct UnexpectedResponseError {
    pub retry_after: Option<RetryAfter>,
    pub status: StatusCode,
    pub body: String,
    pub user_message: Option<String>,
    pub url: Option<String>,
    pub cf_ray: Option<String>,
    pub request_id: Option<String>,
    pub identity_authorization_error: Option<String>,
    pub identity_error_code: Option<String>,
}

const UNEXPECTED_RESPONSE_BODY_MAX_BYTES: usize = 1000;

/// Validate the full JSON body, keeping only the last error.message and
/// truncating it before allocating owned display text.
fn bounded_response_message(body: &str) -> Option<String> {
    #[derive(Clone, Copy)]
    enum Probe {
        Object(&'static str),
        Error,
        Message,
        Ignore,
    }

    impl<'de> DeserializeSeed<'de> for Probe {
        type Value = Option<String>;

        fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> std::result::Result<Self::Value, D::Error> {
            de.deserialize_any(self)
        }
    }

    struct Field(Option<&'static str>);

    impl<'de> DeserializeSeed<'de> for Field {
        type Value = bool;

        fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> std::result::Result<bool, D::Error> {
            de.deserialize_str(self)
        }
    }

    impl<'de> Visitor<'de> for Field {
        type Value = bool;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a response field name")
        }

        fn visit_str<E: serde::de::Error>(self, field: &str) -> std::result::Result<bool, E> {
            Ok(self.0 == Some(field))
        }
    }

    impl<'de> Visitor<'de> for Probe {
        type Value = Option<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON response")
        }

        fn visit_bool<E: serde::de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_i64<E: serde::de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_u64<E: serde::de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_f64<E: serde::de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_str<E: serde::de::Error>(self, msg: &str) -> std::result::Result<Self::Value, E> {
            let msg = msg.trim();
            Ok((matches!(self, Self::Message) && !msg.is_empty())
                .then(|| truncate_with_ellipsis(msg, UNEXPECTED_RESPONSE_BODY_MAX_BYTES)))
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> std::result::Result<Self::Value, M::Error> {
            let (key, selected) = match self {
                Self::Object(key) => (Some(key), Self::Error),
                Self::Error => (Some("message"), Self::Message),
                _ => (None, Self::Ignore),
            };
            let mut message = None;
            while let Some(matches) = map.next_key_seed(Field(key))? {
                let value = map.next_value_seed(if matches { selected } else { Self::Ignore })?;
                if matches {
                    message = value;
                }
            }
            Ok(message)
        }

        fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> std::result::Result<Self::Value, S::Error> {
            while seq.next_element_seed(Self::Ignore)?.is_some() {}
            Ok(None)
        }
    }

    let mut de = serde_json::Deserializer::from_str(body);
    let message = Probe::Object("error").deserialize(&mut de).ok()?;
    de.end().ok()?;
    message
}

impl UnexpectedResponseError {
    /// Prepare the default display text once when mapping an owned provider
    /// error. Explicit provider/customer messages still take precedence; the
    /// raw body remains available for diagnostics and classification.
    pub fn prepare_display(&mut self) {
        if self.user_message.is_none() {
            self.user_message = Some(format!(
                "unexpected status {}: {}",
                self.status,
                self.display_body()
            ));
        }
    }

    fn display_body(&self) -> String {
        if let Some(message) = bounded_response_message(&self.body) {
            return message;
        }
        let body = self.body.trim();
        if body.is_empty() {
            return "Unknown error".to_string();
        }

        truncate_with_ellipsis(body, UNEXPECTED_RESPONSE_BODY_MAX_BYTES)
    }
}

impl std::fmt::Display for UnexpectedResponseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(user_message) = &self.user_message {
            f.write_str(user_message)?;
        } else {
            write!(f, "unexpected status {}: {}", self.status, self.display_body())?;
        }
        if let Some(url) = &self.url {
            write!(f, ", url: {url}")?;
        }
        if let Some(cf_ray) = &self.cf_ray {
            write!(f, ", cf-ray: {cf_ray}")?;
        }
        if let Some(id) = &self.request_id {
            write!(f, ", request id: {id}")?;
        }
        if let Some(auth_error) = &self.identity_authorization_error {
            write!(f, ", auth error: {auth_error}")?;
        }
        if let Some(error_code) = &self.identity_error_code {
            write!(f, ", auth error code: {error_code}")?;
        }
        Ok(())
    }
}

impl std::error::Error for UnexpectedResponseError {}

fn truncate_with_ellipsis(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }

    let mut cut = max_bytes;
    while !text.is_char_boundary(cut) {
        cut = cut.saturating_sub(1);
    }
    let mut truncated = text[..cut].to_string();
    truncated.push_str("...");
    truncated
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

#[derive(Debug)]
pub struct UsageLimitReachedError {
    pub plan_type: Option<PlanType>,
    pub resets_at: Option<DateTime<Utc>>,
    pub rate_limits: Option<Box<RateLimitSnapshot>>,
    pub promo_message: Option<String>,
    pub rate_limit_reached_type: Option<RateLimitReachedType>,
}

impl std::fmt::Display for UsageLimitReachedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(rate_limit_reached_type) = self.rate_limit_reached_type {
            match rate_limit_reached_type {
                RateLimitReachedType::WorkspaceOwnerCreditsDepleted => {
                    return write!(
                        f,
                        "Your workspace is out of credits. Add credits to continue."
                    );
                }
                RateLimitReachedType::WorkspaceMemberCreditsDepleted => {
                    return write!(
                        f,
                        "Your workspace is out of credits. Ask your workspace owner to refill in order to continue."
                    );
                }
                RateLimitReachedType::WorkspaceOwnerUsageLimitReached => {
                    return write!(
                        f,
                        "You hit your spend cap set in your workspace. Increase your spend cap to continue."
                    );
                }
                RateLimitReachedType::WorkspaceMemberUsageLimitReached => {
                    return write!(
                        f,
                        "You hit your spend cap set by the owner of your workspace. Ask an owner to increase your spend cap to continue."
                    );
                }
                RateLimitReachedType::RateLimitReached => {
                    // Generic limits intentionally use the existing promo or plan copy below.
                }
            }
        }

        if let Some(limit_name) = self
            .rate_limits
            .as_ref()
            .and_then(|snapshot| snapshot.limit_name.as_deref())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            && !limit_name.eq_ignore_ascii_case("codex")
        {
            return write!(
                f,
                "You've hit your usage limit for {limit_name}. Switch to another model now,{}",
                retry_suffix_after_or(self.resets_at.as_ref())
            );
        }

        if let Some(promo_message) = &self.promo_message {
            return write!(
                f,
                "You've hit your usage limit. {promo_message},{}",
                retry_suffix_after_or(self.resets_at.as_ref())
            );
        }

        let message = match self.plan_type.as_ref() {
            Some(PlanType::Known(KnownPlan::Plus)) => format!(
                "You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/codex/settings/usage to purchase more credits{}",
                retry_suffix_after_or(self.resets_at.as_ref())
            ),
            Some(PlanType::Known(
                KnownPlan::Team
                | KnownPlan::SelfServeBusinessProLite
                | KnownPlan::SelfServeBusinessUsageBased
                | KnownPlan::Business
                | KnownPlan::Ent26
                | KnownPlan::EnterpriseCbpAutomation
                | KnownPlan::EnterpriseCbpUsageBased,
            )) => {
                format!(
                    "You've hit your usage limit. To get more access now, send a request to your admin{}",
                    retry_suffix_after_or(self.resets_at.as_ref())
                )
            }
            Some(PlanType::Known(KnownPlan::Free)) | Some(PlanType::Known(KnownPlan::Go)) => {
                format!(
                    "You've hit your usage limit. Upgrade to Plus to continue using Codex (https://chatgpt.com/explore/plus),{}",
                    retry_suffix_after_or(self.resets_at.as_ref())
                )
            }
            Some(PlanType::Known(KnownPlan::Pro | KnownPlan::ProLite | KnownPlan::ProMax)) => {
                format!(
                    "You've hit your usage limit. Visit https://chatgpt.com/codex/settings/usage to purchase more credits{}",
                    retry_suffix_after_or(self.resets_at.as_ref())
                )
            }
            Some(PlanType::Known(KnownPlan::Enterprise))
            | Some(PlanType::Known(KnownPlan::Edu)) => format!(
                "You've hit your usage limit.{}",
                retry_suffix(self.resets_at.as_ref())
            ),
            Some(PlanType::Unknown(_)) | None => format!(
                "You've hit your usage limit.{}",
                retry_suffix(self.resets_at.as_ref())
            ),
        };

        write!(f, "{message}")
    }
}

fn retry_suffix(resets_at: Option<&DateTime<Utc>>) -> String {
    if let Some(resets_at) = resets_at {
        let formatted = format_retry_timestamp(resets_at);
        format!(" Try again at {formatted}.")
    } else {
        " Try again later.".to_string()
    }
}

fn retry_suffix_after_or(resets_at: Option<&DateTime<Utc>>) -> String {
    if let Some(resets_at) = resets_at {
        let formatted = format_retry_timestamp(resets_at);
        format!(" or try again at {formatted}.")
    } else {
        " or try again later.".to_string()
    }
}

fn format_retry_timestamp(resets_at: &DateTime<Utc>) -> String {
    let local_reset = resets_at.with_timezone(&Local);
    let local_now = Utc::now().with_timezone(&Local);
    if local_reset.date_naive() == local_now.date_naive() {
        local_reset.format("%-I:%M %p").to_string()
    } else {
        let suffix = day_suffix(local_reset.day());
        local_reset
            .format(&format!("%b %-d{suffix}, %Y %-I:%M %p"))
            .to_string()
    }
}

fn day_suffix(day: u32) -> &'static str {
    match day {
        11..=13 => "th",
        _ => match day % 10 {
            1 => "st",
            2 => "nd", // codespell:ignore
            3 => "rd",
            _ => "th",
        },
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

fn bounded_exec_output(output: &ExecToolCallOutput) -> String {
    let lost = |stream: &crate::exec_output::StreamOutput<String>| {
        stream.truncated || stream.truncated_after_lines.is_some()
    };
    let (parts, truncated) = if !output.aggregated_output.text.trim().is_empty() {
        (
            [output.aggregated_output.text.as_str(), "", ""],
            lost(&output.aggregated_output),
        )
    } else {
        let stderr = output.stderr.text.trim();
        let stdout = output.stdout.text.trim();
        let separate_lost = lost(&output.stderr) || lost(&output.stdout);
        match (stderr.is_empty(), stdout.is_empty()) {
            (false, false) => ([stderr, "\n", stdout], separate_lost),
            (false, true) => ([output.stderr.text.as_str(), "", ""], separate_lost),
            (true, false) => ([output.stdout.text.as_str(), "", ""], separate_lost),
            (true, true) => (
                ["", "", ""],
                lost(&output.aggregated_output) || separate_lost,
            ),
        }
    };
    // Put producer loss before the retained fragment so a later UI head/tail
    // budget cannot hide it. This is independent of display-time shortening.
    const LOSS_MARKER: &str = "[output truncated by producer]\n";
    let budget =
        ERROR_MESSAGE_UI_MAX_BYTES.saturating_sub(if truncated { LOSS_MARKER.len() } else { 0 });
    let text = codex_utils_string::truncate_middle_chars_from_parts(&parts, budget);
    if truncated {
        format!("{LOSS_MARKER}{text}")
    } else {
        text
    }
}


