use crate::auth::SharedAuthProvider;
use crate::common::ResponseEvent;
use crate::common::ResponseStream;
use crate::common::ResponsesWsRequest;
use crate::endpoint::responses_websocket_probe::ResponsesWebsocketProbeError;
use crate::endpoint::responses_websocket_probe::ResponsesWebsocketProbeFailureStage;
use crate::endpoint::responses_websocket_probe::is_probe_rejection;
use crate::endpoint::responses_websocket_probe::probe_tracking_headers;
use crate::endpoint::responses_websocket_silence::ConnectionEnd;
use crate::endpoint::responses_websocket_silence::LinkProbe;
use crate::endpoint::responses_websocket_silence::SilenceMonitor;
use crate::error::ApiError;
use crate::provider::Provider;
use crate::response_event_channel::ResponseEventSender;
use crate::response_event_channel::response_event_channel;
use crate::responses_stream::ResponsesEventError;
use crate::responses_stream::ResponsesEventInterpreter;
use crate::responses_stream::ResponsesStreamMetadata;
use crate::responses_stream::json_headers_to_http_headers;
use crate::telemetry::WebsocketTelemetry;
use bytes::Bytes;
use codex_client::TransportError;
use codex_http_client::{EncodedJsonBody, HttpClientFactory};
use codex_websocket_client::WebSocketConnection;
use codex_websocket_client::WebSocketConnector;
use futures::SinkExt;
use futures::StreamExt;
use http::HeaderMap;
use http::StatusCode;
use serde::Deserialize;
use serde_json::Value;
use serde_json::map::Map as JsonMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::Utf8Bytes;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tracing::Instrument;
use tracing::Span;
use tracing::debug;
use tracing::error;
use tracing::info;
use tracing::instrument;
use tungstenite::extensions::ExtensionsConfig;
use tungstenite::extensions::compression::deflate::DeflateConfig;
use tungstenite::protocol::WebSocketConfig;
use url::Url;

struct WsStream {
    retired: Arc<AtomicBool>,
    handshake_metadata_emitted: bool,
    tx_command: mpsc::Sender<WsCommand>,
    link: LinkProbe,
    rx_message: WsIngressReceiver,
    rx_failure: Option<oneshot::Receiver<WsError>>,
    pending_failure: Option<WsError>,
    response_history: crate::responses_stream::ConnectionResponseHistory,
    pump_task: tokio::task::JoinHandle<()>,
}

const WEBSOCKET_INGRESS_CAPACITY: usize = 1600;
const WEBSOCKET_INGRESS_MAX_QUEUED_BYTES: usize = 64 * 1024 * 1024;
const WEBSOCKET_DISPATCH_ADMISSION_TIMEOUT: Duration = Duration::from_secs(15);
const WEBSOCKET_REQUEST_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const WEBSOCKET_CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// The socket task only has to read local state to answer.
const WEBSOCKET_OBSERVE_TIMEOUT: Duration = Duration::from_secs(1);
const WEBSOCKET_INGRESS_OVERFLOW_MESSAGE: &str =
    "responses websocket ingress queue exceeded its bounded capacity";

#[derive(Clone)]
struct StagedWsMessage {
    message: Message,
    payload_bytes: usize,
    received_at: Instant,
}

#[derive(Clone)]
struct WsIngressSender {
    tx: mpsc::Sender<StagedWsMessage>,
    queued_bytes: Arc<AtomicUsize>,
    capacity_released: Arc<Notify>,
    max_queued_bytes: usize,
}

struct WsIngressReceiver {
    rx: mpsc::Receiver<StagedWsMessage>,
    queued_bytes: Arc<AtomicUsize>,
    capacity_released: Arc<Notify>,
}

#[derive(Debug, PartialEq, Eq)]
enum WsIngressSendError {
    Full,
    Closed,
}

fn ws_ingress_channel(
    capacity: usize,
    max_queued_bytes: usize,
) -> (WsIngressSender, WsIngressReceiver) {
    let (tx, rx) = mpsc::channel(capacity);
    let queued_bytes = Arc::new(AtomicUsize::new(0));
    let capacity_released = Arc::new(Notify::new());
    (
        WsIngressSender {
            tx,
            queued_bytes: Arc::clone(&queued_bytes),
            capacity_released: Arc::clone(&capacity_released),
            max_queued_bytes,
        },
        WsIngressReceiver {
            rx,
            queued_bytes,
            capacity_released,
        },
    )
}

impl WsIngressSender {
    async fn send(&self, staged: &StagedWsMessage) -> Result<(), WsIngressSendError> {
        let payload_bytes = staged.payload_bytes;
        if payload_bytes > self.max_queued_bytes {
            return Err(WsIngressSendError::Full);
        }
        let permit = self
            .tx
            .reserve()
            .await
            .map_err(|_| WsIngressSendError::Closed)?;
        loop {
            // Register before checking the budget to avoid a lost wakeup.
            let released = self.capacity_released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if self
                .queued_bytes
                .try_update(Ordering::AcqRel, Ordering::Acquire, |queued| {
                    queued
                        .checked_add(payload_bytes)
                        .filter(|next| *next <= self.max_queued_bytes)
                })
                .is_ok()
            {
                // No await after charging the budget: cancellation cannot leak it.
                permit.send(staged.clone());
                return Ok(());
            }
            tokio::select! {
                _ = self.tx.closed() => return Err(WsIngressSendError::Closed),
                _ = released => {}
            }
        }
    }
}

