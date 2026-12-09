use std::error::Error as StdError;
use std::fmt;
use std::io;
use std::marker::PhantomData;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{self, Poll};
use std::time::Duration;

use futures_util::future::Either;
use http::uri::{Scheme, Uri};
use pin_project_lite::pin_project;
use socket2::TcpKeepalive;
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::Sleep;
use tracing::{debug, trace, warn};

use super::dns::{self, AddressBatches, GaiResolver, Resolution, Resolve, resolve};
use super::{Connected, Connection};
use crate::rt::TokioIo;

#[path = "staggered.rs"]
mod staggered;

/// A connector for the `http` scheme.
///
/// Performs DNS resolution in a thread pool, and then connects over TCP.
///
/// # Note
///
/// Sets the [`HttpInfo`](HttpInfo) value on responses, which includes
/// transport information such as the remote socket address used.
#[derive(Clone)]
pub struct HttpConnector<R = GaiResolver> {
    config: Arc<Config>,
    resolver: R,
}

/// Extra information about the transport when an HttpConnector is used.
///
/// # Example
///
/// ```
/// # fn doc(res: http::Response<()>) {
/// use hyper_util::client::legacy::connect::HttpInfo;
///
/// // res = http::Response
/// res
///     .extensions()
///     .get::<HttpInfo>()
///     .map(|info| {
///         println!("remote addr = {}", info.remote_addr());
///     });
/// # }
/// ```
///
/// # Note
///
/// If a different connector is used besides [`HttpConnector`](HttpConnector),
/// this value will not exist in the extensions. Consult that specific
/// connector to see what "extra" information it might provide to responses.
#[derive(Clone, Debug)]
pub struct HttpInfo {
    remote_addr: SocketAddr,
    local_addr: SocketAddr,
}

#[derive(Clone)]
struct Config {
    connect_timeout: Option<Duration>,
    enforce_http: bool,
    happy_eyeballs_timeout: Option<Duration>,
    tcp_fallback_budget: Option<Arc<Semaphore>>,
    tcp_keepalive_config: TcpKeepaliveConfig,
    local_address_ipv4: Option<Ipv4Addr>,
    local_address_ipv6: Option<Ipv6Addr>,
    nodelay: bool,
    reuse_address: bool,
    send_buffer_size: Option<usize>,
    recv_buffer_size: Option<usize>,
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    interface: Option<String>,
    #[cfg(any(
        target_os = "illumos",
        target_os = "ios",
        target_os = "macos",
        target_os = "solaris",
        target_os = "tvos",
        target_os = "visionos",
        target_os = "watchos",
    ))]
    interface: Option<std::ffi::CString>,
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    mark: Option<u32>,
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    tcp_user_timeout: Option<Duration>,
}

#[derive(Default, Debug, Clone, Copy)]
struct TcpKeepaliveConfig {
    disabled: bool,
    time: Option<Duration>,
    interval: Option<Duration>,
    retries: Option<u32>,
}

impl TcpKeepaliveConfig {
    /// Converts into a `socket2::TcpKeealive` if there is any keep alive configuration.
    fn into_tcpkeepalive(self) -> Option<TcpKeepalive> {
        if self.disabled {
            return None;
        }
        let mut dirty = false;
        let mut ka = TcpKeepalive::new();
        if let Some(time) = self.time {
            ka = ka.with_time(time);
            dirty = true
        }
        if let Some(interval) = self.interval {
            ka = Self::ka_with_interval(ka, interval, &mut dirty)
        };
        if let Some(retries) = self.retries {
            ka = Self::ka_with_retries(ka, retries, &mut dirty)
        };
        if dirty { Some(ka) } else { None }
    }

    #[cfg(
        // See https://docs.rs/socket2/0.5.8/src/socket2/lib.rs.html#511-525
        any(
            target_os = "android",
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "fuchsia",
            target_os = "illumos",
            target_os = "ios",
            target_os = "visionos",
            target_os = "linux",
            target_os = "macos",
            target_os = "netbsd",
            target_os = "tvos",
            target_os = "watchos",
            target_os = "windows",
        )
    )]
    fn ka_with_interval(ka: TcpKeepalive, interval: Duration, dirty: &mut bool) -> TcpKeepalive {
        *dirty = true;
        ka.with_interval(interval)
    }

    #[cfg(not(
         // See https://docs.rs/socket2/0.5.8/src/socket2/lib.rs.html#511-525
        any(
            target_os = "android",
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "fuchsia",
            target_os = "illumos",
            target_os = "ios",
            target_os = "visionos",
            target_os = "linux",
            target_os = "macos",
            target_os = "netbsd",
            target_os = "tvos",
            target_os = "watchos",
            target_os = "windows",
        )
    ))]
    fn ka_with_interval(ka: TcpKeepalive, _: Duration, _: &mut bool) -> TcpKeepalive {
        ka // no-op as keepalive interval is not supported on this platform
    }

    #[cfg(
        // See https://docs.rs/socket2/0.5.8/src/socket2/lib.rs.html#557-570
        any(
            target_os = "android",
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "fuchsia",
            target_os = "illumos",
            target_os = "ios",
            target_os = "visionos",
            target_os = "linux",
            target_os = "macos",
            target_os = "netbsd",
            target_os = "tvos",
            target_os = "watchos",
        )
    )]
    fn ka_with_retries(ka: TcpKeepalive, retries: u32, dirty: &mut bool) -> TcpKeepalive {
        *dirty = true;
        ka.with_retries(retries)
    }

    #[cfg(not(
        // See https://docs.rs/socket2/0.5.8/src/socket2/lib.rs.html#557-570
        any(
            target_os = "android",
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "fuchsia",
            target_os = "illumos",
            target_os = "ios",
            target_os = "visionos",
            target_os = "linux",
            target_os = "macos",
            target_os = "netbsd",
            target_os = "tvos",
            target_os = "watchos",
        )
    ))]
    fn ka_with_retries(ka: TcpKeepalive, _: u32, _: &mut bool) -> TcpKeepalive {
        ka // no-op as keepalive retries is not supported on this platform
    }
}

