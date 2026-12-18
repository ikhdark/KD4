use crate::auth::SharedAuthProvider;
use crate::common::ResponseStream;
use crate::common::ResponsesWsRequest;
use crate::endpoint::responses_websocket_probe::ResponsesWebsocketProbeError;
use crate::endpoint::responses_websocket_probe::ResponsesWebsocketProbeFailureStage;
use crate::endpoint::responses_websocket_probe::is_probe_rejection;
use crate::endpoint::responses_websocket_probe::probe_tracking_headers;
use crate::error::ApiError;
use crate::provider::Provider;
use crate::responses_stream::ResponsesStreamMetadata;
use crate::telemetry::WebsocketTelemetry;
use bytes::Bytes;
use codex_client::TransportError;
use codex_http_client::HttpClientFactory;
use codex_websocket_client::WebSocketConnector;
use http::HeaderMap;
use http::StatusCode;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tracing::error;
use tracing::info;
use tracing::instrument;
use tungstenite::extensions::ExtensionsConfig;
use tungstenite::extensions::compression::deflate::DeflateConfig;
use tungstenite::protocol::WebSocketConfig;
use url::Url;

mod dispatch;
mod errors;
mod pump;
mod response;

use errors::map_ws_error;
use pump::WsReceiveFailure;
use pump::WsStream;

const TRACE_TARGET: &str = module_path!();
const WEBSOCKET_DISPATCH_ADMISSION_TIMEOUT: Duration = Duration::from_secs(15);

pub struct ResponsesWebsocketConnection {
    dispatch_auth: Option<SharedAuthProvider>,
    pump_handle: tokio::task::AbortHandle,
    retired: Arc<AtomicBool>,
    stream: Arc<Mutex<Option<WsStream>>>,
    // TODO (pakrym): is this the right place for timeout?
    idle_timeout: Duration,
    metadata: ResponsesStreamMetadata,
    telemetry: Option<Arc<dyn WebsocketTelemetry>>,
}

impl std::fmt::Debug for ResponsesWebsocketConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponsesWebsocketConnection")
            .field("stream", &"<ws-stream>")
            .field("idle_timeout", &self.idle_timeout)
            .field("metadata", &self.metadata)
            .field("telemetry", &self.telemetry.as_ref().map(|_| "<telemetry>"))
            .finish()
    }
}

impl ResponsesWebsocketConnection {
    fn new(
        stream: WsStream,
        idle_timeout: Duration,
        metadata: ResponsesStreamMetadata,
        telemetry: Option<Arc<dyn WebsocketTelemetry>>,
    ) -> Self {
        Self {
            pump_handle: stream.pump_task.abort_handle(),
            dispatch_auth: None,
            retired: Arc::clone(&stream.retired),
            stream: Arc::new(Mutex::new(Some(stream))),
            idle_timeout,
            metadata,
            telemetry,
        }
    }

    pub fn logical_transport_id(&self) -> Option<&str> {
        self.telemetry.as_ref()?.logical_transport_id()
    }

