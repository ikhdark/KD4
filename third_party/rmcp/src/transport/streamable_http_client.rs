use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    task::{Poll, ready},
    time::Duration,
};

pub use super::common::client_side_sse::SseEventTooLarge;
use futures::{
    Stream, StreamExt,
    future::BoxFuture,
    stream::{BoxStream, FuturesUnordered},
};
use http::{HeaderName, HeaderValue, StatusCode};
pub use sse_stream::Error as SseError;
use sse_stream::Sse;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::common::client_side_sse::{
    DEFAULT_MAX_SSE_EVENT_SIZE, ExponentialBackoff, ReconnectErrorDisposition, SSE_POLL_BUDGET,
    SseRetryPolicy, SseStreamReconnect, decode_message_event, is_malformed_message,
};
use crate::{
    RoleClient,
    model::{
        ClientJsonRpcMessage, ClientNotification, ClientRequest, ConstString, ErrorData,
        GetExtensions, GetMeta, InitializedNotification, JsonObject, ProtocolVersion, RequestId,
        ServerJsonRpcMessage, ServerResult,
    },
    service::InboundStreamOrigin,
    transport::{
        common::{client_side_sse::SseAutoReconnectStream, mcp_headers},
        worker::{
            RequestCancellationRegistration, Worker, WorkerQuitReason, WorkerSendRequest,
            WorkerTransport,
        },
    },
};

type BoxedSseStream = BoxStream<'static, Result<Sse, SseError>>;
type QueuedSseMessage = (ServerJsonRpcMessage, Option<ProtocolVersion>);
enum SseTaskOrigin {
    Listener,
    Response(Option<RequestId>),
    Unknown,
}
type SseTaskResult<E> = (SseTaskOrigin, Result<(), StreamableHttpError<E>>);
const SESSION_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_MAX_ACTIVE_RESPONSE_STREAMS: usize = 256;
const MAX_TRACKED_SESSION_CALLBACKS: usize = 1024;

fn build_request_headers(
    base: &HashMap<HeaderName, HeaderValue>,
    message: &ClientJsonRpcMessage,
    tool_cache: &ToolHeaderCache,
    version: &ProtocolVersion,
) -> Result<HashMap<HeaderName, HeaderValue>, String> {
    let mut headers = base.clone();
    if *version < ProtocolVersion::STANDARD_HEADERS {
        return Ok(headers);
    }
    let (method, name, arguments) = match message {
        ClientJsonRpcMessage::Request(request) => {
            use ClientRequest::*;
            #[allow(deprecated)]
            let name = match &request.request {
                CallToolRequest(r) => Some(r.params.name.as_ref()),
                GetPromptRequest(r) => Some(r.params.name.as_str()),
                ReadResourceRequest(r) => Some(r.params.uri.as_str()),
                SubscribeRequest(r) => Some(r.params.uri.as_str()),
                UnsubscribeRequest(r) => Some(r.params.uri.as_str()),
                GetTaskRequest(r) => Some(r.params.task_id.as_str()),
                UpdateTaskRequest(r) => Some(r.params.task_id.as_str()),
                CancelTaskRequest(r) => Some(r.params.task_id.as_str()),
                CustomRequest(r) => mcp_headers::extract_name(&r.method, r.params.as_ref()),
                _ => None,
            };
            let arguments = match &request.request {
                CallToolRequest(r) => r.params.arguments.as_ref(),
                CustomRequest(r) if r.method == "tools/call" => r
                    .params
                    .as_ref()
                    .and_then(|p| p.get("arguments"))
                    .and_then(serde_json::Value::as_object),
                _ => None,
            };
            (request.request.method(), name, arguments)
        }
        ClientJsonRpcMessage::Notification(notification) => {
            use ClientNotification::*;
            let (method, name, arguments) = match &notification.notification {
                CancelledNotification(n) => (n.method.as_str(), None, None),
                ProgressNotification(n) => (n.method.as_str(), None, None),
                InitializedNotification(n) => (n.method.as_str(), None, None),
                RootsListChangedNotification(n) => (n.method.as_str(), None, None),
                CustomNotification(n) => (
                    n.method.as_str(),
                    mcp_headers::extract_name(&n.method, n.params.as_ref()),
                    n.params
                        .as_ref()
                        .and_then(|p| p.get("arguments"))
                        .and_then(serde_json::Value::as_object),
                ),
            };
            (method, name, arguments)
        }
        _ => return Ok(headers),
    };
    let schema = (method == "tools/call")
        .then_some(name)
        .flatten()
        .and_then(|name| tool_cache.get(name))
        .map(Arc::as_ref);
    headers.extend(mcp_headers::standard_headers(
        method, name, arguments, schema,
    )?);
    Ok(headers)
}

fn request_version_headers(
    base: &HashMap<HeaderName, HeaderValue>,
    message: &ClientJsonRpcMessage,
    fallback: &ProtocolVersion,
    tool_cache: &ToolHeaderCache,
) -> Result<(ProtocolVersion, HashMap<HeaderName, HeaderValue>), String> {
    let version = match message {
        ClientJsonRpcMessage::Request(request) => request
            .request
            .get_meta()
            .protocol_version()
            .unwrap_or_else(|| fallback.clone()),
        _ => fallback.clone(),
    };
    let mut headers = build_request_headers(base, message, tool_cache, &version)?;
    if let Ok(value) = HeaderValue::from_str(version.as_str()) {
        headers.insert(HeaderName::from_static("mcp-protocol-version"), value);
    }
    Ok((version, headers))
}

#[derive(Default)]
struct ToolHeaderCache {
    complete: HashMap<String, Arc<JsonObject>>,
    current_pages: HashMap<String, Arc<JsonObject>>,
    in_flight: HashMap<RequestId, (u64, Option<String>)>,
    issued_generation: u64,
    active_generation: u64,
    next_cursor: Option<String>,
}

impl ToolHeaderCache {
    fn get(&self, name: &str) -> Option<&Arc<JsonObject>> {
        self.current_pages
            .get(name)
            .or_else(|| self.complete.get(name))
    }

    fn track(&mut self, message: &ClientJsonRpcMessage, version: &ProtocolVersion) {
        if version < &ProtocolVersion::STANDARD_HEADERS {
            return;
        }
        if let ClientJsonRpcMessage::Request(request) = message
            && let ClientRequest::ListToolsRequest(list) = &request.request
        {
            let cursor = list
                .params
                .as_ref()
                .and_then(|params| params.cursor.clone());
            self.track_page(request.id.clone(), cursor);
        }
    }

    fn track_page(&mut self, id: RequestId, cursor: Option<String>) {
        let generation = if cursor.is_none() {
            self.issued_generation += 1;
            self.issued_generation
        } else {
            self.active_generation
        };
        self.in_flight.insert(id, (generation, cursor));
    }

    fn handle(&mut self, message: &mut ServerJsonRpcMessage, version: &ProtocolVersion) {
        use crate::model::ServerNotification::ToolListChangedNotification;
        if let ServerJsonRpcMessage::Notification(notification) = message
            && matches!(&notification.notification, ToolListChangedNotification(_))
        {
            *self = Self::default();
            return;
        }
        if version < &ProtocolVersion::STANDARD_HEADERS {
            return;
        }
        let ServerJsonRpcMessage::Response(response) = message else {
            if let ServerJsonRpcMessage::Error(error) = message
                && let Some(id) = &error.id
            {
                self.remove_page(id);
            }
            return;
        };
        let page = self.remove_page(&response.id);
        let ServerResult::ListToolsResult(list) = &mut response.result else {
            return;
        };
        let update = match &page {
            Some((generation, None)) if *generation > self.active_generation => {
                self.active_generation = *generation;
                self.current_pages.clear();
                true
            }
            Some((generation, Some(cursor))) => {
                *generation == self.active_generation && self.next_cursor.as_ref() == Some(cursor)
            }
            _ => false,
        };
        list.tools.retain(|tool| {
            let validity = mcp_headers::validate_param_header_annotations(&tool.input_schema);
            if update {
                // A redefinition supersedes the old schema even if the new
                // schema is rejected or has no annotated arguments.
                self.complete.remove(tool.name.as_ref());
                self.current_pages.remove(tool.name.as_ref());
                if validity.is_ok() && mcp_headers::has_param_header_annotations(&tool.input_schema) {
                    self.current_pages.insert(tool.name.to_string(), tool.input_schema.clone());
                }
            }
            if let Err(reason) = validity {
                tracing::warn!(tool = %tool.name, "rejecting invalid x-mcp-header annotations: {reason}");
                false
            } else {
                true
            }
        });
        if update {
            self.next_cursor.clone_from(&list.next_cursor);
            if self.next_cursor.is_none() {
                self.complete = std::mem::take(&mut self.current_pages);
            }
        }
    }

    fn remove_page(&mut self, id: &RequestId) -> Option<(u64, Option<String>)> {
        self.in_flight.remove(id).or_else(|| {
            let id = RequestId::Number(id.numeric_string_value()?);
            self.in_flight.remove(&id)
        })
    }
}

fn negotiate_version_headers(
    init_response: &ServerJsonRpcMessage,
    base: HashMap<HeaderName, HeaderValue>,
) -> (ProtocolVersion, HashMap<HeaderName, HeaderValue>) {
    let mut version = ProtocolVersion::default();
    let mut headers = base;
    if let ServerJsonRpcMessage::Response(response) = init_response
        && let ServerResult::InitializeResult(init_result) = &response.result
    {
        version = init_result.protocol_version.clone();
        // HeaderName::from_static requires lowercase
        if let Ok(hv) = HeaderValue::from_str(init_result.protocol_version.as_str()) {
            headers.insert(HeaderName::from_static("mcp-protocol-version"), hv);
        }
    }
    (version, headers)
}

#[derive(Debug, Error)]
#[error("authorization required: {www_authenticate_header}")]
#[non_exhaustive]
pub struct AuthRequiredError {
    pub www_authenticate_header: String,
}

impl AuthRequiredError {
    /// Create a new `AuthRequiredError` instance.
    pub fn new(www_authenticate_header: String) -> Self {
        Self {
            www_authenticate_header,
        }
    }
}

#[derive(Debug, Error)]
#[error("insufficient scope: {www_authenticate_header}")]
#[non_exhaustive]
pub struct InsufficientScopeError {
    pub www_authenticate_header: String,
    pub required_scope: Option<String>,
}

impl InsufficientScopeError {
    /// Create a new `InsufficientScopeError` instance.
    pub fn new(www_authenticate_header: String, required_scope: Option<String>) -> Self {
        Self {
            www_authenticate_header,
            required_scope,
        }
    }

    /// check if scope upgrade is possible (i.e., we know what scope is required)
    pub fn can_upgrade(&self) -> bool {
        self.required_scope.is_some()
    }

    /// get the required scope for upgrade
    pub fn get_required_scope(&self) -> Option<&str> {
        self.required_scope.as_deref()
    }
}

pub(crate) const MAX_RETRY_AFTER_BYTES: usize = 128;

/// Body-free HTTP failure metadata.
///
/// The built-in reqwest client returns this for HTTP 429 and 5xx responses,
/// and for HTTP 410 on SSE resume, which, like HTTP 429, needs no body read.
/// JSON POST 5xx responses containing a valid JSON-RPC error retain that error instead.
/// No response body, request URL, credentials, or other headers are retained.
#[derive(Debug, Error)]
#[error("HTTP {status}")]
#[non_exhaustive]
pub struct HttpStatusError {
    /// HTTP status code (429, 500..=599, or 410 on SSE resume for reqwest).
    pub status: u16,
    /// First raw `Retry-After` value, if valid UTF-8 and at most 128 bytes.
    ///
    /// This is not parsed as a delay or date; callers decide whether and when
    /// to retry. Missing, oversized, or invalid UTF-8 values become `None`.
    pub retry_after: Option<String>,
}

impl HttpStatusError {
    /// Classify a retry-relevant HTTP failure without reading its body.
    pub(super) fn from_headers(status: StatusCode, headers: &http::HeaderMap) -> Option<Self> {
        if status != StatusCode::TOO_MANY_REQUESTS && !status.is_server_error() {
            return None;
        }
        let retry_after = headers
            .get(http::header::RETRY_AFTER)
            .filter(|value| value.as_bytes().len() <= MAX_RETRY_AFTER_BYTES)
            .and_then(|value| std::str::from_utf8(value.as_bytes()).ok())
            .map(str::to_owned);
        Some(Self::new(status.as_u16(), retry_after))
    }

    /// Create HTTP failure metadata for a custom transport backend.
    ///
    /// `retry_after` is retained without parsing if it is at most 128 bytes;
    /// oversized values are discarded. No status-code restriction is imposed
    /// on custom backends.
    pub fn new(status: u16, retry_after: Option<String>) -> Self {
        Self {
            status,
            retry_after: retry_after.filter(|value| value.len() <= MAX_RETRY_AFTER_BYTES),
        }
    }
}

#[derive(Error, Debug)]
#[non_exhaustive]
pub enum StreamableHttpError<E: std::error::Error + Send + Sync + 'static> {
    #[error("SSE error: {0}")]
    Sse(#[from] SseError),
    #[error("Io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Client error: {0}")]
    Client(E),
    #[error("Invalid mirrored request header: {0}")]
    InvalidRequestHeader(String),
    /// HTTP failure metadata from a transport backend.
    #[error(transparent)]
    HttpStatus(#[from] HttpStatusError),
    #[error("unexpected end of stream")]
    UnexpectedEndOfStream,
    /// A stream failed to advance its cursor within the resume attempt limit.
    #[error("SSE resume attempt limit reached without advancing the cursor")]
    ResumeRetryLimit,
    #[error("unexpected server response: {0}")]
    UnexpectedServerResponse(Cow<'static, str>),
    /// A non-streaming HTTP response exceeded the client's byte limit.
    #[error("HTTP response body exceeded the maximum size of {max_size} bytes")]
    ResponseBodyTooLarge { max_size: usize },
    #[error("Unexpected content type: {0:?}")]
    UnexpectedContentType(Option<String>),
    #[error("Server does not support SSE")]
    ServerDoesNotSupportSse,
    #[error("Server does not support delete session")]
    ServerDoesNotSupportDeleteSession,
    #[error("Tokio join error: {0}")]
    TokioJoinError(#[from] tokio::task::JoinError),
    #[error("Deserialize error: {0}")]
    Deserialize(#[from] serde_json::Error),
    #[error("Transport channel closed")]
    TransportChannelClosed,
    #[error("Missing session id in HTTP response")]
    MissingSessionIdInResponse,
    #[cfg(feature = "auth")]
    #[error("Auth error: {0}")]
    Auth(#[from] crate::transport::auth::AuthError),
    #[error("Auth required")]
    AuthRequired(#[source] AuthRequiredError),
    #[error("Insufficient scope")]
    InsufficientScope(#[source] InsufficientScopeError),
    /// HTTP 403 with a challenge other than Bearer `insufficient_scope`.
    #[error("Access denied (HTTP 403)")]
    AccessDenied { www_authenticate_header: String },
    #[error("Header name '{0}' is reserved and conflicts with default headers")]
    ReservedHeaderConflict(String),
    #[error("Session expired (HTTP 404)")]
    SessionExpired,
    /// A replacement session cannot safely accept outstanding old-session replies.
    #[error("Session expired with outstanding server requests; reconnect required")]
    SessionReconnectRequired,
    /// Session recovery timed out. The server may have processed an interrupted POST.
    #[error("Session recovery timed out; the server may have processed the POST")]
    SessionRecoveryTimeout,
    /// The server answered the session re-initialization with a JSON-RPC error.
    #[error("Session re-initialization failed: {0}")]
    ReinitializationFailed(ErrorData),
    /// A cancellation or reply POST did not finish in time.
    #[error("Control POST timed out")]
    ControlRequestTimeout,
}

/// Classify a challenge before discarding response headers or reading a body.
pub(super) fn classify_http_challenge<E>(
    status: StatusCode,
    headers: &http::HeaderMap,
) -> Option<StreamableHttpError<E>>
where
    E: std::error::Error + Send + Sync + 'static,
{
    if !matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return None;
    }
    let mut present = false;
    let values: Vec<_> = headers
        .get_all(http::header::WWW_AUTHENTICATE)
        .iter()
        .inspect(|_| present = true)
        .filter_map(|value| value.to_str().ok())
        .collect();
    if values.is_empty() {
        return present.then_some(StreamableHttpError::UnexpectedServerResponse(
            Cow::Borrowed("invalid www-authenticate header value"),
        ));
    }
    if status == StatusCode::UNAUTHORIZED {
        return Some(StreamableHttpError::AuthRequired(AuthRequiredError::new(
            values.join(", "),
        )));
    }
    for value in &values {
        if let Some(challenge) = parse_bearer_insufficient_scope(value) {
            return Some(StreamableHttpError::InsufficientScope(
                InsufficientScopeError::new((*value).to_owned(), challenge.required_scope),
            ));
        }
    }
    Some(StreamableHttpError::AccessDenied {
        www_authenticate_header: values.join(", "),
    })
}

#[derive(Debug, PartialEq, Eq)]
struct BearerInsufficientScope {
    required_scope: Option<String>,
}

type AuthParameter<'a> = (&'a str, Option<String>);
type ChallengeStart<'a> = (&'a str, Option<AuthParameter<'a>>);

#[derive(Default)]
enum Parameter {
    #[default]
    Missing,
    Value(String),
    Invalid,
}

#[derive(Default)]
struct BearerChallenge {
    error: Parameter,
    scope: Parameter,
}

impl BearerChallenge {
    fn add_parameter(&mut self, name: &str, value: Option<String>) {
        let parameter = if name.eq_ignore_ascii_case("error") {
            &mut self.error
        } else if name.eq_ignore_ascii_case("scope") {
            &mut self.scope
        } else {
            return;
        };

        *parameter = match (&*parameter, value) {
            (Parameter::Missing, Some(value)) => Parameter::Value(value),
            (Parameter::Missing, None) | (Parameter::Value(_), _) | (Parameter::Invalid, _) => {
                Parameter::Invalid
            }
        };
    }

    fn into_insufficient_scope(self) -> Option<BearerInsufficientScope> {
        match self.error {
            Parameter::Value(error) if error == "insufficient_scope" => {
                Some(BearerInsufficientScope {
                    required_scope: match self.scope {
                        Parameter::Value(scope) if valid_scope(&scope) => Some(scope),
                        Parameter::Missing | Parameter::Value(_) | Parameter::Invalid => None,
                    },
                })
            }
            Parameter::Missing | Parameter::Value(_) | Parameter::Invalid => None,
        }
    }
}

/// Parses a Bearer `WWW-Authenticate` challenge with an `insufficient_scope`
/// error and extracts its optional required scope.
///
/// RFC 9110 section 11.2 defines challenge parameters as `auth-param` values
/// whose values are either `token` or `quoted-string`. Quoted strings use HTTP
/// syntax rather than JSON: section 5.6.4 requires recipients to replace each
/// `quoted-pair` with its escaped octet.
///
/// RFC 6750 section 3 permits `scope` in the Bearer challenge at most once.
/// After HTTP quoted-string processing, each scope token can contain `%x21`,
/// `%x23-5B`, or `%x5D-7E`, with `%x20` separating multiple tokens. Therefore
/// returned scopes cannot contain `"` or `\`, even when those characters occur
/// in the header encoding.
fn parse_bearer_insufficient_scope(header: &str) -> Option<BearerInsufficientScope> {
    let segments = split_unquoted_segments(header)?;
    let mut bearer_challenge: Option<BearerChallenge> = None;

    for segment in segments {
        if segment.trim().is_empty() {
            continue;
        }
        if let Some((name, value)) = parse_auth_param(segment) {
            if let Some(challenge) = bearer_challenge.as_mut() {
                challenge.add_parameter(name, value);
            }
            continue;
        }

        if let Some(challenge) = bearer_challenge
            .take()
            .and_then(BearerChallenge::into_insufficient_scope)
        {
            return Some(challenge);
        }

        let (scheme, parameter) = parse_challenge_start(segment)?;
        if scheme.eq_ignore_ascii_case("Bearer") {
            let mut challenge = BearerChallenge::default();
            if let Some((name, value)) = parameter {
                challenge.add_parameter(name, value);
            }
            bearer_challenge = Some(challenge);
        }
    }

    bearer_challenge.and_then(BearerChallenge::into_insufficient_scope)
}

fn parse_challenge_start(segment: &str) -> Option<ChallengeStart<'_>> {
    let segment = segment.trim();
    let parameter_start = segment.find(char::is_whitespace);
    let (scheme, parameter) = match parameter_start {
        Some(parameter_start) => (
            &segment[..parameter_start],
            parse_auth_param(&segment[parameter_start..]),
        ),
        None => (segment, None),
    };

    is_http_token(scheme).then_some((scheme, parameter))
}

fn parse_auth_param(segment: &str) -> Option<AuthParameter<'_>> {
    let (name, value) = segment.trim().split_once('=')?;
    let name = name.trim();
    is_http_token(name).then_some((name, parse_auth_param_value(value.trim())))
}

fn parse_auth_param_value(value: &str) -> Option<String> {
    if let Some(quoted_value) = value.strip_prefix('"') {
        let quoted_value = quoted_value.strip_suffix('"')?;
        let mut decoded = String::with_capacity(quoted_value.len());
        let mut characters = quoted_value.chars();
        while let Some(character) = characters.next() {
            if character == '\\' {
                decoded.push(characters.next()?);
            } else {
                decoded.push(character);
            }
        }
        Some(decoded)
    } else {
        is_http_token(value).then(|| value.to_string())
    }
}

fn split_unquoted_segments(header: &str) -> Option<Vec<&str>> {
    let mut segments = Vec::new();
    let mut segment_start = 0;
    let mut in_quotes = false;
    let mut escaped = false;

    for (position, character) in header.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ',' | ';' if !in_quotes => {
                segments.push(&header[segment_start..position]);
                segment_start = position + character.len_utf8();
            }
            _ => {}
        }
    }

    if in_quotes || escaped {
        None
    } else {
        segments.push(&header[segment_start..]);
        Some(segments)
    }
}

fn valid_scope(scope: &str) -> bool {
    scope.split(' ').all(|token| {
        !token.is_empty()
            && token
                .bytes()
                .all(|byte| matches!(byte, b'!' | b'#'..=b'[' | b']'..=b'~'))
    })
}

fn is_http_token(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Bytes of an unusable JSON body kept in
/// [`StreamableHttpError::UnexpectedServerResponse`].
pub(crate) const JSON_RPC_BODY_PREVIEW_LEN: usize = 256;

/// Short, lossy view of a body that failed to parse as JSON-RPC.
pub(crate) fn json_rpc_body_preview(body: &[u8]) -> Cow<'static, str> {
    if body.is_empty() {
        return Cow::Borrowed("<empty>");
    }
    // Inspect up to three extra bytes to finish a UTF-8 code point crossing
    // the preview boundary. This preserves the old lossy output at that boundary.
    let prefix = &body[..body.len().min(JSON_RPC_BODY_PREVIEW_LEN + 3)];
    let lossy = String::from_utf8_lossy(prefix);
    if lossy.len() <= JSON_RPC_BODY_PREVIEW_LEN {
        return Cow::Owned(lossy.into_owned());
    }
    let mut end = JSON_RPC_BODY_PREVIEW_LEN;
    while end > 0 && !lossy.is_char_boundary(end) {
        end -= 1;
    }
    Cow::Owned(lossy[..end].to_owned())
}

/// Request-POST parse failure, including a body preview so empty / HTML / `{}`
/// are distinguishable from the serde diagnostic alone.
pub(crate) fn json_rpc_parse_error_message(err: &serde_json::Error, body: &[u8]) -> String {
    format!(
        "could not parse JSON response as ServerJsonRpcMessage: {err}: {}",
        json_rpc_body_preview(body)
    )
}

impl<E: std::error::Error + Send + Sync + 'static> StreamableHttpError<E> {
    /// The `WWW-Authenticate` challenge carried by this error, when the
    /// server answered 401 ([`AuthRequired`](Self::AuthRequired)) or 403
    /// ([`InsufficientScope`](Self::InsufficientScope)). Feed it to
    /// [`AuthorizationRequest::with_challenge`](crate::transport::auth::AuthorizationRequest::with_challenge)
    /// to authorize reactively.
    #[cfg(feature = "auth")]
    pub fn auth_challenge(&self) -> Option<&str> {
        match self {
            Self::AuthRequired(error) => Some(&error.www_authenticate_header),
            Self::InsufficientScope(error) => Some(&error.www_authenticate_header),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Error)]
#[non_exhaustive]
pub enum StreamableHttpProtocolError {
    #[error("Missing session id in response")]
    MissingSessionIdInResponse,
}

#[expect(
    clippy::large_enum_variant,
    reason = "boxing the streaming response would add an allocation to the common response path"
)]
#[non_exhaustive]
pub enum StreamableHttpPostResponse {
    Accepted,
    Json(ServerJsonRpcMessage, Option<String>),
    Sse(BoxedSseStream, Option<String>),
}