// ===== impl HttpConnector =====

impl HttpConnector {
    /// Construct a new HttpConnector.
    pub fn new() -> HttpConnector {
        HttpConnector::new_with_resolver(GaiResolver::new())
    }
}

impl<R> HttpConnector<R> {
    /// Construct a new HttpConnector.
    ///
    /// Takes a [`Resolver`](crate::client::legacy::connect::dns#resolvers-are-services) to handle DNS lookups.
    pub fn new_with_resolver(resolver: R) -> HttpConnector<R> {
        HttpConnector {
            config: Arc::new(Config {
                connect_timeout: None,
                enforce_http: true,
                happy_eyeballs_timeout: Some(Duration::from_millis(300)),
                tcp_fallback_budget: None,
                tcp_keepalive_config: TcpKeepaliveConfig::default(),
                local_address_ipv4: None,
                local_address_ipv6: None,
                nodelay: false,
                reuse_address: false,
                send_buffer_size: None,
                recv_buffer_size: None,
                #[cfg(any(
                    target_os = "android",
                    target_os = "fuchsia",
                    target_os = "illumos",
                    target_os = "ios",
                    target_os = "linux",
                    target_os = "macos",
                    target_os = "solaris",
                    target_os = "tvos",
                    target_os = "visionos",
                    target_os = "watchos",
                ))]
                interface: None,
                #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
                mark: None,
                #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
                tcp_user_timeout: None,
            }),
            resolver,
        }
    }

    /// Option to enforce all `Uri`s have the `http` scheme.
    ///
    /// Enabled by default.
    #[inline]
    pub fn enforce_http(&mut self, is_enforced: bool) {
        self.config_mut().enforce_http = is_enforced;
    }

    /// Set that all sockets have `SO_KEEPALIVE` set with the supplied duration
    /// to remain idle before sending TCP keepalive probes.
    ///
    /// If `None`, keepalive is disabled even if an interval or retry count is set.
    ///
    /// Default is `None`.
    #[inline]
    pub fn set_keepalive(&mut self, time: Option<Duration>) {
        let config = &mut self.config_mut().tcp_keepalive_config;
        config.disabled = time.is_none();
        config.time = time;
    }

    /// Set the duration between two successive TCP keepalive retransmissions,
    /// if acknowledgement to the previous keepalive transmission is not received.
    #[inline]
    pub fn set_keepalive_interval(&mut self, interval: Option<Duration>) {
        self.config_mut().tcp_keepalive_config.interval = interval;
    }

    /// Set the number of retransmissions to be carried out before declaring that remote end is not available.
    #[inline]
    pub fn set_keepalive_retries(&mut self, retries: Option<u32>) {
        self.config_mut().tcp_keepalive_config.retries = retries;
    }

    /// Set that all sockets have `SO_NODELAY` set to the supplied value `nodelay`.
    ///
    /// Default is `false`.
    #[inline]
    pub fn set_nodelay(&mut self, nodelay: bool) {
        self.config_mut().nodelay = nodelay;
    }

    /// Sets the value of the SO_SNDBUF option on the socket.
    #[inline]
    pub fn set_send_buffer_size(&mut self, size: Option<usize>) {
        self.config_mut().send_buffer_size = size;
    }

    /// Sets the value of the SO_RCVBUF option on the socket.
    #[inline]
    pub fn set_recv_buffer_size(&mut self, size: Option<usize>) {
        self.config_mut().recv_buffer_size = size;
    }

    /// Set that all sockets are bound to the configured address before connection.
    ///
    /// If `None`, the sockets will not be bound.
    ///
    /// Default is `None`.
    #[inline]
    pub fn set_local_address(&mut self, addr: Option<IpAddr>) {
        let (v4, v6) = match addr {
            Some(IpAddr::V4(a)) => (Some(a), None),
            Some(IpAddr::V6(a)) => (None, Some(a)),
            _ => (None, None),
        };

        let cfg = self.config_mut();

        cfg.local_address_ipv4 = v4;
        cfg.local_address_ipv6 = v6;
    }

    /// Set that all sockets are bound to the configured IPv4 or IPv6 address (depending on host's
    /// preferences) before connection.
    #[inline]
    pub fn set_local_addresses(&mut self, addr_ipv4: Ipv4Addr, addr_ipv6: Ipv6Addr) {
        let cfg = self.config_mut();

        cfg.local_address_ipv4 = Some(addr_ipv4);
        cfg.local_address_ipv6 = Some(addr_ipv6);
    }

    /// Set the connect timeout.
    ///
    /// If a domain resolves to multiple IP addresses, the timeout will be
    /// evenly divided across the eligible addresses. This timeout applies to TCP
    /// attempts only, not DNS resolution.
    ///
    /// Default is `None`.
    #[inline]
    pub fn set_connect_timeout(&mut self, dur: Option<Duration>) {
        self.config_mut().connect_timeout = dur;
    }

    /// Set timeout for [RFC 6555 (Happy Eyeballs)][RFC 6555] algorithm.
    ///
    /// If hostname resolves to both IPv4 and IPv6 addresses and connection
    /// cannot be established using preferred address family before timeout
    /// elapses, then connector will in parallel attempt connection using other
    /// address family.
    ///
    /// If `None`, parallel connection attempts are disabled.
    ///
    /// Default is 300 milliseconds.
    ///
    /// [RFC 6555]: https://tools.ietf.org/html/rfc6555
    #[inline]
    pub fn set_happy_eyeballs_timeout(&mut self, dur: Option<Duration>) {
        self.config_mut().happy_eyeballs_timeout = dur;
    }

    /// Share the new-connection budget with speculative TCP dials after complete DNS lookups.
    ///
    /// The caller must hold one permit for the connection until establishment
    /// completes. A staggered fallback uses another permit only while its TCP
    /// dial is live. Waiting for spare capacity does not stop the original
    /// dial from progressing. Without a shared budget, the existing family-based
    /// scheduling is unchanged.
    pub fn set_tcp_fallback_budget(&mut self, budget: Arc<Semaphore>) {
        self.config_mut().tcp_fallback_budget = Some(budget);
    }

    /// Set that all socket have `SO_REUSEADDR` set to the supplied value `reuse_address`.
    ///
    /// Default is `false`.
    #[inline]
    pub fn set_reuse_address(&mut self, reuse_address: bool) -> &mut Self {
        self.config_mut().reuse_address = reuse_address;
        self
    }

    /// Sets the name of the interface to bind sockets produced by this
    /// connector.
    ///
    /// On Linux, this sets the `SO_BINDTODEVICE` option on this socket (see
    /// [`man 7 socket`] for details). On macOS (and macOS-derived systems like
    /// iOS), illumos, and Solaris, this will instead use the `IP_BOUND_IF`
    /// socket option (see [`man 7p ip`]).
    ///
    /// If a socket is bound to an interface, only packets received from that particular
    /// interface are processed by the socket. Note that this only works for some socket
    /// types, particularly `AF_INET`` sockets.
    ///
    /// On Linux it can be used to specify a [VRF], but the binary needs
    /// to either have `CAP_NET_RAW` or to be run as root.
    ///
    /// This function is only available on the following operating systems:
    /// - Linux, including Android
    /// - Fuchsia
    /// - illumos and Solaris
    /// - macOS, iOS, visionOS, watchOS, and tvOS
    ///
    /// [VRF]: https://www.kernel.org/doc/Documentation/networking/vrf.txt
    /// [`man 7 socket`]: https://man7.org/linux/man-pages/man7/socket.7.html
    /// [`man 7p ip`]: https://docs.oracle.com/cd/E86824_01/html/E54777/ip-7p.html
    #[cfg(any(
        target_os = "android",
        target_os = "fuchsia",
        target_os = "illumos",
        target_os = "ios",
        target_os = "linux",
        target_os = "macos",
        target_os = "solaris",
        target_os = "tvos",
        target_os = "visionos",
        target_os = "watchos",
    ))]
    #[inline]
    pub fn set_interface<S: Into<String>>(&mut self, interface: S) -> &mut Self {
        let interface = interface.into();
        #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
        {
            self.config_mut().interface = Some(interface);
        }
        #[cfg(not(any(target_os = "android", target_os = "fuchsia", target_os = "linux")))]
        {
            let interface = std::ffi::CString::new(interface)
                .expect("interface name should not have nulls in it");
            self.config_mut().interface = Some(interface);
        }
        self
    }

    /// Sets the mark on sockets produced by this connector.
    ///
    /// This sets the `SO_MARK` option on the socket (see [`man 7 socket`]
    /// for details). The mark can be matched by policy routing rules and
    /// packet filters.
    ///
    /// Setting the mark requires the binary to either have `CAP_NET_ADMIN`
    /// or to be run as root.
    ///
    /// This function is only available on the following operating systems:
    /// - Linux, including Android
    /// - Fuchsia
    ///
    /// [`man 7 socket`]: https://man7.org/linux/man-pages/man7/socket.7.html
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    #[inline]
    pub fn set_mark(&mut self, mark: Option<u32>) {
        self.config_mut().mark = mark;
    }

    /// Sets the value of the TCP_USER_TIMEOUT option on the socket.
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    #[inline]
    pub fn set_tcp_user_timeout(&mut self, time: Option<Duration>) {
        self.config_mut().tcp_user_timeout = time;
    }

    // private

    fn config_mut(&mut self) -> &mut Config {
        // If the are HttpConnector clones, this will clone the inner
        // config. So mutating the config won't ever affect previous
        // clones.
        Arc::make_mut(&mut self.config)
    }
}