    pub fn closure_reason(&self) -> Option<&'static str> {
        if self.retired.load(Ordering::Acquire) {
            Some("stream_retired")
        } else if self.pump_handle.is_finished() {
            Some("pump_finished")
        } else {
            None
        }
    }

    pub async fn is_closed(&self) -> bool {
        self.closure_reason().is_some()
    }

    /// Handoff must exclude an active response that may still retire the socket
    /// when its consumer is dropped. Inspect the existing exclusive owner without
    /// waiting; connection health remains a separate check at reuse time.
    pub fn has_active_response(&self) -> bool {
        self.stream.try_lock().is_err()
    }

    pub async fn stream_request(
        &self,
        request: ResponsesWsRequest,
        connection_reused: bool,
        turn_state: Option<Arc<OnceLock<String>>>,
    ) -> Result<ResponseStream, ApiError> {
        self.stream_request_with_dispatch_ready(
            &request,
            connection_reused,
            turn_state,
            || {},
            |_| {},
            || {},
        )
        .await
    }

    pub async fn stream_request_with_dispatch_ready(
        &self,
        request: &ResponsesWsRequest,
        connection_reused: bool,
        turn_state: Option<Arc<OnceLock<String>>>,
        queue_started: impl FnOnce(),
        dispatch_ready: impl FnOnce(Bytes) + Send + 'static,
        stream_established: impl FnOnce() + Send + 'static,
    ) -> Result<ResponseStream, ApiError> {
        self.stream_request_with_response_idle_timeout(
            request,
            connection_reused,
            turn_state,
            /*response_idle_timeout*/ None,
            queue_started,
            dispatch_ready,
            stream_established,
        )
        .await
    }

    /// Like [`Self::stream_request_with_dispatch_ready`], but bounds silence
    /// while waiting for response progress by `response_idle_timeout` when set.
    /// Queueing and sending keep the connection's idle timeout.
    #[allow(clippy::too_many_arguments)]
    #[instrument(
        name = "responses_websocket.stream_request",
        level = "info",
        skip_all,
        fields(transport = "responses_websocket", api.path = "responses")
    )]
    pub async fn stream_request_with_response_idle_timeout(
        &self,
        request: &ResponsesWsRequest,
        connection_reused: bool,
        turn_state: Option<Arc<OnceLock<String>>>,
        response_idle_timeout: Option<Duration>,
        queue_started: impl FnOnce(),
        dispatch_ready: impl FnOnce(Bytes) + Send + 'static,
        stream_established: impl FnOnce() + Send + 'static,
    ) -> Result<ResponseStream, ApiError> {
        self.stream_request_with_transport_attempt(
            request,
            connection_reused,
            turn_state,
            response_idle_timeout,
            queue_started,
            dispatch_ready,
            stream_established,
            None,
        )
        .await
    }

    /// Per-request observer, invoked only when the selected send future is
    /// polled. Queue readiness and successful send retain their own callbacks.
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_request_with_transport_attempt(
        &self,
        request: &ResponsesWsRequest,
        connection_reused: bool,
        turn_state: Option<Arc<OnceLock<String>>>,
        response_idle_timeout: Option<Duration>,
        queue_started: impl FnOnce(),
        dispatch_ready: impl FnOnce(Bytes) + Send + 'static,
        stream_established: impl FnOnce() + Send + 'static,
        transport_attempt: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<ResponseStream, ApiError> {
        self.stream_request_with_observers(
            request,
            connection_reused,
            turn_state,
            response_idle_timeout,
            queue_started,
            dispatch_ready,
            stream_established,
            transport_attempt,
            None,
        )
        .await
    }

    /// Override the connection observer for this physical request only.
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_request_with_observers(
        &self,
        request: &ResponsesWsRequest,
        connection_reused: bool,
        turn_state: Option<Arc<OnceLock<String>>>,
        response_idle_timeout: Option<Duration>,
        queue_started: impl FnOnce(),
        dispatch_ready: impl FnOnce(Bytes) + Send + 'static,
        stream_established: impl FnOnce() + Send + 'static,
        transport_attempt: Option<Arc<dyn Fn() + Send + Sync>>,
        request_telemetry: Option<Arc<dyn WebsocketTelemetry>>,
    ) -> Result<ResponseStream, ApiError> {
        self.stream_request_with_payload_observer(
            request, connection_reused, turn_state, response_idle_timeout, queue_started,
            false, move |bytes, _| dispatch_ready(bytes), stream_established,
            transport_attempt, request_telemetry,
        ).await
    }
}

/// Client for connecting to the Responses WebSocket endpoint for one provider.
pub struct ResponsesWebsocketClient {
    provider: Provider,
    auth: SharedAuthProvider,
}

/// Close frame information captured by a handshake probe.
#[derive(Clone, PartialEq, Eq)]
pub struct ResponsesWebsocketClose {
    /// WebSocket close code returned by the server, absent for an empty close frame.
    pub code: Option<String>,
    /// Human-readable close reason returned by the server.
    pub reason: String,
}

