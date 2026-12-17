use super::CHANNEL_CAPACITY;
use super::ConnectionOrigin;
use super::ControlReserveSender;
use super::TransportEvent;
use super::auth::WebsocketAuthPolicy;
use super::auth::authorize_upgrade;
use super::auth::is_unauthenticated_non_loopback_listener;
use super::forward_prepared_rpc;
use super::prepare_incoming_rpc;
use super::next_connection_id;
use super::serialize_outgoing_message;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::QueuedOutgoingMessage;
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::extract::State;
use axum::extract::connect_info::Connected;
use axum::extract::ws::Message as AxumWebSocketMessage;
use axum::extract::ws::WebSocketUpgrade;
use axum::http::HeaderMap;
use axum::http::Request;
use axum::http::StatusCode;
use axum::http::header::ORIGIN;
use axum::middleware;
use axum::middleware::Next;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::any;
use axum::routing::get;
use axum::serve::IncomingStream;
use axum::serve::Listener;
use futures::SinkExt;
use futures::StreamExt;
use owo_colors::OwoColorize;
use owo_colors::Stream;
use owo_colors::Style;
use std::future::Future;
use std::io::IoSlice;
use std::io::Result as IoResult;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio::time::Sleep;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as TungsteniteWebSocketMessage;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tokio_util::task::TaskTracker;
use tracing::error;
use tracing::info;
use tracing::warn;

/// WebSocket clients can briefly lag behind normal turn output bursts while the
/// writer task is healthy, so give them more headroom than internal channels.
// Eight internal-channel bursts; saturation disconnects only the slow client.
const WEBSOCKET_OUTBOUND_CHANNEL_CAPACITY: usize = 8 * CHANNEL_CAPACITY;
const WEBSOCKET_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
// Bound each sink operation; idle sockets without writes are unaffected.
const WEBSOCKET_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const WEBSOCKET_HTTP_HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_WEBSOCKET_CONNECTIONS: usize = 128;
// Allow probes and HTTP overload replies even when every upgrade slot is in use.
const MAX_WEBSOCKET_TCP_CONNECTIONS: usize = MAX_WEBSOCKET_CONNECTIONS + 8;
const MAX_WEBSOCKET_BATCH_MESSAGES: usize = 64;
const WEBSOCKET_BATCH_TARGET_BYTES: usize = 64 * 1024;
const _: () = assert!(WEBSOCKET_OUTBOUND_CHANNEL_CAPACITY > CHANNEL_CAPACITY);

fn colorize(text: &str, style: Style) -> String {
    text.if_supports_color(Stream::Stderr, |value| value.style(style))
        .to_string()
}

#[allow(clippy::print_stderr)]
fn print_websocket_startup_banner(addr: SocketAddr) {
    let title = colorize("codex app-server (WebSockets)", Style::new().bold().cyan());
    let listening_label = colorize("listening on:", Style::new().dimmed());
    let listen_url = colorize(&format!("ws://{addr}"), Style::new().green());
    let ready_label = colorize("readyz:", Style::new().dimmed());
    let ready_url = colorize(&format!("http://{addr}/readyz"), Style::new().green());
    let health_label = colorize("healthz:", Style::new().dimmed());
    let health_url = colorize(&format!("http://{addr}/healthz"), Style::new().green());
    let note_label = colorize("note:", Style::new().dimmed());
    eprintln!("{title}");
    eprintln!("  {listening_label} {listen_url}");
    eprintln!("  {ready_label} {ready_url}");
    eprintln!("  {health_label} {health_url}");
    if addr.ip().is_loopback() {
        eprintln!(
            "  {note_label} binds localhost only (use SSH port-forwarding for remote access)"
        );
    } else {
        eprintln!("  {note_label} websocket auth is required for non-localhost listeners");
    }
}

struct AdmittedTcpListener {
    listener: TcpListener,
    sockets: Arc<Semaphore>,
}

impl Listener for AdmittedTcpListener {
    type Io = AdmittedTcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        // Saturation leaves new connections in the kernel backlog, not in
        // unbounded HTTP tasks. Axum can still cancel this wait on shutdown.
        let permit = Arc::clone(&self.sockets)
            .acquire_owned()
            .await
            .unwrap_or_else(|_| unreachable!("TCP admission semaphore is never closed"));
        let (stream, addr) = Listener::accept(&mut self.listener).await;
        (
            AdmittedTcpStream {
                stream,
                _permit: permit,
                http: Arc::new(HttpHeaderActivity::default()),
                header_deadline: Some(Box::pin(tokio::time::sleep(WEBSOCKET_HTTP_HEADER_TIMEOUT))),
            },
            addr,
        )
    }

    fn local_addr(&self) -> IoResult<Self::Addr> {
        self.listener.local_addr()
    }
}