static INVALID_NOT_HTTP: &str = "invalid URL, scheme is not http";
static INVALID_MISSING_SCHEME: &str = "invalid URL, scheme is missing";
static INVALID_MISSING_HOST: &str = "invalid URL, host is missing";

// R: Debug required for now to allow adding it to debug output later...
impl<R: fmt::Debug> fmt::Debug for HttpConnector<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpConnector").finish()
    }
}

impl<R> tower_service::Service<Uri> for HttpConnector<R>
where
    R: Resolve + Clone + Send + Sync + 'static,
    R::Future: Send,
{
    type Response = TokioIo<TcpStream>;
    type Error = ConnectError;
    type Future = HttpConnecting<R>;

    fn poll_ready(&mut self, _cx: &mut task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        // Only DNS destinations need resolver readiness. call_async acquires it
        // on the same resolver instance that will start the lookup.
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, dst: Uri) -> Self::Future {
        let mut self_ = self.clone();
        HttpConnecting {
            fut: Box::pin(async move { self_.call_async(dst).await }),
            _marker: PhantomData,
        }
    }
}

fn get_host_port<'u>(config: &Config, dst: &'u Uri) -> Result<(&'u str, u16), ConnectError> {
    trace!(
        "Http::connect; scheme={:?}, host={:?}, port={:?}",
        dst.scheme(),
        dst.host(),
        dst.port(),
    );

    if config.enforce_http {
        if dst.scheme() != Some(&Scheme::HTTP) {
            return Err(ConnectError {
                msg: INVALID_NOT_HTTP,
                addr: None,
                cause: None,
            });
        }
    } else if dst.scheme().is_none() {
        return Err(ConnectError {
            msg: INVALID_MISSING_SCHEME,
            addr: None,
            cause: None,
        });
    }

    let host = match dst.host() {
        Some(s) => s,
        None => {
            return Err(ConnectError {
                msg: INVALID_MISSING_HOST,
                addr: None,
                cause: None,
            });
        }
    };
    let port = match dst.port() {
        Some(port) => port.as_u16(),
        None => {
            if dst.scheme() == Some(&Scheme::HTTPS) {
                443
            } else {
                80
            }
        }
    };

    Ok((host, port))
}