/// Result of a handshake-only Responses WebSocket probe.
#[derive(Clone, PartialEq, Eq)]
pub struct ResponsesWebsocketProbe {
    /// Redacted by callers before displaying or serializing support reports.
    pub url: String,
    /// HTTP status returned by the successful WebSocket upgrade.
    pub status: StatusCode,
    /// Allowlisted tracking headers, never included in Debug output.
    pub headers: HeaderMap,
    /// Whether the server reported reasoning support in the upgrade response.
    pub reasoning_included: bool,
    /// Whether the server returned a model catalog ETag in the upgrade response.
    pub models_etag_present: bool,
    /// Whether the server returned a server-selected model in the upgrade response.
    pub server_model_present: bool,
    /// Whether an explicit provider error envelope arrived after upgrade.
    pub rejection_observed: bool,
    /// Close frame received immediately after upgrade, when one arrives quickly.
    pub immediate_close: Option<ResponsesWebsocketClose>,
}

impl std::fmt::Debug for ResponsesWebsocketClose {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponsesWebsocketClose")
            .field("code", &self.code)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for ResponsesWebsocketProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponsesWebsocketProbe")
            .field("status", &self.status)
            .field("reasoning_included", &self.reasoning_included)
            .field("models_etag_present", &self.models_etag_present)
            .field("server_model_present", &self.server_model_present)
            .field("rejection_observed", &self.rejection_observed)
            .field("immediate_close", &self.immediate_close)
            .finish_non_exhaustive()
    }
}

impl ResponsesWebsocketClient {
    /// Creates a Responses WebSocket client for an already-resolved provider and auth source.
    pub fn new(provider: Provider, auth: SharedAuthProvider) -> Self {
        Self { provider, auth }
    }

    pub async fn connect(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        turn_state: Option<Arc<OnceLock<String>>>,
        telemetry: Option<Arc<dyn WebsocketTelemetry>>,
    ) -> Result<ResponsesWebsocketConnection, ApiError> {
        self.connect_inner(
            http_client_factory,
            extra_headers,
            default_headers,
            turn_state,
            telemetry,
            /*setup_deadline*/ None,
        )
        .await
    }

    /// Opens the connection using the caller's absolute setup deadline for the dial.
    pub async fn connect_with_deadline(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        turn_state: Option<Arc<OnceLock<String>>>,
        telemetry: Option<Arc<dyn WebsocketTelemetry>>,
        deadline: Instant,
    ) -> Result<ResponsesWebsocketConnection, ApiError> {
        self.connect_inner(
            http_client_factory,
            extra_headers,
            default_headers,
            turn_state,
            telemetry,
            Some(deadline),
        )
        .await
    }