impl std::fmt::Debug for StreamableHttpPostResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Accepted => write!(f, "Accepted"),
            Self::Json(arg0, arg1) => f.debug_tuple("Json").field(arg0).field(arg1).finish(),
            Self::Sse(_, arg1) => f.debug_tuple("Sse").field(arg1).finish(),
        }
    }
}

impl StreamableHttpPostResponse {
    pub async fn expect_initialized<E>(
        self,
    ) -> Result<(ServerJsonRpcMessage, Option<String>), StreamableHttpError<E>>
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        match self {
            Self::Json(message, session_id) => Ok((message, session_id)),
            Self::Sse(mut stream, session_id) => {
                while let Some(event) = stream.next().await {
                    let Some(message) = decode_message_event(&event?)? else {
                        continue;
                    };

                    if matches!(
                        message,
                        ServerJsonRpcMessage::Response(_) | ServerJsonRpcMessage::Error(_)
                    ) {
                        return Ok((message, session_id));
                    }

                    debug!(
                        ?message,
                        "received message before initialize response; continuing to drain stream"
                    );
                }

                Err(StreamableHttpError::UnexpectedServerResponse(
                    "empty sse stream".into(),
                ))
            }
            _ => Err(StreamableHttpError::UnexpectedServerResponse(
                "expect initialized, accepted".into(),
            )),
        }
    }

    pub fn expect_json<E>(self) -> Result<ServerJsonRpcMessage, StreamableHttpError<E>>
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        match self {
            Self::Json(message, ..) => Ok(message),
            got => Err(StreamableHttpError::UnexpectedServerResponse(
                format!("expect json, got {got:?}").into(),
            )),
        }
    }

    pub fn expect_accepted_or_json<E>(self) -> Result<(), StreamableHttpError<E>>
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        match self {
            Self::Accepted => Ok(()),
            // Tolerate servers that return 200 with JSON for notifications
            Self::Json(..) => Ok(()),
            got => Err(StreamableHttpError::UnexpectedServerResponse(
                format!("expect accepted or json, got {got:?}").into(),
            )),
        }
    }
}

/// Convert a sessionless discovery rejection into a response the lifecycle
/// layer can classify. The server's own JSON-RPC error is preserved so the
/// lifecycle can tell a modern rejection (retry at a supported version) from a
/// legacy one; `invalid_request` is synthesized only when the body has no error
/// to keep, as with an empty or plain-text 4xx from middleware.
///
/// The id is re-correlated because such middleware rejections cannot echo it
/// (the Python SDK sends the literal `"server-error"`); otherwise the lifecycle
/// discards the response as uncorrelated without classifying it.
///
/// Keep authentication failures and server errors on their original paths.
pub(super) fn legacy_discover_response(
    message: &ClientJsonRpcMessage,
    session_was_attached: bool,
    status: StatusCode,
    body: &str,
) -> Option<StreamableHttpPostResponse> {
    let error = match serde_json::from_str::<ServerJsonRpcMessage>(body) {
        Ok(ServerJsonRpcMessage::Error(error)) => Some(error.error),
        _ => None,
    };
    legacy_discover_response_from_parts(message, session_was_attached, status, error.as_ref(), body)
}

/// Keep protocol errors and display-only prefixes separate. A truncated or
/// transcoded diagnostic is not a complete JSON-RPC message.
pub(super) fn legacy_discover_response_from_parts(
    message: &ClientJsonRpcMessage,
    session_was_attached: bool,
    status: StatusCode,
    error: Option<&ErrorData>,
    body: &str,
) -> Option<StreamableHttpPostResponse> {
    if session_was_attached
        || !status.is_client_error()
        || matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
    {
        return None;
    }

    let ClientJsonRpcMessage::Request(request) = message else {
        return None;
    };
    if !matches!(request.request, ClientRequest::DiscoverRequest(_)) {
        return None;
    }

    let error = error.cloned().unwrap_or_else(|| {
        ErrorData::invalid_request(
            format!("server/discover rejected with HTTP {status}: {body}"),
            None,
        )
    });
    Some(StreamableHttpPostResponse::Json(
        ServerJsonRpcMessage::error(error, Some(request.id.clone())),
        None,
    ))
}

/// Byte limits enforced by the built-in Streamable HTTP clients before parsing.
///
/// The defaults are 16 MiB per SSE event, 16 MiB per JSON response, and 64 KiB
/// per HTTP diagnostic prefix. JSON bodies above their limit are rejected;
/// non-JSON and unchallenged 401/403 error bodies are truncated, preserving
/// legacy discovery fallback where applicable. A zero JSON limit accepts only
/// empty bodies, while a zero diagnostic limit skips the body. For compressed
/// responses, body limits count the decompressed bytes yielded by the HTTP
/// backend, not total memory usage.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct StreamableHttpResponseLimits {
    /// Maximum raw size of an individual SSE event.
    pub max_sse_event_size: usize,
    /// Maximum complete JSON response body, including JSON-RPC error responses.
    pub max_json_response_size: usize,
    /// Maximum diagnostic prefix of a non-success HTTP response body.
    ///
    /// Non-JSON bodies and unchallenged 401/403 error bodies are read only up to
    /// this limit. Other JSON error bodies are first bounded by
    /// `max_json_response_size` and parsed in full; only when they are not
    /// JSON-RPC errors is their diagnostic text truncated to this limit.
    pub max_error_response_size: usize,
}

impl Default for StreamableHttpResponseLimits {
    fn default() -> Self {
        Self {
            max_sse_event_size: DEFAULT_MAX_SSE_EVENT_SIZE,
            max_json_response_size: 16 * 1024 * 1024,
            max_error_response_size: 64 * 1024,
        }
    }
}

/// HTTP backend used by [`StreamableHttpClientTransport`].
///
/// The built-in reqwest and Unix socket clients enforce [`StreamableHttpResponseLimits`]
/// (defaulting to 16 MiB per complete JSON response, 64 KiB per HTTP diagnostic
/// prefix, and 16 MiB per SSE event). Limits count bytes before parsing (after
/// decompression, when enabled in reqwest). Oversized
/// JSON bodies are rejected rather than truncated and parsed (reqwest JSON 5xx
/// failures retain HTTP status metadata), while non-JSON error bodies retain at
/// most the diagnostic prefix so legacy discovery fallback still succeeds.
/// These are size limits, not timeouts for servers that stop sending data.
///
/// Custom implementations that parse SSE responses must override
/// [`Self::post_message_with_max_sse_event_size`] and
/// [`Self::get_stream_with_max_sse_event_size`] to enforce the transport's
/// configured event-size limit.
/// Implementations that buffer JSON or HTTP error responses must also override
/// [`Self::post_message_with_response_limits`] to enforce the body-size limits.
/// A GET that carries a session ID and receives HTTP 404 should yield
/// [`StreamableHttpError::SessionExpired`], as the built-in clients do, so
/// reconnection stops and, when `reinit_on_expired_session` is enabled, the
/// session is re-initialized.
///
/// For legacy http, the transport keeps an open response stream alive until
/// its cancellation send finishes or is dropped. This lets a custom client
/// handle the cancellation using state owned by that stream.
pub trait StreamableHttpClient: Clone + Send + 'static {
    type Error: std::error::Error + Send + Sync + 'static;
    fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> impl Future<Output = Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>>>
    + Send
    + '_;
    /// Send a message while enforcing a maximum raw SSE event size.
    ///
    /// `max_sse_event_size` is not a per-request option: it is the
    /// transport-wide [`StreamableHttpClientTransportConfig::max_sse_event_size`]
    /// value, passed identically on every call because the limit must be applied
    /// inside the client (at the raw byte layer, before SSE parsing) rather than
    /// by the caller.
    ///
    /// Custom clients that parse SSE responses should override this method.
    /// The default implementation delegates to [`Self::post_message`].
    fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        _max_sse_event_size: usize,
    ) -> impl Future<Output = Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>>>
    + Send
    + '_ {
        self.post_message(uri, message, session_id, auth_header, custom_headers)
    }
    /// Send a message with transport-wide limits applied before response parsing.
    ///
    /// The built-in reqwest and Unix socket clients enforce all three limits.
    /// Custom clients that buffer responses must override this method. The
    /// default preserves compatibility with existing clients and forwards only
    /// the SSE limit to [`Self::post_message_with_max_sse_event_size`]; it cannot
    /// impose byte limits on responses that a custom client has already decoded.
    fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> impl Future<Output = Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>>>
    + Send
    + '_ {
        self.post_message_with_max_sse_event_size(
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            limits.max_sse_event_size,
        )
    }
    fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> impl Future<Output = Result<(), StreamableHttpError<Self::Error>>> + Send + '_;
    /// Open an SSE stream, optionally scoped to a legacy session.
    ///
    /// `session_id` is `None` when resuming a stateless response using only
    /// `last_event_id`.
    fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> impl Future<
        Output = Result<
            BoxStream<'static, Result<Sse, SseError>>,
            StreamableHttpError<Self::Error>,
        >,
    > + Send
    + '_;
    /// Open an SSE stream while enforcing a maximum raw event size.
    ///
    /// `max_sse_event_size` is not a per-request option: it is the
    /// transport-wide [`StreamableHttpClientTransportConfig::max_sse_event_size`]
    /// value, passed identically on every call because the limit must be applied
    /// inside the client (at the raw byte layer, before SSE parsing) rather than
    /// by the caller.
    ///
    /// Custom clients that parse SSE responses should override this method.
    /// The default implementation delegates to [`Self::get_stream`].
    fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        _max_sse_event_size: usize,
    ) -> impl Future<
        Output = Result<
            BoxStream<'static, Result<Sse, SseError>>,
            StreamableHttpError<Self::Error>,
        >,
    > + Send
    + '_ {
        self.get_stream(uri, session_id, last_event_id, auth_header, custom_headers)
    }
}

#[non_exhaustive]
pub struct RetryConfig {
    pub max_times: Option<usize>,
    pub min_duration: Duration,
}

struct StreamableHttpClientReconnect<C> {
    pub client: C,
    pub session_id: Option<Arc<str>>,
    pub uri: Arc<str>,
    pub auth_header: Option<String>,
    pub custom_headers: HashMap<HeaderName, HeaderValue>,
    pub max_sse_event_size: usize,
}

impl<C: StreamableHttpClient> SseStreamReconnect for StreamableHttpClientReconnect<C> {
    type Error = StreamableHttpError<C::Error>;
    type Future = BoxFuture<'static, Result<BoxedSseStream, Self::Error>>;
    fn retry_connection(&mut self, last_event_id: Option<&str>) -> Self::Future {
        let client = self.client.clone();
        let uri = self.uri.clone();
        let session_id = self.session_id.clone();
        let auth_header = self.auth_header.clone();
        let custom_headers = self.custom_headers.clone();
        let max_sse_event_size = self.max_sse_event_size;
        let last_event_id = last_event_id.map(|s| s.to_owned());
        Box::pin(async move {
            client
                .get_stream_with_max_sse_event_size(
                    uri,
                    session_id,
                    last_event_id,
                    auth_header,
                    custom_headers,
                    max_sse_event_size,
                )
                .await
        })
    }

    fn classify_reconnect_error(&self, error: &Self::Error) -> ReconnectErrorDisposition {
        match error {
            // Repeating GET cannot enable SSE, repair the cloned credentials,
            // or revive a session the server has already terminated.
            StreamableHttpError::ServerDoesNotSupportSse
            | StreamableHttpError::AuthRequired(_)
            | StreamableHttpError::InsufficientScope(_)
            | StreamableHttpError::AccessDenied { .. }
            | StreamableHttpError::UnexpectedContentType(_)
            | StreamableHttpError::SessionExpired => ReconnectErrorDisposition::Terminate,
            _ => ReconnectErrorDisposition::Retry,
        }
    }

    fn reconnect_retry_after(&self, error: &Self::Error) -> Option<Duration> {
        let StreamableHttpError::HttpStatus(status) = error else {
            return None;
        };
        if status.status != 429 && !(500..=599).contains(&status.status) {
            return None;
        }
        let value = status.retry_after.as_deref()?.trim_ascii();
        if value.bytes().all(|byte| byte.is_ascii_digit()) {
            return value.parse().ok().map(Duration::from_secs);
        }
        let retry_at = httpdate::parse_http_date(value).ok()?;
        Some(retry_at.duration_since(std::time::SystemTime::now()).unwrap_or_default())
    }

    fn map_fatal_stream_error(&mut self, error: SseError) -> Option<Self::Error> {
        Some(StreamableHttpError::Sse(error))
    }
}

const MAX_SSE_RESUME_ATTEMPTS: usize = 3;

/// Limit GETs without changing cursorless reconnects or the caller's delay policy.
struct BoundedStreamResume<C> {
    connector: StreamableHttpClientReconnect<C>,
    resume_attempt: Option<(String, usize)>,
}

impl<C> BoundedStreamResume<C> {
    fn new(connector: StreamableHttpClientReconnect<C>) -> Self {
        Self {
            connector,
            resume_attempt: None,
        }
    }
}

impl<C: StreamableHttpClient> SseStreamReconnect for BoundedStreamResume<C> {
    type Error = StreamableHttpError<C::Error>;
    type Future = BoxFuture<'static, Result<BoxedSseStream, Self::Error>>;

    fn retry_connection(&mut self, last_event_id: Option<&str>) -> Self::Future {
        match (last_event_id, &mut self.resume_attempt) {
            (Some(id), Some((cursor, attempts))) if id == cursor.as_str() => {
                if *attempts >= MAX_SSE_RESUME_ATTEMPTS {
                    return Box::pin(async { Err(StreamableHttpError::ResumeRetryLimit) });
                }
                *attempts += 1;
            }
            (Some(id), _) => self.resume_attempt = Some((id.to_owned(), 1)),
            (None, _) => self.resume_attempt = None,
        }
        self.connector.retry_connection(last_event_id)
    }

    fn classify_reconnect_error(&self, error: &Self::Error) -> ReconnectErrorDisposition {
        if self.resume_attempt.as_ref().is_some_and(|(_, attempts)| {
            *attempts >= MAX_SSE_RESUME_ATTEMPTS
                || matches!(error, StreamableHttpError::HttpStatus(status)
                    if status.status == StatusCode::GONE.as_u16())
        }) {
            return ReconnectErrorDisposition::Terminate;
        }
        self.connector.classify_reconnect_error(error)
    }

    fn reconnect_retry_after(&self, error: &Self::Error) -> Option<Duration> {
        self.connector.reconnect_retry_after(error)
    }

    fn map_fatal_stream_error(&mut self, error: SseError) -> Option<Self::Error> {
        self.connector.map_fatal_stream_error(error)
    }
}

/// Whether a stream-triggered session recovery may run now.
///
/// This is an event-driven throttle, not a scheduler: it only decides whether
/// the session-expired event being handled may trigger recovery. The interval
/// prevents a server that answers every replacement listener with 404 from
/// driving an initialize hot loop. If that listener cannot recover, the
/// transport closes rather than silently losing server-initiated messages.
fn stream_recovery_allowed(last_attempt: Option<tokio::time::Instant>, timeout: Duration) -> bool {
    last_attempt.is_none_or(|attempt| attempt.elapsed() >= timeout)
}

/// Info retained for cleaning up the session when the worker exits.
#[derive(Clone)]
struct SessionCleanupInfo<C> {
    client: C,
    uri: Arc<str>,
    session_id: Arc<str>,
    auth_header: Option<String>,
    protocol_headers: HashMap<HeaderName, HeaderValue>,
}