impl<R> HttpConnector<R>
where
    R: Resolve,
{
    async fn call_async(&mut self, dst: Uri) -> Result<TokioIo<TcpStream>, ConnectError> {
        let config = &self.config;

        let (host, port) = get_host_port(config, &dst)?;
        let host = crate::client::strip_ipv6_brackets(host);

        // If the host is already an IP addr (v4 or v6),
        // skip resolving the dns and start connecting right away.
        let sock = if let Some(addrs) = dns::SocketAddrs::try_parse(host, port) {
            ConnectingTcp::new(addrs, config).connect().await?
        } else {
            let observation = crate::kd4_timing::Span::start("dns_lookup");
            let explicit_port = dst.port().is_some();
            // Consume a resolver-specific error before awaiting either lookup path.
            // Custom resolvers need not make their error or address iterator Send.
            let resolution = match resolve(&mut self.resolver, dns::Name::new(host.into())).await {
                Ok(resolution) => resolution,
                Err(error) => {
                    observation.finish(false);
                    return Err(ConnectError::dns(error));
                }
            };
            match resolution {
                Resolution::Complete(lookup) => {
                    let addrs = {
                        let result = lookup.await;
                        observation.finish(result.is_ok());
                        let addrs = result.map_err(ConnectError::dns)?.map(|mut addr| {
                            set_port(&mut addr, port, explicit_port);
                            addr
                        });
                        dns::SocketAddrs::new(addrs.collect())
                    };
                    connect_resolved(addrs, config).await?
                }
                Resolution::Streaming(batches) => {
                    connect_batches(batches, observation, config, port, explicit_port).await?
                }
            }
        };

        if let Err(e) = sock.set_nodelay(config.nodelay) {
            warn!("tcp set_nodelay error: {}", e);
        }

        Ok(TokioIo::new_observed_socket(sock))
    }
}

impl Connection for TcpStream {
    fn connected(&self) -> Connected {
        let connected = Connected::new();
        if let (Ok(remote_addr), Ok(local_addr)) = (self.peer_addr(), self.local_addr()) {
            connected.extra(HttpInfo {
                remote_addr,
                local_addr,
            })
        } else {
            connected
        }
    }
}

#[cfg(unix)]
impl Connection for tokio::net::UnixStream {
    fn connected(&self) -> Connected {
        Connected::new()
    }
}

#[cfg(windows)]
impl Connection for tokio::net::windows::named_pipe::NamedPipeClient {
    fn connected(&self) -> Connected {
        Connected::new()
    }
}

// Implement `Connection` for generic `TokioIo<T>` so that external crates can
// implement their own `HttpConnector` with `TokioIo<CustomTcpStream>`.
impl<T> Connection for TokioIo<T>
where
    T: Connection,
{
    fn connected(&self) -> Connected {
        self.inner().connected()
    }
}

impl HttpInfo {
    /// Get the remote address of the transport used.
    pub fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    /// Get the local address of the transport used.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

pin_project! {
    // Not publicly exported (so missing_docs doesn't trigger).
    //
    // We return this `Future` instead of the `Pin<Box<dyn Future>>` directly
    // so that users don't rely on it fitting in a `Pin<Box<dyn Future>>` slot
    // (and thus we can change the type in the future).
    #[must_use = "futures do nothing unless polled"]
    #[allow(missing_debug_implementations)]
    pub struct HttpConnecting<R> {
        #[pin]
        fut: BoxConnecting,
        _marker: PhantomData<R>,
    }
}

type ConnectResult = Result<TokioIo<TcpStream>, ConnectError>;
type BoxConnecting = Pin<Box<dyn Future<Output = ConnectResult> + Send>>;

impl<R: Resolve> Future for HttpConnecting<R> {
    type Output = ConnectResult;

