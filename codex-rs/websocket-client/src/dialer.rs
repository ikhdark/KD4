use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use tokio::io::AsyncRead;

use codex_http_client::OutboundProxyRoute;
use codex_http_client::TransportIntervalObservation;
use codex_http_client::TransportIntervalObserver;
use codex_http_client::current_transport_interval_observer;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio::time::sleep_until;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::client_async_with_config;
use tokio_tungstenite::proxy::connect_via_proxy;
use tokio_tungstenite::tungstenite::Error as WebSocketError;
use tokio_tungstenite::tungstenite::error::TlsError;
use tokio_tungstenite::tungstenite::error::UrlError;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::handshake::client::Response;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::proxy::ProxyConfig;

use crate::AsyncIo;
use crate::ConnectionInner;
use crate::TcpNodelay;

const HAPPY_EYEBALLS_DELAY: Duration = Duration::from_millis(250);

/// Pre-established transport streams (TCP, any proxy CONNECT and destination TLS) that await a
/// WebSocket upgrade. No upgrade bytes have been written to them: each upgrade sends its own
/// request, so thread identity and attestation headers stay per connection and only transport
/// setup is shared. A stream is used at most once, kept briefly and checked for a peer close.
const WARM_STREAM_MAX_AGE: Duration = Duration::from_secs(10);
/// Refill is speculative and detached from the foreground dial's budget.
const WARM_STREAM_REFILL_TIMEOUT: Duration = Duration::from_secs(10);
/// `0` keeps transport establishment demand-driven.
const WARM_STREAM_POOL_ENV: &str = "CODEX_WEBSOCKET_TRANSPORT_POOL";

#[derive(Clone, PartialEq, Eq, Hash)]
struct WarmStreamKey {
    route: OutboundProxyRoute,
    target: String,
    tls_config: usize,
    tcp_nodelay: bool,
}

struct WarmStream {
    stream: Box<dyn AsyncIo>,
    ready_at: Instant,
    // Pins the configuration whose address is part of the key.
    _tls_config: Arc<ClientConfig>,
}

// None reserves the key for a refill; Some is its single ready stream. The
// stored Arc also identifies the refill that owns the slot's lifetime.
type WarmStreamPool = HashMap<Arc<WarmStreamKey>, Option<WarmStream>>;

static WARM_STREAMS: LazyLock<StdMutex<WarmStreamPool>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

fn warm_streams() -> std::sync::MutexGuard<'static, WarmStreamPool> {
    WARM_STREAMS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn warm_stream_key(
    request: &Request,
    tls_config: &Arc<ClientConfig>,
    route: &OutboundProxyRoute,
    tcp_nodelay: TcpNodelay,
) -> Option<WarmStreamKey> {
    if std::env::var_os(WARM_STREAM_POOL_ENV).is_some_and(|value| value == "0") {
        return None;
    }
    if !matches!(route, OutboundProxyRoute::Direct | OutboundProxyRoute::Proxy { .. }) {
        return None;
    }
    let uri = request.uri();
    Some(WarmStreamKey {
        route: route.clone(),
        target: format!("{}://{}:{}", uri.scheme_str()?, uri.host()?, websocket_port(request).ok()?),
        tls_config: Arc::as_ptr(tls_config) as usize,
        tcp_nodelay: tcp_nodelay == TcpNodelay::Enabled,
    })
}

fn take_warm_stream(key: &WarmStreamKey) -> Option<Box<dyn AsyncIo>> {
    // Each key holds at most one stream. Take it before checking liveness,
    // so polling and stream destruction don't hold up unrelated keys.
    let mut warm = {
        let mut pool = warm_streams();
        if pool.get(key)?.is_none() {
            return None;
        }
        pool.remove(key).flatten()?
    };
    (warm.ready_at.elapsed() <= WARM_STREAM_MAX_AGE && warm_stream_is_quiet(&mut warm.stream))
        .then_some(warm.stream)
}

