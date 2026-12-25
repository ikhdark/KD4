//! The dial sequence: route, TCP, proxy, TLS and upgrade.

mod phase_timing;
mod proxy_endpoint;
mod resolver;
mod tcp;
mod warm_pool;

use std::io;
use std::sync::Arc;

use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;

use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyRoute;
use codex_http_client::TransportIntervalObserver;
use codex_http_client::TransportIntervalOutcome;
use codex_http_client::build_rustls_client_config_with_custom_ca;
use codex_http_client::current_transport_interval_observer;
use rustls::ClientConfig;
use tokio::runtime::Handle;
use tokio::time::Instant;
use tokio::time::timeout_at;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::client_async_with_config;
use tokio_tungstenite::proxy::{connect_tcp_via_proxy_with, connect_via_proxy};
use tokio_tungstenite::tungstenite::Error as WebSocketError;
use tokio_tungstenite::tungstenite::client::uri_mode;
use tokio_tungstenite::tungstenite::client::uri_port;
use tokio_tungstenite::tungstenite::error::UrlError;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::handshake::client::Response;
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::stream::Mode;

use crate::AsyncIo;
use crate::ConnectionInner;
use crate::TcpNodelay;

use tcp::connect_tcp;
use warm_pool::schedule_warm_refill;
use warm_pool::take_warm_stream;
use warm_pool::warm_stream_key;
use phase_timing::DialPhase;
use phase_timing::observe_dial_interval;
use proxy_endpoint::ProxyEndpoint;
use proxy_endpoint::proxy_server_name;
use proxy_endpoint::redact_proxy_config_error;

const TRANSPORT_SETUP_TIMED_OUT: &str = "WebSocket transport setup timed out";
const UPGRADE_TIMED_OUT: &str = "WebSocket upgrade timed out";

pub(crate) async fn connect(
    request: Request,
    config: WebSocketConfig,
    tls_config: Arc<ClientConfig>,
    proxy_route: OutboundProxyRoute,
    tcp_nodelay: TcpNodelay,
    deadline: Instant,
) -> Result<(ConnectionInner, bool, Response), WebSocketError> {
    connect_route(
        request,
        config,
        tls_config,
        proxy_route,
        tcp_nodelay,
        deadline,
    )
    .await
    .map_err(redact_proxy_config_error)
}

/// The returned flag is true when the first TCP peer is a proxy.
async fn connect_route(
    request: Request,
    config: WebSocketConfig,
    tls_config: Arc<ClientConfig>,
    proxy_route: OutboundProxyRoute,
    tcp_nodelay: TcpNodelay,
    deadline: Instant,
) -> Result<(ConnectionInner, bool, Response), WebSocketError> {
    let proxied = matches!(&proxy_route, OutboundProxyRoute::Proxy { .. });
    if Instant::now() >= deadline {
        return Err(dial_timeout(TRANSPORT_SETUP_TIMED_OUT));
    }

    let observer = current_transport_interval_observer();
    let runtime = Handle::current();
    let warm_key = warm_stream_key(runtime.id(), &request, &tls_config, &proxy_route, tcp_nodelay);
    let warm_acquire = observer
        .as_ref()
        .zip(warm_key.as_ref())
        .map(|(observer, _)| (observer, std::time::Instant::now()));
    let stream = if let Some(stream) = warm_key.as_ref().and_then(take_warm_stream) {
        if let Some((observer, started_at)) = warm_acquire {
            DialPhase::WarmAcquire.report(observer, started_at, TransportIntervalOutcome::Success);
        }
        stream
    } else {
        timeout_at(
            deadline,
            connect_routed_stream(&request, &tls_config, proxy_route, tcp_nodelay, observer.as_ref()),
        )
        .await
        .unwrap_or_else(|_| Err(dial_timeout(TRANSPORT_SETUP_TIMED_OUT)))?
    };

    // Send the HTTP upgrade only once, after transport establishment.
    if Instant::now() >= deadline {
        return Err(dial_timeout(UPGRADE_TIMED_OUT));
    }
    let refill = warm_key.map(|key| (key, request.uri().clone()));
    let (stream, response) = observe_dial_interval(
        observer.as_ref(),
        DialPhase::Upgrade,
        async {
            timeout_at(deadline, client_async_with_config(request, stream, Some(config)))
                .await
                .unwrap_or_else(|_| Err(dial_timeout(UPGRADE_TIMED_OUT)))
        },
    )
    .await?;
    if let Some((key, uri)) = refill {
        schedule_warm_refill(&runtime, key, uri, &tls_config, tcp_nodelay);
    }
    Ok((stream, proxied, response))
}

fn dial_timeout(message: &'static str) -> WebSocketError {
    WebSocketError::Io(io::Error::new(io::ErrorKind::TimedOut, message))
}