    fn poll(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        self.project().fut.poll(cx)
    }
}

// Not publicly exported (so missing_docs doesn't trigger).
pub struct ConnectError {
    msg: &'static str,
    addr: Option<SocketAddr>,
    cause: Option<Box<dyn StdError + Send + Sync>>,
}

impl ConnectError {
    fn new<E>(msg: &'static str, cause: E) -> ConnectError
    where
        E: Into<Box<dyn StdError + Send + Sync>>,
    {
        ConnectError {
            msg,
            addr: None,
            cause: Some(cause.into()),
        }
    }

    fn dns<E>(cause: E) -> ConnectError
    where
        E: Into<Box<dyn StdError + Send + Sync>>,
    {
        ConnectError::new("dns error", cause)
    }

    fn m<E>(msg: &'static str) -> impl FnOnce(E) -> ConnectError
    where
        E: Into<Box<dyn StdError + Send + Sync>>,
    {
        move |cause| ConnectError::new(msg, cause)
    }
}

impl fmt::Debug for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut b = f.debug_tuple("ConnectError");
        b.field(&self.msg);
        if let Some(ref addr) = self.addr {
            b.field(addr);
        }
        if let Some(ref cause) = self.cause {
            b.field(cause);
        }
        b.finish()
    }
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.msg)
    }
}

impl StdError for ConnectError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.cause.as_ref().map(|e| &**e as _)
    }
}

async fn connect_resolved(
    addrs: dns::SocketAddrs,
    config: &Config,
) -> Result<TcpStream, ConnectError> {
    let (Some(delay), Some(budget)) = (config.happy_eyeballs_timeout, &config.tcp_fallback_budget)
    else {
        return ConnectingTcp::new(addrs, config).connect().await;
    };
    let eligible =
        addrs.filter_by_local_address(config.local_address_ipv4, config.local_address_ipv6);
    let len = eligible.len();
    if len <= 1 {
        return ConnectingTcp::new(eligible, config).connect().await;
    }
    let timeout = per_address_timeout(config.connect_timeout, len);
    let (mut preferred, mut other) = eligible.split_by_preference();
    let order = (0..len).map(move |attempt| {
        if attempt % 2 == 0 {
            preferred.next().or_else(|| other.next())
        } else {
            other.next().or_else(|| preferred.next())
        }
        .expect("split preserves the eligible address count")
    });
    staggered::connect(order, delay, budget, |addr| async move {
        debug!("connecting to {}", addr);
        connect(&addr, config, timeout).await.map_err(|mut error| {
            error.addr = Some(addr);
            error
        })
    })
    .await
    .map_err(|error| error.unwrap_or_else(no_usable_address))
}

fn per_address_timeout(timeout: Option<Duration>, len: usize) -> Option<Duration> {
    timeout.and_then(|timeout| timeout.checked_div(len.try_into().unwrap_or(u32::MAX)))
}

fn no_usable_address() -> ConnectError {
    ConnectError::new(
        "tcp connect error",
        io::Error::new(io::ErrorKind::NotConnected, "Network unreachable"),
    )
}

struct ConnectingTcp<'a> {
    preferred: ConnectingTcpRemote,
    fallback: Option<ConnectingTcpFallback>,
    config: &'a Config,
}

impl<'a> ConnectingTcp<'a> {
    fn new(remote_addrs: dns::SocketAddrs, config: &'a Config) -> Self {
        let remote_addrs = remote_addrs.filter_by_local_address(
            config.local_address_ipv4,
            config.local_address_ipv6,
        );
        let connect_timeout = per_address_timeout(config.connect_timeout, remote_addrs.len());

        let (preferred, fallback) = if let Some(delay) = config.happy_eyeballs_timeout {
            let (preferred, fallback) = remote_addrs.split_by_preference();
            let fallback = (!fallback.is_empty()).then(|| ConnectingTcpFallback {
                delay: tokio::time::sleep(delay),
                remote: ConnectingTcpRemote::new(fallback, connect_timeout),
            });
            (preferred, fallback)
        } else {
            (remote_addrs, None)
        };

        Self {
            preferred: ConnectingTcpRemote::new(preferred, connect_timeout),
            fallback,
            config,
        }
    }
}

struct ConnectingTcpFallback {
    delay: Sleep,
    remote: ConnectingTcpRemote,
}

struct ConnectingTcpRemote {
    addrs: dns::SocketAddrs,
    connect_timeout: Option<Duration>,
}

impl ConnectingTcpRemote {
    fn new(addrs: dns::SocketAddrs, connect_timeout: Option<Duration>) -> Self {
        Self {
            addrs,
            connect_timeout,
        }
    }
}

impl ConnectingTcpRemote {
    async fn connect(&mut self, config: &Config) -> Result<TcpStream, ConnectError> {
        let mut err = None;
        for addr in &mut self.addrs {
            debug!("connecting to {}", addr);
            match connect(&addr, config, self.connect_timeout).await {
                Ok(tcp) => {
                    debug!("connected to {}", addr);
                    return Ok(tcp);
                }
                Err(mut e) => {
                    trace!("connect error for {}: {:?}", addr, e);
                    e.addr = Some(addr);
                    // only return the first error, we assume it's the most relevant
                    if err.is_none() {
                        err = Some(e);
                    }
                }
            }
        }

        match err {
            Some(e) => Err(e),
            None => Err(no_usable_address()),
        }
    }
}

