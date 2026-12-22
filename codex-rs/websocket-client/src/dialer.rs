mod resolver;
mod tcp;
mod warm_pool;

use std::future::Future;
use std::io;
use std::sync::Arc;

use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;

use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyRoute;
use codex_http_client::TransportIntervalObservation;
use codex_http_client::TransportIntervalObserver;
use codex_http_client::TransportIntervalOutcome;
use codex_http_client::build_rustls_client_config_with_custom_ca;
use codex_http_client::current_transport_interval_observer;
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use tokio::runtime::Handle;
use tokio::time::Instant;
use tokio::time::timeout_at;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::client_async_with_config;
use tokio_tungstenite::proxy::{connect_tcp_via_proxy_with, connect_via_proxy};
use tokio_tungstenite::tungstenite::Error as WebSocketError;
use tokio_tungstenite::tungstenite::client::uri_mode;
use tokio_tungstenite::tungstenite::client::uri_port;
use tokio_tungstenite::tungstenite::error::TlsError;
use tokio_tungstenite::tungstenite::error::UrlError;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::handshake::client::Response;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::proxy::ProxyConfig;
use tokio_tungstenite::tungstenite::stream::Mode;

use crate::AsyncIo;
use crate::ConnectionInner;
use crate::TcpNodelay;

use tcp::connect_tcp;
use warm_pool::schedule_warm_refill;
use warm_pool::take_warm_stream;
use warm_pool::warm_stream_key;

pub(crate) async fn connect(
    request: Request,
    config: WebSocketConfig,
    tls_config: Arc<ClientConfig>,
    proxy_route: OutboundProxyRoute,
    tcp_nodelay: TcpNodelay,
    local_authorization: Option<HeaderValue>,
    deadline: Instant,
) -> Result<(ConnectionInner, bool, Response), WebSocketError> {
    connect_route(
        request,
        config,
        tls_config,
        proxy_route,
        tcp_nodelay,
        local_authorization,
        deadline,
    )
    .await
    .map_err(redact_proxy_config_error)
}

/// The returned flag is true when the first TCP peer is a proxy.
async fn connect_route(
    mut request: Request,
    config: WebSocketConfig,
    tls_config: Arc<ClientConfig>,
    proxy_route: OutboundProxyRoute,
    tcp_nodelay: TcpNodelay,
    local_authorization: Option<HeaderValue>,
    deadline: Instant,
) -> Result<(ConnectionInner, bool, Response), WebSocketError> {
    let proxied = matches!(&proxy_route, OutboundProxyRoute::Proxy { .. });
    if local_authorization.is_some() && proxied {
        return Err(local_peer_required());
    }
    if Instant::now() >= deadline {
        return Err(dial_timeout("WebSocket transport setup timed out"));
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
        .unwrap_or_else(|_| Err(dial_timeout("WebSocket transport setup timed out")))?
    };

    // Do not put local credentials on the wire unless the exact connected peer
    // is loopback. This also covers a stream claimed from the warm pool.
    if let Some(authorization) = local_authorization {
        let peer = stream.tcp_stream().peer_addr().map_err(WebSocketError::Io)?;
        if !peer.ip().is_loopback() {
            return Err(local_peer_required());
        }
        request.headers_mut().insert(AUTHORIZATION, authorization);
    }

    // Send the HTTP upgrade only once, after transport establishment and any
    // local credential check have succeeded.
    if Instant::now() >= deadline {
        return Err(dial_timeout("WebSocket upgrade timed out"));
    }
    let refill = warm_key.map(|key| (key, request.uri().clone()));
    let (stream, response) = observe_dial_interval(
        observer.as_ref(),
        DialPhase::Upgrade,
        async {
            timeout_at(deadline, client_async_with_config(request, stream, Some(config)))
                .await
                .unwrap_or_else(|_| Err(dial_timeout("WebSocket upgrade timed out")))
        },
    )
    .await?;
    if let Some((key, uri)) = refill {
        schedule_warm_refill(&runtime, key, uri, &tls_config, tcp_nodelay);
    }
    Ok((stream, proxied, response))
}

fn local_peer_required() -> WebSocketError {
    WebSocketError::Io(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "credential-bound WebSocket requires a direct loopback peer; use a loopback IP address or private stdio",
    ))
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