impl<C: StreamableHttpClient> SessionCleanupInfo<C> {
    fn new(
        client: C,
        config: &StreamableHttpClientTransportConfig,
        session_id: Arc<str>,
        protocol_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Self {
        Self {
            client,
            uri: config.uri.clone(),
            session_id,
            auth_header: config.auth_header.clone(),
            protocol_headers,
        }
    }

    async fn delete(cleanup: Option<Self>) {
        // Cleanup session before returning (ensures close() waits for session deletion)
        // Use a timeout to prevent indefinite hangs if the server is unresponsive
        if let Some(cleanup) = cleanup {
            let cleanup_session_id = cleanup.session_id.clone();
            match tokio::time::timeout(
                SESSION_CLEANUP_TIMEOUT,
                cleanup.client.delete_session(
                    cleanup.uri,
                    cleanup.session_id,
                    cleanup.auth_header,
                    cleanup.protocol_headers,
                ),
            )
            .await
            {
                Ok(Ok(_)) => {
                    tracing::info!(
                        session_id = cleanup_session_id.as_ref(),
                        "delete session success"
                    )
                }
                Ok(Err(StreamableHttpError::ServerDoesNotSupportDeleteSession)) => {
                    tracing::info!(
                        session_id = cleanup_session_id.as_ref(),
                        "server doesn't support delete session"
                    )
                }
                Ok(Err(e)) => {
                    tracing::error!(
                        session_id = cleanup_session_id.as_ref(),
                        "fail to delete session: {e}"
                    );
                }
                Err(_elapsed) => {
                    tracing::warn!(
                        session_id = cleanup_session_id.as_ref(),
                        "session cleanup timed out after {:?}",
                        SESSION_CLEANUP_TIMEOUT
                    );
                }
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct StreamableHttpClientWorker<C: StreamableHttpClient> {
    pub client: C,
    pub config: StreamableHttpClientTransportConfig,
}

type PostResponder<C> = tokio::sync::oneshot::Sender<
    Result<(), StreamableHttpError<<C as StreamableHttpClient>::Error>>,
>;

enum PostReply<C: StreamableHttpClient> {
    Replayable(WorkerSendRequest<StreamableHttpClientWorker<C>>),
    Direct(PostResponder<C>),
}

impl<C: StreamableHttpClient> PostReply<C> {
    fn responder_mut(&mut self) -> &mut PostResponder<C> {
        match self {
            Self::Replayable(request) => &mut request.responder,
            Self::Direct(responder) => responder,
        }
    }

    fn into_responder(self) -> PostResponder<C> {
        match self {
            Self::Replayable(request) => request.responder,
            Self::Direct(responder) => responder,
        }
    }
}

struct PostResult<C: StreamableHttpClient> {
    reply: PostReply<C>,
    callback_reply_id: Option<RequestId>,
    request_id: Option<RequestId>,
    is_control: bool,
    is_initialized_notification: bool,
    request_cancellation: Option<Arc<RequestCancellationRegistration>>,
    // None means the send future was dropped, or the request or transport was cancelled.
    response: Option<Result<StreamableHttpPostResponse, StreamableHttpError<C::Error>>>,
    // The protocol version used to send this POST.
    version: ProtocolVersion,
}

/// Keep recovery from switching an application with unresolved old-session
/// callbacks to a replacement on which those replies have no provenance.
#[derive(Default)]
struct SessionCallbacks {
    pending: HashSet<RequestId>,
    untracked_callback: bool,
}

impl SessionCallbacks {
    fn observe(&mut self, message: &ServerJsonRpcMessage) {
        if let ServerJsonRpcMessage::Request(request) = message {
            if self.pending.len() < MAX_TRACKED_SESSION_CALLBACKS {
                if !self.pending.insert(request.id.clone()) {
                    // Distinct handlers cannot be disambiguated for a duplicate ID.
                    self.untracked_callback = true;
                }
            } else {
                self.untracked_callback = true;
            }
        }
    }

    fn recovery_safe(&self) -> bool {
        !self.untracked_callback && self.pending.is_empty()
    }
}

struct PostSession {
    id: Option<Arc<str>>,
    headers: HashMap<HeaderName, HeaderValue>,
    version: ProtocolVersion,
    cancellation: CancellationToken,
}

impl<C: StreamableHttpClient + Default> StreamableHttpClientWorker<C> {
    pub fn new_simple(url: impl Into<Arc<str>>) -> Self {
        Self {
            client: C::default(),
            config: StreamableHttpClientTransportConfig {
                uri: url.into(),
                ..Default::default()
            },
        }
    }
}

impl<C: StreamableHttpClient> StreamableHttpClientWorker<C> {
    pub fn new(client: C, config: StreamableHttpClientTransportConfig) -> Self {
        Self { client, config }
    }
}

impl<C: StreamableHttpClient> StreamableHttpClientWorker<C> {
    fn is_initialize(message: &ClientJsonRpcMessage) -> bool {
        matches!(message, ClientJsonRpcMessage::Request(request)
            if matches!(&request.request, ClientRequest::InitializeRequest(_)))
    }

    // Run initialization and protocol-version changes without other ordinary POSTs.
    fn is_ordering_barrier(
        message: &ClientJsonRpcMessage,
        negotiated_version: &ProtocolVersion,
    ) -> bool {
        match message {
            ClientJsonRpcMessage::Request(request) => {
                matches!(
                    &request.request,
                    ClientRequest::InitializeRequest(_) | ClientRequest::DiscoverRequest(_)
                ) || request
                    .request
                    .get_meta()
                    .protocol_version()
                    .is_some_and(|version| &version != negotiated_version)
            }
            ClientJsonRpcMessage::Notification(notification) => matches!(
                &notification.notification,
                ClientNotification::InitializedNotification(_)
            ),
            _ => false,
        }
    }

    fn post_request(
        client: C,
        config: &StreamableHttpClientTransportConfig,
        send_request: WorkerSendRequest<Self>,
        session: PostSession,
        transport_cancellation: CancellationToken,
        may_replay: bool,
    ) -> BoxFuture<'static, PostResult<C>> {
        let uri = config.uri.clone();
        let auth_header = config.auth_header.clone();
        let response_limits = config.response_limits();
        let control_request_timeout = config.control_request_timeout;
        let is_control = Self::is_control_message(&send_request.message);
        let callback_reply_id = match &send_request.message {
            ClientJsonRpcMessage::Response(response) => Some(response.id.clone()),
            ClientJsonRpcMessage::Error(error) => error.id.clone(),
            _ => None,
        };
        let request_id = Self::client_request_id(&send_request.message);
        let is_initialized_notification = matches!(
            &send_request.message,
            ClientJsonRpcMessage::Notification(notification)
                if matches!(&notification.notification, ClientNotification::InitializedNotification(_))
        );
        let request_cancellation = send_request.cancellation_registration();
        let cancellation = send_request
            .cancellation_token()
            .unwrap_or_else(|| transport_cancellation.child_token());
        Box::pin(async move {
            let (message, mut reply) = if may_replay {
                (
                    send_request.message.clone(),
                    PostReply::Replayable(send_request),
                )
            } else {
                (
                    send_request.message,
                    PostReply::Direct(send_request.responder),
                )
            };
            let response = tokio::select! {
                biased;
                _ = cancellation.cancelled() => None,
                _ = reply.responder_mut().closed() => None,
                _ = session.cancellation.cancelled() => {
                    Some(Err(StreamableHttpError::SessionRecoveryTimeout))
                },
                _ = tokio::time::sleep(control_request_timeout), if is_control => {
                    Some(Err(StreamableHttpError::ControlRequestTimeout))
                },
                response = client.post_message_with_response_limits(
                    uri,
                    message,
                    session.id,
                    auth_header,
                    session.headers,
                    response_limits,
                ) => Some(response),
            };
            PostResult {
                reply,
                callback_reply_id,
                request_id,
                is_control,
                is_initialized_notification,
                request_cancellation,
                response,
                version: session.version,
            }
        })
    }

    fn cancellation_request_id(message: &ClientJsonRpcMessage) -> Option<&RequestId> {
        match message {
            ClientJsonRpcMessage::Notification(notification) => match &notification.notification {
                ClientNotification::CancelledNotification(cancelled) => {
                    cancelled.params.request_id.as_ref()
                }
                _ => None,
            },
            _ => None,
        }
    }

    fn client_request_id(message: &ClientJsonRpcMessage) -> Option<RequestId> {
        match message {
            ClientJsonRpcMessage::Request(request) => Some(request.id.clone()),
            _ => None,
        }
    }

    fn response_id_matches(expected: &RequestId, actual: &RequestId) -> bool {
        expected == actual
            || actual
                .numeric_string_value()
                .is_some_and(|id| *expected == RequestId::Number(id))
    }

    fn server_response_id(message: &ServerJsonRpcMessage) -> Option<&RequestId> {
        match message {
            ServerJsonRpcMessage::Response(response) => Some(&response.id),
            ServerJsonRpcMessage::Error(error) => error.id.as_ref(),
            _ => None,
        }
    }

    fn clear_stream_response_pending(
        pending_stream_response_ids: &mut HashSet<RequestId>,
        message: &ServerJsonRpcMessage,
    ) -> Option<RequestId> {
        let response_id = Self::server_response_id(message)?;
        if let Some(id) = pending_stream_response_ids.take(response_id) {
            return Some(id);
        }
        let id = RequestId::Number(response_id.numeric_string_value()?);
        pending_stream_response_ids.take(&id)
    }

    async fn deliver_sse_message(
        (mut message, version): QueuedSseMessage,
        context: &mut super::worker::WorkerContext<Self>,
        pending_stream_response_ids: &mut HashSet<RequestId>,
        request_stream_cancellations: &mut HashMap<RequestId, Arc<RequestCancellationRegistration>>,
        callbacks: &mut SessionCallbacks,
        tool_header_cache: &mut ToolHeaderCache,
        negotiated_version: &ProtocolVersion,
    ) -> Result<(), WorkerQuitReason<StreamableHttpError<C::Error>>> {
        if let Some(id) = Self::clear_stream_response_pending(pending_stream_response_ids, &message)
        {
            drop(request_stream_cancellations.remove(&id));
        }
        tool_header_cache.handle(&mut message, version.as_ref().unwrap_or(negotiated_version));
        callbacks.observe(&message);
        context.send_to_handler(message).await
    }

    async fn drain_queued_stream_messages(
        sse_worker_rx: &mut tokio::sync::mpsc::Receiver<QueuedSseMessage>,
        context: &mut super::worker::WorkerContext<Self>,
        pending_stream_response_ids: &mut HashSet<RequestId>,
        request_stream_cancellations: &mut HashMap<RequestId, Arc<RequestCancellationRegistration>>,
        callbacks: &mut SessionCallbacks,
        tool_header_cache: &mut ToolHeaderCache,
        negotiated_version: &ProtocolVersion,
    ) -> Result<(), WorkerQuitReason<StreamableHttpError<C::Error>>> {
        // The completed producer's final message was enqueued before it joined.
        // Later refills are outside this snapshot; they cannot delay completion.
        for _ in 0..sse_worker_rx.len() {
            let Ok(message) = sse_worker_rx.try_recv() else {
                break;
            };
            Self::deliver_sse_message(
                message,
                context,
                pending_stream_response_ids,
                request_stream_cancellations,
                callbacks,
                tool_header_cache,
                negotiated_version,
            )
            .await?;
        }
        Ok(())
    }

    async fn fail_pending_stream_responses(
        context: &mut super::worker::WorkerContext<Self>,
        pending_stream_response_ids: &mut HashSet<RequestId>,
    ) -> Result<(), WorkerQuitReason<StreamableHttpError<C::Error>>> {
        if pending_stream_response_ids.is_empty() {
            return Ok(());
        }

        let pending_ids = std::mem::take(pending_stream_response_ids);
        for id in pending_ids {
            context
                .send_to_handler(ServerJsonRpcMessage::error(
                    ErrorData::internal_error(
                        "streamable HTTP session was re-initialized before the response arrived",
                        None,
                    ),
                    Some(id),
                ))
                .await?;
        }
        Ok(())
    }

    async fn fail_pending_responses_except_retries(
        context: &mut super::worker::WorkerContext<Self>,
        pending_stream_response_ids: &mut HashSet<RequestId>,
        recovery_posts: &VecDeque<WorkerSendRequest<Self>>,
    ) -> Result<(), WorkerQuitReason<StreamableHttpError<C::Error>>> {
        // Keep only retries that have not already received a stream response.
        let retry_ids: Vec<_> = recovery_posts
            .iter()
            .filter_map(|request| Self::client_request_id(&request.message))
            .filter(|id| pending_stream_response_ids.remove(id))
            .collect();
        Self::fail_pending_stream_responses(context, pending_stream_response_ids).await?;
        pending_stream_response_ids.extend(retry_ids);
        Ok(())
    }

    fn fail_recovery_posts(
        recovery_posts: &mut VecDeque<WorkerSendRequest<Self>>,
        pending_stream_response_ids: &mut HashSet<RequestId>,
        tool_header_cache: &mut ToolHeaderCache,
        error: StreamableHttpError<C::Error>,
    ) {
        // The backend error cannot be cloned. Return it to one caller
        // and return the original session-expired error to the others.
        let mut recovery_error = Some(error);
        for send_request in recovery_posts.drain(..) {
            let pending = Self::client_request_id(&send_request.message).is_none_or(|id| {
                tool_header_cache.remove_page(&id);
                pending_stream_response_ids.remove(&id)
            });
            let result = if pending {
                Err(recovery_error
                    .take()
                    .unwrap_or(StreamableHttpError::SessionExpired))
            } else {
                Ok(())
            };
            let _ = send_request.responder.send(result);
        }
    }

    /// Convert an SSE stream into JSON-RPC messages with reconnect semantics.
    ///
    /// This is used for request-scoped SSE responses as well as the standalone
    /// GET stream. A request-scoped stream can close before its response arrives,
    /// and SEP-1699 requires the client to honor `retry` and resume with
    /// `Last-Event-ID` in that case.
    fn reconnecting_sse_to_jsonrpc(
        stream: BoxedSseStream,
        client: C,
        session_id: Option<Arc<str>>,
        uri: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
        retry_config: Arc<dyn SseRetryPolicy>,
    ) -> impl Stream<Item = Result<ServerJsonRpcMessage, StreamableHttpError<C::Error>>> + Send + 'static
    {
        SseAutoReconnectStream::new_after_event_id(
            stream,
            BoundedStreamResume::new(StreamableHttpClientReconnect {
                client,
                session_id,
                uri,
                auth_header,
                custom_headers,
                max_sse_event_size,
            }),
            retry_config,
        )
    }

    /// Convert a POST response SSE stream into JSON-RPC messages.
    ///
    /// Request-scoped streams resume via GET once the server has supplied an
    /// event ID. The session header remains optional for stateless transports.
    fn response_sse_to_jsonrpc(
        stream: BoxedSseStream,
        session_id: Option<Arc<str>>,
        client: C,
        uri: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
        retry_config: Arc<dyn SseRetryPolicy>,
        uses_modern_http: bool,
    ) -> BoxStream<'static, Result<ServerJsonRpcMessage, StreamableHttpError<C::Error>>> {
        if uses_modern_http {
            let mut stream = stream;
            return futures::stream::poll_fn(move |cx| {
                // An already-decoded batch of ignored events must not keep
                // the caller from polling cancellation or the other streams.
                for _ in 0..SSE_POLL_BUDGET {
                    let event = match ready!(stream.poll_next_unpin(cx)) {
                        Some(Ok(event)) => event,
                        Some(Err(error)) => {
                            return Poll::Ready(Some(Err(StreamableHttpError::Sse(error))));
                        }
                        None => return Poll::Ready(None),
                    };
                    match decode_message_event(&event) {
                        Ok(Some(message)) => return Poll::Ready(Some(Ok(message))),
                        Ok(None) => {}
                        Err(error) => {
                            return Poll::Ready(Some(Err(StreamableHttpError::Sse(error))));
                        }
                    }
                }
                cx.waker().wake_by_ref();
                Poll::Pending
            })
            .boxed();
        }
        Self::reconnecting_sse_to_jsonrpc(
            stream,
            client,
            session_id,
            uri,
            auth_header,
            custom_headers,
            max_sse_event_size,
            retry_config,
        )
        .boxed()
    }

    async fn run_response_stream(
        mut sse_stream: BoxStream<
            'static,
            Result<ServerJsonRpcMessage, StreamableHttpError<C::Error>>,
        >,
        sse_worker_tx: tokio::sync::mpsc::Sender<QueuedSseMessage>,
        origin: InboundStreamOrigin,
        request_ct: CancellationToken,
        stream_ct: CancellationToken,
        uses_modern_http: bool,
        version: ProtocolVersion,
    ) -> Result<(), StreamableHttpError<C::Error>> {
        tokio::select! {
            biased;
            _ = request_ct.cancelled(), if !uses_modern_http => {
                // Stop reading, but keep the stream until the adapter
                // handles cancellation or the send is dropped.
                stream_ct.cancelled().await;
                Ok(())
            }
            result = Self::execute_sse_stream(
                sse_stream.as_mut(), sse_worker_tx, origin, true, stream_ct.clone(), Some(version),
            ) => result,
        }
    }

    async fn execute_sse_stream(
        sse_stream: impl Stream<Item = Result<ServerJsonRpcMessage, StreamableHttpError<C::Error>>>
        + Send,
        sse_worker_tx: tokio::sync::mpsc::Sender<QueuedSseMessage>,
        origin: InboundStreamOrigin,
        close_on_response: bool,
        ct: CancellationToken,
        version: Option<ProtocolVersion>,
    ) -> Result<(), StreamableHttpError<C::Error>> {
        let mut sse_stream = std::pin::pin!(sse_stream);
        loop {
            let message = tokio::select! {
                event = sse_stream.next() => {
                    event
                }
                _ = ct.cancelled() => {
                    tracing::debug!("cancelled");
                    break;
                }
            };
            let Some(mut message) = message.transpose()? else {
                break;
            };
            // SEP-2260: mark inbound requests with the stream they arrived on
            // for the client receive-side association check.
            if let ServerJsonRpcMessage::Request(request) = &mut message {
                request.request.extensions_mut().insert(origin.clone());
            }
            let is_final_response = close_on_response
                && match (&origin, Self::server_response_id(&message)) {
                    (InboundStreamOrigin::OutboundRequest(expected), Some(actual)) => {
                        Self::response_id_matches(expected, actual)
                    }
                    _ => matches!(
                        message,
                        ServerJsonRpcMessage::Response(_) | ServerJsonRpcMessage::Error(_)
                    ),
                };
            let yield_result = tokio::select! {
                biased;
                _ = ct.cancelled() => break,
                result = sse_worker_tx.send((message, version.clone())) => result,
            };
            if yield_result.is_err() {
                tracing::trace!("streamable http transport worker dropped, exiting");
                break;
            }
            if is_final_response {
                // Polling this stream after completion can resume a finished RPC.
                break;
            }
        }
        Ok(())
    }

    fn spawn_common_stream(
        streams: &mut tokio::task::JoinSet<SseTaskResult<C::Error>>,
        client: C,
        session_id: Arc<str>,
        config: &StreamableHttpClientTransportConfig,
        protocol_headers: HashMap<HeaderName, HeaderValue>,
        sse_worker_tx: tokio::sync::mpsc::Sender<QueuedSseMessage>,
        transport_task_ct: CancellationToken,
    ) {
        let uri = config.uri.clone();
        let auth_header = config.auth_header.clone();
        let retry_config = config.retry_config.clone();
        let max_sse_event_size = config.max_sse_event_size;

        streams.spawn(async move {
            let sse_stream = SseAutoReconnectStream::connect(
                BoundedStreamResume::new(StreamableHttpClientReconnect {
                    client,
                    session_id: Some(session_id),
                    uri,
                    auth_header,
                    custom_headers: protocol_headers,
                    max_sse_event_size,
                }),
                retry_config,
            );
            let result = Self::execute_sse_stream(
                sse_stream,
                sse_worker_tx,
                InboundStreamOrigin::Unassociated,
                false,
                transport_task_ct.child_token(),
                None,
            )
            .await;
            let result = match result {
                Err(StreamableHttpError::ServerDoesNotSupportSse) => Ok(()),
                result => result,
            };
            (SseTaskOrigin::Listener, result)
        });
    }

    /// Read replies during bootstrap without losing provisional session
    /// ownership. Legacy POST streams may close and resume before replying.
    async fn read_startup_response(
        client: C,
        config: &StreamableHttpClientTransportConfig,
        response: StreamableHttpPostResponse,
        legacy: bool,
        headers: HashMap<HeaderName, HeaderValue>,
        context: &mut super::worker::WorkerContext<Self>,
        cleanup: &mut Option<SessionCleanupInfo<C>>,
    ) -> Result<(ServerJsonRpcMessage, Option<String>), StreamableHttpError<C::Error>> {
        let session_id = match &response {
            StreamableHttpPostResponse::Json(_, id) | StreamableHttpPostResponse::Sse(_, id) => id,
            StreamableHttpPostResponse::Accepted => &None,
        };
        if legacy {
            if let Some(id) = session_id {
                *cleanup = Some(SessionCleanupInfo::new(
                    client.clone(),
                    config,
                    Arc::from(id.as_str()),
                    headers.clone(),
                ));
            }
        }
        let StreamableHttpPostResponse::Sse(stream, session_id) = response else {
            return response.expect_initialized().await;
        };
        let session = legacy
            .then(|| session_id.as_deref().map(Arc::<str>::from))
            .flatten();
        let mut messages = Self::response_sse_to_jsonrpc(
            stream,
            session.clone(),
            client.clone(),
            config.uri.clone(),
            config.auth_header.clone(),
            headers.clone(),
            config.max_sse_event_size,
            config.retry_config.clone(),
            !legacy,
        );
        while let Some(message) = messages.next().await {
            let message = message?;
            match message {
                ServerJsonRpcMessage::Response(_) | ServerJsonRpcMessage::Error(_) => {
                    return Ok((message, session_id));
                }
                ServerJsonRpcMessage::Request(request)
                    if legacy
                        && matches!(
                            request.request,
                            crate::model::ServerRequest::PingRequest(_)
                        ) =>
                {
                    let response = ClientJsonRpcMessage::response(
                        crate::model::ClientResult::empty(()),
                        request.id,
                    );
                    tokio::time::timeout(
                        config.control_request_timeout,
                        client.post_message_with_response_limits(
                            config.uri.clone(),
                            response,
                            session.clone(),
                            config.auth_header.clone(),
                            headers.clone(),
                            config.response_limits(),
                        ),
                    )
                    .await
                    .map_err(|_| StreamableHttpError::ControlRequestTimeout)??
                    .expect_accepted_or_json()?;
                }
                ServerJsonRpcMessage::Notification(ref notification)
                    if legacy
                        && matches!(
                            notification.notification,
                            crate::model::ServerNotification::LoggingMessageNotification(_)
                        ) =>
                {
                    context
                        .send_to_handler(message)
                        .await
                        .map_err(|_| StreamableHttpError::TransportChannelClosed)?;
                }
                _ => debug!("ignoring unsupported pre-initialization SSE message"),
            }
        }
        Err(StreamableHttpError::UnexpectedEndOfStream)
    }

    fn initialized_info(message: &ServerJsonRpcMessage) -> Option<&crate::model::InitializeResult> {
        match message {
            ServerJsonRpcMessage::Response(response) => match &response.result {
                ServerResult::InitializeResult(info) => Some(info),
                _ => None,
            },
            _ => None,
        }
    }

    /// Reinitialize an expired session. The replacement is provisional until
    /// its response has been validated and notifications/initialized succeeds.
    async fn perform_reinitialization(
        client: C,
        saved_init_request: ClientJsonRpcMessage,
        config: &StreamableHttpClientTransportConfig,
        context: &mut super::worker::WorkerContext<Self>,
        cleanup: &mut Option<SessionCleanupInfo<C>>,
        original_peer: &crate::model::InitializeResult,
    ) -> Result<
        (
            Option<Arc<str>>,
            ProtocolVersion,
            HashMap<HeaderName, HeaderValue>,
        ),
        StreamableHttpError<C::Error>,
    > {
        let id = Self::client_request_id(&saved_init_request)
            .expect("session recovery requires an initialize request");
        let response = client
            .post_message_with_response_limits(
                config.uri.clone(),
                saved_init_request,
                None,
                config.auth_header.clone(),
                config.custom_headers.clone(),
                config.response_limits(),
            )
            .await?;
        let (init_msg, new_session_id) = Self::read_startup_response(
            client.clone(),
            config,
            response,
            true,
            config.custom_headers.clone(),
            context,
            cleanup,
        )
        .await?;
        if let ServerJsonRpcMessage::Error(error) = &init_msg
            && error
                .id
                .as_ref()
                .is_none_or(|actual| Self::response_id_matches(&id, actual))
        {
            return Err(StreamableHttpError::ReinitializationFailed(
                error.error.clone(),
            ));
        }
        let ServerJsonRpcMessage::Response(response) = &init_msg else {
            return Err(StreamableHttpError::UnexpectedServerResponse(
                "expected correlated recovery initialize result".into(),
            ));
        };
        let ServerResult::InitializeResult(info) = &response.result else {
            return Err(StreamableHttpError::UnexpectedServerResponse(
                "expected correlated recovery initialize result".into(),
            ));
        };
        if !Self::response_id_matches(&id, &response.id) {
            return Err(StreamableHttpError::UnexpectedServerResponse(
                "expected correlated recovery initialize result".into(),
            ));
        }
        if !ProtocolVersion::KNOWN_VERSIONS.contains(&info.protocol_version) {
            return Err(StreamableHttpError::UnexpectedServerResponse(
                "server selected an unsupported protocol version during recovery".into(),
            ));
        }

        let new_session_id = new_session_id.map(Arc::from);
        let (negotiated_version, new_protocol_headers) =
            negotiate_version_headers(&init_msg, config.custom_headers.clone());
        if let Some(cleanup) = cleanup.as_mut() {
            cleanup.protocol_headers = new_protocol_headers.clone();
        }
        if new_session_id.is_none() && !config.allow_stateless {
            return Err(StreamableHttpError::MissingSessionIdInResponse);
        }
        if info != original_peer {
            return Err(StreamableHttpError::UnexpectedServerResponse(
                "server metadata changed during recovery; reconnect required".into(),
            ));
        }

        let initialized_notification = ClientJsonRpcMessage::notification(
            ClientNotification::InitializedNotification(InitializedNotification {
                method: Default::default(),
                extensions: Default::default(),
            }),
        );
        // SEP-2243: notifications carry no Mcp-Param-*, so an empty tool cache suffices.
        let initialized_headers = build_request_headers(
            &new_protocol_headers,
            &initialized_notification,
            &ToolHeaderCache::default(),
            &negotiated_version,
        )
        .map_err(StreamableHttpError::InvalidRequestHeader)?;
        client
            .post_message_with_response_limits(
                config.uri.clone(),
                initialized_notification,
                new_session_id.clone(),
                config.auth_header.clone(),
                initialized_headers,
                config.response_limits(),
            )
            .await?
            .expect_accepted_or_json::<C::Error>()?;

        Ok((new_session_id, negotiated_version, new_protocol_headers))
    }
}

impl<C: StreamableHttpClient> Worker for StreamableHttpClientWorker<C> {
    type Role = RoleClient;
    type Error = StreamableHttpError<C::Error>;
    fn is_control_message(message: &ClientJsonRpcMessage) -> bool {
        match message {
            ClientJsonRpcMessage::Response(_) | ClientJsonRpcMessage::Error(_) => true,
            ClientJsonRpcMessage::Notification(notification) => matches!(
                notification.notification,
                ClientNotification::CancelledNotification(_)
            ),
            ClientJsonRpcMessage::Request(_) => false,
        }
    }
    fn supports_request_cancellation() -> bool {
        true
    }
    fn err_closed() -> Self::Error {
        StreamableHttpError::TransportChannelClosed
    }
    fn err_join(e: tokio::task::JoinError) -> Self::Error {
        StreamableHttpError::TokioJoinError(e)
    }
    fn config(&self) -> super::worker::WorkerConfig {
        super::worker::WorkerConfig {
            name: Some("StreamableHttpClientWorker".into()),
            channel_buffer_capacity: self.config.channel_buffer_capacity,
        }
    }
    async fn run(
        self,
        context: super::worker::WorkerContext<Self>,
    ) -> Result<(), WorkerQuitReason<Self::Error>> {
        let cancellation = context.cancellation_token.clone();
        let mut cleanup = None;
        let mut replacement_cleanup = None;
        let mut streams = tokio::task::JoinSet::new();
        let result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(WorkerQuitReason::Cancelled),
            result = self.run_http(context, &mut cleanup, &mut replacement_cleanup, &mut streams) => result,
        };
        // run_http owns all requests and streams. Its future has finished or
        // been dropped before any DELETE; cleanup is deliberately not cancelled.
        cancellation.cancel();
        streams.shutdown().await;
        tokio::join!(
            SessionCleanupInfo::delete(cleanup),
            SessionCleanupInfo::delete(replacement_cleanup),
        );
        result
    }
}

impl<C: StreamableHttpClient> StreamableHttpClientWorker<C> {
    async fn run_http(
        self,
        mut context: super::worker::WorkerContext<Self>,
        session_cleanup_info: &mut Option<SessionCleanupInfo<C>>,
        replacement_cleanup: &mut Option<SessionCleanupInfo<C>>,
        streams: &mut tokio::task::JoinSet<SseTaskResult<C::Error>>,
    ) -> Result<(), WorkerQuitReason<StreamableHttpError<C::Error>>> {
        let channel_buffer_capacity = self.config.channel_buffer_capacity;
        let (sse_worker_tx, mut sse_worker_rx) =
            tokio::sync::mpsc::channel::<QueuedSseMessage>(channel_buffer_capacity);
        let config = self.config.clone();
        let transport_task_ct = context.cancellation_token.clone();
        let _drop_guard = transport_task_ct.clone().drop_guard();
        let startup_request = context.recv_from_handler().await?;
        let is_legacy_startup = Self::is_initialize(&startup_request.message);
        let mut saved_init_request = None;
        let mut original_peer = None;
        let mut session_id = None;
        let mut negotiated_version = ProtocolVersion::default();
        let mut protocol_headers = config.custom_headers.clone();
        let mut uses_modern_http = !is_legacy_startup;
        let mut tool_header_cache = ToolHeaderCache::default();
        let mut first_inline_request = None;
        if is_legacy_startup {
            saved_init_request = Some(startup_request.message.clone());
            let WorkerSendRequest {
                message,
                mut responder,
                ..
            } = startup_request;
            let response = tokio::select! {
                biased;
                _ = responder.closed() => return Err(WorkerQuitReason::Cancelled),
                response = self.client.post_message_with_response_limits(
                    config.uri.clone(),
                    message,
                    None,
                    config.auth_header.clone(),
                    protocol_headers.clone(),
                    config.response_limits(),
                ) => response,
            };
            let response = match response {
                Ok(response) => {
                    let _ = responder.send(Ok(()));
                    response
                }
                Err(error) => {
                    let _ = responder.send(Err(error));
                    return Err(WorkerQuitReason::fatal(
                        StreamableHttpError::TransportChannelClosed,
                        "send initialize request",
                    ));
                }
            };
            let (message, id) = Self::read_startup_response(
                self.client.clone(),
                &config,
                response,
                true,
                protocol_headers.clone(),
                &mut context,
                session_cleanup_info,
            )
            .await
            .map_err(WorkerQuitReason::fatal_context(
                "process initialize response",
            ))?;
            session_id = id.map(Arc::<str>::from);
            if session_id.is_none() && !config.allow_stateless {
                return Err(WorkerQuitReason::fatal(
                    StreamableHttpError::MissingSessionIdInResponse,
                    "process initialize response",
                ));
            }
            (negotiated_version, protocol_headers) =
                negotiate_version_headers(&message, config.custom_headers.clone());
            original_peer = Self::initialized_info(&message).cloned();
            if let Some(cleanup) = session_cleanup_info.as_mut() {
                cleanup.protocol_headers = protocol_headers.clone();
            }
            context.send_to_handler(message).await?;
            let mut initialized_notification = context.recv_from_handler().await?;
            let initialized_headers = build_request_headers(
                &protocol_headers,
                &initialized_notification.message,
                &tool_header_cache,
                &negotiated_version,
            )
            .map_err(|error| {
                WorkerQuitReason::fatal(
                    StreamableHttpError::InvalidRequestHeader(error),
                    "build initialized notification headers",
                )
            })?;
            let response = tokio::select! {
                biased;
                _ = initialized_notification.responder.closed() => {
                    return Err(WorkerQuitReason::Cancelled);
                }
                response = self.client.post_message_with_response_limits(
                    config.uri.clone(),
                    initialized_notification.message,
                    session_id.clone(),
                    config.auth_header.clone(),
                    initialized_headers,
                    config.response_limits(),
                ) => response.and_then(StreamableHttpPostResponse::expect_accepted_or_json),
            };
            let failed = response.is_err();
            let _ = initialized_notification.responder.send(response);
            if failed {
                return Err(WorkerQuitReason::fatal(
                    StreamableHttpError::TransportChannelClosed,
                    "send initialized notification",
                ));
            }
        } else {
            // Inline startup is an ordinary POST. A timed-out discover send
            // must leave the same transport available for legacy fallback.
            first_inline_request = Some(startup_request);
        }
        #[expect(
            clippy::large_enum_variant,
            reason = "the event is short-lived and boxing would add allocation in the event loop"
        )]
        enum Event<C: StreamableHttpClient> {
            ClientMessage(WorkerSendRequest<StreamableHttpClientWorker<C>>),
            ControlMessage(WorkerSendRequest<StreamableHttpClientWorker<C>>),
            StartPost(WorkerSendRequest<StreamableHttpClientWorker<C>>),
            PostResult(PostResult<C>),
            RecoveryTimeout,
            ServerMessage(QueuedSseMessage),
            StreamResult {
                origin: SseTaskOrigin,
                result: Result<(), StreamableHttpError<C::Error>>,
            },
        }
        let mut pending_stream_response_ids = HashSet::new();
        let mut callbacks = SessionCallbacks::default();
        let mut request_stream_cancellations =
            HashMap::<RequestId, Arc<RequestCancellationRegistration>>::new();
        let mut posts = FuturesUnordered::<BoxFuture<'static, PostResult<C>>>::new();
        let mut control_posts = FuturesUnordered::<BoxFuture<'static, PostResult<C>>>::new();
        let mut session_cancellation = CancellationToken::new();
        let mut pending_message = first_inline_request;
        let mut recovery_posts = VecDeque::<WorkerSendRequest<Self>>::new();
        let mut recovery_deadline: Option<tokio::time::Instant> = None;
        let mut retrying_recovery = false;
        // A session-expired GET has no POST to retry; recovery only replaces the session.
        let mut recovery_requested = false;
        let mut listener_expired = false;
        let mut last_stream_recovery: Option<tokio::time::Instant> = None;
        let mut barrier_in_flight = false;
        let max_concurrent_requests = config.max_concurrent_requests.max(1);
        let max_active_streams = config.max_active_response_streams.max(1);
        let mut awaiting_fallback_initialized = false;
        if let Some(session_id) = &session_id {
            Self::spawn_common_stream(
                streams,
                self.client.clone(),
                session_id.clone(),
                &config,
                protocol_headers.clone(),
                sse_worker_tx.clone(),
                transport_task_ct.clone(),
            );
        }
        // Each POST uses the session and headers chosen when it starts.
        // Only this loop updates the current session and protocol version.
        let loop_result: Result<(), WorkerQuitReason<StreamableHttpError<C::Error>>> = 'main_loop: loop {
            if retrying_recovery && recovery_posts.is_empty() && posts.is_empty() {
                retrying_recovery = false;
            }
            if !retrying_recovery
                && (!recovery_posts.is_empty() || recovery_requested)
                && posts.is_empty()
                && control_posts.is_empty()
            {
                // Old POSTs have finished or reached the drain deadline.
                // Retry only ordinary POSTs that returned SessionExpired, at most once each.
                session_cancellation.cancel();
                recovery_deadline = None;
                recovery_requested = false;
                let recovery = tokio::time::timeout(
                    config.session_recovery_timeout,
                    Self::perform_reinitialization(
                        self.client.clone(),
                        saved_init_request
                            .clone()
                            .expect("session recovery requires an initialize request"),
                        &config,
                        &mut context,
                        replacement_cleanup,
                        original_peer
                            .as_ref()
                            .expect("recovery requires completed initialization"),
                    ),
                )
                .await
                .unwrap_or(Err(StreamableHttpError::SessionRecoveryTimeout));
                match recovery {
                    Ok((new_session_id, new_version, new_headers)) => {
                        streams.abort_all();
                        while streams.join_next().await.is_some() {}
                        request_stream_cancellations.clear();
                        Self::drain_queued_stream_messages(
                            &mut sse_worker_rx,
                            &mut context,
                            &mut pending_stream_response_ids,
                            &mut request_stream_cancellations,
                            &mut callbacks,
                            &mut tool_header_cache,
                            &negotiated_version,
                        )
                        .await?;
                        if !callbacks.recovery_safe() {
                            Self::fail_recovery_posts(
                                &mut recovery_posts,
                                &mut pending_stream_response_ids,
                                &mut tool_header_cache,
                                StreamableHttpError::SessionReconnectRequired,
                            );
                            return Err(WorkerQuitReason::fatal(
                                StreamableHttpError::SessionReconnectRequired,
                                "refusing to route pending callbacks to a replacement session",
                            ));
                        }
                        Self::fail_pending_responses_except_retries(
                            &mut context,
                            &mut pending_stream_response_ids,
                            &recovery_posts,
                        )
                        .await?;
                        tool_header_cache = ToolHeaderCache::default();
                        session_id = new_session_id;
                        negotiated_version = new_version;
                        protocol_headers = new_headers;
                        *session_cleanup_info = replacement_cleanup.take();
                        // Do not send controls queued during recovery to the new session.
                        context.advance_control_generation();
                        session_cancellation = CancellationToken::new();
                        let mut reset = crate::model::CustomNotification::new(
                            "notifications/rmcp/session_reset",
                            None,
                        );
                        reset.extensions.insert(StreamableHttpSessionReset);
                        // This shares the FIFO with replacement replies. The
                        // service invalidates its cache before accepting them.
                        context
                            .send_to_handler(ServerJsonRpcMessage::notification(
                                crate::model::ServerNotification::CustomNotification(reset),
                            ))
                            .await?;
                        listener_expired = false;
                        if let Some(session_id) = &session_id {
                            Self::spawn_common_stream(
                                streams,
                                self.client.clone(),
                                session_id.clone(),
                                &config,
                                protocol_headers.clone(),
                                sse_worker_tx.clone(),
                                transport_task_ct.clone(),
                            );
                        }
                        retrying_recovery = !recovery_posts.is_empty();
                    }
                    Err(error) => {
                        tracing::warn!(%error, "session recovery failed");
                        // Keep the cleanup record owned by run until DELETE settles,
                        // including if shutdown cancels this branch.
                        if let Some(cleanup) = replacement_cleanup.clone() {
                            SessionCleanupInfo::delete(Some(cleanup)).await;
                            *replacement_cleanup = None;
                        }
                        session_cancellation = CancellationToken::new();
                        // The old stream could have queued a reply during the handshake.
                        Self::drain_queued_stream_messages(
                            &mut sse_worker_rx,
                            &mut context,
                            &mut pending_stream_response_ids,
                            &mut request_stream_cancellations,
                            &mut callbacks,
                            &mut tool_header_cache,
                            &negotiated_version,
                        )
                        .await?;
                        Self::fail_recovery_posts(
                            &mut recovery_posts,
                            &mut pending_stream_response_ids,
                            &mut tool_header_cache,
                            error,
                        );
                        if listener_expired {
                            return Err(WorkerQuitReason::fatal(
                                StreamableHttpError::SessionExpired,
                                "session recovery failed after the SSE listener expired",
                            ));
                        }
                    }
                }
                continue;
            }

            // Reserve a stream slot before starting each ordinary POST, since
            // the HTTP response type is not known until the headers arrive.
            // Allow one additional standalone legacy listener.
            let stream_limit = max_active_streams.saturating_add(usize::from(session_id.is_some()));
            let has_post_capacity = posts.len() < max_concurrent_requests
                && streams.len().saturating_add(posts.len()) < stream_limit;
            // A GET-triggered recovery has no queued POSTs, but new ordinary
            // POSTs must still wait for it; otherwise they are sent on the
            // known-expired session and can be canceled at the recovery deadline.
            let may_start = (retrying_recovery
                || (recovery_posts.is_empty() && !recovery_requested))
                && !barrier_in_flight
                && has_post_capacity;
            let may_receive = pending_message.is_none() && !retrying_recovery;
            let queued = if retrying_recovery {
                recovery_posts.front_mut()
            } else {
                pending_message.as_mut()
            };
            let has_queued = queued.is_some();
            let can_process_queued = queued.as_ref().is_some_and(|request| {
                let retry_completed = retrying_recovery
                    && Self::client_request_id(&request.message)
                        .is_some_and(|id| !pending_stream_response_ids.contains(&id));
                let ordering_satisfied =
                    !Self::is_ordering_barrier(&request.message, &negotiated_version)
                        || (posts.is_empty() && control_posts.is_empty());
                let fallback = saved_init_request.is_none()
                    && Self::is_initialize(&request.message)
                    && posts.is_empty()
                    && control_posts.is_empty();
                retry_completed || fallback || (may_start && ordering_satisfied)
            });
            let event = tokio::select! {
                _ = async {
                    if can_process_queued {
                        return;
                    }
                    let request = queued.expect("a POST is queued");
                    let cancellation = request.cancellation_token().unwrap_or_default();
                    tokio::select! {
                        _ = request.responder.closed() => {}
                        _ = cancellation.cancelled() => {}
                    }
                }, if has_queued => {
                    let request = if retrying_recovery {
                        recovery_posts.pop_front()
                    } else {
                        pending_message.take()
                    };
                    Event::StartPost(request.expect("a POST is ready to start"))
                }
                _ = transport_task_ct.cancelled() => {
                    tracing::debug!("cancelled");
                    break 'main_loop Err(WorkerQuitReason::Cancelled);
                }
                message = context.from_handler_rx.recv(), if may_receive => {
                    match message {
                        Some(msg) => Event::ClientMessage(msg),
                        None => break 'main_loop Err(WorkerQuitReason::HandlerTerminated),
                    }
                },
                message = context.control_from_handler_rx.recv(),
                    if control_posts.is_empty() && !session_cancellation.is_cancelled() => {
                    match message {
                        Some(msg) => Event::ControlMessage(msg),
                        None => break 'main_loop Err(WorkerQuitReason::HandlerTerminated),
                    }
                },
                Some(result) = posts.next(), if !posts.is_empty() => {
                    Event::PostResult(result)
                },
                Some(result) = control_posts.next(), if !control_posts.is_empty() => {
                    Event::PostResult(result)
                },
                _ = async {
                    if let Some(deadline) = recovery_deadline {
                        tokio::time::sleep_until(deadline).await;
                    }
                }, if recovery_deadline.is_some() => Event::RecoveryTimeout,
                message = sse_worker_rx.recv() => {
                    let Some(message) = message else {
                        tracing::trace!("transport dropped, exiting");
                        break 'main_loop Err(WorkerQuitReason::HandlerTerminated);
                    };
                    Event::ServerMessage(message)
                },
                terminated_stream = streams.join_next(), if !streams.is_empty() => {
                    match terminated_stream {
                        Some(Ok((origin, result))) => Event::StreamResult { origin, result },
                        Some(Err(error)) => Event::StreamResult {
                            origin: SseTaskOrigin::Unknown,
                            result: Err(StreamableHttpError::TokioJoinError(error)),
                        },
                        None => continue,
                    }
                }
            };
            match event {
                Event::ClientMessage(send_request) => {
                    pending_message = Some(send_request);
                }
                Event::ControlMessage(send_request) => {
                    if send_request.responder.is_closed() {
                        continue;
                    }
                    let cancellation_request_id =
                        Self::cancellation_request_id(&send_request.message);
                    let stale = send_request.control_generation() != context.control_generation();
                    if stale {
                        // Do not send old controls to a replacement session.
                        let result = match cancellation_request_id {
                            Some(_) => Ok(()),
                            None => Err(StreamableHttpError::SessionExpired),
                        };
                        let _ = send_request.responder.send(result);
                        continue;
                    }
                    if let Some(request_id) = cancellation_request_id {
                        drop(request_stream_cancellations.remove(request_id));
                        pending_stream_response_ids.remove(request_id);
                        tool_header_cache.remove_page(request_id);
                        if uses_modern_http {
                            let _ = send_request.responder.send(Ok(()));
                            continue;
                        }
                    }
                    let (version, headers) = match request_version_headers(
                        &protocol_headers,
                        &send_request.message,
                        &negotiated_version,
                        &tool_header_cache,
                    ) {
                        Ok(headers) => headers,
                        Err(error) => {
                            let _ = send_request
                                .responder
                                .send(Err(StreamableHttpError::InvalidRequestHeader(error)));
                            continue;
                        }
                    };
                    control_posts.push(Self::post_request(
                        self.client.clone(),
                        &config,
                        send_request,
                        PostSession {
                            id: session_id.clone(),
                            headers,
                            version,
                            cancellation: session_cancellation.clone(),
                        },
                        transport_task_ct.clone(),
                        false,
                    ));
                }
                Event::RecoveryTimeout => {
                    recovery_deadline = None;
                    session_cancellation.cancel();
                    tracing::warn!("old-session POSTs did not finish before the recovery deadline");
                }
                Event::StartPost(send_request) => {
                    let request_id = Self::client_request_id(&send_request.message);
                    let send_cancelled = send_request.responder.is_closed()
                        || send_request
                            .cancellation_token()
                            .is_some_and(|token| token.is_cancelled());
                    let retry_completed = retrying_recovery
                        && request_id
                            .as_ref()
                            .is_some_and(|id| !pending_stream_response_ids.contains(id));
                    if send_cancelled || retry_completed {
                        if retrying_recovery && let Some(id) = &request_id {
                            pending_stream_response_ids.remove(id);
                            tool_header_cache.remove_page(id);
                        }
                        let _ = send_request.responder.send(Ok(()));
                        continue;
                    }
                    let message = &send_request.message;
                    if saved_init_request.is_none() && Self::is_initialize(message) {
                        let init_request = message.clone();
                        let WorkerSendRequest {
                            message,
                            mut responder,
                            ..
                        } = send_request;
                        // Cleanly abandon any timed-out inline discovery SSE.
                        // Its late frames cannot become part of the legacy handshake.
                        streams.shutdown().await;
                        request_stream_cancellations.clear();
                        pending_stream_response_ids.clear();
                        callbacks = SessionCallbacks::default();
                        tool_header_cache = ToolHeaderCache::default();
                        while sse_worker_rx.try_recv().is_ok() {}
                        let response = tokio::select! {
                            biased;
                            _ = responder.closed() => continue,
                            response = self.client.post_message_with_response_limits(
                                config.uri.clone(),
                                message,
                                None,
                                config.auth_header.clone(),
                                config.custom_headers.clone(),
                                config.response_limits(),
                            ) => response,
                        };
                        let response = match response {
                            Ok(response) => {
                                let _ = responder.send(Ok(()));
                                response
                            }
                            Err(error) => {
                                let _ = responder.send(Err(error));
                                continue;
                            }
                        };
                        uses_modern_http = false;
                        saved_init_request = Some(init_request);
                        let (initialize_response, new_session_id) = Self::read_startup_response(
                            self.client.clone(),
                            &config,
                            response,
                            true,
                            config.custom_headers.clone(),
                            &mut context,
                            session_cleanup_info,
                        )
                        .await
                        .map_err(WorkerQuitReason::fatal_context(
                            "process fallback initialize response",
                        ))?;
                        session_id = new_session_id.map(Arc::from);
                        if session_id.is_none() && !config.allow_stateless {
                            return Err(WorkerQuitReason::fatal(
                                StreamableHttpError::<C::Error>::MissingSessionIdInResponse,
                                "process fallback initialize response",
                            ));
                        }
                        (negotiated_version, protocol_headers) = negotiate_version_headers(
                            &initialize_response,
                            config.custom_headers.clone(),
                        );
                        original_peer = Self::initialized_info(&initialize_response).cloned();
                        if let Some(cleanup) = session_cleanup_info.as_mut() {
                            cleanup.protocol_headers = protocol_headers.clone();
                        }
                        context.send_to_handler(initialize_response).await?;
                        awaiting_fallback_initialized = true;
                        continue;
                    }

                    let barrier = Self::is_ordering_barrier(message, &negotiated_version);
                    debug_assert!(!barrier || (posts.is_empty() && control_posts.is_empty()));
                    let inline_version = match message {
                        ClientJsonRpcMessage::Request(request) => {
                            request.request.get_meta().protocol_version()
                        }
                        _ => None,
                    };
                    let (request_version, request_headers) = match request_version_headers(
                        &protocol_headers,
                        message,
                        &negotiated_version,
                        &tool_header_cache,
                    ) {
                        Ok(headers) => headers,
                        Err(error) => {
                            if retrying_recovery && let Some(id) = &request_id {
                                pending_stream_response_ids.remove(id);
                                tool_header_cache.remove_page(id);
                            }
                            let _ = send_request
                                .responder
                                .send(Err(StreamableHttpError::InvalidRequestHeader(error)));
                            continue;
                        }
                    };
                    if inline_version.is_some() {
                        negotiated_version = request_version.clone();
                        if let Ok(value) = HeaderValue::from_str(request_version.as_str()) {
                            protocol_headers
                                .insert(HeaderName::from_static("mcp-protocol-version"), value);
                        }
                        if let Some(cleanup) = session_cleanup_info.as_mut() {
                            cleanup.protocol_headers = protocol_headers.clone();
                        }
                    }
                    tool_header_cache.track(message, &request_version);
                    barrier_in_flight = barrier;
                    // The common stream can return a response before this POST finishes.
                    if let Some(request_id) = request_id {
                        pending_stream_response_ids.insert(request_id);
                    }
                    posts.push(Self::post_request(
                        self.client.clone(),
                        &config,
                        send_request,
                        PostSession {
                            id: session_id.clone(),
                            headers: request_headers,
                            version: request_version,
                            cancellation: session_cancellation.clone(),
                        },
                        transport_task_ct.clone(),
                        !retrying_recovery
                            && config.reinit_on_expired_session
                            && saved_init_request.is_some()
                            && original_peer.is_some(),
                    ));
                }
                Event::PostResult(PostResult {
                    reply,
                    callback_reply_id,
                    request_id,
                    is_control,
                    is_initialized_notification,
                    request_cancellation,
                    response,
                    version,
                }) => {
                    if !is_control {
                        // An ordering barrier runs without other ordinary POSTs.
                        barrier_in_flight = false;
                    }
                    if request_id.is_some()
                        && matches!(
                            &response,
                            Some(Err(_) | Ok(StreamableHttpPostResponse::Accepted))
                        )
                    {
                        // Resolve any common-stream reply already queued before failing
                        // this POST or moving it to the recovery queue.
                        Self::drain_queued_stream_messages(
                            &mut sse_worker_rx,
                            &mut context,
                            &mut pending_stream_response_ids,
                            &mut request_stream_cancellations,
                            &mut callbacks,
                            &mut tool_header_cache,
                            &negotiated_version,
                        )
                        .await?;
                    }
                    if request_id
                        .as_ref()
                        .is_some_and(|id| !pending_stream_response_ids.contains(id))
                    {
                        // A stream response or cancellation already completed this request.
                        let _ = reply.into_responder().send(Ok(()));
                        continue;
                    }
                    let will_retry =
                        matches!(&response, Some(Err(StreamableHttpError::SessionExpired)))
                            && matches!(&reply, PostReply::Replayable(_));
                    let awaits_stream_response = !is_control
                        && matches!(&response, Some(Ok(StreamableHttpPostResponse::Sse(..))));
                    if !will_retry && !awaits_stream_response && let Some(id) = &request_id {
                        pending_stream_response_ids.remove(id);
                        if !matches!(&response, Some(Ok(StreamableHttpPostResponse::Json(..)))) {
                            tool_header_cache.remove_page(id);
                        }
                    }
                    let Some(response) = response else {
                        let _ = reply.into_responder().send(Ok(()));
                        continue;
                    };
                    if let Some(id) = callback_reply_id
                        && matches!(
                            &response,
                            Ok(StreamableHttpPostResponse::Accepted
                                | StreamableHttpPostResponse::Json(..))
                        )
                    {
                        callbacks.pending.remove(&id);
                    }
                    let responder = match reply {
                        PostReply::Replayable(request) if will_retry => {
                            if !session_cancellation.is_cancelled() {
                                recovery_deadline.get_or_insert_with(|| {
                                    tokio::time::Instant::now() + config.session_recovery_timeout
                                });
                            }
                            recovery_posts.push_back(request);
                            continue;
                        }
                        reply => reply.into_responder(),
                    };
                    let send_result = match response {
                        Err(e) => Err(e),
                        Ok(StreamableHttpPostResponse::Accepted) if request_id.is_some() => {
                            Err(StreamableHttpError::UnexpectedServerResponse(
                                Cow::Borrowed("request POST acknowledged without a JSON-RPC reply"),
                            ))
                        }
                        Ok(StreamableHttpPostResponse::Accepted) => {
                            tracing::trace!("client message accepted");
                            Ok(())
                        }
                        Ok(StreamableHttpPostResponse::Json(mut message, ..)) => {
                            tool_header_cache.handle(&mut message, &version);
                            callbacks.observe(&message);
                            context.send_to_handler(message).await?;
                            Ok(())
                        }
                        Ok(StreamableHttpPostResponse::Sse(..)) if is_control => {
                            // Control sends use a reserved POST slot and do not
                            // initiate request-scoped SSE response streams.
                            Err(StreamableHttpError::UnexpectedServerResponse(
                                "unexpected SSE response to a control POST".into(),
                            ))
                        }
                        Ok(StreamableHttpPostResponse::Sse(stream, ..)) => {
                            let stream_request_id = request_id;
                            let sse_stream = Self::response_sse_to_jsonrpc(
                                stream,
                                session_id.clone(),
                                self.client.clone(),
                                config.uri.clone(),
                                config.auth_header.clone(),
                                protocol_headers.clone(),
                                config.max_sse_event_size,
                                self.config.retry_config.clone(),
                                uses_modern_http,
                            );
                            let request_ct = request_cancellation
                                .as_ref()
                                .map(|registration| registration.token())
                                .unwrap_or_else(|| transport_task_ct.child_token());
                            // A legacy adapter may need the open stream to handle cancellation.
                            let stream_ct = if uses_modern_http {
                                request_ct.clone()
                            } else {
                                request_cancellation
                                    .as_ref()
                                    .map(|registration| registration.lifetime_token())
                                    .unwrap_or_else(|| request_ct.clone())
                            };
                            if let (Some(request_id), Some(registration)) =
                                (stream_request_id.as_ref(), request_cancellation)
                            {
                                request_stream_cancellations
                                    .insert(request_id.clone(), registration);
                            }
                            let stream_tx = sse_worker_tx.clone();
                            let origin = match &stream_request_id {
                                Some(id) => InboundStreamOrigin::OutboundRequest(id.clone()),
                                None => InboundStreamOrigin::Unassociated,
                            };
                            streams.spawn(async move {
                                let result = Self::run_response_stream(
                                    sse_stream,
                                    stream_tx,
                                    origin,
                                    request_ct,
                                    stream_ct,
                                    uses_modern_http,
                                    version,
                                )
                                .await;
                                (SseTaskOrigin::Response(stream_request_id), result)
                            });
                            tracing::trace!("got new sse stream");
                            Ok(())
                        }
                    };
                    let initialized = awaiting_fallback_initialized && is_initialized_notification;
                    let initialized_failed = initialized && send_result.is_err();
                    let _ = responder.send(send_result);
                    if initialized_failed {
                        return Err(WorkerQuitReason::fatal(
                            StreamableHttpError::TransportChannelClosed,
                            "send fallback initialized notification",
                        ));
                    }
                    if initialized {
                        if let Some(session_id) = &session_id {
                            Self::spawn_common_stream(
                                streams,
                                self.client.clone(),
                                session_id.clone(),
                                &config,
                                protocol_headers.clone(),
                                sse_worker_tx.clone(),
                                transport_task_ct.clone(),
                            );
                        }
                        awaiting_fallback_initialized = false;
                    }
                }
                Event::ServerMessage(message) => {
                    Self::deliver_sse_message(
                        message,
                        &mut context,
                        &mut pending_stream_response_ids,
                        &mut request_stream_cancellations,
                        &mut callbacks,
                        &mut tool_header_cache,
                        &negotiated_version,
                    )
                    .await?;
                }
                Event::StreamResult { origin, result } => {
                    let session_expired =
                        matches!(&result, Err(StreamableHttpError::SessionExpired));
                    let malformed = matches!(
                        &result,
                        Err(StreamableHttpError::Sse(error)) if is_malformed_message(error)
                    );
                    let is_listener = matches!(&origin, SseTaskOrigin::Listener);
                    if matches!(&origin, SseTaskOrigin::Response(Some(_)))
                        || (is_listener && (malformed || session_expired))
                    {
                        Self::drain_queued_stream_messages(
                            &mut sse_worker_rx,
                            &mut context,
                            &mut pending_stream_response_ids,
                            &mut request_stream_cancellations,
                            &mut callbacks,
                            &mut tool_header_cache,
                            &negotiated_version,
                        )
                        .await?;
                    }
                    if let SseTaskOrigin::Response(Some(request_id)) = origin {
                        let cancelled = request_stream_cancellations
                            .remove(&request_id)
                            .is_some_and(|registration| registration.token().is_cancelled());
                        tool_header_cache.remove_page(&request_id);
                        if pending_stream_response_ids.remove(&request_id) && !cancelled {
                            // The interrupted POST already ran and its response
                            // stream is gone, so replaying it is unsafe; fail the
                            // caller with the session-expiry signal instead.
                            let error = if session_expired {
                                ErrorData::internal_error("Session expired (HTTP 404)", None)
                            } else if malformed {
                                ErrorData::parse_error("invalid JSON-RPC SSE message", None)
                            } else {
                                ErrorData::transport_closed(
                                    "streamable HTTP response stream closed before its final response",
                                )
                            };
                            context
                                .send_to_handler(ServerJsonRpcMessage::error(
                                    error,
                                    Some(request_id),
                                ))
                                .await?;
                        }
                    }
                    if session_expired
                        && config.reinit_on_expired_session
                        && saved_init_request.is_some()
                        && original_peer.is_some()
                    {
                        listener_expired |= is_listener;
                        if stream_recovery_allowed(
                            last_stream_recovery,
                            config.session_recovery_timeout,
                        ) {
                            let now = tokio::time::Instant::now();
                            last_stream_recovery = Some(now);
                            recovery_requested = true;
                            if !session_cancellation.is_cancelled() {
                                recovery_deadline
                                    .get_or_insert(now + config.session_recovery_timeout);
                            }
                        } else if is_listener
                            && !recovery_requested
                            && (retrying_recovery || recovery_posts.is_empty())
                        {
                            return Err(WorkerQuitReason::fatal(
                                StreamableHttpError::SessionExpired,
                                "SSE listener expired before another session recovery was allowed",
                            ));
                        }
                    }
                    if let Err(error) = result {
                        if is_listener && malformed {
                            return Err(WorkerQuitReason::fatal(
                                error,
                                "invalid JSON-RPC on the SSE listener",
                            ));
                        }
                        if malformed {
                            tracing::warn!(%error, "sse client event stream terminated with error");
                        } else {
                            tracing::warn!(?error, "sse client event stream terminated with error");
                        }
                    }
                }
            }
        };

