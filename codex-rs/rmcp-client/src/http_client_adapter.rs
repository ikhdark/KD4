//! RMCP Streamable HTTP adapter built on top of the shared `HttpClient`
//! capability.
//!
//! This module runs in the orchestrator process. It turns high-level RMCP
//! operations like `post_message` and `get_stream` into calls on
//! `Arc<dyn HttpClient>`, which may be:
//! - a local HTTP client that issues requests from the orchestrator, or
//! - a remote HTTP client that forwards requests to the remote runtime

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::SystemTime;

use codex_api::SharedAuthProvider;
use codex_exec_server::ExecServerError;
use codex_exec_server::HttpClient;
use codex_exec_server::HttpHeader;
use codex_exec_server::HttpRedirectPolicy;
use codex_exec_server::HttpRequestParams;
use codex_exec_server::HttpResponseBodyStream;
use futures::stream::BoxStream;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::StatusCode;
use http::header::ACCEPT;
use http::header::AUTHORIZATION;
use http::header::CONTENT_TYPE;
use http::header::WWW_AUTHENTICATE;
use rmcp::model::ClientJsonRpcMessage;
use rmcp::model::ClientNotification;
use rmcp::model::ConstString;
use rmcp::model::JsonRpcMessage;
use rmcp::model::RequestId;
use rmcp::model::ServerJsonRpcMessage;
use rmcp::transport::streamable_http_client::AuthRequiredError;
use rmcp::transport::streamable_http_client::HttpStatusError;
use rmcp::transport::streamable_http_client::InsufficientScopeError;
use rmcp::transport::streamable_http_client::StreamableHttpClient;
use rmcp::transport::streamable_http_client::StreamableHttpError;
use rmcp::transport::streamable_http_client::StreamableHttpPostResponse;
use rmcp::transport::streamable_http_client::StreamableHttpResponseLimits;
use sse_stream::Sse;
use tokio::time::Instant;
use url::Url;

use crate::oauth::OAuthRequestAuthority;

mod sse_body;
mod www_authenticate;

use self::sse_body::sse_stream_from_body;
use self::www_authenticate::insufficient_scope_challenge;

const EVENT_STREAM_MIME_TYPE: &str = "text/event-stream";
const JSON_MIME_TYPE: &str = "application/json";
const HEADER_SESSION_ID: &str = "Mcp-Session-Id";
const NON_JSON_RESPONSE_BODY_PREVIEW_BYTES: usize = 8_192;
const MAX_JSON_RPC_ERROR_BODY_BYTES: usize = 1024 * 1024;
/// Matches the stdio transport's per-message limit (`MCP_STDOUT_MAX_MESSAGE_BYTES`).
pub(crate) const MAX_JSON_RESPONSE_BODY_BYTES: usize = 64 * 1024 * 1024;
const ERROR_BODY_PREVIEW_TIMEOUT: Duration = Duration::from_millis(25);
const JSON_RPC_ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub(crate) struct StreamableHttpClientAdapter {
    http_client: Arc<dyn HttpClient>,
    default_headers: HeaderMap,
    auth_provider: Option<SharedAuthProvider>,
    oauth_authority: Option<OAuthRequestAuthority>,
    initialize_deadline: Arc<Mutex<Option<Instant>>>,
    initialize_session: Arc<InitializeSessionCleanup>,
}

const SESSION_DELETE_TIMEOUT_MS: u64 = 5_000;
const SESSION_DELETE_TIMEOUT: Duration = Duration::from_millis(SESSION_DELETE_TIMEOUT_MS);

/// Tracks the session issued by one handshake attempt's `initialize` POST until
/// RMCP takes ownership of its cleanup.
///
/// RMCP's legacy startup records its session cleanup only for a handshake that
/// reaches the message loop; a timeout, dropped handshake or failed
/// `notifications/initialized` POST leaves a server-issued session that is never
/// deleted. This adapter sees both POSTs and every DELETE, so it deletes such an
/// orphan itself instead of changing the dependency.
#[derive(Default)]
pub(crate) struct InitializeSessionCleanup {
    state: Mutex<InitializeSessionState>,
}

#[derive(Default)]
struct InitializeSessionState {
    issued: Option<IssuedSession>,
    abandoned: bool,
}

struct IssuedSession {
    // Carries no `initialize_session` link back to this state.
    adapter: StreamableHttpClientAdapter,
    uri: Arc<str>,
    session: Arc<str>,
    auth_token: Option<String>,
    custom_headers: HashMap<HeaderName, HeaderValue>,
}