/// A usable stream has nothing to read yet. End of stream, data or an error means the peer
/// closed it or wrote unsolicited bytes, so it is dropped rather than upgraded.
fn warm_stream_is_quiet(stream: &mut Box<dyn AsyncIo>) -> bool {
    let mut byte = [0_u8; 1];
    let mut buffer = tokio::io::ReadBuf::new(&mut byte);
    let waker = futures::task::noop_waker();
    let mut context = std::task::Context::from_waker(&waker);
    matches!(
        std::pin::Pin::new(stream).poll_read(&mut context, &mut buffer),
        std::task::Poll::Pending
    )
}

struct WarmRefill {
    key: Arc<WarmStreamKey>,
}

impl WarmRefill {
    fn reserve(key: WarmStreamKey) -> Option<Self> {
        let mut pool = warm_streams();
        if pool.contains_key(&key) {
            return None;
        }
        let key = Arc::new(key);
        pool.insert(Arc::clone(&key), None);
        Some(Self { key })
    }

    fn publish(&self, warm: WarmStream) -> bool {
        let mut pool = warm_streams();
        // Only this refill can replace its pending reservation with a stream.
        let Some(slot @ None) = pool.get_mut(self.key.as_ref()) else {
            return false;
        };
        *slot = Some(warm);
        true
    }
}

impl Drop for WarmRefill {
    fn drop(&mut self) {
        let removed = {
            let mut pool = warm_streams();
            // A taken stream releases the slot immediately. Its old timer
            // must not remove a newer reservation or stream for the same key.
            if pool
                .get_key_value(self.key.as_ref())
                .is_some_and(|(owner, _)| Arc::ptr_eq(owner, &self.key))
            {
                pool.remove(self.key.as_ref())
            } else {
                None
            }
        };
        drop(removed);
    }
}

/// Replaces a used stream for the next dial of the same destination. Only the destination
/// URI is copied; no request header reaches a warm stream.
fn schedule_warm_refill(
    key: WarmStreamKey,
    request: &Request,
    tls_config: &Arc<ClientConfig>,
    route: OutboundProxyRoute,
    tcp_nodelay: TcpNodelay,
) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let Ok(target) = Request::builder().uri(request.uri().clone()).body(()) else {
        return;
    };
    // Move the reservation into the task before its first poll so shutdown
    // releases the slot whether it is pending or has a ready stream.
    let Some(refill) = WarmRefill::reserve(key) else {
        return;
    };
    let tls_config = Arc::clone(tls_config);
    runtime.spawn(async move {
        let Ok(Ok(stream)) = tokio::time::timeout(
            WARM_STREAM_REFILL_TIMEOUT,
            connect_routed_stream(&target, &tls_config, route, tcp_nodelay, None),
        )
        .await
        else {
            return;
        };
        if !refill.publish(WarmStream {
            stream,
            ready_at: Instant::now(),
            _tls_config: tls_config,
        }) {
            return;
        }
        // The owner drops the unused socket on expiry or runtime shutdown.
        tokio::time::sleep(WARM_STREAM_MAX_AGE).await;
    });
}

pub(crate) async fn connect(
    request: Request,
    config: WebSocketConfig,
    tls_config: Arc<ClientConfig>,
    proxy_route: OutboundProxyRoute,
    tcp_nodelay: TcpNodelay,
    direct_route_only: bool,
) -> Result<(ConnectionInner, Response), WebSocketError> {
    connect_route(request, config, tls_config, proxy_route, tcp_nodelay, direct_route_only)
        .await
        .map_err(redact_proxy_config_error)
}

