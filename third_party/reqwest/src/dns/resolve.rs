use hyper_util::client::legacy::connect::dns::{
    AddressBatches, Name as HyperName, Resolution, Resolve as HyperResolve,
};

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::task::{Context, Poll};

use crate::error::BoxError;

/// Alias for an `Iterator` trait object over `SocketAddr`.
pub type Addrs = Box<dyn Iterator<Item = SocketAddr> + Send>;

/// Alias for the `Future` type returned by a DNS resolver.
pub type Resolving = Pin<Box<dyn Future<Output = Result<Addrs, BoxError>> + Send>>;

/// Trait for customizing DNS resolution in reqwest.
pub trait Resolve: Send + Sync {
    /// Performs DNS resolution on a `Name`.
    /// The return type is a future containing an iterator of `SocketAddr`.
    ///
    /// It differs from `tower_service::Service<Name>` in several ways:
    ///  * It is assumed that `resolve` will always be ready to poll.
    ///  * It does not need a mutable reference to `self`.
    ///  * Since trait objects cannot make use of associated types, it requires
    ///    wrapping the returned `Future` and its contained `Iterator` with `Box`.
    ///
    /// Explicitly specified port in the URL will override any port in the resolved `SocketAddr`s.
    /// Otherwise, port `0` will be replaced by the conventional port for the given scheme (e.g. 80 for http).
    fn resolve(&self, name: Name) -> Resolving;

    // Internal transport hook. Old custom resolvers retain their complete
    // batch, order, error and iterator semantics without implementing this.
    #[doc(hidden)]
    fn resolve_mode(&self, name: Name) -> Resolution<Resolving> {
        Resolution::Complete(self.resolve(name))
    }
}

/// A name that must be resolved to addresses.
#[derive(Debug)]
pub struct Name(pub(super) HyperName);

/// A more general trait implemented for types implementing `Resolve`.
///
/// Unnameable, only exported to aid seeing what implements this.
pub trait IntoResolve {
    #[doc(hidden)]
    fn into_resolve(self) -> Arc<dyn Resolve>;
}

impl Name {
    /// View the name as a string.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl FromStr for Name {
    type Err = sealed::InvalidNameError;

    fn from_str(host: &str) -> Result<Self, Self::Err> {
        HyperName::from_str(host)
            .map(Name)
            .map_err(|_| sealed::InvalidNameError { _ext: () })
    }
}

#[derive(Clone)]
pub(crate) struct DynResolver {
    resolver: Arc<dyn Resolve>,
}

impl DynResolver {
    pub(crate) fn new(resolver: Arc<dyn Resolve>) -> Self {
        Self { resolver }
    }

    #[cfg(feature = "socks")]
    pub(crate) fn gai() -> Self {
        Self::new(Arc::new(super::gai::GaiResolver::new()))
    }

    fn resolve_mode(&self, name: HyperName) -> Resolution<Resolving> {
        match self.resolver.resolve_mode(Name(name)) {
            Resolution::Complete(resolving) => {
                Resolution::Complete(Box::pin(async move { resolving.await.map_err(crate::error::dns) }))
            }
            Resolution::Streaming(mut batches) => {
                Resolution::Streaming(AddressBatches::from_poll_fn(move |cx| {
                    batches.poll_next(cx).map(|batch| batch.map(|result| result.map_err(crate::error::dns)))
                }))
            }
        }
    }

    #[cfg(any(feature = "socks", feature = "http3"))]
    pub(crate) async fn address_batches(&self, name: HyperName) -> Result<AddressBatches, BoxError> {
        match self.resolve_mode(name) {
            Resolution::Complete(resolving) => Ok(single_batch(resolving.await?)),
            Resolution::Streaming(batches) => Ok(batches),
        }
    }

    /// Resolve an HTTP host and port, not just a domain name.
    ///
    /// This does the same thing that hyper-util's HttpConnector does, before
    /// calling out to its underlying DNS resolver.
    #[cfg(feature = "socks")]
    pub(crate) async fn http_resolve(
        &self,
        target: &http::Uri,
    ) -> Result<AddressBatches, BoxError> {
        let host = target.host().ok_or("missing host")?;
        let default_port = match target.scheme_str() {
            Some("https") => 443,
            Some("socks4") | Some("socks4a") | Some("socks5") | Some("socks5h") => 1080,
            _ => 80,
        };
        let explicit_port = target.port_u16();

        // http::Uri includes the brackets in an IPv6 host. Numeric hosts never
        // go through DNS, just as in hyper-util's HttpConnector.
        let literal = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host)
            .parse::<std::net::IpAddr>()
            .ok()
            .map(|ip| SocketAddr::new(ip, 0));
        let mut batches = if let Some(addr) = literal {
            single_batch(Box::new(std::iter::once(addr)))
        } else {
            self.address_batches(host.parse()?).await?
        };