#[derive(Default)]
struct HttpHeaderActivity {
    complete_request: AtomicBool,
    upgraded: AtomicBool,
}

struct AdmittedTcpStream {
    stream: TcpStream,
    // Hyper transfers this IO to the upgraded WebSocket, keeping the permit
    // alive until the socket actually closes, including on failed upgrades.
    _permit: OwnedSemaphorePermit,
    http: Arc<HttpHeaderActivity>,
    header_deadline: Option<Pin<Box<Sleep>>>,
}

impl AsyncRead for AdmittedTcpStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<IoResult<()>> {
        let io = self.get_mut();
        if let Some(deadline) = &mut io.header_deadline {
            if io.http.upgraded.load(Ordering::Relaxed) {
                io.header_deadline = None;
            } else {
                // Rearm only after Hyper parsed a complete HTTP request. A
                // partial header cannot extend the deadline by trickling bytes.
                if io.http.complete_request.swap(false, Ordering::Relaxed) {
                    deadline
                        .as_mut()
                        .reset(Instant::now() + WEBSOCKET_HTTP_HEADER_TIMEOUT);
                }
                if deadline.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "websocket HTTP header deadline exceeded",
                    )));
                }
            }
        }
        Pin::new(&mut io.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for AdmittedTcpStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<IoResult<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<IoResult<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<IoResult<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<IoResult<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

#[derive(Clone)]
struct WebSocketPeer {
    addr: SocketAddr,
    http: Arc<HttpHeaderActivity>,
}

impl Connected<IncomingStream<'_, AdmittedTcpListener>> for WebSocketPeer {
    fn connect_info(stream: IncomingStream<'_, AdmittedTcpListener>) -> Self {
        Self {
            addr: *stream.remote_addr(),
            http: Arc::clone(&stream.io().http),
        }
    }
}

async fn note_complete_http_request(
    ConnectInfo(peer): ConnectInfo<WebSocketPeer>,
    request: Request<Body>,
    next: Next,
) -> Response {
    peer.http.complete_request.store(true, Ordering::Relaxed);
    next.run(request).await
}

#[derive(Clone)]
struct WebSocketListenerState {
    transport_event_tx: ControlReserveSender<TransportEvent>,
    auth_policy: Arc<WebsocketAuthPolicy>,
    shutdown_token: CancellationToken,
    connection_tasks: TaskTracker,
    connections: Arc<tokio::sync::Semaphore>,
}

async fn readiness_handler(State(state): State<WebSocketListenerState>) -> StatusCode {
    if state.transport_event_tx.is_closed() || state.shutdown_token.is_cancelled() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    }
}

async fn health_check_handler() -> StatusCode {
    StatusCode::OK
}

async fn reject_requests_with_origin_header(
    request: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    if request.headers().contains_key(ORIGIN) {
        warn!(
            method = %request.method(),
            "rejecting websocket listener request with Origin header"
        );
        Err(StatusCode::FORBIDDEN)
    } else {
        Ok(next.run(request).await)
    }
}

async fn websocket_upgrade_handler(
    websocket: WebSocketUpgrade,
    ConnectInfo(peer): ConnectInfo<WebSocketPeer>,
    State(state): State<WebSocketListenerState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let peer_addr = peer.addr;
    if let Err(err) = authorize_upgrade(&headers, state.auth_policy.as_ref()) {
        warn!(
            %peer_addr,
            message = err.message(),
            "rejecting websocket client during upgrade"
        );
        return (err.status_code(), err.message()).into_response();
    }
    let Ok(connection_permit) = state.connections.clone().try_acquire_owned() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [("retry-after", "1")],
            "websocket connection limit reached",
        )
            .into_response();
    };
    info!(%peer_addr, "websocket client connected");
    // Track from admission, including upgrades that have not started their callback yet.
    let connection_guard = state.connection_tasks.token();
    websocket
        .on_upgrade(move |stream| async move {
            peer.http.upgraded.store(true, Ordering::Relaxed);
            let _connection_permit = connection_permit;
            let _connection_guard = connection_guard;
            let (websocket_writer, websocket_reader) = stream.split();
            run_websocket_connection(
                websocket_writer,
                websocket_reader,
                state.transport_event_tx,
                state.shutdown_token,
            )
            .await;
        })
        .into_response()
}