async fn connect_route(
    request: Request,
    config: WebSocketConfig,
    tls_config: Arc<ClientConfig>,
    proxy_route: OutboundProxyRoute,
    tcp_nodelay: TcpNodelay,
    direct_route_only: bool,
) -> Result<(ConnectionInner, Response), WebSocketError> {
    // Resolve the default environment path without rediscovering system policy.
    // Snapshot bypass matching below preserves the WebSocket transport contract.
    let proxy_route = match proxy_route {
        OutboundProxyRoute::TransportDefault => codex_http_client::websocket_environment_proxy_route(
            &request.uri().to_string(),
        ),
        route => route,
    };
    let routes = match proxy_route {
        OutboundProxyRoute::Fallback { routes } => routes,
        route => vec![route],
    };

    let observer = current_transport_interval_observer();
    let mut routes = routes.into_iter().peekable();
    let stream = loop {
        let route = routes.next().ok_or_else(invalid_proxy_config)?;
        if direct_route_only {
            let direct = match &route {
                OutboundProxyRoute::Direct => true,
                OutboundProxyRoute::Proxy { no_proxy, .. } => no_proxy
                    .as_deref()
                    .is_some_and(|bypass| no_proxy_matches(bypass, request.uri())),
                OutboundProxyRoute::Fallback { .. } | OutboundProxyRoute::TransportDefault => false,
            };
            if !direct {
                // Do not skip a mandatory/PAC proxy to try a later DIRECT alternative.
                // No TCP or CONNECT operation for this route has started.
                return Err(WebSocketError::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "credential-bound WebSocket requires an explicitly direct or bypassed route; use a permitted local route or private stdio",
                )));
            }
        }
        let warm_key = warm_stream_key(&request, &tls_config, &route, tcp_nodelay);
        let warm_acquire = observer
            .as_ref()
            .zip(warm_key.as_ref())
            .map(|(observer, _)| (observer, std::time::Instant::now()));
        if let Some(stream) = warm_key.as_ref().and_then(take_warm_stream) {
            if let Some((observer, started_at)) = warm_acquire {
                observer(TransportIntervalObservation {
                    phase: "websocket_warm_transport_acquire",
                    started_at,
                    completed_at: std::time::Instant::now(),
                    wire_bytes: None,
                    provenance: "websocket_warm_stream_pool",
                    connection_id: None,
                    connection_scoped: true,
                    outcome: "success",
                });
            }
            // Transport setup only; the upgrade below still carries this request's headers.
            if let Some(key) = warm_key {
                schedule_warm_refill(key, &request, &tls_config, route, tcp_nodelay);
            }
            break stream;
        }
        match connect_routed_stream(
            &request,
            &tls_config,
            route.clone(),
            tcp_nodelay,
            observer.as_ref(),
        )
        .await
        {
            Ok(stream) => {
                if let Some(key) = warm_key {
                    schedule_warm_refill(key, &request, &tls_config, route, tcp_nodelay);
                }
                break stream;
            }
            Err(error) if routes.peek().is_some()
                && !codex_http_client::is_permanent_connection_error(&error) => continue,
            Err(error) => return Err(error),
        }
    };

    // TCP, CONNECT and destination TLS have all succeeded before leaving the
    // candidate loop. Send the HTTP upgrade exactly once; never fail over on
    // an authorization/policy rejection or an ambiguous upgrade write.
    let (stream, response) = client_async_with_config(
        request,
        stream,
        Some(config),
    ).await?;
    Ok((stream, response))
}

async fn connect_routed_stream(
    request: &Request,
    tls_config: &Arc<ClientConfig>,
    route: OutboundProxyRoute,
    tcp_nodelay: TcpNodelay,
    observer: Option<&TransportIntervalObserver>,
) -> Result<Box<dyn AsyncIo>, WebSocketError> {
    let proxy_url = match route {
        OutboundProxyRoute::Direct => None,
        OutboundProxyRoute::Proxy { url, no_proxy } => {
            let bypass = no_proxy.as_deref().is_some_and(|no_proxy| {
                no_proxy_matches(no_proxy, request.uri())
            });
            (!bypass).then_some(url)
        }
        // Resolved PAC plans are flat and never rediscover ambient policy.
        OutboundProxyRoute::Fallback { .. } | OutboundProxyRoute::TransportDefault => return Err(invalid_proxy_config()),
    };
    let stream: Box<dyn AsyncIo> = match proxy_url {
        None => {
            let host = websocket_host(request)?;
            let port = websocket_port(request)?;
            Box::new(
                connect_tcp(host_port(host, port), tcp_nodelay, observer)
                    .await
                    .map_err(WebSocketError::Io)?,
            )
        }
        Some(url) => {
            let proxy = ProxyEndpoint::parse(&url)?;
            let host = websocket_host(request)?;
            let port = websocket_port(request)?;
            let stream = connect_tcp(proxy.config.authority(), tcp_nodelay, observer)
                .await
                .map_err(WebSocketError::Io)?;
            let stream: Box<dyn AsyncIo> = if proxy.tls {
                let server_name = proxy_server_name(&proxy.config.host)?;
                let stream = observe_dial_interval(
                    observer,
                    "tls_handshake",
                    "websocket_proxy_tls",
                    TlsConnector::from(Arc::clone(tls_config)).connect(server_name, stream),
                )
                .await
                .map_err(WebSocketError::Io)?;
                Box::new(stream)
            } else {
                Box::new(stream)
            };
            connect_via_proxy(stream, &proxy.config, host, port).await?
        }
    };

    if request.uri().scheme_str() == Some("wss") {
        let server_name = proxy_server_name(websocket_host(request)?)?;
        let stream = observe_dial_interval(
            observer,
            "tls_handshake",
            "websocket_destination_tls",
            TlsConnector::from(Arc::clone(tls_config)).connect(server_name, stream),
        )
        .await
        .map_err(WebSocketError::Io)?;
        Ok(Box::new(stream))
    } else {
        Ok(stream)
    }
}