        Ok(AddressBatches::from_poll_fn(move |cx| {
            batches.poll_next(cx).map(|batch| {
                batch.map(|result| {
                    result.map(|addrs| {
                        Box::new(addrs.map(move |addr| {
                            apply_resolver_port(addr, explicit_port, default_port)
                        })) as Addrs
                    })
                })
            })
        }))
    }
}

#[cfg(any(feature = "socks", feature = "http3"))]
pub(crate) fn single_batch(addrs: Addrs) -> AddressBatches {
    let mut addrs = Some(addrs);
    AddressBatches::from_poll_fn(move |_| Poll::Ready(addrs.take().map(Ok)))
}

/// Apply the port precedence documented by `Resolve`.
#[cfg(any(feature = "socks", feature = "http3"))]
pub(crate) fn apply_resolver_port(
    mut addr: SocketAddr,
    explicit_port: Option<u16>,
    default_port: u16,
) -> SocketAddr {
    if let Some(port) = explicit_port {
        addr.set_port(port);
    } else if addr.port() == 0 {
        addr.set_port(default_port);
    }
    addr
}

pub(crate) fn canonical_override_domain(domain: &str) -> Result<String, url::ParseError> {
    url::Host::parse(domain).map(|host| host.to_string())
}

impl HyperResolve for DynResolver {
    type Addrs = Addrs;
    type Error = BoxError;
    type Future = Resolving;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn resolve(&mut self, name: HyperName) -> Self::Future {
        let resolving = self.resolver.resolve(Name(name));
        // Tag resolution failures so `Error::is_dns` can recognize them once.
        Box::pin(async move { resolving.await.map_err(crate::error::dns) })
    }

    fn resolve_mode(&mut self, name: HyperName) -> Resolution<Self::Future> {
        DynResolver::resolve_mode(self, name)
    }
}

pub(crate) struct DnsResolverWithOverrides {
    dns_resolver: Arc<dyn Resolve>,
    overrides: HashMap<String, Arc<[SocketAddr]>>,
}

impl DnsResolverWithOverrides {
    pub(crate) fn new(
        dns_resolver: Arc<dyn Resolve>,
        overrides: HashMap<String, Vec<SocketAddr>>,
    ) -> Self {
        DnsResolverWithOverrides {
            dns_resolver,
            overrides: overrides
                .into_iter()
                .map(|(name, addrs)| (name, addrs.into()))
                .collect(),
        }
    }
}

impl Resolve for DnsResolverWithOverrides {
    fn resolve(&self, name: Name) -> Resolving {
        match self.overrides.get(name.as_str()) {
            Some(dest) => override_batch(dest),
            None => self.dns_resolver.resolve(name),
        }
    }

    fn resolve_mode(&self, name: Name) -> Resolution<Resolving> {
        match self.overrides.get(name.as_str()) {
            Some(dest) => Resolution::Complete(override_batch(dest)),
            None => self.dns_resolver.resolve_mode(name),
        }
    }
}

fn override_batch(dest: &Arc<[SocketAddr]>) -> Resolving {
    let addrs: Addrs = Box::new(OverrideAddrs {
        addrs: Arc::clone(dest),
        next: 0,
    });
    Box::pin(std::future::ready(Ok(addrs)))
}

struct OverrideAddrs {
    addrs: Arc<[SocketAddr]>,
    next: usize,
}

impl Iterator for OverrideAddrs {
    type Item = SocketAddr;

    fn next(&mut self) -> Option<Self::Item> {
        let addr = *self.addrs.get(self.next)?;
        self.next += 1;
        Some(addr)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.addrs.len() - self.next;
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for OverrideAddrs {}

impl IntoResolve for Arc<dyn Resolve> {
    fn into_resolve(self) -> Arc<dyn Resolve> {
        self
    }
}

impl<R> IntoResolve for Arc<R>
where
    R: Resolve + 'static,
{
    fn into_resolve(self) -> Arc<dyn Resolve> {
        self
    }
}

impl<R> IntoResolve for R
where
    R: Resolve + 'static,
{
    fn into_resolve(self) -> Arc<dyn Resolve> {
        Arc::new(self)
    }
}

mod sealed {
    use std::fmt;

    #[derive(Debug)]
    pub struct InvalidNameError {
        pub(super) _ext: (),
    }

    impl fmt::Display for InvalidNameError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("invalid DNS name")
        }
    }

    impl std::error::Error for InvalidNameError {}
}
