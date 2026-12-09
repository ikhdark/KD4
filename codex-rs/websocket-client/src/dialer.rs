use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::hash::BuildHasher;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex as StdMutex;
use std::sync::Weak;
use std::time::Duration;

use tokio::io::AsyncRead;

use codex_http_client::OutboundProxyRoute;
use codex_http_client::TransportIntervalObservation;
use codex_http_client::TransportIntervalObserver;
use codex_http_client::current_transport_interval_observer;
use codex_http_client::proxy_bypasses_url;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use tokio::net::TcpStream;
use tokio::runtime::Handle;
use tokio::runtime::Id;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio::time::sleep_until;
use tokio::time::timeout_at;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::client_async_with_config;
use tokio_tungstenite::proxy::{connect_tcp_via_proxy_with, connect_via_proxy};
use tokio_tungstenite::tungstenite::Error as WebSocketError;
use tokio_tungstenite::tungstenite::client::uri_port;
use tokio_tungstenite::tungstenite::error::TlsError;
use tokio_tungstenite::tungstenite::error::UrlError;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::handshake::client::Response;
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::proxy::ProxyConfig;

use crate::AsyncIo;
use crate::ConnectionInner;
use crate::TcpNodelay;

const HAPPY_EYEBALLS_DELAY: Duration = Duration::from_millis(250);
const FALLBACK_TRANSPORT_MAX_TIME: Duration = Duration::from_secs(5);

/// Pre-established transport streams (TCP, any proxy CONNECT and destination TLS) that await a
/// WebSocket upgrade. No upgrade bytes have been written to them: each upgrade sends its own
/// request, so thread identity and attestation headers stay per connection and only transport
/// setup is shared. A stream is used at most once, kept briefly and checked for a peer close.
const WARM_STREAM_MAX_AGE: Duration = Duration::from_secs(10);
/// Refill is speculative and detached from the foreground dial's budget.
const WARM_STREAM_REFILL_TIMEOUT: Duration = Duration::from_secs(10);
/// Pending and ready spares share this process-wide cap; a foreground dial never waits for one.
const MAX_WARM_SLOTS: usize = 16;
const MAX_RECENT_WARM_DEMAND: usize = 64;
/// `0` keeps transport establishment demand-driven.
const WARM_STREAM_POOL_ENV: &str = "CODEX_WEBSOCKET_TRANSPORT_POOL";

#[derive(PartialEq, Eq, Hash)]
struct WarmStreamKey {
    runtime: Id,
    route: OutboundProxyRoute,
    target: String,
    tls_config: usize,
    tcp_nodelay: bool,
}

struct WarmStream {
    stream: Box<dyn AsyncIo>,
    ready_at: Instant,
    consumed: oneshot::Sender<()>,
    // Pins the configuration whose address is part of the key.
    _tls_config: Arc<ClientConfig>,
}

struct RecentWarmDemand {
    fingerprint: u64,
    at: std::time::Instant,
    // Keep the fingerprint's TLS allocation address unique without retaining the config.
    _tls_config: Weak<ClientConfig>,
}

#[derive(Default)]
struct WarmStreamPool {
    // None reserves the key for a refill; Some is its single ready stream.
    // The stored Arc also identifies the refill that owns the slot's lifetime.
    slots: HashMap<Arc<WarmStreamKey>, Option<WarmStream>>,
    recent_demand: VecDeque<RecentWarmDemand>,
}

static WARM_STREAMS: LazyLock<StdMutex<WarmStreamPool>> =
    LazyLock::new(|| StdMutex::new(WarmStreamPool::default()));

