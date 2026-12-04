//! DNS Resolution used by the `HttpConnector`.
//!
//! This module contains:
//!
//! - A [`GaiResolver`] that is the default resolver for the `HttpConnector`.
//! - The `Name` type used as an argument to custom resolvers.
//!
//! # Resolvers are `Service`s
//!
//! A resolver is just a
//! `Service<Name, Response = impl Iterator<Item = SocketAddr>>`.
//!
//! A simple resolver that ignores the name and always returns a specific
//! address:
//!
//! ```rust,ignore
//! use std::{convert::Infallible, iter, net::SocketAddr};
//!
//! let resolver = tower::service_fn(|_name| async {
//!     Ok::<_, Infallible>(iter::once(SocketAddr::from(([127, 0, 0, 1], 8080))))
//! });
//! ```
use std::error::Error;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, ToSocketAddrs};
use std::pin::Pin;
use std::str::FromStr;
use std::task::{self, Poll};
use std::{fmt, io, vec};

use tokio::task::JoinHandle;
use tower_service::Service;

#[doc(hidden)]
pub use self::sealed::Resolve;

/// Internal resolver result: an ordinary complete lookup or address batches
/// produced as they become available.
#[doc(hidden)]
pub enum Resolution<F> {
    Complete(F),
    Streaming(AddressBatches),
}

type BoxError = Box<dyn Error + Send + Sync>;
type AddressBatch = Box<dyn Iterator<Item = SocketAddr> + Send>;
type BatchPoll = Poll<Option<Result<AddressBatch, BoxError>>>;

/// An internal, cancellation-by-drop stream of DNS address batches.
///
/// A resolution error is terminal. Producers must not report one for an
/// unavailable family if they obtained usable addresses from another family.
#[doc(hidden)]
pub struct AddressBatches {
    poll: Box<dyn FnMut(&mut task::Context<'_>) -> BatchPoll + Send>,
}

impl AddressBatches {
    /// Wrap the owned state machine driving the lookup.
    pub fn from_poll_fn(
        poll: impl FnMut(&mut task::Context<'_>) -> BatchPoll + Send + 'static,
    ) -> Self {
        Self { poll: Box::new(poll) }
    }

    /// Poll for the next address batch.
    pub fn poll_next(&mut self, cx: &mut task::Context<'_>) -> BatchPoll {
        (self.poll)(cx)
    }

    /// Wait for the next address batch.
    pub async fn next(&mut self) -> Option<Result<AddressBatch, BoxError>> {
        std::future::poll_fn(|cx| self.poll_next(cx)).await
    }
}

/// A domain name to resolve into IP addresses.
#[derive(Clone, Hash, Eq, PartialEq)]
pub struct Name {
    host: Box<str>,
}

/// A resolver using blocking `getaddrinfo` calls in a threadpool.
#[derive(Clone)]
pub struct GaiResolver {
    _priv: (),
}

/// An iterator of IP addresses returned from `getaddrinfo`.
pub struct GaiAddrs {
    inner: SocketAddrs,
}

/// A future to resolve a name returned by `GaiResolver`.
pub struct GaiFuture {
    inner: JoinHandle<Result<SocketAddrs, io::Error>>,
}

impl Name {
    pub(super) fn new(host: Box<str>) -> Name {
        Name { host }
    }

    /// View the hostname as a string slice.
    pub fn as_str(&self) -> &str {
        &self.host
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.host, f)
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.host, f)
    }
}

impl FromStr for Name {
    type Err = InvalidNameError;

    fn from_str(host: &str) -> Result<Self, Self::Err> {
        // Possibly add validation later
        Ok(Name::new(host.into()))
    }
}

/// Error indicating a given string was not a valid domain name.
#[derive(Debug)]
pub struct InvalidNameError(());

impl fmt::Display for InvalidNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Not a valid domain name")
    }
}

impl Error for InvalidNameError {}