pub async fn start_websocket_acceptor(
    bind_address: SocketAddr,
    transport_event_tx: ControlReserveSender<TransportEvent>,
    shutdown_token: CancellationToken,
    auth_policy: WebsocketAuthPolicy,
) -> IoResult<JoinHandle<()>> {
    validate_websocket_listener(bind_address, &auth_policy)?;
    let listener = TcpListener::bind(bind_address).await?;
    start_websocket_acceptor_with_listener(
        listener,
        transport_event_tx,
        shutdown_token,
        auth_policy,
    )
}

/// Start the production acceptor and report the address of its owned listener.
/// Callers passing port zero can connect without a separate reservation bind.
pub async fn start_websocket_acceptor_with_local_addr(
    bind_address: SocketAddr,
    transport_event_tx: ControlReserveSender<TransportEvent>,
    shutdown_token: CancellationToken,
    auth_policy: WebsocketAuthPolicy,
) -> IoResult<(SocketAddr, JoinHandle<()>)> {
    validate_websocket_listener(bind_address, &auth_policy)?;
    let listener = TcpListener::bind(bind_address).await?;
    let local_addr = listener.local_addr()?;
    let handle = start_websocket_acceptor_with_listener(
        listener,
        transport_event_tx,
        shutdown_token,
        auth_policy,
    )?;
    Ok((local_addr, handle))
}

fn start_websocket_acceptor_with_listener(
    listener: TcpListener,
    transport_event_tx: ControlReserveSender<TransportEvent>,
    shutdown_token: CancellationToken,
    auth_policy: WebsocketAuthPolicy,
) -> IoResult<JoinHandle<()>> {
    let local_addr = listener.local_addr()?;
    print_websocket_startup_banner(local_addr);
    info!("app-server websocket listening on ws://{local_addr}");

    let connection_tasks = TaskTracker::new();
    let router = Router::new()
        .route("/readyz", get(readiness_handler))
        .route("/healthz", get(health_check_handler))
        .fallback(any(websocket_upgrade_handler))
        .layer(middleware::from_fn(reject_requests_with_origin_header))
        .layer(middleware::from_fn(note_complete_http_request))
        .with_state(WebSocketListenerState {
            transport_event_tx,
            auth_policy: Arc::new(auth_policy),
            shutdown_token: shutdown_token.clone(),
            connection_tasks: connection_tasks.clone(),
            connections: Arc::new(Semaphore::new(MAX_WEBSOCKET_CONNECTIONS)),
        });
    let listener_shutdown = shutdown_token.clone();
    let server = axum::serve(
        AdmittedTcpListener {
            listener,
            sockets: Arc::new(Semaphore::new(MAX_WEBSOCKET_TCP_CONNECTIONS)),
        },
        router.into_make_service_with_connect_info::<WebSocketPeer>(),
    )
    .with_graceful_shutdown(async move {
        listener_shutdown.cancelled().await;
    });
    Ok(tokio::spawn(async move {
        if let Err(err) = server.await {
            error!("websocket acceptor failed: {err}");
        }
        shutdown_token.cancel();
        connection_tasks.close();
        connection_tasks.wait().await;
        info!("websocket acceptor shutting down");
    }))
}

pub fn validate_websocket_listener(
    bind_address: SocketAddr,
    auth_policy: &WebsocketAuthPolicy,
) -> IoResult<()> {
    if is_unauthenticated_non_loopback_listener(bind_address, auth_policy) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "refusing to start non-loopback websocket listener {bind_address} without auth; configure `--ws-auth capability-token` or `--ws-auth signed-bearer-token`"
            ),
        ));
    }
    Ok(())
}