impl WsIngressReceiver {
    async fn recv(&mut self) -> Option<StagedWsMessage> {
        let staged = self.rx.recv().await?;
        self.queued_bytes
            .fetch_sub(staged.payload_bytes, Ordering::AcqRel);
        self.capacity_released.notify_waiters();
        Some(staged)
    }

    fn try_recv(&mut self) -> Option<StagedWsMessage> {
        let staged = self.rx.try_recv().ok()?;
        self.queued_bytes
            .fetch_sub(staged.payload_bytes, Ordering::AcqRel);
        self.capacity_released.notify_waiters();
        Some(staged)
    }
}

enum WsCommand {
    Send {
        message: Message,
        dispatch_guard: Option<Arc<dyn codex_http_client::RequestDispatchGuard>>,
        receipt: WsSendReceipt,
    },
    /// Ask a quiet connection to prove it is alive.
    Ping,
    /// Refresh the TCP state behind the probe and prove this task is running.
    Observe(oneshot::Sender<()>),
}

/// Dropping a queued command proves it was never handed to the socket. Dropping
/// an active write does not. Resolve that distinction even when the pump exits.
struct WsSendReceipt {
    tx_result: Option<oneshot::Sender<Result<(), WsSendError>>>,
    dispatch_started: bool,
}

impl WsSendReceipt {
    fn is_closed(&self) -> bool {
        self.tx_result.as_ref().is_none_or(oneshot::Sender::is_closed)
    }

    fn finish(mut self, result: Result<(), WsSendError>) {
        if let Some(tx_result) = self.tx_result.take() {
            let _ = tx_result.send(result);
        }
    }
}

impl Drop for WsSendReceipt {
    fn drop(&mut self) {
        if let Some(tx_result) = self.tx_result.take() {
            let _ = tx_result.send(Err(if self.dispatch_started {
                WsSendError::OutcomeUnknown
            } else {
                WsSendError::NotSent
            }));
        }
    }
}

#[derive(Debug)]
enum WsSendError {
    Admission(String),
    NotSent,
    OutcomeUnknown,
    Socket(WsError),
}

impl WsStream {
    fn new(inner: WebSocketConnection) -> Self {
        let retired = Arc::new(AtomicBool::new(false));
        let pump_retired = Arc::clone(&retired);
        let (tx_command, mut rx_command) = mpsc::channel::<WsCommand>(32);
        let (tx_message, rx_message) = ws_ingress_channel(
            WEBSOCKET_INGRESS_CAPACITY,
            WEBSOCKET_INGRESS_MAX_QUEUED_BYTES,
        );
        let (tx_failure, rx_failure) = oneshot::channel();
        let link = LinkProbe::default();
        let pump_link = link.clone();

        let pump_task = tokio::spawn(async move {
            let mut inner = inner;
            let mut tx_failure = Some(tx_failure);
            let mut pending_message = None;
            loop {
                tokio::select! {
                    command = rx_command.recv() => {
                        let Some(command) = command else {
                            break;
                        };
                        let (message, dispatch_guard, mut receipt) = match command {
                            WsCommand::Send { message, dispatch_guard, receipt } => {
                                (message, dispatch_guard, receipt)
                            }
                            WsCommand::Ping => {
                                pump_link.ping(&mut inner).await;
                                continue;
                            }
                            WsCommand::Observe(observed) => {
                                pump_link.observe(&inner);
                                let _ = observed.send(());
                                continue;
                            }
                        };
                        // A cancelled queued request must never be sent later.
                        if receipt.is_closed() {
                            continue;
                        }
                        if pump_retired.load(Ordering::Acquire) {
                            receipt.finish(Err(WsSendError::NotSent));
                            continue;
                        }
                        receipt.dispatch_started = true;
                        pump_link.request_starting(&inner);
                        let result = codex_http_client::with_dispatch_guard(dispatch_guard,
                            codex_http_client::admit_dispatch(inner.send(message))).await
                            .map_err(WsSendError::Admission)
                            .and_then(|result| result.map_err(WsSendError::Socket));
                        let should_break = matches!(&result, Err(WsSendError::Socket(_)));
                        receipt.finish(result);
                        if should_break {
                            break;
                        }
                    }
                    // Pause reads at the ingress bounds, but keep dispatch commands
                    // runnable: a reused connection sends before draining ingress.
                    result = async {
                        match pending_message.as_ref() {
                            Some(message) => tx_message.send(message).await,
                            None => std::future::pending().await,
                        }
                    }, if pending_message.is_some() => {
                        match result {
                            Ok(()) => {
                                if matches!(
                                    pending_message.take(),
                                    Some(StagedWsMessage { message: Message::Close(_), .. })
                                ) {
                                    break;
                                }
                            }
                            Err(WsIngressSendError::Full) => {
                                if let Some(tx_failure) = tx_failure.take() {
                                    let _ = tx_failure.send(WsError::Io(std::io::Error::other(
                                        WEBSOCKET_INGRESS_OVERFLOW_MESSAGE,
                                    )));
                                }
                                break;
                            }
                            Err(WsIngressSendError::Closed) => break,
                        }
                    }
                    message = inner.next(), if pending_message.is_none() => {
                        let Some(message) = message else {
                            pump_retired.store(true, Ordering::Release);
                            break;
                        };
                        match message {
                            Ok(Message::Ping(payload)) => {
                                let result = tokio::time::timeout(
                                    WEBSOCKET_CONTROL_WRITE_TIMEOUT, inner.send(Message::Pong(payload)),
                                ).await.unwrap_or_else(|_| Err(WsError::Io(std::io::Error::new(
                                    std::io::ErrorKind::TimedOut, "websocket pong write timed out",
                                ))));
                                if let Err(err) = result {
                                    if let Some(tx_failure) = tx_failure.take() {
                                        let _ = tx_failure.send(err);
                                    }
                                    break;
                                }
                            }
                            Ok(Message::Pong(payload)) => pump_link.pong(&payload, &inner),
                            Ok(message @ (Message::Text(_)
                            | Message::Binary(_)
                            | Message::Close(_)
                            | Message::Frame(_))) => {
                                // Publish Close before staging it: ingress backpressure
                                // must not leave a closed socket eligible for dispatch.
                                if matches!(&message, Message::Close(_)) {
                                    pump_retired.store(true, Ordering::Release);
                                }
                                pending_message = Some(StagedWsMessage {
                                    payload_bytes: message.len(),
                                    message,
                                    received_at: Instant::now(),
                                });
                            }
                            Err(err) => {
                                if let Some(tx_failure) = tx_failure.take() {
                                    let _ = tx_failure.send(err);
                                }
                                break;
                            }
                        }
                    }
                }
            }
            pump_retired.store(true, Ordering::Release);
        });

        Self {
            retired,
            handshake_metadata_emitted: false,
            tx_command,
            link,
            rx_message,
            rx_failure: Some(rx_failure),
            pending_failure: None,
            response_history: Default::default(),
            pump_task,
        }
    }

