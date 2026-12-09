//! Proxy-aware WebSocket connection setup shared by Codex API clients.

mod dialer;
mod tcp_path;

pub use dialer::connect_http_transport;
pub use tcp_path::TcpPathState;

use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use codex_http_client::BuildCustomCaTransportError;
use codex_http_client::HttpClientFactory;
use codex_http_client::build_rustls_client_config_with_custom_ca;
use futures::Sink;
use futures::Stream;
use rustls::ClientConfig;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::WebSocketStream as TungsteniteStream;
use tokio_tungstenite::tungstenite::Error as WebSocketError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::uri_port;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::handshake::client::Response;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Connects WebSockets through the mandatory outbound resolver.
///
/// Each connection resolves its destination through [`HttpClientFactory`] before opening a socket.
#[derive(Clone)]
pub struct WebSocketConnector {
    http_client_factory: HttpClientFactory,
    tls_config: Arc<ClientConfig>,
    tcp_nodelay: TcpNodelay,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TcpNodelay {
    Default,
    Enabled,
}

impl WebSocketConnector {
    /// Creates a connector using native roots and any configured Codex custom CA bundle.
    ///
    /// The same TLS configuration secures both HTTPS proxy tunnels and `wss` targets, so every
    /// route honors the Codex custom-CA policy.
    pub fn new(
        http_client_factory: &HttpClientFactory,
    ) -> Result<Self, BuildCustomCaTransportError> {
        Ok(Self {
            http_client_factory: http_client_factory.clone(),
            tls_config: build_rustls_client_config_with_custom_ca()?,
            tcp_nodelay: TcpNodelay::Default,
        })
    }

    /// Disables Nagle's algorithm for latency-sensitive WebSocket connections.
    pub fn with_tcp_nodelay(mut self) -> Self {
        self.tcp_nodelay = TcpNodelay::Enabled;
        self
    }

    /// Resolves and connects the WebSocket using the default connection setup timeout.
    pub async fn connect(
        &self,
        request: Request,
        config: WebSocketConfig,
    ) -> Result<(WebSocketConnection, Response), WebSocketError> {
        self.connect_with_deadline(request, config, Instant::now() + DEFAULT_CONNECT_TIMEOUT)
            .await
    }

    /// Connects using an absolute deadline shared by proxy resolution, transport selection and
    /// the WebSocket upgrade. Pass the enclosing setup deadline when the caller has one.
    pub async fn connect_with_deadline(
        &self,
        request: Request,
        config: WebSocketConfig,
        deadline: Instant,
    ) -> Result<(WebSocketConnection, Response), WebSocketError> {
        self.connect_inner(request, config, deadline, None).await
    }

    /// Connects under the same resolver, adding the authorization header only if the selected
    /// route is direct and the connected peer is loopback.
    pub async fn connect_with_local_authorization(
        &self,
        request: Request,
        config: WebSocketConfig,
        deadline: Instant,
        authorization: HeaderValue,
    ) -> Result<(WebSocketConnection, Response), WebSocketError> {
        self.connect_inner(request, config, deadline, Some(authorization))
            .await
    }

    async fn connect_inner(
        &self,
        request: Request,
        config: WebSocketConfig,
        deadline: Instant,
        local_authorization: Option<HeaderValue>,
    ) -> Result<(WebSocketConnection, Response), WebSocketError> {
        // Reject unsupported schemes and explicit invalid ports before proxy discovery
        // or admission of a physical dispatch.
        uri_port(request.uri())?;
        let proxy_route = self
            .http_client_factory
            .resolve_proxy_route_with_deadline(request.uri().to_string(), Some(deadline))
            .await
            .map_err(WebSocketError::Io)?;
        tracing::debug!(
            target: "codex_websocket_client::routing", {
            event.name = "codex.websocket.route_selected",
            route = ?proxy_route,
            destination_port = request.uri().port_u16(),
            },
            "WebSocket route selected without endpoint or credential content"
        );
        let result = codex_http_client::admit_dispatch(dialer::connect(
            request,
            config,
            Arc::clone(&self.tls_config),
            proxy_route,
            self.tcp_nodelay,
            local_authorization,
            deadline,
        ))
        .await
        .map_err(|error| {
            WebSocketError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                DispatchRejected(error),
            ))
        })?;
        let (inner, proxied, response) = result?;
        Ok((WebSocketConnection { inner, proxied }, response))
    }
}

/// The connection was refused before its first network poll because the request lost its
/// dispatch authority (for example, an account change). Nothing was sent, so callers can tell
/// it apart from a socket failure that should count against the transport.
#[derive(Debug)]
pub struct DispatchRejected(String);

impl std::fmt::Display for DispatchRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DispatchRejected {}

/// An established WebSocket independent of its direct, proxy, and TLS transport layers.
///
/// This implements [`Stream`] and [`Sink`] so protocol clients can process Tungstenite messages
/// without knowing which concrete network stream route selection produced.
pub struct WebSocketConnection {
    inner: ConnectionInner,
    proxied: bool,
}

impl WebSocketConnection {
    /// The kernel's current view of the underlying TCP connection, where the platform offers one.
    pub fn tcp_path_state(&self) -> Option<TcpPathState> {
        tcp_path::read(self.inner.get_ref().tcp_stream(), self.proxied)
    }

    /// Sets how long unacknowledged data may wait before the system fails the connection. None
    /// restores the system default.
    pub fn set_tcp_resend_limit(&self, limit: Option<Duration>) {
        tcp_path::set_resend_limit(self.inner.get_ref().tcp_stream(), limit);
    }
}

impl Stream for WebSocketConnection {
    type Item = Result<Message, WebSocketError>;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.get_mut().inner).poll_next(context)
    }
}

impl Sink<Message> for WebSocketConnection {
    type Error = WebSocketError;

    fn poll_ready(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.get_mut().inner).poll_ready(context)
    }

    fn start_send(self: Pin<&mut Self>, message: Message) -> Result<(), Self::Error> {
        Pin::new(&mut self.get_mut().inner).start_send(message)
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(context)
    }

    fn poll_close(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.get_mut().inner).poll_close(context)
    }
}

pub(crate) type ConnectionInner = TungsteniteStream<Box<dyn AsyncIo>>;

/// Async network I/O carried through optional proxy and target TLS handshakes.
pub(crate) trait AsyncIo: AsyncRead + AsyncWrite + Send + Unpin {
    /// The TCP connection under any TLS and proxy layers.
    fn tcp_stream(&self) -> &TcpStream;
}

impl AsyncIo for TcpStream {
    fn tcp_stream(&self) -> &TcpStream {
        self
    }
}

impl<S: AsyncIo> AsyncIo for TlsStream<S> {
    fn tcp_stream(&self) -> &TcpStream {
        self.get_ref().0.tcp_stream()
    }
}

impl AsyncIo for Box<dyn AsyncIo> {
    fn tcp_stream(&self) -> &TcpStream {
        (**self).tcp_stream()
    }
}