/// Proxy settings can carry credentials. Never surface rejected configuration values.
fn redact_proxy_config_error(error: WebSocketError) -> WebSocketError {
    match error {
        WebSocketError::Url(UrlError::InvalidProxyConfig(_)) => invalid_proxy_config(),
        error => error,
    }
}

/// `ProxyConfig` keeps the URI brackets around an IPv6 literal, which rustls rejects as a name.
fn proxy_server_name(host: &str) -> Result<ServerName<'static>, WebSocketError> {
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    ServerName::try_from(host.to_string())
        .map_err(|_| WebSocketError::Tls(TlsError::InvalidDnsName))
}

#[derive(Debug, PartialEq, Eq)]
struct ProxyEndpoint {
    config: ProxyConfig,
    tls: bool,
}

impl ProxyEndpoint {
    fn parse(url: &str) -> Result<Self, WebSocketError> {
        let mut parsed_url = url::Url::parse(url).map_err(|_| invalid_proxy_config())?;
        let tls = parsed_url.scheme() == "https";
        if tls {
            // Capture the HTTPS default before changing schemes: `Url` normalizes default ports,
            // so setting 443 before rewriting to HTTP would discard it and later imply port 80.
            let port = parsed_url
                .port_or_known_default()
                .ok_or_else(invalid_proxy_config)?;
            parsed_url
                .set_scheme("http")
                .map_err(|_| invalid_proxy_config())?;
            parsed_url
                .set_port(Some(port))
                .map_err(|_| invalid_proxy_config())?;
        }
        let config = ProxyConfig::parse(parsed_url.as_str()).map_err(|error| match error {
            WebSocketError::Url(UrlError::UnsupportedProxyScheme) => error,
            _ => invalid_proxy_config(),
        })?;
        Ok(Self { config, tls })
    }
}

fn invalid_proxy_config() -> WebSocketError {
    WebSocketError::Url(UrlError::InvalidProxyConfig("<redacted>".to_string()))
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

#[derive(Clone, Copy)]
enum DialPhase {
    WarmAcquire,
    DnsLookup,
    TcpConnect,
    ProxyTls,
    ProxyTunnel,
    DestinationTls,
    Upgrade,
}

impl DialPhase {
    fn report(
        self,
        observer: &TransportIntervalObserver,
        started_at: std::time::Instant,
        outcome: TransportIntervalOutcome,
    ) {
        let (phase, provenance) = match self {
            Self::WarmAcquire => (TransportIntervalObservation::WARM_WEBSOCKET_ACQUISITION, "websocket_warm_stream_pool"),
            Self::DnsLookup => ("dns_lookup", "websocket_host_resolver"),
            Self::TcpConnect => ("tcp_connect", "websocket_happy_eyeballs_dial"),
            Self::ProxyTls => ("tls_handshake", "websocket_proxy_tls"),
            Self::ProxyTunnel => ("proxy_connect", "websocket_proxy_tunnel"),
            Self::DestinationTls => ("tls_handshake", "websocket_destination_tls"),
            Self::Upgrade => ("websocket_upgrade", "websocket_http_upgrade"),
        };
        observer(TransportIntervalObservation {
            phase,
            started_at,
            completed_at: std::time::Instant::now(),
            wire_bytes: None,
            provenance,
            connection_id: None,
            connection_scoped: true,
            outcome: match outcome {
                TransportIntervalOutcome::Unfinished => "abandoned",
                TransportIntervalOutcome::Success => "success",
                TransportIntervalOutcome::Failure => "failed",
            },
        });
    }
}

async fn observe_dial_interval<T, E>(
    observer: Option<&TransportIntervalObserver>,
    phase: DialPhase,
    future: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    struct DialInterval<'a> {
        observer: &'a TransportIntervalObserver,
        phase: DialPhase,
        started_at: std::time::Instant,
        outcome: TransportIntervalOutcome,
    }

    impl Drop for DialInterval<'_> {
        fn drop(&mut self) {
            self.phase.report(self.observer, self.started_at, self.outcome);
        }
    }

    let mut interval = observer.map(|observer| DialInterval {
        observer,
        phase,
        started_at: std::time::Instant::now(),
        outcome: TransportIntervalOutcome::Unfinished,
    });
    let result = future.await;
    if let Some(interval) = &mut interval {
        interval.outcome = TransportIntervalOutcome::from(&result);
    }
    result
}