    async fn send(&self, message: Message, idle_timeout: Duration) -> Result<(), ApiError> {
        let dispatch_guard = codex_http_client::bind_dispatch_guard(None);
        let admission_timeout = idle_timeout.min(WEBSOCKET_DISPATCH_ADMISSION_TIMEOUT);
        let write_timeout = idle_timeout.min(WEBSOCKET_REQUEST_WRITE_TIMEOUT);
        // Reserve before transferring the non-idempotent command. Failure here
        // proves no dispatch; after transfer, even a lost acknowledgement is unknown.
        let permit = tokio::time::timeout(admission_timeout, self.tx_command.reserve())
            .await
            .map_err(|_| ApiError::Retryable {
                message: "timeout waiting for websocket send queue before dispatch".into(),
                delay: None,
            })?
            .map_err(|_| websocket_closed_before_dispatch())?;
        let (tx_result, rx_result) = oneshot::channel();
        permit.send(WsCommand::Send {
            message,
            dispatch_guard,
            receipt: WsSendReceipt { tx_result: Some(tx_result), dispatch_started: false },
        });
        let reason = match tokio::time::timeout(write_timeout, rx_result).await {
            Ok(Ok(Ok(()))) => return Ok(()),
            Ok(Ok(Err(WsSendError::NotSent | WsSendError::Socket(WsError::Protocol(ProtocolError::SendAfterClosing))))) => {
                return Err(websocket_closed_before_dispatch());
            }
            Ok(Ok(Err(WsSendError::Admission(error)))) => return Err(ApiError::Transport(TransportError::Build(error))),
            Ok(Ok(Err(WsSendError::Socket(error)))) => format!("failed to send websocket request: {error}"),
            Ok(Ok(Err(WsSendError::OutcomeUnknown))) => "websocket write was interrupted".into(),
            Ok(Err(_)) => "websocket send acknowledgement was lost".into(),
            Err(_) => format!(
                "websocket request write timed out after {}ms",
                write_timeout.as_millis(),
            ),
        };
        Err(ApiError::ProviderFailure {
            code: Some("dispatch_outcome_unknown".into()),
            message: format!(
                "Model request outcome is unknown after dispatch ({reason}); automatic replay was stopped to avoid duplicate generation."
            ),
        })
    }

    /// Never waits: a full queue already shows that the socket task is not draining it.
    fn request_ping(&self) {
        self.link.requested();
        let _ = self.tx_command.try_send(WsCommand::Ping);
    }