/// Proxy settings can carry credentials, and Tungstenite's environment parser echoes the value it
/// rejected, so no route may surface it.
fn redact_proxy_config_error(error: WebSocketError) -> WebSocketError {
    match error {
        WebSocketError::Url(UrlError::InvalidProxyConfig(_)) => invalid_proxy_config(),
        error => error,
    }
}

// Apply the pinned Tungstenite host/suffix/port semantics to the resolved
// snapshot. Its private matcher cannot be reused without rereading the environment,
// and the system-proxy matcher intentionally supports broader bypass patterns.
fn no_proxy_matches(no_proxy: &str, uri: &tokio_tungstenite::tungstenite::http::Uri) -> bool {
    let Some(host) = uri.host() else { return false };
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("wss") { 443 } else { 80 });
    let no_proxy = no_proxy.trim();
    if no_proxy == "*" {
        return true;
    }
    no_proxy.split(',').map(str::trim).any(|entry| {
        if entry.is_empty() {
            return false;
        }
        let (entry_host, entry_port) = if entry.starts_with('[') {
            if let Some(close) = entry.find(']') {
                let host = &entry[..=close];
                let remainder = &entry[close + 1..];
                (host, remainder.strip_prefix(':').and_then(|port| port.parse::<u16>().ok()))
            } else {
                (entry, None)
            }
        } else if entry.matches(':').count() == 1 {
            entry.rsplit_once(':').map_or((entry, None), |(host, port)| {
                (host, port.parse::<u16>().ok())
            })
        } else {
            (entry, None)
        };
        if entry_port.is_some_and(|entry_port| entry_port != port) { return false; }
        let entry_host = entry_host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(entry_host);
        if host == entry_host {
            return true;
        }
        if let Some(suffix) = entry_host.strip_prefix('.') {
            host == suffix || host.ends_with(&format!(".{suffix}"))
        } else {
            host.ends_with(&format!(".{entry_host}"))
        }
    })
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
    request
        .uri()
        .port_u16()
        .or_else(|| match request.uri().scheme_str() {
            Some("ws") => Some(80),
            Some("wss") => Some(443),
            _ => None,
        })
        .ok_or(WebSocketError::Url(UrlError::UnsupportedUrlScheme))
}

fn host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

async fn observe_dial_interval<T, E>(
    observer: Option<&TransportIntervalObserver>,
    phase: &'static str,
    provenance: &'static str,
    future: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    struct DialInterval<'a> {
        observer: &'a TransportIntervalObserver,
        phase: &'static str,
        provenance: &'static str,
        started_at: std::time::Instant,
        outcome: &'static str,
    }

    impl Drop for DialInterval<'_> {
        fn drop(&mut self) {
            (self.observer)(TransportIntervalObservation {
                phase: self.phase,
                started_at: self.started_at,
                completed_at: std::time::Instant::now(),
                wire_bytes: None,
                provenance: self.provenance,
                connection_id: None,
                connection_scoped: true,
                outcome: self.outcome,
            });
        }
    }

    let mut interval = observer.map(|observer| DialInterval {
        observer,
        phase,
        provenance,
        started_at: std::time::Instant::now(),
        outcome: "abandoned",
    });
    let result = future.await;
    if let Some(interval) = &mut interval {
        interval.outcome = if result.is_ok() { "success" } else { "failed" };
    }
    result
}