/// What an `initialize` POST needs to remember in order to delete its session.
struct InitializeCleanupRequest {
    uri: Arc<str>,
    auth_token: Option<String>,
    custom_headers: HashMap<HeaderName, HeaderValue>,
}

impl InitializeSessionCleanup {
    fn lock(&self) -> std::sync::MutexGuard<'_, InitializeSessionState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn issued(&self, session: IssuedSession) {
        let mut state = self.lock();
        let orphan = if state.abandoned {
            Some(session)
        } else if let Some(issued) = &mut state.issued
            && issued.uri == session.uri
            && issued.session == session.session
        {
            // An OAuth refresh can repeat initialize for the same session.
            // Keep the latest request credentials without deleting that session.
            *issued = session;
            None
        } else {
            state.issued.replace(session)
        };
        drop(state);
        if let Some(orphan) = orphan {
            spawn_orphaned_session_delete(orphan);
        }
    }

    /// RMCP owns the session once the `initialized` notification is accepted or
    /// it issues its own DELETE.
    fn released(&self, session: &str) {
        let mut state = self.lock();
        if state
            .issued
            .as_ref()
            .is_some_and(|issued| issued.session.as_ref() == session)
        {
            state.issued = None;
        }
    }

    /// The attempt ended without a running service: delete its unreleased
    /// session now, or as soon as a still-running `initialize` POST returns one.
    pub(crate) fn abandon(&self) {
        let mut state = self.lock();
        state.abandoned = true;
        let orphan = state.issued.take();
        drop(state);
        if let Some(orphan) = orphan {
            spawn_orphaned_session_delete(orphan);
        }
    }

    /// The handshake succeeded. A session already transferred to RMCP was
    /// released; any remaining session (e.g. from a prior auth challenge) is an orphan.
    pub(crate) fn complete(&self) {
        let orphan = self.lock().issued.take();
        if let Some(orphan) = orphan {
            spawn_orphaned_session_delete(orphan);
        }
    }
}

fn spawn_orphaned_session_delete(orphan: IssuedSession) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        tracing::warn!("no async runtime to delete an abandoned streamable HTTP MCP session");
        return;
    };
    runtime.spawn(async move {
        let IssuedSession {
            adapter,
            uri,
            session,
            auth_token,
            custom_headers,
        } = orphan;
        match tokio::time::timeout(
            SESSION_DELETE_TIMEOUT,
            adapter.delete_session(uri, session, auth_token, custom_headers),
        )
        .await
        {
            Ok(Ok(())) => tracing::debug!("deleted abandoned streamable HTTP MCP session"),
            Ok(Err(error)) => {
                tracing::warn!("failed to delete abandoned streamable HTTP MCP session: {error}");
            }
            Err(_elapsed) => tracing::warn!(
                "deleting an abandoned streamable HTTP MCP session timed out after {SESSION_DELETE_TIMEOUT:?}"
            ),
        }
    });
}

/// Abandons the attempt's unreleased session when dropped, including when the
/// caller cancels the handshake, unless the handshake completed first.
pub(crate) struct InitializeSessionGuard(Option<Arc<InitializeSessionCleanup>>);

impl InitializeSessionGuard {
    pub(crate) fn new(cleanup: Arc<InitializeSessionCleanup>) -> Self {
        Self(Some(cleanup))
    }

    pub(crate) fn complete(&mut self) {
        if let Some(cleanup) = self.0.take() {
            cleanup.complete();
        }
    }
}