        loop_result
    }
}

/// Local marker on the `notifications/rmcp/session_reset` custom notification.
////
/// The HTTP worker emits this after replacing an expired legacy session with
/// an equivalent one, before replaying requests. Legacy session-local state
/// (for example, resource subscriptions and logging levels) must be restored
/// by the application. In a client handler's `on_custom_notification`, check
/// `NotificationContext::extensions` for this marker, not just the method:
/// the remote server cannot set local extensions.
#[derive(Debug, Clone, Copy)]
pub struct StreamableHttpSessionReset;

/// A client-agnostic HTTP transport for RMCP that supports streaming responses.
///
/// This transport allows you to choose your preferred HTTP client implementation
/// by implementing the [`StreamableHttpClient`] trait. The transport handles
/// session management, SSE streaming, and automatic reconnection.
///
/// # Usage
///
/// ## Using reqwest
///
/// ```rust,no_run
/// use rmcp::transport::StreamableHttpClientTransport;
///
/// // Enable the reqwest feature in Cargo.toml:
/// // rmcp = { version = "0.5", features = ["transport-streamable-http-client-reqwest"] }
///
/// let transport = StreamableHttpClientTransport::from_uri("http://localhost:8000/mcp");
/// ```
///
/// ## Using a custom HTTP client
///
/// ```rust,no_run
/// use rmcp::transport::streamable_http_client::{
///     StreamableHttpClient,
///     StreamableHttpClientTransport,
///     StreamableHttpClientTransportConfig
/// };
/// use std::sync::Arc;
/// use std::collections::HashMap;
/// use futures::stream::BoxStream;
/// use rmcp::model::ClientJsonRpcMessage;
/// use http::{HeaderName, HeaderValue};
/// use sse_stream::{Sse, Error as SseError};
///
/// #[derive(Clone)]
/// struct MyHttpClient;
///
/// #[derive(Debug, thiserror::Error)]
/// struct MyError;
///
/// impl std::fmt::Display for MyError {
///     fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
///         write!(f, "MyError")
///     }
/// }
///
/// impl StreamableHttpClient for MyHttpClient {
///     type Error = MyError;
///
///     async fn post_message(
///         &self,
///         _uri: Arc<str>,
///         _message: ClientJsonRpcMessage,
///         _session_id: Option<Arc<str>>,
///         _auth_header: Option<String>,
///         _custom_headers: HashMap<HeaderName, HeaderValue>,
///     ) -> Result<rmcp::transport::streamable_http_client::StreamableHttpPostResponse, rmcp::transport::streamable_http_client::StreamableHttpError<Self::Error>> {
///         todo!()
///     }
///
///     async fn delete_session(
///         &self,
///         _uri: Arc<str>,
///         _session_id: Arc<str>,
///         _auth_header: Option<String>,
///         _custom_headers: HashMap<HeaderName, HeaderValue>,
///     ) -> Result<(), rmcp::transport::streamable_http_client::StreamableHttpError<Self::Error>> {
///         todo!()
///     }
///
///     async fn get_stream(
///         &self,
///         _uri: Arc<str>,
///         _session_id: Option<Arc<str>>,
///         _last_event_id: Option<String>,
///         _auth_header: Option<String>,
///         _custom_headers: HashMap<HeaderName, HeaderValue>,
///     ) -> Result<BoxStream<'static, Result<Sse, SseError>>, rmcp::transport::streamable_http_client::StreamableHttpError<Self::Error>> {
///         todo!()
///     }
/// }
///
/// let transport = StreamableHttpClientTransport::with_client(
///     MyHttpClient,
///     StreamableHttpClientTransportConfig::with_uri("http://localhost:8000/mcp")
/// );
/// ```
///
/// # Feature Flags
///
/// - `transport-streamable-http-client`: Base feature providing the generic transport infrastructure
/// - `transport-streamable-http-client-reqwest`: Includes reqwest HTTP client support with convenience methods
pub type StreamableHttpClientTransport<C> = WorkerTransport<StreamableHttpClientWorker<C>>;