    /// Queue a diagnostic snapshot without borrowing the response reader while it runs. The
    /// receiver resolves once it was taken, or at once if it cannot be queued.
    fn request_link_observation(&self) -> oneshot::Receiver<()> {
        let (tx_observed, rx_observed) = oneshot::channel();
        self.link.requested();
        let _ = self.tx_command.try_send(WsCommand::Observe(tx_observed));
        rx_observed
    }

    async fn next(&mut self) -> Option<Result<StagedWsMessage, WsError>> {
        loop {
            if let Some(error) = self.pending_failure.take() {
                if let Some(message) = self.rx_message.try_recv() {
                    self.pending_failure = Some(error);
                    return Some(Ok(message));
                }
                return Some(Err(error));
            }

            if let Some(rx_failure) = self.rx_failure.as_mut() {
                tokio::select! {
                    biased;
                    failure = rx_failure => {
                        self.rx_failure = None;
                        match failure {
                            Ok(error) => {
                                self.pending_failure = Some(error);
                                continue;
                            }
                            Err(_) => {}
                        }
                    }
                    message = self.rx_message.recv() => return message.map(Ok),
                }
            } else {
                return self.rx_message.recv().await.map(Ok);
            }
        }
    }

    fn is_closed(&self) -> bool {
        self.retired.load(Ordering::Acquire)
            || self.pending_failure.is_some()
            || self.pump_task.is_finished()
            || self.response_history.must_retire()
    }
}

impl Drop for WsStream {
    fn drop(&mut self) {
        self.pump_task.abort();
    }
}