async fn connect_routed_stream(
    request: &Request,
    tls_config: &Arc<ClientConfig>,
    route: OutboundProxyRoute,
    tcp_nodelay: TcpNodelay,
    observer: Option<&TransportIntervalObserver>,
) -> Result<Box<dyn AsyncIo>, WebSocketError> {
    let host = websocket_host(request)?;
    let port = websocket_port(request)?;
    let mode = uri_mode(request.uri())?;
    let stream = connect_route_transport(
        host,
        port,
        route,
        || Ok(Arc::clone(tls_config)),
        tcp_nodelay,
        observer,
    )
    .await?;

    if matches!(mode, Mode::Tls) {
        let server_name = proxy_server_name(host)?;
        let stream = observe_dial_interval(
            observer,
            DialPhase::DestinationTls,
            TlsConnector::from(Arc::clone(tls_config)).connect(server_name, stream),
        )
        .await
        .map_err(WebSocketError::Io)?;
        Ok(Box::new(stream))
    } else {
        Ok(stream)
    }
}

/// Open an HTTP(S) byte stream through the mandatory outbound resolver.
///
/// The destination protocol owns its own TLS handshake after CONNECT. An HTTPS
/// proxy uses shared system/custom roots and receives no destination identity or metadata.
pub async fn connect_http_transport(
    factory: HttpClientFactory,
    uri: Uri,
    deadline: Option<Instant>,
) -> Result<impl AsyncRead + AsyncWrite + Send + Unpin, WebSocketError> {
    let default_port = match uri.scheme_str() {
        Some("http") => 80,
        Some("https") => 443,
        _ => return Err(WebSocketError::Url(UrlError::UnsupportedUrlScheme)),
    };
    let authority = uri
        .authority()
        .ok_or(WebSocketError::Url(UrlError::NoHostName))?;
    let host = authority.host();
    let host_port = authority.as_str().rsplit('@').next().unwrap_or_default();
    let port = if host_port == host {
        default_port
    } else {
        uri.port_u16()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid explicit HTTP port"))?
    };

    let route = factory
        .resolve_proxy_route_with_deadline(uri.to_string(), deadline)
        .await?;
    let connect = connect_route_transport(
        host,
        port,
        route,
        || {
            build_rustls_client_config_with_custom_ca()
                .map_err(io::Error::from)
                .map_err(WebSocketError::Io)
        },
        TcpNodelay::Enabled,
        None,
    );
    let result = match deadline {
        Some(deadline) => timeout_at(deadline, connect)
            .await
            .unwrap_or_else(|_| Err(dial_timeout("HTTP transport setup timed out"))),
        None => connect.await,
    };
    result.map_err(redact_proxy_config_error)
}

async fn connect_route_transport(
    host: &str,
    port: u16,
    route: OutboundProxyRoute,
    proxy_tls_config: impl FnOnce() -> Result<Arc<ClientConfig>, WebSocketError>,
    tcp_nodelay: TcpNodelay,
    observer: Option<&TransportIntervalObserver>,
) -> Result<Box<dyn AsyncIo>, WebSocketError> {
    let proxy_url = match route {
        OutboundProxyRoute::Direct => None,
        OutboundProxyRoute::Proxy { url } => Some(url),
    };
    match proxy_url {
        None => Ok(Box::new(
            connect_tcp(host_port(host, port), tcp_nodelay, observer).await?,
        )),
        Some(url) => {
            let proxy = ProxyEndpoint::parse(&url)?;
            let stream = connect_tcp(proxy.config.authority(), tcp_nodelay, observer)
                .await
                .map_err(WebSocketError::Io)?;
            let tunnel: Box<dyn AsyncIo> = if proxy.tls {
                let server_name = proxy_server_name(&proxy.config.host)?;
                let stream = observe_dial_interval(
                    observer,
                    DialPhase::ProxyTls,
                    TlsConnector::from(proxy_tls_config()?).connect(server_name, stream),
                )
                .await
                .map_err(WebSocketError::Io)?;
                Box::new(observe_dial_interval(
                    observer,
                    DialPhase::ProxyTunnel,
                    connect_via_proxy(stream, &proxy.config, host, port),
                )
                .await?)
            } else {
                Box::new(observe_dial_interval(
                    observer,
                    DialPhase::ProxyTunnel,
                    connect_tcp_via_proxy_with(stream, &proxy.config, host, port, || {
                        connect_tcp(proxy.config.authority(), tcp_nodelay, observer)
                    }),
                )
                .await?)
            };
            Ok(tunnel)
        }
    }
}

fn websocket_host(request: &Request) -> Result<&str, WebSocketError> {
    request
        .uri()
        .host()
        .ok_or(WebSocketError::Url(UrlError::NoHostName))
}

fn websocket_port(request: &Request) -> Result<u16, WebSocketError> {
    uri_port(request.uri())
}

fn host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}