pub(crate) async fn run_websocket_connection<M, SinkError, StreamError>(
    websocket_writer: impl futures::sink::Sink<M, Error = SinkError> + Send + 'static,
    websocket_reader: impl futures::stream::Stream<Item = Result<M, StreamError>> + Send + 'static,
    transport_event_tx: ControlReserveSender<TransportEvent>,
    shutdown_token: CancellationToken,
) where
    M: AppServerWebSocketMessage + Send + 'static,
    SinkError: Send + 'static,
    StreamError: std::fmt::Display + Send + 'static,
{
    let connection_id = next_connection_id();
    let (writer_tx, writer_rx) =
        mpsc::channel::<QueuedOutgoingMessage>(WEBSOCKET_OUTBOUND_CHANNEL_CAPACITY);
    let writer_tx_for_reader = writer_tx.clone();
    let disconnect_token = shutdown_token.child_token();
    let registered = tokio::select! {
        biased;
        _ = disconnect_token.cancelled() => return,
        _ = tokio::time::sleep(Duration::from_secs(30)) => return,
        result = transport_event_tx
        .send_unreserved(TransportEvent::ConnectionOpened {
            connection_id,
            origin: ConnectionOrigin::WebSocket,
            writer: writer_tx,
            disconnect_sender: Some(disconnect_token.clone()),
        })
        => result,
    };
    if registered.is_err() {
        return;
    }

    // One ping signal is enough to flush tungstenite's pending automatic pong.
    // A close reply is separate and never waits behind that signal.
    let (ping_flush_tx, ping_flush_rx) = mpsc::channel(1);
    let (close_tx, close_rx) = oneshot::channel();
    let mut outbound_task = AbortOnDropHandle::new(tokio::spawn(run_websocket_outbound_loop(
        websocket_writer,
        writer_rx,
        ping_flush_rx,
        close_rx,
        connection_id,
        disconnect_token.clone(),
    )));
    let mut inbound_task = AbortOnDropHandle::new(tokio::spawn(run_websocket_inbound_loop(
        websocket_reader,
        transport_event_tx.clone(),
        writer_tx_for_reader,
        ping_flush_tx,
        close_tx,
        connection_id,
        disconnect_token.clone(),
    )));

    tokio::select! {
        _ = disconnect_token.cancelled() => {
            outbound_task.abort();
            inbound_task.abort();
            let _ = outbound_task.await;
            let _ = inbound_task.await;
        }
        _ = &mut outbound_task => {
            disconnect_token.cancel();
            inbound_task.abort();
            let _ = inbound_task.await;
        }
        result = &mut inbound_task => {
            // Tungstenite queues the peer's close reply while reading. Let the writer
            // flush it, but never let a stalled peer delay cancellation or shutdown.
            let outbound_finished = if matches!(result, Ok(true)) {
                tokio::select! {
                    _ = disconnect_token.cancelled() => false,
                    result = timeout(WEBSOCKET_CLOSE_TIMEOUT, &mut outbound_task) => result.is_ok(),
                }
            } else {
                false
            };
            disconnect_token.cancel();
            if !outbound_finished {
                outbound_task.abort();
                let _ = outbound_task.await;
            }
        }
    }

    // Normal disconnects must reach the processor for per-connection cleanup.
    // During listener shutdown it may no longer drain ingress: retain an
    // immediately publishable close, but never hold shutdown behind a full queue.
    if let Err(mpsc::error::TrySendError::Full(event)) =
        transport_event_tx.try_send_unreserved(TransportEvent::ConnectionClosed { connection_id })
    {
        tokio::select! {
            biased;
            _ = shutdown_token.cancelled() => {}
            _ = transport_event_tx.send_unreserved(event) => {}
        }
    }
}

pub(crate) enum IncomingWebSocketMessage<'a> {
    Text(&'a str),
    Binary,
    Ping,
    Pong,
    Close,
}

/// Converts concrete WebSocket message types into the small message surface the
/// app-server transport needs, and constructs the only outbound frames it
/// sends directly.
pub(crate) trait AppServerWebSocketMessage: Sized {
    fn text(text: String) -> Self;
    fn incoming(&self) -> Option<IncomingWebSocketMessage<'_>>;
}

impl AppServerWebSocketMessage for AxumWebSocketMessage {
    fn text(text: String) -> Self {
        Self::Text(text.into())
    }

    fn incoming(&self) -> Option<IncomingWebSocketMessage<'_>> {
        Some(match self {
            Self::Text(text) => IncomingWebSocketMessage::Text(text.as_str()),
            Self::Binary(_) => IncomingWebSocketMessage::Binary,
            Self::Ping(_) => IncomingWebSocketMessage::Ping,
            Self::Pong(_) => IncomingWebSocketMessage::Pong,
            Self::Close(_) => IncomingWebSocketMessage::Close,
        })
    }
}

impl AppServerWebSocketMessage for TungsteniteWebSocketMessage {
    fn text(text: String) -> Self {
        Self::Text(text.into())
    }