const WEBSOCKET_CONNECTION_LIMIT_REACHED_CODE: &str = "websocket_connection_limit_reached";
const WEBSOCKET_CONNECTION_LIMIT_REACHED_MESSAGE: &str = "Responses websocket connection limit reached (60 minutes). Create a new websocket connection to continue.";
const PREVIOUS_RESPONSE_NOT_FOUND_CODE: &str = "previous_response_not_found";
const PREVIOUS_RESPONSE_NOT_FOUND_MESSAGE: &str =
    "Previous response was not found. Retrying the full request.";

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

    pub async fn is_closed(&self) -> bool {
        self.retired.load(Ordering::Acquire) || self.pump_handle.is_finished()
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

    /// Override the connection observer for this physical request only.
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_request_with_payload_observer(
        &self,
        request: &ResponsesWsRequest,
        connection_reused: bool,
        turn_state: Option<Arc<OnceLock<String>>>,
        response_idle_timeout: Option<Duration>,
        queue_started: impl FnOnce(),
        capture_digest: bool,
        dispatch_ready: impl FnOnce(Bytes, Option<String>) + Send + 'static,
        stream_established: impl FnOnce() + Send + 'static,
        transport_attempt: Option<Arc<dyn Fn() + Send + Sync>>,
        request_telemetry: Option<Arc<dyn WebsocketTelemetry>>,
    ) -> Result<ResponseStream, ApiError> {
        let (tx_event, rx_event) = response_event_channel::<ApiError>(1600);
        let stream = Arc::clone(&self.stream);
        let dispatch_auth = self.dispatch_auth.clone();
        let dispatch_guard = codex_http_client::bind_dispatch_guard(
            dispatch_auth
                .as_ref()
                .and_then(|auth| auth.dispatch_guard()),
        );
        let retired = Arc::clone(&self.retired);
        let idle_timeout = self.idle_timeout;
        let response_idle_timeout = response_idle_timeout.unwrap_or(idle_timeout);
        let metadata = self.metadata.clone();
        let upstream_request_id = metadata.upstream_request_id().map(str::to_string);
        let telemetry = request_telemetry.or_else(|| self.telemetry.clone());
        let (request_text, digest) = if capture_digest {
            let (body, digest) = EncodedJsonBody::encode_with_sha256(request)
                .map_err(|err| ApiError::Stream(format!("failed to encode websocket request: {err}")))?;
            let text = Utf8Bytes::try_from(body.shared_bytes())
                .map_err(|err| ApiError::Stream(format!("failed to encode websocket request: {err}")))?;
            (text, Some(digest))
        } else {
            (serialize_websocket_request(request)?, None)
        };
        let encoded_request: Bytes = request_text.clone().into();
        let (tx_send_complete, rx_send_complete) = oneshot::channel();
        queue_started();

        let current_span = Span::current();
        tokio::spawn(
            #[expect(
                clippy::await_holding_invalid_type,
                reason = "the guard serializes exclusive use of the websocket stream for the lifetime of the response stream"
            )]
            async move {
                let mut guard = tokio::select! {
                    biased;
                    _ = tx_event.closed() => return,
                    guard = tokio::time::timeout(idle_timeout.min(WEBSOCKET_DISPATCH_ADMISSION_TIMEOUT), stream.lock()) => {
                        match guard {
                            Ok(guard) => guard,
                            Err(_) => {
                                // Nothing was sent: do not retire the active connection or
                                // turn local contention into a provider replay/fallback.
                                let _ = tx_send_complete.send(());
                                let _ = tx_event.send(Err(ApiError::Transport(
                                    TransportError::PreDispatch(
                                        "timeout waiting for websocket dispatch queue".to_string(),
                                    ),
                                ))).await;
                                return;
                            }
                        }
                    },
                };
                // Abandon queued work without invalidating an unused connection.
                if tx_event.is_closed() {
                    return;
                }
                // Queue admission may outlive logout/account replacement. Check
                // after the exclusive socket wait, not when setup was prepared.
                if let Some(auth) = dispatch_auth
                    && let Err(err) = auth.validate_auth_scope()
                {
                    let _ = tx_send_complete.send(());
                    let _ = tx_event
                        .send(Err(ApiError::Transport(TransportError::from(err))))
                        .await;
                    return;
                }
                let result = 'response: {
                    let Some(ws_stream) = guard.as_mut() else {
                        let _ = tx_send_complete.send(());
                        let _ = tx_event
                            .send(Err(websocket_closed_before_dispatch()))
                            .await;
                        return;
                    };

                    dispatch_ready(encoded_request, digest);
                    let mut send_polled = false;
                    let send_result = tokio::select! {
                        biased;
                        _ = tx_event.closed() => {
                            // An unpolled send cannot have reached the pump.
                            if !send_polled {
                                return;
                            }
                            Err(ApiError::Stream("response event consumer dropped".to_string()))
                        },
                        result = async {
                            send_polled = true;
                            codex_http_client::with_dispatch_guard(dispatch_guard, async {
                                codex_http_client::admit_dispatch(send_websocket_request(
                                    ws_stream,
                                    request_text,
                                    idle_timeout,
                                    telemetry.as_ref(),
                                    connection_reused,
                                    transport_attempt.as_deref(),
                                )).await.map_err(|error| ApiError::Transport(TransportError::Build(error)))?
                            }).await
                        } => result,
                    };
                    let send_succeeded = send_result.is_ok();
                    if send_succeeded {
                        stream_established();
                    }
                    let _ = tx_send_complete.send(());
                    if let Err(err) = send_result {
                        Err(err)
                    } else {
                        let initial_events = if ws_stream.handshake_metadata_emitted {
                            metadata.reused_websocket_initial_events()
                        } else {
                            ws_stream.handshake_metadata_emitted = true;
                            metadata.initial_events()
                        };
                        for event in initial_events {
                            if tx_event.send(Ok(event)).await.is_err() {
                                break 'response Err(ApiError::Stream(
                                    "response event consumer dropped".to_string(),
                                ));
                            }
                        }

                        run_websocket_response_stream(
                            ws_stream,
                            tx_event.clone(),
                            response_idle_timeout,
                            telemetry,
                            metadata,
                            turn_state,
                        )
                        .await
                    }
                };

                if let Err(err) = result {
                    // A terminal stream error should reach the caller immediately. Waiting for a
                    // graceful close handshake here can stall indefinitely and mask the error.
                    retired.store(true, Ordering::Release);
                    let failed_stream = guard.take();
                    drop(guard);
                    drop(failed_stream);
                    let _ = tx_event.send(Err(err)).await;
                } else if guard.as_ref().is_some_and(WsStream::is_closed) {
                    retired.store(true, Ordering::Release);
                    let failed_stream = guard.take();
                    drop(guard);
                    drop(failed_stream);
                }
            }
            .instrument(current_span),
        );
        let _ = rx_send_complete.await;

        Ok(ResponseStream {
            rx_event,
            upstream_request_id,
        })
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

    #[instrument(
        name = "responses_websocket.connect",
        level = "info",
        skip_all,
        fields(transport = "responses_websocket", api.path = "responses")
    )]
    pub async fn connect(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        turn_state: Option<Arc<OnceLock<String>>>,
        telemetry: Option<Arc<dyn WebsocketTelemetry>>,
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
            connect_websocket(ws_url, headers, http_client_factory, turn_state.clone()),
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
                Ok(Some(message)) => message.map_err(|err| ResponsesWebsocketProbeError {
                    error: Box::new(ApiError::Stream(format!(
                        "failed to read websocket probe event: {err}"
                    ))),
                    stage: ResponsesWebsocketProbeFailureStage::Unknown,
                    status: Some(status),
                    rejection_observed,
                    headers: Some(headers.clone()),
                })?.message,
                Ok(None) | Err(_) => break None,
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
    for (name, value) in &default_headers {
        if let http::header::Entry::Vacant(entry) = headers.entry(name) {
            entry.insert(value.clone());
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
    let response = connector.connect(request, websocket_config()).await;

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
                        .is_some_and(|source| source.is::<rustls::Error>()) =>
                {
                    ResponsesWebsocketProbeFailureStage::Tls
                }
                _ => ResponsesWebsocketProbeFailureStage::Unknown,
            };
            return Err(ResponsesWebsocketProbeError::before_upgrade(
                map_ws_error(err, &url),
                stage,
            ));
        }
    };

    let metadata = ResponsesStreamMetadata::from_headers(response.headers());
    metadata.apply_turn_state(turn_state.as_deref());
    Ok(ConnectedWebsocket {
        stream: WsStream::new(stream),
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

fn map_ws_error(err: WsError, url: &Url) -> ApiError {
    match err {
        WsError::Http(response) => {
            let status = response.status();
            let headers = response.headers().clone();
            let retry_after = codex_http_client::RetryAfter::from_headers(&headers);
            let body = response
                .body()
                .as_ref()
                .and_then(|bytes| String::from_utf8(bytes.clone()).ok());
            ApiError::Transport(TransportError::Http {
                status,
                url: Some(url.to_string()),
                headers: Some(headers),
                body,
                retry_after,
            })
        }
        WsError::ConnectionClosed | WsError::AlreadyClosed => {
            ApiError::WebsocketConnect("websocket closed during connection establishment".to_string())
        }
        WsError::Tls(error) if codex_http_client::is_permanent_connection_error(&error) => {
            ApiError::Transport(TransportError::Build(format!(
                "permanent websocket TLS configuration failure: {error}"
            )))
        }
        WsError::Url(err) => ApiError::Transport(TransportError::Build(format!(
            "invalid websocket configuration: {err}"
        ))),
        // Lost dispatch authority before any byte was sent. Match the HTTP and
        // WebSocket send paths: a request-build failure, not a transport fault
        // that would demote WebSockets for the session.
        WsError::Io(err)
            if err
                .get_ref()
                .is_some_and(
                    <dyn std::error::Error + Send + Sync>::is::<codex_websocket_client::DispatchRejected>,
                ) =>
        {
            ApiError::Transport(TransportError::Build(err.to_string()))
        }
        WsError::Io(err) if codex_http_client::is_permanent_connection_error(&err) => {
            ApiError::Transport(TransportError::Build(format!(
                "permanent websocket configuration failure: {err}"
            )))
        }
        // This adapter is only called by connector.connect, before a usable
        // socket or response.create exists. Established reads and ambiguous
        // writes have separate adapters and retain their replay budget.
        WsError::Io(err) => ApiError::WebsocketConnect(err.to_string()),
        other => ApiError::WebsocketConnect(other.to_string()),
    }
}

#[derive(Debug, Deserialize)]
struct WrappedWebsocketError {
    code: Option<String>,
    message: Option<String>,
    headers: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct WrappedWebsocketErrorEvent {
    #[serde(alias = "status_code")]
    status: Option<u16>,
    #[serde(default)]
    error: Option<WrappedWebsocketError>,
    #[serde(default)]
    headers: Option<JsonMap<String, Value>>,
}

fn map_wrapped_websocket_error_event(
    envelope: &Value,
    original_payload: &str,
    interpreter: &ResponsesEventInterpreter,
) -> Option<ApiError> {
    // A late error can be the first frame dequeued after a new send. Honor
    // explicit response identities before granting any replay classification.
    let mut ids = [
        envelope.get("response_id"),
        envelope.get("response").and_then(|response| response.get("id")),
        envelope.get("error").and_then(|error| error.get("response_id")),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str);
    if let Some(id) = ids.next()
        && (!interpreter.admits_error_response_id(id) || ids.any(|other| id != other))
    {
        return Some(ApiError::invalid_response(
            "websocket error belongs to a different response",
        ));
    }
    let WrappedWebsocketErrorEvent { status, error, headers } =
        WrappedWebsocketErrorEvent::deserialize(envelope).ok()?;
    // Nested error headers describe this rejection, not the surrounding frame.
    // Keep top-level headers as a compatibility fallback.
    let mut headers = headers.as_ref().map(json_headers_to_http_headers);
    let mut retry_after = headers
        .as_ref()
        .and_then(codex_http_client::RetryAfter::from_headers);
    if let Some(nested) = error.as_ref()
        .and_then(|error| error.headers.as_ref())
        .and_then(Value::as_object)
    {
        let nested = json_headers_to_http_headers(nested);
        retry_after = codex_http_client::RetryAfter::from_headers(&nested).or(retry_after);
        headers.get_or_insert_with(HeaderMap::new)
            .extend(nested);
    }

    if let Some(error) = error.as_ref()
        && let Some(code) = error.code.as_deref()
        && let Some(fallback_message) = match code {
            WEBSOCKET_CONNECTION_LIMIT_REACHED_CODE => {
                Some(WEBSOCKET_CONNECTION_LIMIT_REACHED_MESSAGE)
            }
            PREVIOUS_RESPONSE_NOT_FOUND_CODE => Some(PREVIOUS_RESPONSE_NOT_FOUND_MESSAGE),
            _ => None,
        }
    {
        return Some(ApiError::WebsocketRejected {
            reason: if code == PREVIOUS_RESPONSE_NOT_FOUND_CODE {
                codex_protocol::error::WebsocketRecoveryReason::PreviousResponseNotFound
            } else {
                codex_protocol::error::WebsocketRecoveryReason::ConnectionLimitReached
            },
            message: error
                .message
                .clone()
                .unwrap_or_else(|| fallback_message.to_string()),
            delay: retry_after,
        });
    }

    let status = StatusCode::from_u16(status?).ok()?;
    if status.is_success() {
        return None;
    }

    Some(ApiError::Transport(TransportError::Http {
        status,
        url: None,
        headers,
        body: Some(original_payload.to_owned()),
        retry_after,
    }))
}

async fn run_websocket_response_stream(
    ws_stream: &mut WsStream,
    tx_event: ResponseEventSender<ApiError>,
    idle_timeout: Duration,
    telemetry: Option<Arc<dyn WebsocketTelemetry>>,
    metadata: ResponsesStreamMetadata,
    turn_state: Option<Arc<OnceLock<String>>>,
) -> Result<(), ApiError> {
    let history = std::mem::take(&mut ws_stream.response_history);
    let mut interpreter =
        ResponsesEventInterpreter::new(&metadata, turn_state).with_connection_history(history);
    let mut progress_deadline = tokio::time::Instant::now() + idle_timeout;
    let mut received_text = false;
    let mut response_accepted = false;
    let mut silence = SilenceMonitor::new(ws_stream.link.clone(), idle_timeout);
    let report_silence = |evidence| {
        if let (Some(telemetry), Some(evidence)) = (telemetry.as_ref(), evidence) {
            telemetry.on_response_silence(evidence);
        }
    };
    loop {
        if tokio::time::Instant::now() >= progress_deadline {
            report_silence(Some(silence.timed_out()));
            return Err(ApiError::Stream(
                "model progress timeout waiting for websocket".into(),
            ));
        }
        let poll_start = Instant::now();
        let response = loop {
            let wake_at = silence.arm(progress_deadline.min(silence.next_probe_at()));
            // Waking to probe only drops a wait. The read holds no message across an await.
            let polled = tokio::select! {
                biased;
                _ = tx_event.closed() => {
                    report_silence(silence.response_ended(/*end*/ None));
                    return Err(ApiError::Stream(
                        "response event consumer dropped".to_string(),
                    ));
                }
                polled = tokio::time::timeout_at(wake_at, ws_stream.next()) => polled,
            };
            if let Ok(message) = polled {
                break Ok(message);
            }
            silence.timer_fired();
            if Instant::now() < progress_deadline {
                silence.arm(progress_deadline);
                let observation = ws_stream.request_link_observation();
                // Keep consuming frames and honoring cancellation and the original
                // watchdog while the socket task services the optional diagnostic.
                tokio::select! {
                    biased;
                    _ = tx_event.closed() => {
                        report_silence(silence.response_ended(/*end*/ None));
                        return Err(ApiError::Stream("response event consumer dropped".into()));
                    }
                    response = tokio::time::timeout_at(progress_deadline, ws_stream.next()) => {
                        if let Ok(message) = response {
                            break Ok(message);
                        }
                        silence.timer_fired();
                    }
                    _ = tokio::time::timeout(WEBSOCKET_OBSERVE_TIMEOUT, observation) => {
                        report_silence(silence.probe_due());
                        ws_stream.request_ping();
                        continue;
                    }
                };
            }
            report_silence(Some(silence.timed_out()));
            break Err(ApiError::Stream(format!(
                "idle timeout waiting for websocket after {}ms",
                idle_timeout.as_millis()
            )));
        };
        let dequeued_at = Instant::now();
        let mut raw_ingress_residence = None;
        let mut received_at = None;
        let response = response.map(|result| {
            result.map(|result| {
                result.map(|staged| {
                    raw_ingress_residence = Some(dequeued_at.duration_since(staged.received_at));
                    received_at = Some(staged.received_at);
                    staged.message
                })
            })
        });
        // Before the poll telemetry: a `tracing::enabled!` check there can make a filtered
        // subscriber drop the next event on this thread.
        match (&response, received_at) {
            (Ok(Some(Ok(Message::Text(_) | Message::Binary(_)))), Some(received_at)) => {
                report_silence(silence.frame_received(received_at));
            }
            (Ok(Some(Ok(Message::Close(_)))), _) => {
                report_silence(silence.response_ended(Some(ConnectionEnd::Closed)));
            }
            (Ok(Some(Err(error))), _) => {
                report_silence(silence.response_ended(ConnectionEnd::from_error(error)));
            }
            (Ok(None), _) => report_silence(silence.response_ended(/*end*/ None)),
            // A timeout has already been reported.
            (Ok(Some(Ok(_))) | Err(_), _) => {}
        }
        if let Some(t) = telemetry.as_ref() {
            t.on_ws_event_with_ingress(
                &response,
                dequeued_at.duration_since(poll_start),
                raw_ingress_residence,
            );
        }
        let message = match response {
            Ok(Some(Ok(msg))) => msg,
            Ok(Some(Err(err))) => return Err(websocket_read_error(err)),
            Ok(None) => {
                return Err(ApiError::Stream(
                    "stream closed before response.completed".into(),
                ));
            }
            Err(err) => {
                return Err(err);
            }
        };

        match message {
            Message::Text(text) => {
                received_text = true;
                let observe = telemetry.as_ref().map(|t| {
                    move |observation, created_with_response_id| {
                        if created_with_response_id {
                            t.on_response_created();
                        }
                        t.on_provider_observation(observation);
                    }
                });
                let events = match interpreter.process_payload_with_error_mapper(
                    &text,
                    |envelope, interpreter| map_wrapped_websocket_error_event(envelope, &text, interpreter),
                    observe,
                ) {
                    Ok(events) => events,
                    Err(ResponsesEventError::Parse(error)) => {
                        debug!(
                            payload_bytes = text.len(),
                            category = ?error.classify(),
                            line = error.line(),
                            column = error.column(),
                            "failed to parse websocket event"
                        );
                        return Err(ApiError::invalid_response(
                            crate::responses_stream::decode_diagnostic(
                                &format!(
                                    "failed to parse websocket event ({} payload bytes)",
                                    text.len()
                                ),
                                &error,
                            ),
                        ));
                    }
                    Err(ResponsesEventError::Api(ApiError::WebsocketRejected { reason, .. }))
                        if response_accepted =>
                    {
                        // A late or inconsistent rejection cannot prove the
                        // generation was never accepted; don't grant a free replay.
                        return Err(ApiError::invalid_response(format!(
                            "websocket rejected an already accepted response: {reason:?}"
                        )));
                    }
                    Err(ResponsesEventError::Api(error)) => return Err(error),
                };
                let mut completed = false;
                for event in events {
                    if let Some(telemetry) = telemetry.as_ref() {
                        telemetry.on_response_event();
                    }
                    let advances = event.advances_model_response();
                    response_accepted |= advances || matches!(event, ResponseEvent::Created);
                    let is_completed = matches!(event, ResponseEvent::Completed { .. });
                    let delivery_start = Instant::now();
                    tx_event.send(Ok(event)).await?;
                    if advances {
                        progress_deadline = tokio::time::Instant::now() + idle_timeout;
                    } else {
                        progress_deadline += delivery_start.elapsed();
                    }
                    completed |= is_completed;
                }
                if interpreter.take_model_progress() {
                    progress_deadline = tokio::time::Instant::now() + idle_timeout;
                }
                if completed {
                    ws_stream.response_history = interpreter.into_connection_history();
                    return Ok(());
                }
                silence.retain_frame(text);
            }
            Message::Binary(_) => {
                return Err(ApiError::invalid_response(
                    "unexpected binary websocket event",
                ));
            }
            Message::Close(frame) => {
                let mut message =
                    "websocket closed by server before response.completed".to_string();
                let code = frame.as_ref().map(|frame| u16::from(frame.code));
                if let Some(frame) = frame {
                    message.push_str(&format!(
                        " (code {}, reason: {:?})",
                        frame.code,
                        frame.reason.as_str()
                    ));
                }
                if code == Some(1009) && !received_text {
                    return Err(ApiError::WebsocketRejected {
                        reason: codex_protocol::error::WebsocketRecoveryReason::MessageTooLarge,
                        message,
                        delay: None,
                    });
                }
                return Err(ApiError::WebsocketClosed { code, message });
            }
            Message::Frame(_) => {}
            Message::Ping(_) | Message::Pong(_) => {}
        }
    }
}

/// The pump or tungstenite proved rejection before writing this request.
fn websocket_closed_before_dispatch() -> ApiError {
    ApiError::WebsocketRejected {
        reason: codex_protocol::error::WebsocketRecoveryReason::ConnectionClosedBeforeDispatch,
        message: "websocket closed before the request could be written".into(),
        delay: None,
    }
}

fn websocket_read_error(err: WsError) -> ApiError {
    let message = match err {
        WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => {
            "websocket closed before response.completed".to_string()
        }
        WsError::Protocol(_) => return ApiError::invalid_response("invalid websocket protocol frame"),
        WsError::Capacity(_) => return ApiError::invalid_response("websocket frame exceeds capacity"),
        WsError::Utf8(_) => return ApiError::invalid_response("invalid websocket UTF-8 message"),
        err => err.to_string(),
    };
    ApiError::Stream(message)
}

async fn send_websocket_request(
    ws_stream: &WsStream,
    request_text: Utf8Bytes,
    idle_timeout: Duration,
    telemetry: Option<&Arc<dyn WebsocketTelemetry>>,
    connection_reused: bool,
    transport_attempt: Option<&(dyn Fn() + Send + Sync)>,
) -> Result<(), ApiError> {
    let request_start = Instant::now();
    if let Some(observer) = transport_attempt {
        observer();
    }
    let result = ws_stream
        .send(Message::Text(request_text), idle_timeout)
        .await;

    if let Some(t) = telemetry.as_ref() {
        t.on_ws_request(
            request_start.elapsed(),
            result.as_ref().err(),
            connection_reused,
        );
    }

    result?;

    Ok(())
}

fn serialize_websocket_request(request: &ResponsesWsRequest) -> Result<Utf8Bytes, ApiError> {
    serde_json::to_string(request)
        .map(Utf8Bytes::from)
        .map_err(|err| ApiError::Stream(format!("failed to encode websocket request: {err}")))
}