impl<C: StreamableHttpClient> StreamableHttpClientTransport<C> {
    /// Creates a new transport with a custom HTTP client implementation.
    ///
    /// This method allows you to use any HTTP client that implements the [`StreamableHttpClient`] trait.
    /// Use this when you want to use a custom HTTP client or when the reqwest feature is not enabled.
    ///
    /// # Arguments
    ///
    /// * `client` - Your HTTP client implementation
    /// * `config` - Transport configuration including the server URI
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use rmcp::transport::streamable_http_client::{
    ///     StreamableHttpClient,
    ///     StreamableHttpClientTransport,
    ///     StreamableHttpClientTransportConfig
    /// };
    /// use std::sync::Arc;
    /// use std::collections::HashMap;
    /// use futures::stream::BoxStream;
    /// use rmcp::model::ClientJsonRpcMessage;
    /// use http::{HeaderName, HeaderValue};
    /// use sse_stream::{Sse, Error as SseError};
    ///
    /// // Define your custom client
    /// #[derive(Clone)]
    /// struct MyHttpClient;
    ///
    /// #[derive(Debug, thiserror::Error)]
    /// struct MyError;
    ///
    /// impl std::fmt::Display for MyError {
    ///     fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    ///         write!(f, "MyError")
    ///     }
    /// }
    ///
    /// impl StreamableHttpClient for MyHttpClient {
    ///     type Error = MyError;
    ///
    ///     async fn post_message(
    ///         &self,
    ///         _uri: Arc<str>,
    ///         _message: ClientJsonRpcMessage,
    ///         _session_id: Option<Arc<str>>,
    ///         _auth_header: Option<String>,
    ///         _custom_headers: HashMap<HeaderName, HeaderValue>,
    ///     ) -> Result<rmcp::transport::streamable_http_client::StreamableHttpPostResponse, rmcp::transport::streamable_http_client::StreamableHttpError<Self::Error>> {
    ///         todo!()
    ///     }
    ///
    ///     async fn delete_session(
    ///         &self,
    ///         _uri: Arc<str>,
    ///         _session_id: Arc<str>,
    ///         _auth_header: Option<String>,
    ///         _custom_headers: HashMap<HeaderName, HeaderValue>,
    ///     ) -> Result<(), rmcp::transport::streamable_http_client::StreamableHttpError<Self::Error>> {
    ///         todo!()
    ///     }
    ///
    ///     async fn get_stream(
    ///         &self,
    ///         _uri: Arc<str>,
    ///         _session_id: Option<Arc<str>>,
    ///         _last_event_id: Option<String>,
    ///         _auth_header: Option<String>,
    ///         _custom_headers: HashMap<HeaderName, HeaderValue>,
    ///     ) -> Result<BoxStream<'static, Result<Sse, SseError>>, rmcp::transport::streamable_http_client::StreamableHttpError<Self::Error>> {
    ///         todo!()
    ///     }
    /// }
    ///
    /// let transport = StreamableHttpClientTransport::with_client(
    ///     MyHttpClient,
    ///     StreamableHttpClientTransportConfig::with_uri("http://localhost:8000/mcp")
    /// );
    /// ```
    pub fn with_client(client: C, config: StreamableHttpClientTransportConfig) -> Self {
        let worker = StreamableHttpClientWorker::new(client, config);
        WorkerTransport::spawn(worker)
    }
}
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StreamableHttpClientTransportConfig {
    pub uri: Arc<str>,
    /// SSE reconnect delay and retry policy. Resume GETs are additionally
    /// capped at three attempts without a cursor change; HTTP 410 ends a resume
    /// immediately. This cap does not apply to GETs without a cursor.
    pub retry_config: Arc<dyn SseRetryPolicy>,
    pub channel_buffer_capacity: usize,
    /// Maximum number of ordinary http POSTs in progress (default: 16).
    /// A POST stops counting when it completes or opens an sse response stream.
    /// Zero is treated as one. Cancellation and replies use a separate queue
    /// with one extra POST slot and use [`Self::control_request_timeout`].
    pub max_concurrent_requests: usize,
    /// Maximum number of request-scoped SSE streams and ordinary POSTs
    /// combined. Control POSTs and the standalone session listener do not
    /// consume this quota. Defaults to 256; a value of zero acts as one.
    pub max_active_response_streams: usize,
    /// Maximum time a cancellation or reply POST can run after it starts (default: five seconds).
    /// Time spent waiting in the control queue does not count toward this timeout.
    pub control_request_timeout: Duration,
    /// Maximum wait for old POSTs to finish from the first recovery trigger (default: five seconds).
    /// The new initialization handshake has a separate timeout of the same length.
    /// An unfinished old POST returns [`StreamableHttpError::SessionRecoveryTimeout`]
    /// and is not retried because the server may have processed it.
    pub session_recovery_timeout: Duration,
    /// if true, the transport will not require a session to be established
    pub allow_stateless: bool,
    /// The value to send in the authorization header
    pub auth_header: Option<String>,
    /// Custom HTTP headers to include with every request
    pub custom_headers: HashMap<HeaderName, HeaderValue>,
    /// Maximum raw size of one SSE event accepted from the server.
    ///
    /// The built-in reqwest and Unix socket clients enforce this value. Custom
    /// [`StreamableHttpClient`] implementations must override the corresponding
    /// `*_with_max_sse_event_size` methods to enforce it.
    pub max_sse_event_size: usize,
    /// Maximum complete JSON response body (default: 16 MiB).
    ///
    /// Built-in clients enforce this before decoding, including initialization,
    /// discovery, control requests and session recovery. Custom clients must
    /// override [`StreamableHttpClient::post_message_with_response_limits`].
    /// Zero accepts only an empty body; increase this for larger tool results.
    pub max_json_response_size: usize,
    /// Maximum HTTP error diagnostic prefix (default: 64 KiB).
    ///
    /// Non-JSON and unchallenged 401/403 error bodies are truncated, without
    /// draining the stream, so a large diagnostic page does not prevent legacy
    /// discovery fallback. Other JSON errors instead use `max_json_response_size`
    /// before parsing; only malformed or non-error JSON is truncated for
    /// diagnostics. Zero skips diagnostic text.
    /// Authentication challenges and session-expired responses are returned
    /// without buffering their bodies. Custom clients must override
    /// [`StreamableHttpClient::post_message_with_response_limits`].
    pub max_error_response_size: usize,
    /// Automatically creates a new session when the server reports an expired
    /// session (`http 404`).
    ///
    /// Ordinary POSTs that fail with `SessionExpired` in the same session share one
    /// recovery attempt:
    /// 1. Wait for old POSTs, up to [`Self::session_recovery_timeout`].
    /// 2. Repeat the original `initialize` handshake and open new streams.
    /// 3. Retry each ordinary POST that failed with `SessionExpired` once.
    ///
    /// Control POSTs and other POST failures are not retried. If recovery or a retry
    /// fails, the transport returns an error to the caller.
    ///
    /// A `404` on an SSE resume or listener GET is always terminal: the session is
    /// gone, so the interrupted request fails with a session-expired error instead
    /// of being replayed. It makes a single recovery request and restarts the
    /// listener on the new session.
    ///
    /// Stream-triggered recovery is event-driven, not scheduled:
    /// [`Self::session_recovery_timeout`] is a minimum interval between attempts,
    /// not a retry window. If the replacement listener also receives a `404`
    /// inside that interval with no other recovery queued, or listener-triggered
    /// recovery fails, the transport closes instead of staying connected
    /// without server-initiated messages. No timer retries recovery.
    pub reinit_on_expired_session: bool,
}

impl StreamableHttpClientTransportConfig {
    pub fn with_uri(uri: impl Into<Arc<str>>) -> Self {
        Self {
            uri: uri.into(),
            ..Default::default()
        }
    }