impl Drop for InitializeSessionGuard {
    fn drop(&mut self) {
        if let Some(cleanup) = self.0.take() {
            cleanup.abandon();
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum StreamableHttpClientAdapterError {
    #[error("streamable HTTP session expired with 404 Not Found")]
    SessionExpired404,
    #[error(transparent)]
    HttpRequest(#[from] ExecServerError),
    #[error("HTTP {status}: {body_preview}")]
    UnexpectedHttpStatus {
        status: StatusCode,
        body_preview: String,
        retry_after: Option<Duration>,
        retry_after_received_at: tokio::time::Instant,
    },
    #[error("invalid HTTP header: {0}")]
    Header(String),
    #[error("MCP request authentication rejected: {0}")]
    Auth(#[from] codex_api::AuthError),
    #[error("MCP OAuth request authority rejected: {0}")]
    OAuthAuthority(String),
}

impl StreamableHttpClientAdapter {
    pub(crate) fn new(
        http_client: Arc<dyn HttpClient>,
        default_headers: HeaderMap,
        auth_provider: Option<SharedAuthProvider>,
        initialize_deadline: Arc<Mutex<Option<Instant>>>,
    ) -> Self {
        Self {
            http_client,
            default_headers,
            auth_provider,
            oauth_authority: None,
            initialize_deadline,
            initialize_session: Arc::default(),
        }
    }

    pub(crate) fn with_oauth_authority(mut self, authority: Option<OAuthRequestAuthority>) -> Self {
        self.oauth_authority = authority;
        self
    }

    pub(crate) fn with_initialize_deadline(
        mut self,
        initialize_deadline: Arc<Mutex<Option<Instant>>>,
    ) -> Self {
        self.initialize_deadline = initialize_deadline;
        self
    }

    /// Starts a new handshake attempt's session record, so a reused client never
    /// shares one with an earlier attempt.
    pub(crate) fn with_fresh_initialize_session(mut self) -> Self {
        self.initialize_session = Arc::default();
        self
    }

    pub(crate) fn initialize_session(&self) -> Arc<InitializeSessionCleanup> {
        Arc::clone(&self.initialize_session)
    }

    fn observe_initialize_session(&self, session: &str, request: InitializeCleanupRequest) {
        let mut adapter = self.clone();
        adapter.initialize_session = Arc::default();
        self.initialize_session.issued(IssuedSession {
            adapter,
            uri: request.uri,
            session: session.into(),
            auth_token: request.auth_token,
            custom_headers: request.custom_headers,
        });
    }
}

impl StreamableHttpClient for StreamableHttpClientAdapter {
    type Error = StreamableHttpClientAdapterError;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> std::result::Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        self.post_message_with_max_sse_event_size(
            uri,
            message,
            session_id,
            auth_token,
            custom_headers,
            StreamableHttpResponseLimits::default().max_sse_event_size,
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> std::result::Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let mut limits = StreamableHttpResponseLimits::default();
        limits.max_sse_event_size = max_sse_event_size;
        limits.max_json_response_size = MAX_JSON_RESPONSE_BODY_BYTES;
        self.post_message_with_response_limits(
            uri,
            message,
            session_id,
            auth_token,
            custom_headers,
            limits,
        )
        .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> std::result::Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let (mcp_method, mcp_request_id) = client_jsonrpc_message_fields(&message);
        let outgoing_request_id = match &message {
            JsonRpcMessage::Request(request) => Some(&request.id),
            _ => None,
        };
        let has_session_id = session_id.is_some();
        let initialized_session = if mcp_method.as_deref() == Some("notifications/initialized") {
            session_id.as_deref()
        } else {
            None
        };
        let cleanup_request =
            (mcp_method.as_deref() == Some("initialize")).then(|| InitializeCleanupRequest {
                uri: Arc::clone(&uri),
                auth_token: auth_token.clone(),
                custom_headers: custom_headers.clone(),
            });
        let redirect_policy = self.redirect_policy(
            &custom_headers,
            auth_token.is_some() || has_session_id,
        );
        let mut headers = self.default_headers.clone();
        headers.extend(custom_headers);
        self.add_auth_headers(&mut headers).await?;
        insert_header(
            &mut headers,
            ACCEPT,
            [EVENT_STREAM_MIME_TYPE, JSON_MIME_TYPE].join(", "),
            StreamableHttpClientAdapterError::Header,
        )?;
        insert_header(
            &mut headers,
            CONTENT_TYPE,
            JSON_MIME_TYPE.to_string(),
            StreamableHttpClientAdapterError::Header,
        )?;
        if let Some(auth_token) = auth_token {
            insert_header(
                &mut headers,
                AUTHORIZATION,
                format!("Bearer {auth_token}"),
                StreamableHttpClientAdapterError::Header,
            )?;
        }
        if let Some(session_id_value) = session_id.as_ref() {
            insert_header(
                &mut headers,
                HeaderName::from_static("mcp-session-id"),
                session_id_value.to_string(),
                StreamableHttpClientAdapterError::Header,
            )?;
        }

        // RMCP's bootstrap worker can outlive a dropped handshake future. Pass
        // its remaining budget to the HTTP owner, including remote executors.
        let timeout_ms = if matches!(
            mcp_method.as_deref(),
            Some("initialize" | "notifications/initialized" | "server/discover")
        ) {
            self.initialize_deadline
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .map(|deadline| {
                    u64::try_from(deadline.saturating_duration_since(Instant::now()).as_millis())
                        .unwrap_or(u64::MAX)
                        .max(1)
                })
        } else {
            None
        };
        let body = serde_json::to_vec(&message).map_err(StreamableHttpError::Deserialize)?;
        let has_authorization_header = headers.contains_key(AUTHORIZATION);
        let response = self
            .http_client
            .http_request_stream(HttpRequestParams {
                method: "POST".to_string(),
                url: uri.to_string(),
                headers: protocol_headers(&headers),
                body: Some(body.into()),
                timeout_ms,
                redirect_policy,
                request_id: "buffered-request".to_string(),
                stream_response: true,
            })
            .await;
        let (response, mut body_stream) = match response {
            Ok(response) => response,
            Err(error) => {
                log_post_message_http_error(
                    &uri,
                    mcp_method.as_deref(),
                    mcp_request_id.as_deref(),
                    has_session_id,
                    has_authorization_header,
                );
                return Err(StreamableHttpError::Client(
                    StreamableHttpClientAdapterError::from(error),
                ));
            }
        };

        // A failed initialize can still allocate a session. Take custody before
        // any status branch or potentially interrupted body read.
        let response_session_id = response_header(&response.headers, HEADER_SESSION_ID);
        if let (Some(session), Some(request)) = (response_session_id.as_deref(), cleanup_request) {
            self.observe_initialize_session(session, request);
        }

        if response.status == StatusCode::NOT_FOUND.as_u16() && has_session_id {
            return Err(StreamableHttpError::Client(
                StreamableHttpClientAdapterError::SessionExpired404,
            ));
        }
        if response.status == StatusCode::UNAUTHORIZED.as_u16()
            && let Some(header) = response_auth_challenge(&response.headers)
        {
            return Err(StreamableHttpError::AuthRequired(AuthRequiredError::new(
                header,
            )));
        }
        if response.status == StatusCode::FORBIDDEN.as_u16()
            && let Some(challenge) = insufficient_scope_challenge(&response.headers)
        {
            return Err(StreamableHttpError::InsufficientScope(
                InsufficientScopeError::new(
                    challenge.www_authenticate_header,
                    challenge.required_scope,
                ),
            ));
        }
        if matches!(
            StatusCode::from_u16(response.status).ok(),
            Some(StatusCode::ACCEPTED | StatusCode::NO_CONTENT)
        ) {
            if let Some(session) = initialized_session {
                self.initialize_session.released(session);
            }
            return Ok(StreamableHttpPostResponse::Accepted);
        }

        let content_type = response_header(&response.headers, CONTENT_TYPE);
        if !status_is_success(response.status) {
            // Capture server advice before diagnostics, then carry its receipt time
            // through handshake cleanup and recovery without restarting the wait.
            let received_wall_time = SystemTime::now();
            let retry_after_received_at = tokio::time::Instant::now();
            let retry_after = retry_after(&response.headers, received_wall_time);
            // Only a correlated error can complete this send as a JSON-RPC
            // response. Notifications and replies to server requests have no
            // pending client request for the worker to route an error to.
            let error_request_id = outgoing_request_id.filter(|_| {
                !retryable_post_response_status(mcp_method.as_deref(), response.status)
                    && content_type
                        .as_deref()
                        .is_some_and(|content_type| has_media_type(content_type, JSON_MIME_TYPE))
            });
            let limit = if error_request_id.is_some() {
                MAX_JSON_RPC_ERROR_BODY_BYTES.min(limits.max_json_response_size)
            } else {
                NON_JSON_RESPONSE_BODY_PREVIEW_BYTES.min(limits.max_error_response_size)
            };
            // Give structured errors time to arrive, but never let optional
            // diagnostics hold a known failure hostage to EOF.
            let preview_timeout = if error_request_id.is_some() {
                JSON_RPC_ERROR_BODY_TIMEOUT
            } else {
                ERROR_BODY_PREVIEW_TIMEOUT
            };
            let (body, preview_status) =
                collect_timed_body_prefix(&mut body_stream, limit, preview_timeout).await;
            if let Some(request_id) = error_request_id
                && matches!(&preview_status, BodyPreviewStatus::Complete)
                && let Some(message) = parse_json_rpc_error(&body, request_id)
            {
                return Ok(StreamableHttpPostResponse::Json(message, response_session_id));
            }
            let preview = preview_status.render(&body, "error body preview", || {
                format!("HTTP error body exceeds {limit}-byte collection limit")
            });
            return Err(unexpected_http_status_error(
                response.status,
                preview,
                retry_after,
                retry_after_received_at,
            ));
        }
        match content_type.as_deref() {
            Some(content_type) if has_media_type(content_type, EVENT_STREAM_MIME_TYPE) => {
                let event_stream = sse_stream_from_body(body_stream, limits.max_sse_event_size);
                // RMCP rejects an SSE reply to `initialized`, so never release here.
                Ok(StreamableHttpPostResponse::Sse(
                    event_stream,
                    response_session_id,
                ))
            }
            Some(content_type) if has_media_type(content_type, JSON_MIME_TYPE) => {
                let body = collect_body(&mut body_stream, limits.max_json_response_size).await?;
                let message: ServerJsonRpcMessage =
                    serde_json::from_slice(&body).map_err(StreamableHttpError::Deserialize)?;
                if let Some(session) = initialized_session {
                    self.initialize_session.released(session);
                }
                Ok(StreamableHttpPostResponse::Json(message, response_session_id))
            }
            _ => {
                let content_type = content_type.unwrap_or_else(|| "missing-content-type".into());
                let (body, preview_status) = collect_timed_body_prefix(
                    &mut body_stream,
                    NON_JSON_RESPONSE_BODY_PREVIEW_BYTES.min(limits.max_error_response_size),
                    ERROR_BODY_PREVIEW_TIMEOUT,
                )
                .await;
                let preview = preview_status
                    .render(&body, "body preview", || "body preview truncated".into());
                // A preview failure must not turn a deterministic protocol error
                // into a retryable transport failure.
                Err(StreamableHttpError::UnexpectedContentType(Some(format!(
                    "{content_type}; body: {preview}"
                ))))
            }
        }
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session: Arc<str>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> std::result::Result<(), StreamableHttpError<Self::Error>> {
        self.initialize_session.released(&session);
        let redirect_policy = self.redirect_policy(&custom_headers, true);
        let mut headers = self.default_headers.clone();
        headers.extend(custom_headers);
        self.add_auth_headers(&mut headers).await?;
        if let Some(auth_token) = auth_token {
            insert_header(
                &mut headers,
                AUTHORIZATION,
                format!("Bearer {auth_token}"),
                StreamableHttpClientAdapterError::Header,
            )?;
        }
        insert_header(
            &mut headers,
            HeaderName::from_static("mcp-session-id"),
            session.to_string(),
            StreamableHttpClientAdapterError::Header,
        )?;

        let (response, body_stream) = self
            .http_client
            .http_request_stream(HttpRequestParams {
                method: "DELETE".to_string(),
                url: uri.to_string(),
                headers: protocol_headers(&headers),
                body: None,
                timeout_ms: Some(SESSION_DELETE_TIMEOUT_MS),
                redirect_policy,
                request_id: "buffered-request".to_string(),
                stream_response: true,
            })
            .await
            .map_err(StreamableHttpClientAdapterError::from)
            .map_err(StreamableHttpError::Client)?;
        // Only response metadata matters; do not wait for the body or its EOF.
        drop(body_stream);

        if response.status == StatusCode::UNAUTHORIZED.as_u16()
            && let Some(challenge) = response_auth_challenge(&response.headers)
        {
            return Err(StreamableHttpError::AuthRequired(AuthRequiredError::new(challenge)));
        }
        if response.status == StatusCode::FORBIDDEN.as_u16()
            && let Some(challenge) = insufficient_scope_challenge(&response.headers)
        {
            return Err(StreamableHttpError::InsufficientScope(InsufficientScopeError::new(
                challenge.www_authenticate_header, challenge.required_scope,
            )));
        }
        if response.status == StatusCode::METHOD_NOT_ALLOWED.as_u16() {
            return Ok(());
        }
        if !status_is_success(response.status) {
            return Err(unexpected_http_status_error(
                response.status,
                "DELETE request failed".to_string(),
                retry_after(&response.headers, SystemTime::now()),
                tokio::time::Instant::now(),
            ));
        }
        Ok(())
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> std::result::Result<
        BoxStream<'static, std::result::Result<Sse, sse_stream::Error>>,
        StreamableHttpError<Self::Error>,
    > {
        self.get_stream_with_max_sse_event_size(
            uri,
            session_id,
            last_event_id,
            auth_token,
            custom_headers,
            StreamableHttpResponseLimits::default().max_sse_event_size,
        )
        .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> std::result::Result<
        BoxStream<'static, std::result::Result<Sse, sse_stream::Error>>,
        StreamableHttpError<Self::Error>,
    > {
        let has_session_id = session_id.is_some();
        let redirect_policy =
            self.redirect_policy(&custom_headers, auth_token.is_some() || has_session_id);
        let mut headers = self.default_headers.clone();
        headers.extend(custom_headers);
        self.add_auth_headers(&mut headers).await?;
        insert_header(
            &mut headers,
            ACCEPT,
            EVENT_STREAM_MIME_TYPE.to_string(),
            StreamableHttpClientAdapterError::Header,
        )?;
        if let Some(session_id) = session_id {
            insert_header(
                &mut headers,
                HeaderName::from_static("mcp-session-id"),
                session_id.to_string(),
                StreamableHttpClientAdapterError::Header,
            )?;
        }
        if let Some(last_event_id) = last_event_id.filter(|cursor| !cursor.is_empty()) {
            insert_header(
                &mut headers,
                HeaderName::from_static("last-event-id"),
                last_event_id,
                StreamableHttpClientAdapterError::Header,
            )?;
        }
        if let Some(auth_token) = auth_token {
            insert_header(
                &mut headers,
                AUTHORIZATION,
                format!("Bearer {auth_token}"),
                StreamableHttpClientAdapterError::Header,
            )?;
        }

        let (response, body_stream) = self
            .http_client
            .http_request_stream(HttpRequestParams {
                method: "GET".to_string(),
                url: uri.to_string(),
                headers: protocol_headers(&headers),
                body: None,
                timeout_ms: None,
                redirect_policy,
                request_id: "buffered-request".to_string(),
                stream_response: true,
            })
            .await
            .map_err(StreamableHttpClientAdapterError::from)
            .map_err(StreamableHttpError::Client)?;

        if response.status == StatusCode::METHOD_NOT_ALLOWED.as_u16() {
            return Err(StreamableHttpError::ServerDoesNotSupportSse);
        }
        if response.status == StatusCode::NOT_FOUND.as_u16() && has_session_id {
            // A listener/resume GET can signal expiry without replaying an
            // interrupted POST. Keep the distinct POST error above so RMCP
            // cannot automatically resend a state-changing request.
            return Err(StreamableHttpError::SessionExpired);
        }
        if response.status == StatusCode::UNAUTHORIZED.as_u16()
            && let Some(challenge) = response_auth_challenge(&response.headers)
        {
            return Err(StreamableHttpError::AuthRequired(AuthRequiredError::new(challenge)));
        }
        if response.status == StatusCode::FORBIDDEN.as_u16()
            && let Some(challenge) = insufficient_scope_challenge(&response.headers)
        {
            return Err(StreamableHttpError::InsufficientScope(InsufficientScopeError::new(
                challenge.www_authenticate_header, challenge.required_scope,
            )));
        }
        if !status_is_success(response.status) {
            if (response.status == StatusCode::TOO_MANY_REQUESTS.as_u16()
                || (500..600).contains(&response.status))
                && let Some(delay) = retry_after(&response.headers, SystemTime::now())
            {
                // The executor adapter has already interpreted either the delay
                // or HTTP date. Round up at the whole-second RMCP boundary.
                let seconds = delay.as_secs().saturating_add(u64::from(delay.subsec_nanos() != 0));
                return Err(StreamableHttpError::HttpStatus(HttpStatusError::new(
                    response.status,
                    Some(seconds.to_string()),
                )));
            }
            return Err(unexpected_http_status_error(
                response.status,
                "GET request failed".to_string(),
                retry_after(&response.headers, SystemTime::now()),
                tokio::time::Instant::now(),
            ));
        }

        match response_header(&response.headers, CONTENT_TYPE).as_deref() {
            Some(content_type) if has_media_type(content_type, EVENT_STREAM_MIME_TYPE) => {}
            Some(content_type) => {
                return Err(StreamableHttpError::UnexpectedContentType(Some(
                    content_type.to_string(),
                )));
            }
            None => {
                return Err(StreamableHttpError::UnexpectedContentType(None));
            }
        }

        Ok(sse_stream_from_body(body_stream, max_sse_event_size))
    }
}

impl StreamableHttpClientAdapter {
    // The executor envelope cannot preserve origin-bound credential provenance.
    // Do not let its ordinary redirect handling forward arbitrary configured
    // headers, managed credentials, or MCP session authority to another origin.
    fn redirect_policy(
        &self,
        custom_headers: &HashMap<HeaderName, HeaderValue>,
        has_transport_authority: bool,
    ) -> HttpRedirectPolicy {
        if !self.default_headers.is_empty()
            || !custom_headers.is_empty()
            || self.auth_provider.is_some()
            || has_transport_authority
        {
            HttpRedirectPolicy::Stop
        } else {
            HttpRedirectPolicy::Follow
        }
    }

    async fn add_auth_headers(
        &self,
        headers: &mut HeaderMap,
    ) -> Result<(), StreamableHttpError<StreamableHttpClientAdapterError>> {
        if let Some(authority) = &self.oauth_authority {
            authority.check().await.map_err(|error| {
                StreamableHttpError::Client(StreamableHttpClientAdapterError::OAuthAuthority(
                    error.to_string(),
                ))
            })?;
        }
        if let Some(auth_provider) = &self.auth_provider {
            auth_provider
                .try_add_auth_headers(headers)
                .map_err(StreamableHttpClientAdapterError::Auth)
                .map_err(StreamableHttpError::Client)?;
        }
        Ok(())
    }
}

fn body_preview(body: impl Into<String>) -> String {
    let mut body_preview = body.into();
    let body_len = body_preview.len();
    if body_len > NON_JSON_RESPONSE_BODY_PREVIEW_BYTES {
        let mut boundary = NON_JSON_RESPONSE_BODY_PREVIEW_BYTES;
        while !body_preview.is_char_boundary(boundary) {
            boundary = boundary.saturating_sub(1);
        }
        body_preview.truncate(boundary);
        let _ = write!(
            body_preview,
            "... (truncated {} bytes)",
            body_len.saturating_sub(boundary)
        );
    }
    body_preview
}

fn client_jsonrpc_message_fields(
    message: &ClientJsonRpcMessage,
) -> (Option<String>, Option<String>) {
    match message {
        JsonRpcMessage::Request(request) => (
            Some(request.request.method().to_string()),
            Some(request.id.to_string()),
        ),
        JsonRpcMessage::Response(response) => (None, Some(response.id.to_string())),
        JsonRpcMessage::Notification(notification) => {
            let method = match &notification.notification {
                ClientNotification::CancelledNotification(notification) => {
                    notification.method.as_str()
                }
                ClientNotification::ProgressNotification(notification) => {
                    notification.method.as_str()
                }
                ClientNotification::InitializedNotification(notification) => {
                    notification.method.as_str()
                }
                ClientNotification::RootsListChangedNotification(notification) => {
                    notification.method.as_str()
                }
                ClientNotification::CustomNotification(notification) => {
                    notification.method.as_str()
                }
                _ => return (None, None),
            };
            (Some(method.to_string()), None)
        }
        JsonRpcMessage::Error(error) => (None, error.id.as_ref().map(ToString::to_string)),
    }
}

fn log_post_message_http_error(
    uri: &str,
    mcp_method: Option<&str>,
    mcp_request_id: Option<&str>,
    has_session_id: bool,
    has_authorization_header: bool,
) {
    let parsed_url = Url::parse(uri).ok();
    tracing::warn!(
        endpoint_scheme = parsed_url.as_ref().map(Url::scheme).unwrap_or("<invalid>"),
        endpoint_host = parsed_url
            .as_ref()
            .and_then(Url::host_str)
            .unwrap_or("<invalid>"),
        endpoint_path = parsed_url.as_ref().map(Url::path).unwrap_or("<invalid>"),
        endpoint_has_query = parsed_url.as_ref().is_some_and(|url| url.query().is_some()),
        mcp_method = mcp_method.unwrap_or("<none>"),
        mcp_request_id = mcp_request_id.unwrap_or("<none>"),
        has_session_id = has_session_id,
        has_authorization_header = has_authorization_header,
        "streamable HTTP post_message failed"
    );
}

fn insert_header<Error>(
    headers: &mut HeaderMap,
    name: HeaderName,
    value: String,
    map_error: impl FnOnce(String) -> Error,
) -> std::result::Result<(), StreamableHttpError<Error>>
where
    Error: std::error::Error + Send + Sync + 'static,
{
    let value = HeaderValue::from_str(&value)
        .map_err(|error| StreamableHttpError::Client(map_error(error.to_string())))?;
    headers.insert(name, value);
    Ok(())
}

fn has_media_type(content_type: &str, expected: &str) -> bool {
    content_type
        .split(';')
        .next()
        .is_some_and(|essence| essence.trim().eq_ignore_ascii_case(expected))
}

fn protocol_headers(headers: &HeaderMap) -> Vec<HttpHeader> {
    headers
        .iter()
        .map(|(name, value)| HttpHeader::from_bytes(name.as_str(), value.as_bytes()))
        .collect()
}

fn response_header(headers: &[HttpHeader], name: impl AsRef<str>) -> Option<String> {
    let name = name.as_ref();
    headers
        .iter()
        .find(|header| header.name.eq_ignore_ascii_case(name))
        .and_then(|header| header.value.as_text())
        .map(str::to_owned)
}

fn response_auth_challenge(headers: &[HttpHeader]) -> Option<String> {
    let values = headers.iter()
        .filter(|header| header.name.eq_ignore_ascii_case(WWW_AUTHENTICATE.as_str()))
        .filter_map(|header| header.value.as_text())
        .collect::<Vec<_>>();
    (!values.is_empty()).then(|| values.join(", "))
}

fn status_is_success(status: u16) -> bool {
    StatusCode::from_u16(status).is_ok_and(|status| status.is_success())
}

fn retryable_post_response_status(mcp_method: Option<&str>, status: u16) -> bool {
    let Ok(status) = StatusCode::from_u16(status) else {
        return false;
    };
    is_retryable_http_status(status)
        && matches!(
            mcp_method,
            Some(
                "initialize"
                    | "notifications/initialized"
                    | "tools/list"
                    | "resources/list"
                    | "resources/templates/list"
                    | "resources/read"
            )
        )
}

pub(crate) fn is_retryable_http_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::REQUEST_TIMEOUT
            | StatusCode::TOO_MANY_REQUESTS
            | StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    )
}

fn retry_after(headers: &[HttpHeader], now: SystemTime) -> Option<Duration> {
    let value = response_header(headers, "retry-after")?;
    codex_network_types::parse_retry_after_delay(&value, now)
}

fn unexpected_http_status_error(
    status: u16,
    body_preview: String,
    retry_after: Option<Duration>,
    retry_after_received_at: tokio::time::Instant,
) -> StreamableHttpError<StreamableHttpClientAdapterError> {
    match StatusCode::from_u16(status) {
        Ok(status) => {
            StreamableHttpError::Client(StreamableHttpClientAdapterError::UnexpectedHttpStatus {
                status,
                body_preview,
                retry_after,
                retry_after_received_at,
            })
        }
        Err(_) => StreamableHttpError::UnexpectedServerResponse(
            format!("invalid HTTP status {status}: {body_preview}").into(),
        ),
    }
}

fn parse_json_rpc_error(body: &[u8], request_id: &RequestId) -> Option<ServerJsonRpcMessage> {
    let message = serde_json::from_slice::<ServerJsonRpcMessage>(body).ok()?;
    match &message {
        JsonRpcMessage::Error(error) if error.id.as_ref() == Some(request_id) => Some(message),
        _ => None,
    }
}

enum BodyPreviewStatus {
    Complete,
    Truncated,
    Unavailable(StreamableHttpError<StreamableHttpClientAdapterError>),
    TimedOut,
}

impl BodyPreviewStatus {
    fn render(
        self,
        body: &[u8],
        description: &str,
        truncated_notice: impl FnOnce() -> String,
    ) -> String {
        let notice = match self {
            Self::Complete => None,
            Self::Truncated => Some(truncated_notice()),
            Self::Unavailable(error) => Some(format!("{description} unavailable: {error}")),
            Self::TimedOut => Some(format!("{description} timed out")),
        };
        let prefix = &body[..body.len().min(NON_JSON_RESPONSE_BODY_PREVIEW_BYTES)];
        match notice {
            Some(notice) if prefix.is_empty() => notice,
            Some(notice) => format!("{}... ({notice})", body_preview(String::from_utf8_lossy(prefix))),
            None => body_preview(String::from_utf8_lossy(prefix)),
        }
    }
}

async fn collect_timed_body_prefix(
    body_stream: &mut HttpResponseBodyStream,
    limit: usize,
    timeout: Duration,
) -> (Vec<u8>, BodyPreviewStatus) {
    // Keep received bytes outside the timed future so an interrupted read
    // cannot discard the diagnostic prefix. Only EOF makes the body complete.
    let mut body = Vec::new();
    let status =
        match tokio::time::timeout(timeout, collect_body_prefix(body_stream, &mut body, limit)).await
        {
            Ok(Ok(false)) => BodyPreviewStatus::Complete,
            Ok(Ok(true)) => BodyPreviewStatus::Truncated,
            Ok(Err(error)) => BodyPreviewStatus::Unavailable(error),
            Err(_) => BodyPreviewStatus::TimedOut,
        };
    (body, status)
}

async fn collect_body_prefix(
    body_stream: &mut HttpResponseBodyStream,
    body: &mut Vec<u8>,
    limit: usize,
) -> std::result::Result<bool, StreamableHttpError<StreamableHttpClientAdapterError>> {
    while let Some(chunk) = body_stream
        .recv_bytes()
        .await
        .map_err(StreamableHttpClientAdapterError::from)
        .map_err(StreamableHttpError::Client)?
    {
        let remaining = limit - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if chunk.len() > remaining {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn collect_body(
    body_stream: &mut HttpResponseBodyStream,
    limit: usize,
) -> std::result::Result<Vec<u8>, StreamableHttpError<StreamableHttpClientAdapterError>> {
    let mut body = Vec::new();
    if collect_body_prefix(body_stream, &mut body, limit).await? {
        return Err(StreamableHttpError::UnexpectedServerResponse(
            format!("MCP JSON response body exceeded the {limit}-byte limit").into(),
        ));
    }
    Ok(body)
}