    #[instrument(
        name = "responses_websocket.connect",
        level = "info",
        skip_all,
        fields(transport = "responses_websocket", api.path = "responses")
    )]
    async fn connect_inner(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        turn_state: Option<Arc<OnceLock<String>>>,
        telemetry: Option<Arc<dyn WebsocketTelemetry>>,
        setup_deadline: Option<Instant>,
    ) -> Result<ResponsesWebsocketConnection, ApiError> {
        let ws_url = self
            .provider
            .websocket_url_for_path("responses")
            .map_err(|err| {
                ApiError::Transport(TransportError::Build(format!(
                    "failed to build websocket URL: {err}"
                )))
            })?;

        let mut headers =
            merge_request_headers(&self.provider.headers, extra_headers, default_headers);
        self.auth
            .try_add_auth_headers(&mut headers)
            .map_err(TransportError::from)?;

        let connected = codex_http_client::with_dispatch_guard(
            self.auth.dispatch_guard(),
            connect_websocket(
                ws_url,
                headers,
                http_client_factory,
                turn_state.clone(),
                setup_deadline,
            ),
        )
        .await
        .map_err(|failure| *failure.error)?;
        let mut connection = ResponsesWebsocketConnection::new(
            connected.stream,
            self.provider.stream_idle_timeout,
            connected.metadata,
            telemetry,
        );
        connection.dispatch_auth = Some(self.auth.clone());
        Ok(connection)
    }

    /// Opens a WebSocket connection long enough to validate the upgrade response.
    ///
    /// The probe uses the same URL construction, headers, authentication, TLS,
    /// and custom-CA path as a real Responses WebSocket connection, but it does
    /// not send a request frame. After the HTTP 101 upgrade succeeds, it waits
    /// briefly for an immediate server close frame so diagnostics can distinguish
    /// a usable connection from a policy rejection that closes right away.
    pub async fn probe_handshake(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        immediate_close_timeout: Duration,
    ) -> Result<ResponsesWebsocketProbe, ResponsesWebsocketProbeError> {
        self.probe_handshake_inner(
            http_client_factory,
            extra_headers,
            default_headers,
            immediate_close_timeout,
            /*setup_deadline*/ None,
        )
        .await
    }

    /// Uses the caller's absolute setup deadline for the dial. The caller can still
    /// bound the entire probe, including its post-upgrade observation.
    pub async fn probe_handshake_with_deadline(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        immediate_close_timeout: Duration,
        deadline: Instant,
    ) -> Result<ResponsesWebsocketProbe, ResponsesWebsocketProbeError> {
        self.probe_handshake_inner(
            http_client_factory,
            extra_headers,
            default_headers,
            immediate_close_timeout,
            Some(deadline),
        )
        .await
    }

    async fn probe_handshake_inner(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        immediate_close_timeout: Duration,
        setup_deadline: Option<Instant>,
    ) -> Result<ResponsesWebsocketProbe, ResponsesWebsocketProbeError> {
        let ws_url = self
            .provider
            .websocket_url_for_path("responses")
            .map_err(|err| {
                ApiError::Transport(TransportError::Build(format!(
                    "failed to build websocket URL: {err}"
                )))
            })?;

        let mut headers =
            merge_request_headers(&self.provider.headers, extra_headers, default_headers);
        self.auth
            .try_add_auth_headers(&mut headers)
            .map_err(TransportError::from)
            .map_err(ApiError::from)?;

        let connected = codex_http_client::with_dispatch_guard(
            self.auth.dispatch_guard(),
            connect_websocket(
                ws_url.clone(),
                headers,
                http_client_factory,
                /*turn_state*/ None,
                setup_deadline,
            ),
        )
        .await?;
        let status = connected.response.status();
        let headers = probe_tracking_headers(connected.response.headers());
        let mut stream = connected.stream;
        let deadline = Instant::now() + immediate_close_timeout;
        let mut rejection_observed = false;
        let immediate_close = loop {
            if Instant::now() >= deadline {
                break None;
            }
            let message = match tokio::time::timeout_at(deadline, stream.next()).await {
                Ok(Some(Ok(message))) => message.message,
                Ok(Some(Err(WsReceiveFailure::Socket(err) | WsReceiveFailure::Local(err)))) => {
                    return Err(ResponsesWebsocketProbeError {
                        error: Box::new(ApiError::Stream(format!(
                            "failed to read websocket probe event: {err}"
                        ))),
                        stage: ResponsesWebsocketProbeFailureStage::Unknown,
                        status: Some(status),
                        rejection_observed,
                        headers: Some(headers.clone()),
                    });
                }
                Ok(Some(Err(WsReceiveFailure::Eof)) | None) | Err(_) => break None,
            };
            rejection_observed |= is_probe_rejection(&message);
            if let Some(close) = immediate_close_from_message(message) {
                break Some(close);
            }
        };

        Ok(ResponsesWebsocketProbe {
            url: ws_url.to_string(),
            status,
            headers,
            reasoning_included: connected.metadata.reasoning_included(),
            models_etag_present: connected.metadata.models_etag_present(),
            server_model_present: connected.metadata.server_model_present(),
            rejection_observed,
            immediate_close,
        })
    }
}

fn immediate_close_from_message(message: Message) -> Option<ResponsesWebsocketClose> {
    let Message::Close(frame) = message else {
        return None;
    };
    Some(
        frame
            .map(close_frame_to_probe)
            .unwrap_or(ResponsesWebsocketClose {
                code: None,
                reason: String::new(),
            }),
    )
}

fn close_frame_to_probe(frame: CloseFrame) -> ResponsesWebsocketClose {
    ResponsesWebsocketClose {
        code: Some(frame.code.to_string()),
        reason: frame.reason.to_string(),
    }
}