fn warm_streams() -> std::sync::MutexGuard<'static, WarmStreamPool> {
    WARM_STREAMS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn warm_stream_key(
    runtime: Id,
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
        runtime,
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
        if pool.slots.get(key)?.is_none() {
            return None;
        }
        pool.slots.remove(key).flatten()?
    };
    // Removing the slot also retires its expiry task, even if the stream is stale or not quiet.
    drop(warm.consumed);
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
    fn reserve(key: WarmStreamKey, tls_config: &Arc<ClientConfig>) -> Option<Self> {
        let mut pool = warm_streams();
        // One successful upgrade is not evidence of near-term reuse. Only warm a key
        // after another successful upgrade inside the spare's useful lifetime.
        let now = std::time::Instant::now();
        while pool
            .recent_demand
            .front()
            .is_some_and(|entry| now.duration_since(entry.at) >= WARM_STREAM_MAX_AGE)
        {
            pool.recent_demand.pop_front();
        }
        // History need not retain credential-bearing route URLs. A fingerprint collision
        // can suggest a refill but never allow one slot's transport to satisfy another key.
        let fingerprint = pool.slots.hasher().hash_one(&key);
        let previous = pool.recent_demand.iter().position(|entry| entry.fingerprint == fingerprint);
        if let Some(index) = previous {
            pool.recent_demand.remove(index);
        } else if pool.recent_demand.len() >= MAX_RECENT_WARM_DEMAND {
            pool.recent_demand.pop_front();
        }
        pool.recent_demand.push_back(RecentWarmDemand {
            fingerprint,
            at: now,
            _tls_config: Arc::downgrade(tls_config),
        });
        if previous.is_none() || pool.slots.len() >= MAX_WARM_SLOTS || pool.slots.contains_key(&key)
        {
            return None;
        }
        let key = Arc::new(key);
        pool.slots.insert(Arc::clone(&key), None);
        Some(Self { key })
    }

    fn publish(&self, warm: WarmStream) -> bool {
        let mut pool = warm_streams();
        // Only this refill can replace its pending reservation with a stream.
        let Some(slot @ None) = pool.slots.get_mut(self.key.as_ref()) else {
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
                .slots
                .get_key_value(self.key.as_ref())
                .is_some_and(|(owner, _)| Arc::ptr_eq(owner, &self.key))
            {
                pool.slots.remove(self.key.as_ref())
            } else {
                None
            }
        };
        drop(removed);
    }
}

/// Prepares a spare after a successful upgrade with demonstrated repeat demand.
/// Only the destination URI is copied; no request header reaches a warm stream.
fn schedule_warm_refill(
    runtime: &Handle,
    key: WarmStreamKey,
    uri: Uri,
    tls_config: &Arc<ClientConfig>,
    tcp_nodelay: TcpNodelay,
) {
    // Move the reservation into the task before its first poll so shutdown
    // releases the slot whether it is pending or has a ready stream.
    let Some(refill) = WarmRefill::reserve(key, tls_config) else {
        return;
    };
    let Ok(target) = Request::builder().uri(uri).body(()) else {
        return;
    };
    let route = refill.key.route.clone();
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
        let ready_at = Instant::now();
        let (consumed, taken) = oneshot::channel();
        if !refill.publish(WarmStream {
            stream,
            ready_at,
            consumed,
            _tls_config: tls_config,
        }) {
            return;
        }
        // Expiry and runtime shutdown still drop the exact slot. Claiming it closes the
        // sender, so the owner no longer sleeps for the original lifetime of the spare.
        let _ = timeout_at(ready_at + WARM_STREAM_MAX_AGE, taken).await;
    });
}