    fn incoming(&self) -> Option<IncomingWebSocketMessage<'_>> {
        Some(match self {
            Self::Text(text) => IncomingWebSocketMessage::Text(text.as_str()),
            Self::Binary(_) => IncomingWebSocketMessage::Binary,
            Self::Ping(_) => IncomingWebSocketMessage::Ping,
            Self::Pong(_) => IncomingWebSocketMessage::Pong,
            Self::Close(_) => IncomingWebSocketMessage::Close,
            Self::Frame(_) => return None,
        })
    }
}

async fn websocket_write_succeeded<E>(
    write: impl Future<Output = Result<(), E>>,
    connection_id: ConnectionId,
    operation: &'static str,
) -> bool {
    match timeout(WEBSOCKET_WRITE_TIMEOUT, write).await {
        Ok(result) => result.is_ok(),
        Err(_) => {
            // A partial or buffered write may already have reached the peer.
            // Retire this writer without acknowledging or retrying the frame.
            warn!(
                ?connection_id,
                operation, "websocket write deadline expired"
            );
            false
        }
    }
}

async fn run_websocket_outbound_loop<M, SinkError>(
    websocket_writer: impl futures::sink::Sink<M, Error = SinkError> + Send + 'static,
    mut writer_rx: mpsc::Receiver<QueuedOutgoingMessage>,
    mut ping_flush_rx: mpsc::Receiver<()>,
    mut close_rx: oneshot::Receiver<()>,
    connection_id: ConnectionId,
    disconnect_token: CancellationToken,
) where
    M: AppServerWebSocketMessage + Send + 'static,
    SinkError: Send + 'static,
{
    tokio::pin!(websocket_writer);
    'writer: loop {
        let queued_message = tokio::select! {
            biased;
            _ = disconnect_token.cancelled() => break,
            close = &mut close_rx => {
                if close.is_ok() {
                    let _ = timeout(WEBSOCKET_CLOSE_TIMEOUT, websocket_writer.flush()).await;
                }
                break;
            }
            ping = ping_flush_rx.recv() => {
                if ping.is_none()
                    || !websocket_write_succeeded(websocket_writer.flush(), connection_id, "pong flush").await
                {
                    break;
                }
                if disconnect_token.is_cancelled() || !close_rx.is_empty() {
                    continue;
                }
                // Give ready application output a turn before another ping.
                // This is a fixed burst bound, not probabilistic select fairness.
                match writer_rx.try_recv() {
                    Ok(queued_message) => Some(queued_message),
                    Err(mpsc::error::TryRecvError::Empty) => continue,
                    Err(mpsc::error::TryRecvError::Disconnected) => break,
                }
            }
            queued_message = writer_rx.recv() => queued_message,
        };
        let Some(mut queued_message) = queued_message else {
            break;
        };
        let mut batch_bytes = 0;
        let mut write_complete_tx = None;
        let mut delivery_credits = Vec::new();
        for index in 0..MAX_WEBSOCKET_BATCH_MESSAGES {
            let flush_boundary = !queued_message.message.can_batch();
            let encoded = queued_message.encoded_json.take();
            let json = match encoded {
                Some(mut encoded) => {
                    delivery_credits.extend(encoded.delivery_credit.take());
                    if encoded.streamed_len.is_some() {
                        serialize_outgoing_message(queued_message.message)
                    } else {
                        String::from_utf8(encoded.bytes).ok()
                    }
                }
                None => serialize_outgoing_message(queued_message.message),
            };
            if let Some(json) = json {
                batch_bytes += json.len();
                if !websocket_write_succeeded(
                    websocket_writer.feed(M::text(json)),
                    connection_id,
                    "application feed",
                )
                .await
                {
                    break 'writer;
                }
                write_complete_tx = queued_message.write_complete_tx;
            }
            if disconnect_token.is_cancelled() {
                break 'writer;
            }
            // Coalesce only already queued deltas, without a timer. Lifecycle,
            // readiness and error events flush before any later output.
            if flush_boundary
                || write_complete_tx.is_some()
                || batch_bytes >= WEBSOCKET_BATCH_TARGET_BYTES
                || index + 1 == MAX_WEBSOCKET_BATCH_MESSAGES
                || !ping_flush_rx.is_empty()
                || !close_rx.is_empty()
            {
                break;
            }
            match writer_rx.try_recv() {
                Ok(next) => queued_message = next,
                Err(_) => break,
            }
        }
        if batch_bytes == 0 {
            continue;
        }
        if !websocket_write_succeeded(websocket_writer.flush(), connection_id, "application flush")
            .await
        {
            break;
        }
        if let Some(write_complete_tx) = write_complete_tx {
            let _ = write_complete_tx.send(std::time::Instant::now());
        }
    }
}