fn merge_request_headers(
    provider_headers: &HeaderMap,
    extra_headers: HeaderMap,
    default_headers: HeaderMap,
) -> HeaderMap {
    let mut headers = provider_headers.clone();
    headers.extend(extra_headers);
    for name in default_headers.keys() {
        if !headers.contains_key(name) {
            for value in default_headers.get_all(name) {
                headers.append(name, value.clone());
            }
        }
    }
    headers
}

struct ConnectedWebsocket {
    stream: WsStream,
    response: tokio_tungstenite::tungstenite::handshake::client::Response,
    metadata: ResponsesStreamMetadata,
}

async fn connect_websocket(
    url: Url,
    headers: HeaderMap,
    http_client_factory: &HttpClientFactory,
    turn_state: Option<Arc<OnceLock<String>>>,
    setup_deadline: Option<Instant>,
) -> Result<ConnectedWebsocket, ResponsesWebsocketProbeError> {
    info!("connecting to responses websocket");

    let mut request = url.as_str().into_client_request().map_err(|err| {
        ApiError::Transport(TransportError::Build(format!(
            "failed to build websocket request: {err}"
        )))
    })?;
    request.headers_mut().extend(headers);

    let http_client_factory = http_client_factory.clone();
    let connector =
        tokio::task::spawn_blocking(move || WebSocketConnector::new(&http_client_factory))
            .await
            .map_err(|err| {
                ApiError::Stream(format!("websocket TLS configuration task failed: {err}"))
            })?
            .map_err(|err| {
                ResponsesWebsocketProbeError::before_upgrade(
                    ApiError::Transport(TransportError::Build(format!(
                        "failed to configure websocket TLS: {err}"
                    ))),
                    ResponsesWebsocketProbeFailureStage::Tls,
                )
            })?
            .with_tcp_nodelay();
    let response = match setup_deadline {
        Some(deadline) => {
            connector
                .connect_with_deadline(request, websocket_config(), deadline)
                .await
        }
        None => connector.connect(request, websocket_config()).await,
    };

    let (stream, response) = match response {
        Ok((stream, response)) => {
            info!(
                status = %response.status(),
                "successfully connected to responses websocket"
            );
            (stream, response)
        }
        Err(err) => {
            error!("failed to connect to responses websocket");
            let stage = match &err {
                WsError::Tls(_) => ResponsesWebsocketProbeFailureStage::Tls,
                WsError::Io(error)
                    if error
                        .get_ref()
                        .is_some_and(<dyn std::error::Error + Send + Sync>::is::<rustls::Error>) =>
                {
                    ResponsesWebsocketProbeFailureStage::Tls
                }
                _ => ResponsesWebsocketProbeFailureStage::Unknown,
            };
            // The dialer can finish with the same timeout before the caller's
            // outer timer is polled. Keep that failure in the timeout category.
            let error = if matches!(&err, WsError::Io(error) if error.kind() == std::io::ErrorKind::TimedOut)
                && setup_deadline.is_some_and(|deadline| Instant::now() >= deadline)
            {
                ApiError::Transport(TransportError::ConnectionTimeout)
            } else {
                map_ws_error(err, &url)
            };
            return Err(ResponsesWebsocketProbeError::before_upgrade(error, stage));
        }
    };

    let metadata = ResponsesStreamMetadata::from_headers(response.headers());
    metadata.apply_turn_state(turn_state.as_deref());
    // The handshake already rejected any extension this client did not offer.
    let compressed = response
        .headers()
        .get_all(http::header::SEC_WEBSOCKET_EXTENSIONS)
        .iter()
        .any(|value| value.to_str().is_ok_and(|value| value.contains("permessage-deflate")));
    Ok(ConnectedWebsocket {
        stream: WsStream::new(stream, compressed),
        response,
        metadata,
    })
}

fn websocket_config() -> WebSocketConfig {
    let mut extensions = ExtensionsConfig::default();
    extensions.permessage_deflate = Some(DeflateConfig::default());

    let mut config = WebSocketConfig::default();
    config.extensions = extensions;
    config
}