    /// Set how many ordinary POSTs can run at once. One keeps them serial; zero also means one.
    pub fn max_concurrent_requests(mut self, limit: usize) -> Self {
        self.max_concurrent_requests = limit.max(1);
        self
    }

    /// Set the timeout for cancellation and reply POSTs, starting when each POST starts.
    pub fn control_request_timeout(mut self, timeout: Duration) -> Self {
        self.control_request_timeout = timeout;
        self
    }

    /// Set the separate timeouts for waiting for old POSTs and creating a replacement session.
    pub fn session_recovery_timeout(mut self, timeout: Duration) -> Self {
        self.session_recovery_timeout = timeout;
        self
    }

    /// Set the authorization header to send with requests
    ///
    /// # Arguments
    ///
    /// * `value` - A bearer token without the `Bearer ` prefix
    pub fn auth_header<T: Into<String>>(mut self, value: T) -> Self {
        // set our authorization header
        self.auth_header = Some(value.into());
        self
    }

    /// Set custom HTTP headers to include with every request
    ///
    /// # Arguments
    ///
    /// * `custom_headers` - A HashMap of header names to header values
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use std::collections::HashMap;
    /// use http::{HeaderName, HeaderValue};
    /// use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    ///
    /// let mut headers = HashMap::new();
    /// headers.insert(
    ///     HeaderName::from_static("x-custom-header"),
    ///     HeaderValue::from_static("custom-value")
    /// );
    ///
    /// let config = StreamableHttpClientTransportConfig::with_uri("http://localhost:8000")
    ///     .custom_headers(headers);
    /// ```
    pub fn custom_headers(mut self, custom_headers: HashMap<HeaderName, HeaderValue>) -> Self {
        self.custom_headers = custom_headers;
        self
    }

    /// Set the maximum raw size of one SSE event accepted from the server.
    pub fn max_sse_event_size(mut self, bytes: usize) -> Self {
        self.max_sse_event_size = bytes;
        self
    }

    /// Set the maximum JSON response body size before decoding.
    pub fn max_json_response_size(mut self, bytes: usize) -> Self {
        self.max_json_response_size = bytes;
        self
    }

    /// Set the maximum HTTP error diagnostic prefix size (not the JSON limit).
    pub fn max_error_response_size(mut self, bytes: usize) -> Self {
        self.max_error_response_size = bytes;
        self
    }

    fn response_limits(&self) -> StreamableHttpResponseLimits {
        StreamableHttpResponseLimits {
            max_sse_event_size: self.max_sse_event_size,
            max_json_response_size: self.max_json_response_size,
            max_error_response_size: self.max_error_response_size,
        }
    }