const WEBSOCKET_INLINE_JSON_BYTES: usize = 64 * 1024;
static WEBSOCKET_JSON_JOBS: Semaphore = Semaphore::const_new(4);
static WEBSOCKET_JSON_BYTES: Semaphore = Semaphore::const_new(super::INGRESS_BYTE_BUDGET);

async fn forward_websocket_rpc<M: AppServerWebSocketMessage + Send + 'static>(
    message: M,
    transport_event_tx: &ControlReserveSender<TransportEvent>,
    writer: &mpsc::Sender<QueuedOutgoingMessage>,
    connection_id: ConnectionId,
    disconnect_token: &CancellationToken,
) -> bool {
    let Some(IncomingWebSocketMessage::Text(text)) = message.incoming() else {
        return false;
    };
    if text.len() <= WEBSOCKET_INLINE_JSON_BYTES {
        return forward_prepared_rpc(transport_event_tx, writer, connection_id, prepare_incoming_rpc(text));
    }
    let Ok(input_bytes) = u32::try_from(text.len()) else {
        return false;
    };
    // Do not wait for space while retaining an unadmitted frame. Input and
    // worker credit stay with the offloaded job even if the client disconnects.
    let Ok(input_credit) = WEBSOCKET_JSON_BYTES.try_acquire_many(input_bytes) else {
        warn!(?connection_id, "closing websocket over the shared JSON decode budget");
        return false;
    };
    let job_credit = tokio::select! {
        biased;
        () = disconnect_token.cancelled() => return false,
        credit = WEBSOCKET_JSON_JOBS.acquire() => match credit {
            Ok(credit) => credit,
            Err(_) => return false,
        },
    };
    let work = AbortOnDropHandle::new(tokio::task::spawn_blocking(move || {
        let _job_credit = job_credit;
        let Some(IncomingWebSocketMessage::Text(text)) = message.incoming() else {
            unreachable!("only text frames are admitted for JSON preparation");
        };
        (prepare_incoming_rpc(text), input_credit)
    }));
    let (prepared, _input_credit) = tokio::select! {
        biased;
        () = disconnect_token.cancelled() => return false,
        result = work => match result {
            Ok(prepared) => prepared,
            Err(_) => return false,
        },
    };
    forward_prepared_rpc(transport_event_tx, writer, connection_id, prepared)
}

async fn run_websocket_inbound_loop<M, StreamError>(
    websocket_reader: impl futures::stream::Stream<Item = Result<M, StreamError>> + Send + 'static,
    transport_event_tx: ControlReserveSender<TransportEvent>,
    writer_tx_for_reader: mpsc::Sender<QueuedOutgoingMessage>,
    ping_flush_tx: mpsc::Sender<()>,
    close_tx: oneshot::Sender<()>,
    connection_id: ConnectionId,
    disconnect_token: CancellationToken,
) -> bool
where
    M: AppServerWebSocketMessage + Send + 'static,
    StreamError: std::fmt::Display + Send + 'static,
{
    tokio::pin!(websocket_reader);
    loop {
        tokio::select! {
            _ = disconnect_token.cancelled() => {
                break;
            }
            incoming_message = websocket_reader.next() => {
                match incoming_message {
                    Some(Ok(message)) => match message.incoming() {
                        Some(IncomingWebSocketMessage::Text(_)) => {
                            if !forward_websocket_rpc(
                                message,
                                &transport_event_tx,
                                &writer_tx_for_reader,
                                connection_id,
                                &disconnect_token,
                            ).await {
                                break;
                            }
                        }
                        Some(IncomingWebSocketMessage::Ping) => {
                            // Both transports queue an automatic pong while reading.
                            match ping_flush_tx.try_send(()) {
                                Ok(()) | Err(mpsc::error::TrySendError::Full(())) => {}
                                Err(mpsc::error::TrySendError::Closed(())) => break,
                            }
                        }
                        Some(IncomingWebSocketMessage::Pong) => {}
                        Some(IncomingWebSocketMessage::Close) => {
                            return !disconnect_token.is_cancelled() && close_tx.send(()).is_ok();
                        }
                        Some(IncomingWebSocketMessage::Binary) => {
                            warn!("dropping unsupported binary websocket message");
                        }
                        None => {}
                    },
                    None => break,
                    Some(Err(err)) => {
                        warn!("websocket receive error: {err}");
                        break;
                    }
                }
            }
        }
    }
    false
}