fn bind_local_address(
    socket: &socket2::Socket,
    dst_addr: &SocketAddr,
    local_addr_ipv4: &Option<Ipv4Addr>,
    local_addr_ipv6: &Option<Ipv6Addr>,
) -> io::Result<()> {
    match (*dst_addr, local_addr_ipv4, local_addr_ipv6) {
        (SocketAddr::V4(_), Some(addr), _) => {
            socket.bind(&SocketAddr::new((*addr).into(), 0).into())?;
        }
        (SocketAddr::V6(_), _, Some(addr)) => {
            socket.bind(&SocketAddr::new((*addr).into(), 0).into())?;
        }
        _ => {
            if cfg!(windows) {
                // Windows requires a socket be bound before calling connect
                let any: SocketAddr = match *dst_addr {
                    SocketAddr::V4(_) => ([0, 0, 0, 0], 0).into(),
                    SocketAddr::V6(_) => ([0, 0, 0, 0, 0, 0, 0, 0], 0).into(),
                };
                socket.bind(&any.into())?;
            }
        }
    }

    Ok(())
}

async fn connect(
    addr: &SocketAddr,
    config: &Config,
    connect_timeout: Option<Duration>,
) -> Result<TcpStream, ConnectError> {
    // TODO(eliza): if Tokio's `TcpSocket` gains support for setting the
    // keepalive timeout, it would be nice to use that instead of socket2,
    // and avoid the unsafe `into_raw_fd`/`from_raw_fd` dance...
    use socket2::{Domain, Protocol, Socket, Type};

    let domain = Domain::for_address(*addr);
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))
        .map_err(ConnectError::m("tcp open error"))?;

    // When constructing a Tokio `TcpSocket` from a raw fd/socket, the user is
    // responsible for ensuring O_NONBLOCK is set.
    socket
        .set_nonblocking(true)
        .map_err(ConnectError::m("tcp set_nonblocking error"))?;

    if let Some(tcp_keepalive) = &config.tcp_keepalive_config.into_tcpkeepalive() {
        if let Err(e) = socket.set_tcp_keepalive(tcp_keepalive) {
            warn!("tcp set_keepalive error: {}", e);
        }
    }

    // That this only works for some socket types, particularly AF_INET sockets.
    #[cfg(any(
        target_os = "android",
        target_os = "fuchsia",
        target_os = "illumos",
        target_os = "ios",
        target_os = "linux",
        target_os = "macos",
        target_os = "solaris",
        target_os = "tvos",
        target_os = "visionos",
        target_os = "watchos",
    ))]
    if let Some(interface) = &config.interface {
        // On Linux-like systems, set the interface to bind using
        // `SO_BINDTODEVICE`.
        #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
        socket
            .bind_device(Some(interface.as_bytes()))
            .map_err(ConnectError::m("tcp bind interface error"))?;

        // On macOS-like and Solaris-like systems, we instead use `IP_BOUND_IF`.
        // This socket option desires an integer index for the interface, so we
        // must first determine the index of the requested interface name using
        // `if_nametoindex`.
        #[cfg(any(
            target_os = "illumos",
            target_os = "ios",
            target_os = "macos",
            target_os = "solaris",
            target_os = "tvos",
            target_os = "visionos",
            target_os = "watchos",
        ))]
        {
            let idx = unsafe { libc::if_nametoindex(interface.as_ptr()) };
            let idx = std::num::NonZeroU32::new(idx).ok_or_else(|| {
                // If the index is 0, check errno and return an I/O error.
                ConnectError::new(
                    "error converting interface name to index",
                    io::Error::last_os_error(),
                )
            })?;
            // Different setsockopt calls are necessary depending on whether the
            // address is IPv4 or IPv6.
            match addr {
                SocketAddr::V4(_) => socket.bind_device_by_index_v4(Some(idx)),
                SocketAddr::V6(_) => socket.bind_device_by_index_v6(Some(idx)),
            }
            .map_err(ConnectError::m("tcp bind interface error"))?;
        }
    }

    // On Linux-like systems, set the packet mark using `SO_MARK`.
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    if let Some(mark) = config.mark {
        socket
            .set_mark(mark)
            .map_err(ConnectError::m("tcp set_mark error"))?;
    }

    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    if let Some(tcp_user_timeout) = &config.tcp_user_timeout {
        if let Err(e) = socket.set_tcp_user_timeout(Some(*tcp_user_timeout)) {
            warn!("tcp set_tcp_user_timeout error: {}", e);
        }
    }

    bind_local_address(
        &socket,
        addr,
        &config.local_address_ipv4,
        &config.local_address_ipv6,
    )
    .map_err(ConnectError::m("tcp bind local error"))?;

    // Convert the `Socket` to a Tokio `TcpSocket`.
    let socket = TcpSocket::from_std_stream(socket.into());

    if config.reuse_address {
        if let Err(e) = socket.set_reuseaddr(true) {
            warn!("tcp set_reuse_address error: {}", e);
        }
    }

    if let Some(size) = config.send_buffer_size {
        if let Err(e) = socket.set_send_buffer_size(size.try_into().unwrap_or(u32::MAX)) {
            warn!("tcp set_buffer_size error: {}", e);
        }
    }

    if let Some(size) = config.recv_buffer_size {
        if let Err(e) = socket.set_recv_buffer_size(size.try_into().unwrap_or(u32::MAX)) {
            warn!("tcp set_recv_buffer_size error: {}", e);
        }
    }

    let connect = socket.connect(*addr);
    let observation = crate::kd4_timing::Span::start("tcp_connect");
    let result = match connect_timeout {
        Some(dur) => match tokio::time::timeout(dur, connect).await {
            Ok(Ok(s)) => Ok(s),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(io::Error::new(io::ErrorKind::TimedOut, e)),
        },
        None => connect.await,
    }
    .map_err(ConnectError::m("tcp connect error"));
    observation.finish(result.is_ok());
    result
}