pub(crate) async fn connect(
    request: Request,
    config: WebSocketConfig,
    tls_config: Arc<ClientConfig>,
    proxy_route: OutboundProxyRoute,
    tcp_nodelay: TcpNodelay,
    direct_route_only: bool,
    deadline: Instant,
) -> Result<(ConnectionInner, bool, Response), WebSocketError> {
    connect_route(
        request,
        config,
        tls_config,
        proxy_route,
        tcp_nodelay,
        direct_route_only,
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
    direct_route_only: bool,
    deadline: Instant,
) -> Result<(ConnectionInner, bool, Response), WebSocketError> {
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
    let runtime = Handle::current();
    let mut routes = routes.into_iter().peekable();
    let (stream, proxied, warm_key) = loop {
        let route = routes.next().ok_or_else(invalid_proxy_config)?;
        let proxied = matches!(&route, OutboundProxyRoute::Proxy { no_proxy, .. }
            if !no_proxy.as_deref().is_some_and(|bypass| {
                proxy_bypasses_url(bypass, &request.uri().to_string())
            }));
        if direct_route_only {
            let direct = match &route {
                OutboundProxyRoute::Direct => true,
                OutboundProxyRoute::Proxy { no_proxy, .. } => no_proxy
                    .as_deref()
                    .is_some_and(|bypass| proxy_bypasses_url(bypass, &request.uri().to_string())),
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
        let now = Instant::now();
        if now >= deadline {
            return Err(dial_timeout("WebSocket transport setup timed out"));
        }
        let warm_key = warm_stream_key(runtime.id(), &request, &tls_config, &route, tcp_nodelay);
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
            break (stream, proxied, warm_key);
        }

        let remaining_routes = routes.len();
        let candidate_deadline = if remaining_routes == 0 {
            deadline
        } else {
            // A stalled candidate must leave time both for later routes and for the upgrade.
            let shares = u32::try_from(remaining_routes + 2).unwrap_or(u32::MAX);
            now + FALLBACK_TRANSPORT_MAX_TIME.min((deadline - now) / shares)
        };
        match timeout_at(
            candidate_deadline,
            connect_routed_stream(&request, &tls_config, route, tcp_nodelay, observer.as_ref()),
        )
        .await
        .unwrap_or_else(|_| Err(dial_timeout("WebSocket transport setup timed out")))
        {
            Ok(stream) => break (stream, proxied, warm_key),
            Err(error) if routes.peek().is_some()
                && !codex_http_client::is_permanent_connection_error(&error) => continue,
            Err(error) => return Err(error),
        }
    };

    // TCP, CONNECT and destination TLS have all succeeded before leaving the
    // candidate loop. Send the HTTP upgrade exactly once; never fail over on
    // an authorization/policy rejection or an ambiguous upgrade write.
    if Instant::now() >= deadline {
        return Err(dial_timeout("WebSocket upgrade timed out"));
    }
    let refill = warm_key.map(|key| (key, request.uri().clone()));
    let (stream, response) = observe_dial_interval(
        observer.as_ref(),
        "websocket_upgrade",
        "websocket_http_upgrade",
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
    let proxy_url = match route {
        OutboundProxyRoute::Direct => None,
        OutboundProxyRoute::Proxy { url, no_proxy } => {
            let bypass = no_proxy.as_deref().is_some_and(|no_proxy| {
                proxy_bypasses_url(no_proxy, &request.uri().to_string())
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
            let tunnel: Box<dyn AsyncIo> = if proxy.tls {
                let server_name = proxy_server_name(&proxy.config.host)?;
                let stream = observe_dial_interval(
                    observer,
                    "tls_handshake",
                    "websocket_proxy_tls",
                    TlsConnector::from(Arc::clone(tls_config)).connect(server_name, stream),
                )
                .await
                .map_err(WebSocketError::Io)?;
                Box::new(observe_dial_interval(
                    observer,
                    "proxy_connect",
                    "websocket_proxy_tunnel",
                    connect_via_proxy(stream, &proxy.config, host, port),
                )
                .await?)
            } else {
                Box::new(observe_dial_interval(
                    observer,
                    "proxy_connect",
                    "websocket_proxy_tunnel",
                    connect_tcp_via_proxy_with(stream, &proxy.config, host, port, || {
                        connect_tcp(proxy.config.authority(), tcp_nodelay, observer)
                    }),
                )
                .await?)
            };
            tunnel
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


#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    #[test]
    fn explicit_http_proxy_reaches_the_websocket_consumer() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(explicit_http_proxy());
    }

    async fn explicit_http_proxy() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let proxy = listener.local_addr().unwrap();
        let request = "ws://example.invalid:80/a"
            .into_client_request()
            .unwrap();
        let roots = rustls::RootCertStore::empty();
        let config = tokio_tungstenite::tungstenite::client::rustls_client_config(roots)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let connection = connect(
            request,
            WebSocketConfig::default(),
            Arc::new(config),
            OutboundProxyRoute::Proxy {
                url: format!("http://{proxy}"),
                no_proxy: None,
            },
            TcpNodelay::Enabled,
            false,
            deadline,
        );
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            assert!(request.starts_with(b"CONNECT example.invalid:80 HTTP/1.1\r\n"));
            stream
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            use futures::SinkExt;
            ws.send(tokio_tungstenite::tungstenite::Message::text("ready"))
                .await
                .unwrap();
        };
        timeout_at(deadline, async {
            let (connected, _) = futures::future::join(connection, server).await;
            let (mut stream, nodelay, response) = connected.unwrap();
            assert!(nodelay);
            assert_eq!(response.status().as_u16(), 101);
            use futures::StreamExt;
            let first = stream.next().await.unwrap().unwrap();
            assert_eq!(first.into_text().unwrap(), "ready");
        })
        .await
        .unwrap();
    }
}