    /// Set whether the transport should attempt transparent re-initialization on session expiration
    /// See [`Self::reinit_on_expired_session`] for details.
    /// # Example
    /// ```rust,no_run
    /// use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    /// let config = StreamableHttpClientTransportConfig::with_uri("http://localhost:8000")
    ///     .reinit_on_expired_session(true);
    /// ```
    pub fn reinit_on_expired_session(mut self, enable: bool) -> Self {
        self.reinit_on_expired_session = enable;
        self
    }
}

impl Default for StreamableHttpClientTransportConfig {
    fn default() -> Self {
        Self {
            uri: "localhost".into(),
            retry_config: Arc::new(ExponentialBackoff::default()),
            channel_buffer_capacity: 16,
            max_concurrent_requests: 16,
            max_active_response_streams: DEFAULT_MAX_ACTIVE_RESPONSE_STREAMS,
            control_request_timeout: Duration::from_secs(5),
            session_recovery_timeout: Duration::from_secs(5),
            allow_stateless: true,
            auth_header: None,
            custom_headers: HashMap::new(),
            max_sse_event_size: DEFAULT_MAX_SSE_EVENT_SIZE,
            max_json_response_size: StreamableHttpResponseLimits::default().max_json_response_size,
            max_error_response_size: StreamableHttpResponseLimits::default()
                .max_error_response_size,
            reinit_on_expired_session: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;
    use crate::{
        model::{
            GetExtensions, ListToolsResult, NumberOrString, ServerRequest, ServerResult, Tool,
        },
        service::InboundStreamOrigin,
    };

    #[tokio::test]
    async fn shared_sse_drain_returns_despite_repeated_refills() {
        let (to_handler, mut handler_rx) = tokio::sync::mpsc::channel(1);
        let (sse_tx, mut sse_rx) = tokio::sync::mpsc::channel(2);
        let response = |id| (legacy_init_response(NumberOrString::Number(id)), None);
        let mut context = super::super::worker::WorkerContext::with_test_handler(to_handler);
        let mut pending = HashSet::new();
        let mut cancellations = HashMap::new();
        let mut callbacks = SessionCallbacks::default();
        let mut cache = ToolHeaderCache::default();
        let version = ProtocolVersion::V_2025_11_25;
        let response_id = |message| match message {
            ServerJsonRpcMessage::Response(response) => response.id,
            _ => panic!("expected SSE response"),
        };

        for index in 0..32 {
            let id = index * 2;
            pending.extend([NumberOrString::Number(id), NumberOrString::Number(id + 1)]);
            sse_tx.try_send(response(id)).unwrap();
            sse_tx.try_send(response(id + 1)).unwrap();
            {
                let mut drain = std::pin::pin!(
                    StreamableHttpClientWorker::<StartupClient>::drain_queued_stream_messages(
                        &mut sse_rx,
                        &mut context,
                        &mut pending,
                        &mut cancellations,
                        &mut callbacks,
                        &mut cache,
                        &version,
                    )
                );
                assert!(futures::poll!(&mut drain).is_pending());
                // The worker is blocked on the handler queue. Replace the two
                // dequeued messages before allowing the original drain to resume.
                sse_tx.try_send(response(1000 + id)).unwrap();
                sse_tx.try_send(response(1001 + id)).unwrap();
                assert_eq!(response_id(handler_rx.try_recv().unwrap()), NumberOrString::Number(id));
                assert!(futures::poll!(&mut drain).is_ready());
                assert_eq!(response_id(handler_rx.try_recv().unwrap()), NumberOrString::Number(id + 1));
            }
            // Each snapshot leaves the exact two refills for later worker turns.
            assert_eq!(response_id(sse_rx.try_recv().unwrap().0), NumberOrString::Number(1000 + id));
            assert_eq!(response_id(sse_rx.try_recv().unwrap().0), NumberOrString::Number(1001 + id));
            assert!(pending.is_empty());
        }
    }

    fn legacy_initialize() -> ClientJsonRpcMessage {
        serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "fixture", "version": "1" }
            }
        }))
        .unwrap()
    }

    #[derive(Clone, Copy)]
    enum StartupBehavior {
        StallPost,
        StallSse,
        FailInitialized,
        PollWithPing,
        RetryInitialGet,
        StallDiscoveryPost,
        StallDiscoverySse,
    }

    #[derive(Clone)]
    struct StartupClient {
        behavior: StartupBehavior,
        started: Arc<tokio::sync::Notify>,
        delete_ids: Arc<Mutex<Vec<String>>>,
        resumed_cursors: Arc<Mutex<Vec<String>>>,
        ping_ids: Arc<Mutex<Vec<RequestId>>>,
        initial_gets: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl StartupClient {
        fn new(behavior: StartupBehavior) -> Self {
            Self {
                behavior,
                started: Arc::default(),
                delete_ids: Arc::default(),
                resumed_cursors: Arc::default(),
                ping_ids: Arc::default(),
                initial_gets: Arc::default(),
            }
        }
    }

    fn legacy_init_response(id: RequestId) -> ServerJsonRpcMessage {
        serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": id, "result": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "serverInfo": { "name": "fixture", "version": "1" }
            }
        }))
        .unwrap()
    }

    fn fixture_event(message: ServerJsonRpcMessage, id: Option<&str>) -> Sse {
        Sse {
            event: None,
            data: Some(serde_json::to_string(&message).unwrap()),
            id: id.map(str::to_owned),
            retry: None,
        }
    }

    impl StreamableHttpClient for StartupClient {
        type Error = std::io::Error;

        async fn post_message(
            &self,
            _uri: Arc<str>,
            message: ClientJsonRpcMessage,
            session: Option<Arc<str>>,
            _auth: Option<String>,
            _headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
            match message {
                ClientJsonRpcMessage::Request(request) => {
                    assert!(session.is_none());
                    self.started.notify_one();
                    if matches!(&request.request, ClientRequest::DiscoverRequest(_)) {
                        return match self.behavior {
                            StartupBehavior::StallDiscoveryPost => futures::future::pending().await,
                            StartupBehavior::StallDiscoverySse => {
                                Ok(StreamableHttpPostResponse::Sse(
                                    futures::stream::pending().boxed(),
                                    None,
                                ))
                            }
                            _ => panic!("unexpected discovery request"),
                        };
                    }
                    let id = request.id;
                    match self.behavior {
                        StartupBehavior::StallPost => futures::future::pending().await,
                        StartupBehavior::StallSse => Ok(StreamableHttpPostResponse::Sse(
                            futures::stream::pending().boxed(),
                            Some("allocated".into()),
                        )),
                        StartupBehavior::FailInitialized
                        | StartupBehavior::RetryInitialGet
                        | StartupBehavior::StallDiscoveryPost
                        | StartupBehavior::StallDiscoverySse => {
                            Ok(StreamableHttpPostResponse::Json(
                                legacy_init_response(id),
                                Some("allocated".into()),
                            ))
                        }
                        StartupBehavior::PollWithPing => Ok(StreamableHttpPostResponse::Sse(
                            futures::stream::iter([Ok(Sse {
                                event: None,
                                data: None,
                                id: Some("cursor".into()),
                                retry: Some(0),
                            })])
                            .boxed(),
                            Some("allocated".into()),
                        )),
                    }
                }
                ClientJsonRpcMessage::Response(response) => {
                    assert_eq!(session.as_deref(), Some("allocated"));
                    self.ping_ids.lock().unwrap().push(response.id);
                    Ok(StreamableHttpPostResponse::Accepted)
                }
                ClientJsonRpcMessage::Notification(_) => {
                    assert_eq!(session.as_deref(), Some("allocated"));
                    if matches!(self.behavior, StartupBehavior::FailInitialized) {
                        return Err(StreamableHttpError::UnexpectedEndOfStream);
                    }
                    Ok(StreamableHttpPostResponse::Accepted)
                }
                _ => panic!("unexpected startup message"),
            }
        }

        async fn delete_session(
            &self,
            _uri: Arc<str>,
            id: Arc<str>,
            _auth: Option<String>,
            _headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<(), StreamableHttpError<Self::Error>> {
            self.delete_ids.lock().unwrap().push(id.to_string());
            Ok(())
        }

        async fn get_stream(
            &self,
            _uri: Arc<str>,
            session: Option<Arc<str>>,
            cursor: Option<String>,
            _auth: Option<String>,
            _headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<BoxedSseStream, StreamableHttpError<Self::Error>> {
            assert_eq!(session.as_deref(), Some("allocated"));
            let Some(cursor) = cursor else {
                if !matches!(self.behavior, StartupBehavior::RetryInitialGet) {
                    return Err(StreamableHttpError::ServerDoesNotSupportSse);
                }
                if self
                    .initial_gets
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    == 0
                {
                    return Err(std::io::Error::other("temporary GET failure").into());
                }
                return Ok(futures::stream::iter([Ok(Sse {
                    event: None,
                    id: None,
                    retry: None,
                    data: Some(
                        r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#.into(),
                    ),
                })])
                .chain(futures::stream::pending())
                .boxed());
            };
            self.resumed_cursors.lock().unwrap().push(cursor);
            let ping = serde_json::from_value(json!({
                "jsonrpc": "2.0", "id": 9, "method": "ping"
            }))
            .unwrap();
            let client = self.clone();
            let events = futures::stream::once(async move { Ok(fixture_event(ping, None)) }).chain(
                futures::stream::once(async move {
                    assert_eq!(*client.ping_ids.lock().unwrap(), [RequestId::Number(9)]);
                    Ok(fixture_event(
                        legacy_init_response(RequestId::Number(1)),
                        None,
                    ))
                }),
            );
            Ok(events.boxed())
        }
    }

    async fn fixture_deadline<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(3), future)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn close_interrupts_first_message_post_and_sse_with_provisional_cleanup() {
        use crate::transport::Transport;
        for behavior in [
            None,
            Some(StartupBehavior::StallPost),
            Some(StartupBehavior::StallSse),
        ] {
            let client = StartupClient::new(behavior.unwrap_or(StartupBehavior::StallPost));
            let mut transport = StreamableHttpClientTransport::with_client(
                client.clone(),
                StreamableHttpClientTransportConfig::default(),
            );
            let mut send_task = None;
            match behavior {
                Some(StartupBehavior::StallPost) => {
                    send_task = Some(tokio::spawn(transport.send(legacy_initialize())));
                    fixture_deadline(client.started.notified()).await;
                }
                Some(StartupBehavior::StallSse) => {
                    fixture_deadline(transport.send(legacy_initialize()))
                        .await
                        .unwrap();
                }
                _ => {}
            }
            fixture_deadline(transport.close()).await.unwrap();
            if let Some(task) = send_task {
                let _ = task.await;
            }
            let deletes = client.delete_ids.lock().unwrap();
            if matches!(behavior, Some(StartupBehavior::StallSse)) {
                assert_eq!(*deletes, ["allocated"]);
            } else {
                assert!(deletes.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn cancelled_discovery_post_or_sse_still_allows_legacy_fallback() {
        use crate::transport::Transport;

        for behavior in [
            StartupBehavior::StallDiscoveryPost,
            StartupBehavior::StallDiscoverySse,
        ] {
            let client = StartupClient::new(behavior);
            let config = StreamableHttpClientTransportConfig {
                max_active_response_streams: 1,
                ..Default::default()
            };
            let mut transport = StreamableHttpClientTransport::with_client(client.clone(), config);
            let discover = serde_json::from_value(json!({
                "jsonrpc": "2.0", "id": 99, "method": "server/discover", "params": {}
            }))
            .unwrap();
            let mut send = Box::pin(transport.send(discover));
            if matches!(behavior, StartupBehavior::StallDiscoveryPost) {
                tokio::select! {
                    result = &mut send => panic!("discovery POST should remain pending: {result:?}"),
                    _ = fixture_deadline(client.started.notified()) => {}
                }
                drop(send);
            } else {
                fixture_deadline(send).await.unwrap();
            }
            fixture_deadline(transport.send(legacy_initialize()))
                .await
                .unwrap();
            assert!(matches!(
                fixture_deadline(transport.receive()).await,
                Some(ServerJsonRpcMessage::Response(_))
            ));
            let initialized = ClientJsonRpcMessage::notification(
                ClientNotification::InitializedNotification(InitializedNotification::default()),
            );
            fixture_deadline(transport.send(initialized)).await.unwrap();
            fixture_deadline(transport.close()).await.unwrap();
            assert_eq!(*client.delete_ids.lock().unwrap(), ["allocated"]);
        }
    }

    #[tokio::test]
    async fn failed_initialized_post_still_deletes_the_session() {
        use crate::transport::Transport;
        let client = StartupClient::new(StartupBehavior::FailInitialized);
        let mut transport = StreamableHttpClientTransport::with_client(
            client.clone(),
            StreamableHttpClientTransportConfig::default(),
        );
        fixture_deadline(transport.send(legacy_initialize()))
            .await
            .unwrap();
        assert!(matches!(
            fixture_deadline(transport.receive()).await,
            Some(ServerJsonRpcMessage::Response(_))
        ));
        let notification = ClientJsonRpcMessage::notification(
            ClientNotification::InitializedNotification(InitializedNotification::default()),
        );
        assert!(
            fixture_deadline(transport.send(notification))
                .await
                .is_err()
        );
        let _ = fixture_deadline(transport.close()).await;
        assert_eq!(*client.delete_ids.lock().unwrap(), ["allocated"]);
    }

    #[tokio::test]
    async fn legacy_initialization_resumes_and_answers_ping_before_reading_result() {
        use crate::transport::Transport;
        let client = StartupClient::new(StartupBehavior::PollWithPing);
        let mut transport = StreamableHttpClientTransport::with_client(
            client.clone(),
            StreamableHttpClientTransportConfig::default(),
        );
        fixture_deadline(transport.send(legacy_initialize()))
            .await
            .unwrap();
        let message = fixture_deadline(transport.receive()).await.unwrap();
        assert!(matches!(message, ServerJsonRpcMessage::Response(_)));
        let initialized = ClientJsonRpcMessage::notification(
            ClientNotification::InitializedNotification(InitializedNotification::default()),
        );
        fixture_deadline(transport.send(initialized)).await.unwrap();
        fixture_deadline(transport.close()).await.unwrap();
        assert_eq!(*client.resumed_cursors.lock().unwrap(), ["cursor"]);
        assert_eq!(*client.ping_ids.lock().unwrap(), [RequestId::Number(9)]);
    }

    #[derive(Clone)]
    struct InlineCatalogClient {
        observed: Arc<Mutex<Vec<String>>>,
    }

    impl StreamableHttpClient for InlineCatalogClient {
        type Error = std::io::Error;

        async fn post_message(
            &self,
            _uri: Arc<str>,
            message: ClientJsonRpcMessage,
            session: Option<Arc<str>>,
            _auth: Option<String>,
            headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
            assert!(session.is_none());
            let ClientJsonRpcMessage::Request(request) = message else {
                panic!("unexpected inline message");
            };
            match request.request {
                ClientRequest::ListToolsRequest(_) => {
                    let valid = tool(
                        "valid",
                        json!({ "type": "string", "x-mcp-header": "Value" }),
                    );
                    let invalid = tool("invalid", json!({ "type": "string", "x-mcp-header": "" }));
                    let response = ServerJsonRpcMessage::response(
                        ServerResult::ListToolsResult(ListToolsResult::with_all_items(vec![
                            valid, invalid,
                        ])),
                        request.id,
                    );
                    let stream =
                        futures::stream::iter([Ok(fixture_event(response, Some("final")))]).boxed();
                    Ok(StreamableHttpPostResponse::Sse(stream, None))
                }
                ClientRequest::CallToolRequest(call) => {
                    assert_eq!(
                        call.params.arguments.unwrap().get("value"),
                        Some(&json!("body-and-header"))
                    );
                    let header = headers
                        .get(&HeaderName::from_static("mcp-param-value"))
                        .unwrap_or_else(|| panic!("annotated value not routed: {headers:?}"));
                    self.observed
                        .lock()
                        .unwrap()
                        .push(header.to_str().unwrap().to_owned());
                    Ok(StreamableHttpPostResponse::Json(
                        ServerJsonRpcMessage::response(ServerResult::empty(()), request.id),
                        None,
                    ))
                }
                _ => panic!("unexpected method"),
            }
        }

        async fn delete_session(
            &self,
            _uri: Arc<str>,
            _id: Arc<str>,
            _auth: Option<String>,
            _headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<(), StreamableHttpError<Self::Error>> {
            panic!("modern protocol has no session")
        }

        async fn get_stream(
            &self,
            _uri: Arc<str>,
            _session: Option<Arc<str>>,
            _cursor: Option<String>,
            _auth: Option<String>,
            _headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<BoxedSseStream, StreamableHttpError<Self::Error>> {
            panic!("modern protocol does not have an SSE GET path")
        }
    }

    #[tokio::test]
    async fn inline_final_sse_result_filters_invalid_tools_and_caches_valid_headers() {
        use crate::transport::Transport;
        let client = InlineCatalogClient {
            observed: Arc::default(),
        };
        let mut transport = StreamableHttpClientTransport::with_client(
            client.clone(),
            StreamableHttpClientTransportConfig::default(),
        );
        let list = serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/list",
        }))
        .unwrap();
        fixture_deadline(transport.send(list)).await.unwrap();
        let Some(ServerJsonRpcMessage::Response(response)) =
            fixture_deadline(transport.receive()).await
        else {
            panic!("expected the list-tools response");
        };
        let ServerResult::ListToolsResult(result) = response.result else {
            panic!("expected list-tools result");
        };
        assert_eq!(
            result
                .tools
                .iter()
                .map(|tool| tool.name.as_ref())
                .collect::<Vec<_>>(),
            ["valid"]
        );
        let call = serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "valid", "arguments": {"value": "body-and-header"}}
        }))
        .unwrap();
        fixture_deadline(transport.send(call)).await.unwrap();
        assert!(matches!(
            fixture_deadline(transport.receive()).await,
            Some(ServerJsonRpcMessage::Response(_))
        ));
        assert_eq!(*client.observed.lock().unwrap(), ["body-and-header"]);
        fixture_deadline(transport.close()).await.unwrap();
    }

    #[derive(Clone)]
    struct StreamBudgetClient {
        opened: Arc<Mutex<Vec<RequestId>>>,
        replies:
            Arc<Mutex<HashMap<RequestId, tokio::sync::oneshot::Receiver<ServerJsonRpcMessage>>>>,
        control_posts: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl StreamableHttpClient for StreamBudgetClient {
        type Error = std::io::Error;

        async fn post_message(
            &self,
            _uri: Arc<str>,
            message: ClientJsonRpcMessage,
            session: Option<Arc<str>>,
            _auth: Option<String>,
            _headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
            assert!(session.is_none());
            match message {
                ClientJsonRpcMessage::Request(request) => {
                    let id = request.id;
                    self.opened.lock().unwrap().push(id.clone());
                    let reply = self.replies.lock().unwrap().remove(&id).unwrap();
                    let stream = futures::stream::once(async move {
                        Ok(fixture_event(reply.await.unwrap(), None))
                    })
                    .boxed();
                    Ok(StreamableHttpPostResponse::Sse(stream, None))
                }
                ClientJsonRpcMessage::Response(_) => {
                    self.control_posts
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Ok(StreamableHttpPostResponse::Accepted)
                }
                _ => panic!("unexpected budget fixture message"),
            }
        }

        async fn delete_session(
            &self,
            _uri: Arc<str>,
            _id: Arc<str>,
            _auth: Option<String>,
            _headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<(), StreamableHttpError<Self::Error>> {
            panic!("modern requests do not allocate a session");
        }

        async fn get_stream(
            &self,
            _uri: Arc<str>,
            _session: Option<Arc<str>>,
            _cursor: Option<String>,
            _auth: Option<String>,
            _headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<BoxedSseStream, StreamableHttpError<Self::Error>> {
            panic!("modern requests do not open a standalone listener");
        }
    }

    #[tokio::test]
    async fn active_response_stream_limit_preserves_control_lane() {
        use crate::transport::Transport;
        let (first, first_reply) = tokio::sync::oneshot::channel();
        let (second, second_reply) = tokio::sync::oneshot::channel();
        let ids = [RequestId::Number(1), RequestId::Number(2)];
        let client = StreamBudgetClient {
            opened: Arc::default(),
            replies: Arc::new(Mutex::new(HashMap::from([
                (ids[0].clone(), first_reply),
                (ids[1].clone(), second_reply),
            ]))),
            control_posts: Arc::default(),
        };
        let mut transport = StreamableHttpClientTransport::with_client(
            client.clone(),
            StreamableHttpClientTransportConfig {
                max_active_response_streams: 1,
                ..Default::default()
            },
        );
        let ping = |id| {
            serde_json::from_value(json!({"jsonrpc":"2.0", "id":id, "method":"ping"})).unwrap()
        };
        fixture_deadline(transport.send(ping(1))).await.unwrap();
        let mut send_second = Box::pin(transport.send(ping(2)));
        assert!(futures::poll!(send_second.as_mut()).is_pending());
        let control = ClientJsonRpcMessage::response(
            crate::model::ClientResult::empty(()),
            RequestId::Number(99),
        );
        tokio::select! {
            result = &mut send_second => panic!("second POST bypassed stream budget: {result:?}"),
            result = fixture_deadline(transport.send(control)) => result.unwrap(),
        }
        assert_eq!(*client.opened.lock().unwrap(), [ids[0].clone()]);
        assert_eq!(
            client
                .control_posts
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        first
            .send(ServerJsonRpcMessage::response(
                ServerResult::empty(()),
                ids[0].clone(),
            ))
            .unwrap();
        fixture_deadline(send_second).await.unwrap();
        assert_eq!(*client.opened.lock().unwrap(), ids);
        second
            .send(ServerJsonRpcMessage::response(
                ServerResult::empty(()),
                ids[1].clone(),
            ))
            .unwrap();
        for id in ids {
            let Some(ServerJsonRpcMessage::Response(response)) =
                fixture_deadline(transport.receive()).await
            else {
                panic!("expected final response");
            };
            assert_eq!(response.id, id);
        }
        fixture_deadline(transport.close()).await.unwrap();
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum RecoveryBehavior {
        WrongId,
        WrongResult,
        UnsupportedVersion,
        MissingSession,
        ChangedPeer,
        FailInitialized,
        Success,
        PendingOldCallback,
    }

    #[derive(Clone)]
    struct RecoveryClient {
        behavior: RecoveryBehavior,
        initialize_count: Arc<std::sync::atomic::AtomicUsize>,
        initialized: Arc<Mutex<Vec<String>>>,
        deletes: Arc<Mutex<Vec<String>>>,
        ordinary_posts: Arc<Mutex<Vec<String>>>,
    }

    impl StreamableHttpClient for RecoveryClient {
        type Error = std::io::Error;

        async fn post_message(
            &self,
            _uri: Arc<str>,
            message: ClientJsonRpcMessage,
            session: Option<Arc<str>>,
            _auth: Option<String>,
            _headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
            match message {
                ClientJsonRpcMessage::Request(request)
                    if matches!(request.request, ClientRequest::InitializeRequest(_)) =>
                {
                    assert!(session.is_none());
                    let replacing = self
                        .initialize_count
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        != 0;
                    let mut response = legacy_init_response(request.id);
                    let mut id = Some(if replacing { "S2" } else { "S1" }.to_owned());
                    if replacing {
                        let ServerJsonRpcMessage::Response(reply) = &mut response else {
                            unreachable!("fixture initialize response");
                        };
                        let ServerResult::InitializeResult(result) = &mut reply.result else {
                            unreachable!("fixture initialize result");
                        };
                        match self.behavior {
                            RecoveryBehavior::WrongId => reply.id = RequestId::Number(42),
                            RecoveryBehavior::WrongResult => reply.result = ServerResult::empty(()),
                            RecoveryBehavior::UnsupportedVersion => {
                                result.protocol_version =
                                    serde_json::from_value(json!("2030-01-01")).unwrap();
                            }
                            RecoveryBehavior::ChangedPeer => {
                                result.instructions = Some("different peer instructions".into());
                            }
                            RecoveryBehavior::MissingSession => id = None,
                            _ => {}
                        }
                    }
                    Ok(StreamableHttpPostResponse::Json(response, id))
                }
                ClientJsonRpcMessage::Notification(_) => {
                    let session = session.unwrap().to_string();
                    self.initialized.lock().unwrap().push(session.clone());
                    if session == "S2" && self.behavior == RecoveryBehavior::FailInitialized {
                        return Err(StreamableHttpError::UnexpectedEndOfStream);
                    }
                    Ok(StreamableHttpPostResponse::Accepted)
                }
                ClientJsonRpcMessage::Request(request) => {
                    let session = session.unwrap().to_string();
                    self.ordinary_posts.lock().unwrap().push(session.clone());
                    if session == "S1" {
                        Err(StreamableHttpError::SessionExpired)
                    } else {
                        Ok(StreamableHttpPostResponse::Json(
                            ServerJsonRpcMessage::response(ServerResult::empty(()), request.id),
                            None,
                        ))
                    }
                }
                unexpected => panic!("unexpected POST in recovery fixture: {unexpected:?}"),
            }
        }

        async fn delete_session(
            &self,
            _uri: Arc<str>,
            id: Arc<str>,
            _auth: Option<String>,
            _headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<(), StreamableHttpError<Self::Error>> {
            self.deletes.lock().unwrap().push(id.to_string());
            Ok(())
        }

        async fn get_stream(
            &self,
            _uri: Arc<str>,
            session: Option<Arc<str>>,
            _cursor: Option<String>,
            _auth: Option<String>,
            _headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<BoxedSseStream, StreamableHttpError<Self::Error>> {
            if session.as_deref() != Some("S1")
                || self.behavior != RecoveryBehavior::PendingOldCallback
            {
                return Err(StreamableHttpError::ServerDoesNotSupportSse);
            }
            let ping = serde_json::from_value(json!({
                "jsonrpc":"2.0", "id":9, "method":"ping"
            }))
            .unwrap();
            Ok(futures::stream::iter([Ok(fixture_event(ping, None))])
                .chain(futures::stream::pending())
                .boxed())
        }
    }

    #[tokio::test]
    async fn recovery_validates_reply_and_session_and_signals_reset_before_replay() {
        use crate::transport::Transport;

        for behavior in [
            RecoveryBehavior::WrongId,
            RecoveryBehavior::WrongResult,
            RecoveryBehavior::UnsupportedVersion,
            RecoveryBehavior::MissingSession,
            RecoveryBehavior::ChangedPeer,
            RecoveryBehavior::FailInitialized,
            RecoveryBehavior::Success,
            RecoveryBehavior::PendingOldCallback,
        ] {
            let client = RecoveryClient {
                behavior,
                initialize_count: Arc::default(),
                initialized: Arc::default(),
                deletes: Arc::default(),
                ordinary_posts: Arc::default(),
            };
            let mut transport = StreamableHttpClientTransport::with_client(
                client.clone(),
                StreamableHttpClientTransportConfig {
                    allow_stateless: false,
                    ..Default::default()
                },
            );
            fixture_deadline(transport.send(legacy_initialize()))
                .await
                .unwrap();
            assert!(matches!(
                fixture_deadline(transport.receive()).await,
                Some(ServerJsonRpcMessage::Response(_))
            ));
            let initialized = ClientJsonRpcMessage::notification(
                ClientNotification::InitializedNotification(InitializedNotification::default()),
            );
            fixture_deadline(transport.send(initialized)).await.unwrap();
            if behavior == RecoveryBehavior::PendingOldCallback {
                assert!(matches!(
                    fixture_deadline(transport.receive()).await,
                    Some(ServerJsonRpcMessage::Request(_))
                ));
            }
            let ping = serde_json::from_value(json!({
                "jsonrpc":"2.0", "id":2, "method":"ping"
            }))
            .unwrap();
            let result = fixture_deadline(transport.send(ping)).await;
            if behavior == RecoveryBehavior::Success {
                result.unwrap();
                let Some(ServerJsonRpcMessage::Notification(notification)) =
                    fixture_deadline(transport.receive()).await
                else {
                    panic!("successful recovery must notify the client before replay");
                };
                let crate::model::ServerNotification::CustomNotification(reset) =
                    notification.notification
                else {
                    panic!("expected a local reset signal");
                };
                assert!(
                    reset
                        .extensions
                        .get::<StreamableHttpSessionReset>()
                        .is_some()
                );
                assert!(matches!(
                    fixture_deadline(transport.receive()).await,
                    Some(ServerJsonRpcMessage::Response(_))
                ));
                assert_eq!(*client.ordinary_posts.lock().unwrap(), ["S1", "S2"]);
            } else {
                assert!(result.is_err(), "{behavior:?}");
                assert_eq!(
                    *client.ordinary_posts.lock().unwrap(),
                    ["S1"],
                    "{behavior:?}"
                );
                if behavior == RecoveryBehavior::PendingOldCallback {
                    assert!(matches!(
                        result,
                        Err(StreamableHttpError::SessionReconnectRequired)
                    ));
                    let stale = ClientJsonRpcMessage::response(
                        crate::model::ClientResult::empty(()),
                        RequestId::Number(9),
                    );
                    assert!(fixture_deadline(transport.send(stale)).await.is_err());
                }
            }
            let _ = fixture_deadline(transport.close()).await;
            let mut deletes = client.deletes.lock().unwrap().clone();
            deletes.sort();
            match behavior {
                RecoveryBehavior::Success => assert_eq!(deletes, ["S2"]),
                RecoveryBehavior::MissingSession => assert_eq!(deletes, ["S1"]),
                _ => assert_eq!(deletes, ["S1", "S2"], "{behavior:?}"),
            }
            if matches!(
                behavior,
                RecoveryBehavior::Success
                    | RecoveryBehavior::FailInitialized
                    | RecoveryBehavior::PendingOldCallback
            ) {
                assert_eq!(
                    *client.initialized.lock().unwrap(),
                    ["S1", "S2"],
                    "{behavior:?}"
                );
            } else {
                assert_eq!(*client.initialized.lock().unwrap(), ["S1"], "{behavior:?}");
            }
        }
    }

    #[tokio::test]
    async fn standalone_listener_retries_initial_connection_failure() {
        use crate::transport::Transport;
        let client = StartupClient::new(StartupBehavior::RetryInitialGet);
        let config = StreamableHttpClientTransportConfig {
            retry_config: Arc::new(ExponentialBackoff {
                max_times: Some(2),
                base_duration: Duration::ZERO,
                max_delay: None,
            }),
            ..Default::default()
        };
        let mut transport = StreamableHttpClientTransport::with_client(client.clone(), config);
        fixture_deadline(transport.send(legacy_initialize()))
            .await
            .unwrap();
        assert!(matches!(
            fixture_deadline(transport.receive()).await,
            Some(ServerJsonRpcMessage::Response(_))
        ));
        let initialized = ClientJsonRpcMessage::notification(
            ClientNotification::InitializedNotification(InitializedNotification::default()),
        );
        fixture_deadline(transport.send(initialized)).await.unwrap();
        assert!(matches!(
            fixture_deadline(transport.receive()).await,
            Some(ServerJsonRpcMessage::Notification(_))
        ));
        assert_eq!(
            client
                .initial_gets
                .load(std::sync::atomic::Ordering::Relaxed),
            2
        );
        fixture_deadline(transport.close()).await.unwrap();
    }

    #[tokio::test]
    async fn final_legacy_response_never_reopens_sse() {
        let client = StatelessReconnectClient::default();
        let records = client.reconnects.clone();
        let id = RequestId::Number(1);
        let mut event = fixture_event(legacy_init_response(id.clone()), Some("finished"));
        event.retry = Some(0);
        let stream =
            StreamableHttpClientWorker::<StatelessReconnectClient>::response_sse_to_jsonrpc(
                futures::stream::iter([Ok(event)]).boxed(),
                None,
                client,
                Arc::from("http://localhost/mcp"),
                None,
                HashMap::new(),
                DEFAULT_MAX_SSE_EVENT_SIZE,
                Arc::new(ExponentialBackoff::default()),
                false,
            );
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        fixture_deadline(
            StreamableHttpClientWorker::<StatelessReconnectClient>::execute_sse_stream(
                stream,
                tx,
                InboundStreamOrigin::OutboundRequest(id),
                true,
                CancellationToken::new(),
                None,
            ),
        )
        .await
        .unwrap();
        assert!(rx.try_recv().is_ok());
        assert!(records.lock().unwrap().is_empty());
    }

    #[test]
    fn catalog_generation_preserves_pages_and_evicts_removed_or_rejected_tools() {
        let mut cache = ToolHeaderCache::default();
        let version = ProtocolVersion::V_2026_07_28;
        let annotated = |name| tool(name, json!({ "type": "string", "x-mcp-header": "Value" }));
        let mut page = |id, cursor: Option<&str>, next: Option<&str>, tools| {
            let id = RequestId::Number(id);
            cache.track_page(id.clone(), cursor.map(str::to_owned));
            let mut result = ListToolsResult::with_all_items(tools);
            result.next_cursor = next.map(str::to_owned);
            cache.handle(
                &mut ServerJsonRpcMessage::response(ServerResult::ListToolsResult(result), id),
                &version,
            );
            (
                cache.get("old").is_some(),
                cache.get("first").is_some(),
                cache.get("second").is_some(),
            )
        };
        assert_eq!(
            page(1, None, None, vec![annotated("old")]),
            (true, false, false)
        );
        assert_eq!(
            page(2, None, Some("next"), vec![annotated("first")]),
            (true, true, false)
        );
        assert_eq!(
            page(3, Some("next"), None, vec![annotated("second")]),
            (false, true, true)
        );
        let invalid = tool("first", json!({ "type": "string", "x-mcp-header": "" }));
        assert_eq!(
            page(4, None, Some("another"), vec![invalid]),
            (false, false, true)
        );
    }

    #[tokio::test]
    async fn modern_response_id_never_causes_reconnect_after_eof() {
        let client = StatelessReconnectClient::default();
        let records = client.reconnects.clone();
        let initial = futures::stream::iter([Ok(Sse {
            event: None,
            data: None,
            id: Some("ignored-modern-cursor".into()),
            retry: Some(0),
        })])
        .boxed();
        let mut stream =
            StreamableHttpClientWorker::<StatelessReconnectClient>::response_sse_to_jsonrpc(
                initial,
                None,
                client,
                Arc::from("http://localhost/mcp"),
                None,
                HashMap::new(),
                DEFAULT_MAX_SSE_EVENT_SIZE,
                Arc::new(ExponentialBackoff::default()),
                true,
            );
        assert!(fixture_deadline(stream.next()).await.is_none());
        assert!(records.lock().unwrap().is_empty());
    }

    #[test]
    fn modern_response_stream_yields_between_skipped_events() {
        use std::{
            sync::atomic::{AtomicUsize, Ordering},
            task::{Context, Poll},
        };

        #[derive(Default)]
        struct Wakes(AtomicUsize);
        impl futures::task::ArcWake for Wakes {
            fn wake_by_ref(this: &Arc<Self>) {
                this.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        // The event decoder can return items already parsed from one body frame,
        // without yielding to the runtime between these ignored extension events.
        let mut body = b"event: extension\ndata: ignored\n\n".repeat(128);
        let expected = RequestId::Number(1);
        let response = fixture_event(legacy_init_response(expected.clone()), None);
        body.extend_from_slice(&bytes::Bytes::from(response));
        let source = futures::stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from(body))]);
        let client = StatelessReconnectClient::default();
        let records = client.reconnects.clone();
        let mut stream =
            StreamableHttpClientWorker::<StatelessReconnectClient>::response_sse_to_jsonrpc(
                sse_stream::SseStream::from_bytes_stream(source).boxed(),
                None,
                client,
                Arc::from("http://localhost/mcp"),
                None,
                HashMap::new(),
                DEFAULT_MAX_SSE_EVENT_SIZE,
                Arc::new(ExponentialBackoff::default()),
                true,
            );
        let wakes = Arc::new(Wakes::default());
        let waker = futures::task::waker_ref(&wakes);
        let mut cx = Context::from_waker(&waker);
        assert!(stream.poll_next_unpin(&mut cx).is_pending());
        assert!(stream.poll_next_unpin(&mut cx).is_pending());
        assert_eq!(wakes.0.load(Ordering::Relaxed), 2);
        let Poll::Ready(Some(Ok(ServerJsonRpcMessage::Response(response)))) =
            stream.poll_next_unpin(&mut cx)
        else {
            panic!("missing response after yielding");
        };
        assert_eq!(response.id, expected);
        assert!(matches!(stream.poll_next_unpin(&mut cx), Poll::Ready(None)));
        assert!(records.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancelling_sse_forwarding_does_not_wait_for_capacity() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let message = legacy_init_response(RequestId::Number(1));
        tx.send((message.clone(), None)).await.unwrap();
        let ct = CancellationToken::new();
        let stream = futures::stream::iter([Ok(message)]);
        let future = StreamableHttpClientWorker::<StatelessReconnectClient>::execute_sse_stream(
            stream,
            tx,
            InboundStreamOrigin::Unassociated,
            false,
            ct.clone(),
            None,
        );
        let mut future = std::pin::pin!(future);
        assert!(futures::poll!(future.as_mut()).is_pending());
        ct.cancel();
        fixture_deadline(future).await.unwrap();
    }

    #[test]
    fn preview_preserves_lossy_prefix_at_multibyte_boundary() {
        let mut body = vec![b'x'; JSON_RPC_BODY_PREVIEW_LEN - 1];
        body.extend_from_slice("🦀suffix".as_bytes());
        assert_eq!(
            json_rpc_body_preview(&body),
            "x".repeat(JSON_RPC_BODY_PREVIEW_LEN - 1)
        );
        let invalid = vec![0xff; 1024 * 1024];
        assert_eq!(
            json_rpc_body_preview(&invalid),
            "�".repeat(JSON_RPC_BODY_PREVIEW_LEN / 3)
        );
    }

    #[test]
    fn json_rpc_body_preview_empty_html_and_object() {
        assert_eq!(json_rpc_body_preview(b""), "<empty>");
        assert_eq!(json_rpc_body_preview(b"{}"), "{}");
        assert_eq!(
            json_rpc_body_preview(b"<html>not json</html>"),
            "<html>not json</html>"
        );
    }

    #[test]
    fn json_rpc_body_preview_truncates_long_bodies() {
        let long = vec![b'x'; JSON_RPC_BODY_PREVIEW_LEN + 40];
        let preview = json_rpc_body_preview(&long);
        assert_eq!(preview.len(), JSON_RPC_BODY_PREVIEW_LEN);
        assert!(preview.chars().all(|c| c == 'x'));
    }

    #[test]
    fn json_rpc_parse_error_message_includes_preview() {
        let err = serde_json::from_slice::<ServerJsonRpcMessage>(b"{}").unwrap_err();
        let msg = json_rpc_parse_error_message(&err, b"{}");
        assert!(msg.contains("could not parse JSON response as ServerJsonRpcMessage"));
        assert!(msg.contains("{}"), "missing body preview: {msg}");
    }

    #[expect(
        deprecated,
        reason = "Sampling is deprecated by SEP-2577 but remains the canonical restricted request"
    )]
    fn sampling_request_message(id: i64) -> ServerJsonRpcMessage {
        use crate::model::{CreateMessageRequest, CreateMessageRequestParams, SamplingMessage};
        ServerJsonRpcMessage::request(
            ServerRequest::CreateMessageRequest(CreateMessageRequest::new(
                CreateMessageRequestParams::new(vec![SamplingMessage::user_text("hi")], 16),
            )),
            NumberOrString::Number(id),
        )
    }

    #[tokio::test]
    async fn execute_sse_stream_marks_inbound_requests_with_origin() {
        for origin in [
            InboundStreamOrigin::Unassociated,
            InboundStreamOrigin::OutboundRequest(RequestId::Number(3)),
        ] {
            let response = ServerJsonRpcMessage::response(
                ServerResult::ListToolsResult(ListToolsResult::default()),
                NumberOrString::Number(1),
            );
            let stream = futures::stream::iter([Ok(sampling_request_message(9)), Ok(response)]);
            let (tx, mut rx) = tokio::sync::mpsc::channel(4);
            StreamableHttpClientWorker::<StatelessReconnectClient>::execute_sse_stream(
                stream,
                tx,
                origin.clone(),
                false,
                CancellationToken::new(),
                None,
            )
            .await
            .expect("stream completes");

            let ServerJsonRpcMessage::Request(request) =
                rx.recv().await.expect("request forwarded").0
            else {
                panic!("expected request first");
            };
            assert_eq!(
                request.request.extensions().get::<InboundStreamOrigin>(),
                Some(&origin),
                "inbound requests must carry their stream origin"
            );
            // Responses are correlated by JSON-RPC id; no marker needed or added.
            assert!(matches!(
                rx.recv().await.expect("response forwarded").0,
                ServerJsonRpcMessage::Response(_)
            ));
        }
    }

    type ReconnectAttempt = (Option<String>, Option<String>);

    #[derive(Clone, Default)]
    struct StatelessReconnectClient {
        reconnects: Arc<Mutex<Vec<ReconnectAttempt>>>,
    }

    impl StreamableHttpClient for StatelessReconnectClient {
        type Error = std::io::Error;

        async fn post_message(
            &self,
            _uri: Arc<str>,
            _message: ClientJsonRpcMessage,
            _session_id: Option<Arc<str>>,
            _auth_header: Option<String>,
            _custom_headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
            Err(StreamableHttpError::UnexpectedServerResponse(
                "unexpected POST".into(),
            ))
        }

        async fn delete_session(
            &self,
            _uri: Arc<str>,
            _session_id: Arc<str>,
            _auth_header: Option<String>,
            _custom_headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<(), StreamableHttpError<Self::Error>> {
            Ok(())
        }

        async fn get_stream(
            &self,
            _uri: Arc<str>,
            session_id: Option<Arc<str>>,
            last_event_id: Option<String>,
            _auth_header: Option<String>,
            _custom_headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<BoxedSseStream, StreamableHttpError<Self::Error>> {
            self.reconnects
                .lock()
                .expect("lock reconnects")
                .push((session_id.map(|id| id.to_string()), last_event_id));
            let response = ServerJsonRpcMessage::response(
                ServerResult::ListToolsResult(ListToolsResult::default()),
                NumberOrString::Number(1),
            );
            Ok(futures::stream::once(async move {
                Ok(Sse {
                    event: None,
                    data: Some(serde_json::to_string(&response).expect("serialize response")),
                    id: Some("event-1".into()),
                    retry: None,
                })
            })
            .boxed())
        }
    }

    #[test]
    fn session_expired_reconnect_error_is_terminal() {
        let reconnect = StreamableHttpClientReconnect {
            client: StatelessReconnectClient::default(),
            session_id: Some("session-1".into()),
            uri: Arc::from("http://scripted/mcp"),
            auth_header: None,
            custom_headers: HashMap::new(),
            max_sse_event_size: DEFAULT_MAX_SSE_EVENT_SIZE,
        };
        assert!(matches!(
            reconnect.classify_reconnect_error(&StreamableHttpError::SessionExpired),
            ReconnectErrorDisposition::Terminate
        ));
        assert!(matches!(
            reconnect.classify_reconnect_error(&StreamableHttpError::Client(
                std::io::Error::other("transient")
            )),
            ReconnectErrorDisposition::Retry
        ));
    }

    #[test]
    fn stream_recovery_is_rate_limited_to_one_attempt_per_timeout() {
        let timeout = Duration::from_secs(5);
        assert!(stream_recovery_allowed(None, timeout));
        assert!(!stream_recovery_allowed(
            Some(tokio::time::Instant::now()),
            timeout
        ));
        assert!(stream_recovery_allowed(
            Some(tokio::time::Instant::now() - timeout),
            timeout
        ));
    }

    #[tokio::test]
    async fn stateless_response_reconnects_with_last_event_id() {
        let initial = futures::stream::iter([Ok(Sse {
            event: None,
            data: None,
            id: Some("event-0".into()),
            retry: Some(0),
        })])
        .boxed();
        let client = StatelessReconnectClient::default();
        let reconnects = client.reconnects.clone();
        let stream =
            StreamableHttpClientWorker::<StatelessReconnectClient>::response_sse_to_jsonrpc(
                initial,
                None,
                client,
                Arc::from("http://localhost/mcp"),
                None,
                HashMap::new(),
                DEFAULT_MAX_SSE_EVENT_SIZE,
                Arc::new(ExponentialBackoff {
                    max_times: Some(1),
                    base_duration: Duration::ZERO,
                    max_delay: None,
                }),
                false,
            );
        let mut stream = std::pin::pin!(stream);

        let message = stream.next().await.expect("replayed response").unwrap();

        assert!(matches!(message, ServerJsonRpcMessage::Response(_)));
        assert_eq!(
            reconnects.lock().expect("lock reconnects").as_slice(),
            &[(None, Some("event-0".into()))]
        );
    }

    #[derive(Clone, Default)]
    struct ResumedRequestClient {
        reconnects: Arc<Mutex<Vec<ReconnectAttempt>>>,
    }

    impl StreamableHttpClient for ResumedRequestClient {
        type Error = std::io::Error;

        async fn post_message(
            &self,
            _uri: Arc<str>,
            _message: ClientJsonRpcMessage,
            _session_id: Option<Arc<str>>,
            _auth_header: Option<String>,
            _custom_headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
            Err(StreamableHttpError::UnexpectedServerResponse(
                "unexpected POST".into(),
            ))
        }

        async fn delete_session(
            &self,
            _uri: Arc<str>,
            _session_id: Arc<str>,
            _auth_header: Option<String>,
            _custom_headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<(), StreamableHttpError<Self::Error>> {
            Ok(())
        }

        async fn get_stream(
            &self,
            _uri: Arc<str>,
            session_id: Option<Arc<str>>,
            last_event_id: Option<String>,
            _auth_header: Option<String>,
            _custom_headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<BoxedSseStream, StreamableHttpError<Self::Error>> {
            self.reconnects
                .lock()
                .expect("lock reconnects")
                .push((session_id.map(|id| id.to_string()), last_event_id));
            let request = sampling_request_message(9);
            let response = ServerJsonRpcMessage::response(
                ServerResult::ListToolsResult(ListToolsResult::default()),
                NumberOrString::Number(3),
            );
            // Stay open like a live connection: the matching response must
            // finish execution without waiting for EOF or reconnecting.
            Ok(futures::stream::iter([request, response].map(|message| {
                Ok(Sse {
                    event: None,
                    data: Some(serde_json::to_string(&message).expect("serialize message")),
                    id: None,
                    retry: None,
                })
            }))
            .chain(futures::stream::pending())
            .boxed())
        }
    }

    /// SEP-1699 resumes a broken POST SSE stream via GET + Last-Event-ID
    /// beneath `execute_sse_stream`, so the SEP-2260 origin marker must span
    /// resumes; if reconnection were hoisted above the marker attach point,
    /// replayed associated requests would be wrongly rejected with -32602.
    #[tokio::test]
    async fn resumed_post_stream_requests_keep_outbound_origin() {
        let initial = futures::stream::iter([Ok(Sse {
            event: None,
            data: None,
            id: Some("e1".into()),
            retry: Some(0),
        })])
        .boxed();
        let client = ResumedRequestClient::default();
        let reconnects = client.reconnects.clone();
        let sse_stream =
            StreamableHttpClientWorker::<ResumedRequestClient>::response_sse_to_jsonrpc(
                initial,
                None,
                client,
                Arc::from("http://localhost/mcp"),
                None,
                HashMap::new(),
                DEFAULT_MAX_SSE_EVENT_SIZE,
                Arc::new(ExponentialBackoff {
                    max_times: Some(1),
                    base_duration: Duration::ZERO,
                    max_delay: None,
                }),
                false,
            );

        let origin = InboundStreamOrigin::OutboundRequest(RequestId::Number(3));
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        StreamableHttpClientWorker::<ResumedRequestClient>::execute_sse_stream(
            sse_stream,
            tx,
            origin.clone(),
            true,
            CancellationToken::new(),
            None,
        )
        .await
        .expect("stream completes");

        assert_eq!(
            reconnects.lock().expect("lock reconnects").as_slice(),
            &[(None, Some("e1".into()))],
            "the request must arrive on the resumed connection"
        );
        let ServerJsonRpcMessage::Request(request) = rx.recv().await.expect("request forwarded").0
        else {
            panic!("expected request first");
        };
        assert_eq!(
            request.request.extensions().get::<InboundStreamOrigin>(),
            Some(&origin),
            "origin marker must survive SSE resumption"
        );
        assert!(matches!(
            rx.recv().await.expect("response forwarded").0,
            ServerJsonRpcMessage::Response(_)
        ));
    }

    fn tool(name: &'static str, annotation: serde_json::Value) -> Tool {
        let schema = json!({
            "type": "object",
            "properties": {
                "value": annotation,
            },
        });
        Tool::new(
            name,
            name,
            Arc::new(schema.as_object().expect("object schema").clone()),
        )
    }

    #[test]
    fn cache_tools_removes_invalid_header_annotations() {
        let valid = tool(
            "valid",
            json!({ "type": "string", "x-mcp-header": "Value" }),
        );
        let invalid = tool("invalid", json!({ "type": "string", "x-mcp-header": "" }));
        let mut message = ServerJsonRpcMessage::response(
            ServerResult::ListToolsResult(ListToolsResult::with_all_items(vec![valid, invalid])),
            NumberOrString::Number(1),
        );
        let mut cache = ToolHeaderCache::default();
        cache.track_page(NumberOrString::Number(1), None);
        cache.handle(&mut message, &ProtocolVersion::V_2026_07_28);

        let ServerJsonRpcMessage::Response(response) = &mut message else {
            panic!("expected tools/list response");
        };
        let ServerResult::ListToolsResult(result) = &mut response.result else {
            panic!("expected tools/list result");
        };
        assert_eq!(
            (
                result
                    .tools
                    .iter()
                    .map(|tool| tool.name.as_ref())
                    .collect::<Vec<_>>(),
                cache
                    .complete
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
            ),
            (vec!["valid"], vec!["valid"])
        );
    }

    #[test]
    fn cache_tools_keeps_property_names_in_dependency_maps() {
        for keyword in ["dependentRequired", "dependencies"] {
            let valid = tool(
                "valid",
                json!({
                    "type": "object",
                    "properties": {
                        "x-mcp-header": { "type": "string" },
                        "tenant": { "type": "string", "x-mcp-header": "Tenant" }
                    },
                    (keyword): { "x-mcp-header": ["tenant"] }
                }),
            );
            let mut message = ServerJsonRpcMessage::response(
                ServerResult::ListToolsResult(ListToolsResult::with_all_items(vec![valid])),
                NumberOrString::Number(1),
            );
            let mut cache = ToolHeaderCache::default();
            cache.track_page(NumberOrString::Number(1), None);
            cache.handle(&mut message, &ProtocolVersion::V_2026_07_28);

            let ServerJsonRpcMessage::Response(response) = message else {
                panic!("expected tools/list response");
            };
            let ServerResult::ListToolsResult(result) = response.result else {
                panic!("expected tools/list result");
            };
            assert_eq!(
                (
                    result
                        .tools
                        .iter()
                        .map(|tool| tool.name.as_ref())
                        .collect::<Vec<_>>(),
                    cache
                        .complete
                        .keys()
                        .map(String::as_str)
                        .collect::<Vec<_>>(),
                ),
                (vec!["valid"], vec!["valid"])
            );
        }
    }

    #[test]
    fn cache_tools_keeps_nested_annotations_and_drops_array_annotations() {
        let nested = tool(
            "nested",
            json!({
                "type": "object",
                "properties": { "region": { "type": "string", "x-mcp-header": "Region" } },
            }),
        );
        let in_items = tool(
            "in_items",
            json!({ "type": "array", "items": { "type": "string", "x-mcp-header": "Item" } }),
        );
        let mut message = ServerJsonRpcMessage::response(
            ServerResult::ListToolsResult(ListToolsResult::with_all_items(vec![nested, in_items])),
            NumberOrString::Number(1),
        );
        let mut cache = ToolHeaderCache::default();
        cache.track_page(NumberOrString::Number(1), None);
        cache.handle(&mut message, &ProtocolVersion::V_2026_07_28);

        let ServerJsonRpcMessage::Response(response) = &mut message else {
            panic!("expected tools/list response");
        };
        let ServerResult::ListToolsResult(result) = &mut response.result else {
            panic!("expected tools/list result");
        };
        assert_eq!(
            (
                result
                    .tools
                    .iter()
                    .map(|tool| tool.name.as_ref())
                    .collect::<Vec<_>>(),
                cache
                    .complete
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
            ),
            (vec!["nested"], vec!["nested"])
        );
    }

    #[test]
    fn cache_tools_preserves_pre_standard_header_results() {
        let invalid = tool("legacy", json!({ "type": "string", "x-mcp-header": "" }));
        let mut message = ServerJsonRpcMessage::response(
            ServerResult::ListToolsResult(ListToolsResult::with_all_items(vec![invalid])),
            NumberOrString::Number(1),
        );
        let mut cache = ToolHeaderCache::default();
        cache.track_page(NumberOrString::Number(1), None);
        cache.handle(&mut message, &ProtocolVersion::V_2025_11_25);

        let ServerJsonRpcMessage::Response(response) = message else {
            panic!("expected tools/list response");
        };
        let ServerResult::ListToolsResult(result) = response.result else {
            panic!("expected tools/list result");
        };
        assert_eq!(
            result
                .tools
                .iter()
                .map(|tool| tool.name.as_ref())
                .collect::<Vec<_>>(),
            vec!["legacy"]
        );
    }

    #[cfg(feature = "transport-streamable-http-client-reqwest")]
    #[test]
    fn clear_stream_response_pending_accepts_stringified_numeric_id() {
        let mut pending = HashSet::from([NumberOrString::Number(1)]);
        let response = ServerJsonRpcMessage::response(
            ServerResult::ListToolsResult(ListToolsResult::default()),
            NumberOrString::String("1".into()),
        );

        let matched_id =
            StreamableHttpClientWorker::<reqwest::Client>::clear_stream_response_pending(
                &mut pending,
                &response,
            );

        assert_eq!(matched_id, Some(NumberOrString::Number(1)));
        assert!(pending.is_empty());
    }

    #[cfg(feature = "transport-streamable-http-client-reqwest")]
    #[test]
    fn clear_stream_response_pending_prefers_exact_string_id() {
        let string_id = NumberOrString::String("1".into());
        let mut pending = HashSet::from([NumberOrString::Number(1), string_id.clone()]);
        let response = ServerJsonRpcMessage::response(
            ServerResult::ListToolsResult(ListToolsResult::default()),
            string_id.clone(),
        );

        let matched_id =
            StreamableHttpClientWorker::<reqwest::Client>::clear_stream_response_pending(
                &mut pending,
                &response,
            );

        assert_eq!(matched_id, Some(string_id));
        assert_eq!(pending, HashSet::from([NumberOrString::Number(1)]));
    }
}