impl GaiResolver {
    /// Construct a new `GaiResolver`.
    pub fn new() -> Self {
        GaiResolver { _priv: () }
    }
}

impl Service<Name> for GaiResolver {
    type Response = GaiAddrs;
    type Error = io::Error;
    type Future = GaiFuture;

    fn poll_ready(&mut self, _cx: &mut task::Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let blocking = tokio::task::spawn_blocking(move || {
            (&*name.host, 0)
                .to_socket_addrs()
                .map(SocketAddrs::Many)
        });

        GaiFuture { inner: blocking }
    }
}

impl fmt::Debug for GaiResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad("GaiResolver")
    }
}

impl Future for GaiFuture {
    type Output = Result<GaiAddrs, io::Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.inner).poll(cx).map(|res| match res {
            Ok(Ok(addrs)) => Ok(GaiAddrs { inner: addrs }),
            Ok(Err(err)) => Err(err),
            Err(join_err) => {
                if join_err.is_cancelled() {
                    Err(io::Error::new(io::ErrorKind::Interrupted, join_err))
                } else {
                    panic!("gai background task failed: {join_err:?}")
                }
            }
        })
    }
}

impl fmt::Debug for GaiFuture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad("GaiFuture")
    }
}

impl Drop for GaiFuture {
    fn drop(&mut self) {
        self.inner.abort();
    }
}

impl Iterator for GaiAddrs {
    type Item = SocketAddr;

    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl fmt::Debug for GaiAddrs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad("GaiAddrs")
    }
}

pub(super) enum SocketAddrs {
    Single(Option<SocketAddr>),
    Many(vec::IntoIter<SocketAddr>),
}

impl SocketAddrs {
    pub(super) fn new(addrs: Vec<SocketAddr>) -> Self {
        if addrs.len() <= 1 {
            Self::Single(addrs.into_iter().next())
        } else {
            Self::Many(addrs.into_iter())
        }
    }

    pub(super) fn try_parse(host: &str, port: u16) -> Option<SocketAddrs> {
        if let Ok(addr) = host.parse::<Ipv4Addr>() {
            let addr = SocketAddrV4::new(addr, port);
            return Some(Self::Single(Some(SocketAddr::V4(addr))));
        }
        if let Ok(addr) = host.parse::<Ipv6Addr>() {
            let addr = SocketAddrV6::new(addr, port, 0, 0);
            return Some(Self::Single(Some(SocketAddr::V6(addr))));
        }
        None
    }

    fn as_slice(&self) -> &[SocketAddr] {
        match self {
            Self::Single(addr) => addr.as_slice(),
            Self::Many(addrs) => addrs.as_slice(),
        }
    }

    pub(super) fn filter_by_local_address(
        self,
        local_addr_ipv4: Option<Ipv4Addr>,
        local_addr_ipv6: Option<Ipv6Addr>,
    ) -> Self {
        let keep_v6 = match (local_addr_ipv4, local_addr_ipv6) {
            (Some(_), None) => false,
            (None, Some(_)) => true,
            _ => return self,
        };
        match self {
            Self::Single(addr) => Self::Single(addr.filter(|addr| addr.is_ipv6() == keep_v6)),
            Self::Many(addrs) => {
                Self::new(addrs.filter(|addr| addr.is_ipv6() == keep_v6).collect())
            }
        }
    }

    pub(super) fn split_by_preference(self) -> (SocketAddrs, SocketAddrs) {
        let Self::Many(addrs) = self else {
            return (self, Self::Single(None));
        };
        let Some(first) = addrs.as_slice().first() else {
            return (Self::Single(None), Self::Single(None));
        };
        let preferring_v6 = first.is_ipv6();
        if addrs.as_slice().iter().all(|addr| addr.is_ipv6() == preferring_v6) {
            return (Self::Many(addrs), Self::Single(None));
        }

        // Keep resolver order within each family. Collecting the Vec iterator
        // can reuse its allocation for preferred addresses.
        let mut preferred: Vec<_> = addrs.collect();
        let mut fallback = Vec::new();
        preferred.retain(|addr| {
            if addr.is_ipv6() == preferring_v6 {
                true
            } else {
                fallback.push(*addr);
                false
            }
        });
        (Self::new(preferred), Self::new(fallback))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.as_slice().len()
    }
}