async fn connect_tcp(
    address: String,
    tcp_nodelay: TcpNodelay,
    observer: Option<&TransportIntervalObserver>,
) -> io::Result<TcpStream> {
    // Numeric addresses do not run DNS. For names this measures resolver wall
    // time (including cache/hosts-file resolution), not DNS packet time.
    let resolver_observer = observer.filter(|_| address.parse::<SocketAddr>().is_err());
    let addresses = observe_dial_interval(
        resolver_observer,
        "dns_lookup",
        "websocket_host_resolver",
        tokio::net::lookup_host(address),
    )
    .await?
    .collect::<Vec<_>>();
    // This is the elapsed Happy Eyeballs dial, not each parallel socket's RTT.
    let stream = observe_dial_interval(
        observer,
        "tcp_connect",
        "websocket_happy_eyeballs_dial",
        connect_happy_eyeballs(addresses, TcpStream::connect),
    )
    .await?;
    if tcp_nodelay == TcpNodelay::Enabled {
        stream.set_nodelay(/*nodelay*/ true)?;
    }
    Ok(stream)
}

async fn connect_happy_eyeballs<T, F, Fut>(
    addresses: Vec<SocketAddr>,
    mut connect: F,
) -> io::Result<T>
where
    F: FnMut(SocketAddr) -> Fut,
    Fut: Future<Output = io::Result<T>>,
{
    let mut addresses = addresses.into_iter();
    let Some(first_address) = addresses.next() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "could not resolve to any address",
        ));
    };

    let first_is_ipv4 = first_address.is_ipv4();
    let mut preferred = VecDeque::new();
    let mut alternate = VecDeque::new();
    for address in addresses {
        if address.is_ipv4() == first_is_ipv4 {
            preferred.push_back(address);
        } else {
            alternate.push_back(address);
        }
    }

    let mut addresses = VecDeque::new();
    while !preferred.is_empty() || !alternate.is_empty() {
        if let Some(address) = alternate.pop_front() {
            addresses.push_back(address);
        }
        if let Some(address) = preferred.pop_front() {
            addresses.push_back(address);
        }
    }

    let mut attempts = FuturesUnordered::new();
    attempts.push(connect(first_address));
    let mut next_attempt_at = Instant::now() + HAPPY_EYEBALLS_DELAY;
    let mut last_error = None;

    loop {
        if addresses.is_empty() {
            match attempts.next().await {
                Some(Ok(stream)) => return Ok(stream),
                Some(Err(error)) => {
                    if attempts.is_empty() {
                        return Err(error);
                    }
                    last_error = Some(error);
                }
                None => {
                    return Err(last_error.unwrap_or_else(|| {
                        io::Error::other("connection attempts ended without an error")
                    }));
                }
            }
            continue;
        }

        tokio::select! {
            result = attempts.next() => {
                match result {
                    Some(Ok(stream)) => return Ok(stream),
                    Some(Err(error)) => {
                        last_error = Some(error);
                        let address = take_next_address(&mut addresses)?;
                        attempts.push(connect(address));
                        next_attempt_at = Instant::now() + HAPPY_EYEBALLS_DELAY;
                    }
                    None => {
                        let address = take_next_address(&mut addresses)?;
                        attempts.push(connect(address));
                        next_attempt_at = Instant::now() + HAPPY_EYEBALLS_DELAY;
                    }
                }
            }
            _ = sleep_until(next_attempt_at) => {
                let address = take_next_address(&mut addresses)?;
                attempts.push(connect(address));
                next_attempt_at = Instant::now() + HAPPY_EYEBALLS_DELAY;
            }
        }
    }
}

fn take_next_address(addresses: &mut VecDeque<SocketAddr>) -> io::Result<SocketAddr> {
    addresses
        .pop_front()
        .ok_or_else(|| io::Error::other("connection address queue unexpectedly empty"))
}