impl ConnectingTcp<'_> {
    async fn connect(mut self) -> Result<TcpStream, ConnectError> {
        match self.fallback {
            None => self.preferred.connect(self.config).await,
            Some(mut fallback) => {
                let preferred_fut = pin!(self.preferred.connect(self.config));
                let fallback_fut = pin!(fallback.remote.connect(self.config));
                let fallback_delay = pin!(fallback.delay);

                let (result, future) =
                    match futures_util::future::select(preferred_fut, fallback_delay).await {
                        Either::Left((result, _fallback_delay)) => {
                            (result, Either::Right(fallback_fut))
                        }
                        Either::Right(((), preferred_fut)) => {
                            // Delay is done, start polling both the preferred and the fallback
                            futures_util::future::select(preferred_fut, fallback_fut)
                                .await
                                .factor_first()
                        }
                    };

                if result.is_err() {
                    // Fallback to the remaining future (could be preferred or fallback)
                    // if we get an error
                    future.await
                } else {
                    result
                }
            }
        }
    }
}

// Streaming lookups supply at most one batch per address family. Race the first
// batch against arrival of the other without dropping either future.
async fn connect_batches(
    mut batches: AddressBatches,
    observation: crate::kd4_timing::Span,
    config: &Config,
    port: u16,
    explicit_port: bool,
) -> Result<TcpStream, ConnectError> {
    let mut observation = Some(observation);
    let mut next = async || {
        loop {
            let batch = batches.next().await;
            // A batch makes some addresses available, not the whole lookup
            // complete. If TCP wins before the resolver terminates, dropping
            // the span records an abandoned lookup without delaying the dial.
            if matches!(&batch, None | Some(Err(_))) {
                if let Some(observation) = observation.take() {
                    observation.finish(batch.is_none());
                }
            }
            let Some(batch) = batch else {
                return Ok::<_, ConnectError>(None);
            };
            let addrs = batch.map_err(ConnectError::dns)?.map(|mut addr| {
                set_port(&mut addr, port, explicit_port);
                addr
            });
            let addrs = dns::SocketAddrs::new(addrs.collect()).filter_by_local_address(
                config.local_address_ipv4,
                config.local_address_ipv6,
            );
            if !addrs.is_empty() {
                // The total count isn't known yet. The caller's connection
                // deadline still covers DNS and both batches.
                let timeout = per_address_timeout(config.connect_timeout, addrs.len());
                return Ok(Some(ConnectingTcpRemote::new(addrs, timeout)));
            }
        }
    };
    let Some(mut first) = next().await? else {
        return ConnectingTcp::new(dns::SocketAddrs::new(Vec::new()), config)
            .connect()
            .await;
    };

    let deadline = config
        .happy_eyeballs_timeout
        .map(|delay| tokio::time::Instant::now() + delay);
    let preferred = pin!(first.connect(config));
    let arrival = pin!(next());
    match futures_util::future::select(preferred, arrival).await {
        Either::Left((Ok(socket), _)) => Ok(socket),
        Either::Left((Err(error), arrival)) => match arrival.await? {
            Some(mut late) => late.connect(config).await,
            None => Err(error),
        },
        Either::Right((Ok(None), preferred)) => preferred.await,
        Either::Right((Err(error), _)) => Err(error),
        Either::Right((Ok(Some(mut late)), preferred)) => {
            let Some(deadline) = deadline else {
                return match preferred.await {
                    Ok(socket) => Ok(socket),
                    Err(_) => late.connect(config).await,
                };
            };
            let fallback_delay = pin!(tokio::time::sleep_until(deadline));
            let fallback = pin!(async move { late.connect(config).await });
            let (result, remaining) =
                match futures_util::future::select(preferred, fallback_delay).await {
                    Either::Left((result, _)) => (result, Either::Left(fallback)),
                    Either::Right(((), preferred)) => {
                        futures_util::future::select(preferred, fallback)
                            .await
                            .factor_first()
                    }
                };
            if result.is_err() {
                remaining.await
            } else {
                result
            }
        }
    }
}