impl Iterator for SocketAddrs {
    type Item = SocketAddr;
    #[inline]
    fn next(&mut self) -> Option<SocketAddr> {
        match self {
            Self::Single(addr) => addr.take(),
            Self::Many(addrs) => addrs.next(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = self.len();
        (len, Some(len))
    }
}

#[cfg(test)]
mod address_iteration_tests {
    use super::*;

    #[test]
    fn address_sizing_and_family_order_survive_partial_iteration() {
        let v6a = "[::1]:80".parse().unwrap();
        let v6b = "[::1]:81".parse().unwrap();
        let v4a = "127.0.0.1:80".parse().unwrap();
        let v4b = "127.0.0.1:81".parse().unwrap();
        let mut addresses = GaiAddrs {
            inner: SocketAddrs::new(vec![v4a, v6a, v4a, v6b, v4b]),
        };
        assert_eq!(addresses.size_hint(), (5, Some(5)));
        assert_eq!(addresses.next(), Some(v4a));
        assert_eq!(addresses.size_hint(), (4, Some(4)));
        let (preferred, fallback) = addresses.inner.split_by_preference();
        assert_eq!(preferred.collect::<Vec<_>>(), [v6a, v6b]);
        assert_eq!(fallback.collect::<Vec<_>>(), [v4a, v4b]);

        let literal = SocketAddrs::try_parse("127.0.0.1", 80).unwrap();
        assert_eq!(literal.size_hint(), (1, Some(1)));
        let rejected = literal.filter_by_local_address(None, Some(Ipv6Addr::LOCALHOST));
        assert!(rejected.is_empty());
    }
}

mod sealed {
    use std::task::{self, Poll};

    use super::{Name, Resolution, SocketAddr};
    use tower_service::Service;

    /// Resolve a connector destination using a complete or streaming DNS lookup.
    ///
    /// A `Service<Name>` returning an address iterator supplies a complete lookup.
    pub trait Resolve {
        /// Addresses from an ordinary complete lookup.
        type Addrs: Iterator<Item = SocketAddr>;
        /// Error from readiness or a complete lookup.
        type Error: Into<Box<dyn std::error::Error + Send + Sync>>;
        /// The complete address lookup future.
        type Future: Future<Output = Result<Self::Addrs, Self::Error>>;

        /// Reserve capacity on this resolver for the next lookup.
        fn poll_ready(&mut self, cx: &mut task::Context<'_>) -> Poll<Result<(), Self::Error>>;
        /// Start a complete lookup after readiness.
        fn resolve(&mut self, name: Name) -> Self::Future;

        /// Start a lookup after readiness, optionally yielding address batches.
        fn resolve_mode(&mut self, name: Name) -> Resolution<Self::Future> {
            Resolution::Complete(self.resolve(name))
        }
    }

    impl<S> Resolve for S
    where
        S: Service<Name>,
        S::Response: Iterator<Item = SocketAddr>,
        S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        type Addrs = S::Response;
        type Error = S::Error;
        type Future = S::Future;

        fn poll_ready(&mut self, cx: &mut task::Context<'_>) -> Poll<Result<(), Self::Error>> {
            Service::poll_ready(self, cx)
        }

        fn resolve(&mut self, name: Name) -> Self::Future {
            Service::call(self, name)
        }
    }
}

pub(super) async fn resolve<R>(
    resolver: &mut R,
    name: Name,
) -> Result<Resolution<R::Future>, R::Error>
where
    R: Resolve,
{
    std::future::poll_fn(|cx| resolver.poll_ready(cx)).await?;
    Ok(resolver.resolve_mode(name))
}


