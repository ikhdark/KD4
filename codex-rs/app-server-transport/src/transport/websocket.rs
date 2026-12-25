//! The TCP WebSocket listener: banner, health routes, upgrade admission, listener validation.

mod admission;
mod connection;

use self::admission::AdmittedTcpListener;
use self::admission::WebSocketPeer;
use self::admission::note_complete_http_request;
use super::ControlReserveSender;
use super::TransportEvent;
use super::auth::WebsocketAuthPolicy;
use super::auth::authorize_upgrade;
use super::auth::is_unauthenticated_non_loopback_listener;
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::extract::State;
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
use futures::StreamExt;
use owo_colors::OwoColorize;
use owo_colors::Stream;
use owo_colors::Style;
use std::io::Result as IoResult;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::error;
use tracing::info;
use tracing::warn;
pub(crate) use connection::run_websocket_connection;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const MAX_WEBSOCKET_CONNECTIONS: usize = 128;
// Allow probes and HTTP overload replies even when every upgrade slot is in use.
const MAX_WEBSOCKET_TCP_CONNECTIONS: usize = MAX_WEBSOCKET_CONNECTIONS + 8;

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