/// Respect explicit ports in the URI, if none, either
/// keep non `0` ports resolved from a custom dns resolver,
/// or use the default port for the scheme.
fn set_port(addr: &mut SocketAddr, host_port: u16, explicit: bool) {
    if explicit || addr.port() == 0 {
        addr.set_port(host_port)
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::{Ready, ready};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::net::TcpListener;
    use tower_service::Service;

    struct Resolver {
        reserved: Arc<AtomicBool>,
        owns: bool,
        addresses: Vec<SocketAddr>,
    }

    impl Clone for Resolver {
        fn clone(&self) -> Self {
            Self {
                reserved: self.reserved.clone(),
                owns: false,
                addresses: self.addresses.clone(),
            }
        }
    }

    impl Drop for Resolver {
        fn drop(&mut self) {
            if self.owns {
                self.reserved.store(false, Ordering::SeqCst);
            }
        }
    }

    impl Service<dns::Name> for Resolver {
        type Response = std::vec::IntoIter<SocketAddr>;
        type Error = io::Error;
        type Future = Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(&mut self, _: &mut task::Context<'_>) -> Poll<Result<(), Self::Error>> {
            if self.owns || !self.reserved.swap(true, Ordering::SeqCst) {
                self.owns = true;
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        }

        fn call(&mut self, _: dns::Name) -> Self::Future {
            assert!(self.owns, "call requires a reservation on this resolver");
            self.owns = false;
            self.reserved.store(false, Ordering::SeqCst);
            ready(Ok(self.addresses.clone().into_iter()))
        }
    }

    #[tokio::test]
    async fn connector_can_use_the_second_streamed_address_batch() {
        let preferred = tokio::net::TcpSocket::new_v6().unwrap();
        preferred.bind("[::1]:0".parse().unwrap()).unwrap();
        let first = preferred.local_addr().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second = listener.local_addr().unwrap();
        // The first port remains owned and bound, but isn't accepting connections.
        let mut endpoints = [first, second].into_iter();
        let batches = AddressBatches::from_poll_fn(move |_| {
            Poll::Ready(endpoints.next().map(|address| {
                let addresses = Box::new(std::iter::once(address)) as Box<dyn Iterator<Item = _> + Send>;
                Ok(addresses)
            }))
        });

        let mut connector = HttpConnector::new();
        connector.set_happy_eyeballs_timeout(Some(Duration::ZERO));
        let socket = tokio::time::timeout(
            Duration::from_secs(2),
            connect_batches(
                batches,
                crate::kd4_timing::Span::start("dns_lookup"),
                &connector.config,
                80,
                false,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(socket.peer_addr().unwrap(), second);
    }

    #[tokio::test]
    async fn connector_reserves_dns_on_the_call_instance_and_skips_it_for_ips() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let reserved = Arc::new(AtomicBool::new(false));
        let mut connector = HttpConnector::new_with_resolver(Resolver {
            reserved: reserved.clone(),
            owns: false,
            addresses: vec![addr],
        });

        let limit = Duration::from_secs(2);
        tokio::time::timeout(limit, std::future::poll_fn(|cx| connector.poll_ready(cx)))
            .await.unwrap().unwrap();
        let stream = tokio::time::timeout(
            limit, connector.call(Uri::from_static("http://example.test/")),
        ).await.unwrap().unwrap();
        assert_eq!(stream.inner().peer_addr().unwrap(), addr);
        assert!(!reserved.swap(true, Ordering::SeqCst));

        tokio::time::timeout(limit, std::future::poll_fn(|cx| connector.poll_ready(cx)))
            .await.unwrap().unwrap();
        let stream = tokio::time::timeout(
            limit, connector.call(format!("http://{addr}/").parse().unwrap()),
        ).await.unwrap().unwrap();
        assert_eq!(stream.inner().peer_addr().unwrap(), addr);
    }

    #[tokio::test]
    async fn local_family_filter_and_timeout_split_do_not_depend_on_racing() {
        let addresses = [
            "[::1]:80".parse::<SocketAddr>().unwrap(),
            "127.0.0.1:80".parse().unwrap(),
            "127.0.0.2:80".parse().unwrap(),
        ];
        let total = Duration::from_millis(120);
        for delay in [None, Some(Duration::ZERO), Some(total), Some(total * 2)] {
            let mut connector = HttpConnector::new();
            connector.set_connect_timeout(Some(total));
            connector.set_happy_eyeballs_timeout(delay);
            let config = &connector.config;
            let connecting = ConnectingTcp::new(dns::SocketAddrs::new(addresses.to_vec()), config);
            assert_eq!(connecting.preferred.connect_timeout, Some(total / 3));
            assert_eq!(connecting.fallback.is_some(), delay.is_some());
            if let Some(fallback) = connecting.fallback {
                assert_eq!(fallback.remote.connect_timeout, Some(total / 3));
            }

            for local in [IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST)] {
                connector.set_local_address(Some(local));
                let connecting =
                    ConnectingTcp::new(dns::SocketAddrs::new(addresses.to_vec()), &connector.config);
                assert!(connecting.fallback.is_none());
                let eligible: Vec<_> = connecting.preferred.addrs.collect();
                assert!(!eligible.is_empty());
                assert!(eligible.iter().all(|addr| addr.is_ipv4() == local.is_ipv4()));
            }
        }
    }

    #[tokio::test]
    async fn setup_error_does_not_skip_later_address() {
        let listener = TcpListener::bind("[::1]:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut connector = HttpConnector::new();
        connector.set_local_addresses(Ipv4Addr::new(192, 0, 2, 100), Ipv6Addr::LOCALHOST);
        connector.set_happy_eyeballs_timeout(None);
        let first = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), addr.port());
        let cannot_bind = connect(&first, &connector.config, Some(Duration::from_secs(1)))
            .await.unwrap_err();
        assert_eq!(cannot_bind.to_string(), "tcp bind local error");
        let addrs = dns::SocketAddrs::new(vec![first, addr]);
        let stream = ConnectingTcp::new(addrs, &connector.config).connect().await.unwrap();
        assert_eq!(stream.peer_addr().unwrap(), addr);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn explicit_keepalive_disable_survives_interval_and_retries() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut connector = HttpConnector::new();
        let destination: Uri = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
        connector.set_keepalive_interval(Some(Duration::from_secs(10)));
        connector.set_keepalive_retries(Some(3));
        connector.set_keepalive(None);
        let io = connector.call(destination.clone()).await.unwrap();
        assert!(!socket2::SockRef::from(io.inner()).keepalive().unwrap());
        connector.set_keepalive(Some(Duration::from_secs(10)));
        let io = connector.call(destination).await.unwrap();
        assert!(socket2::SockRef::from(io.inner()).keepalive().unwrap());
    }
}


