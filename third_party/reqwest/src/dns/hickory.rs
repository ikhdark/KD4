//! DNS resolution via the [hickory-resolver](https://github.com/hickory-dns/hickory-dns) crate

use hickory_resolver::{
    config::{LookupIpStrategy, ResolverConfig, ResolverOpts},
    lookup_ip::LookupIp,
    net::runtime::TokioRuntimeProvider,
    proto::rr::{domain::usage::ONION, IntoName, Name as DnsName, RecordType},
    TokioResolver,
};
use hyper_util::client::legacy::connect::dns::{AddressBatches, Resolution};

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use tokio::sync::Mutex;
use tokio::task::{self, JoinHandle};

use crate::error::BoxError;

use super::{Addrs, Name, Resolve, Resolving};

/// Lazy system resolver, initialized on first use inside a Tokio runtime.
#[derive(Debug, Default, Clone)]
pub(crate) struct HickoryDnsResolver {
    state: Arc<ResolverState<SystemResolver>>,
}

#[derive(Debug)]
struct SystemResolver {
    resolver: TokioResolver,
    domain: Option<DnsName>,
    search: Vec<DnsName>,
}

impl SystemResolver {
    fn build(config: ResolverConfig, mut options: ResolverOpts) -> Result<Self, BoxError> {
        let domain = config.domain.clone();
        let search = config.search.clone();
        options.ip_strategy = LookupIpStrategy::Ipv6AndIpv4;
        let resolver = TokioResolver::builder_with_config(config, TokioRuntimeProvider::default())
            .with_options(options)
            .build()?;
        Ok(Self { resolver, domain, search })
    }

    fn candidates(&self, name: &str) -> Result<Vec<DnsName>, BoxError> {
        let name = name.into_name()?;
        if name.is_fqdn()
            || ONION.zone_of(&name)
                && name.trim_to(2).iter().next().is_some_and(|label| label.len() == 56)
        {
            return Ok(vec![name]);
        }

        // Match Hickory's search precedence, but keep each candidate's A and
        // AAAA queries together. Independent searches could combine addresses
        // belonging to different names (e.g. host.corp and host.example).
        let raw_first =
            name.num_labels() as usize > self.resolver.options().ndots || name.is_localhost();
        let mut raw = name.clone();
        raw.set_fqdn(true);
        let mut candidates = Vec::with_capacity(2 + self.search.len());
        if !raw_first {
            candidates.push(raw.clone());
        }
        for suffix in self.search.iter().rev().chain(self.domain.iter()) {
            if let Ok(candidate) = name.clone().append_domain(suffix) {
                if !candidates.contains(&candidate) {
                    candidates.push(candidate);
                }
            }
        }
        if raw_first {
            candidates.push(raw);
        }
        Ok(candidates)
    }
}

#[derive(Debug)]
struct ResolverState<R> {
    ready: OnceLock<R>,
    running: Mutex<Option<JoinHandle<Result<R, BoxError>>>>,
}

impl<R> Default for ResolverState<R> {
    fn default() -> Self {
        Self {
            ready: OnceLock::new(),
            running: Mutex::new(None),
        }
    }
}

impl<R: Send + Sync + 'static> ResolverState<R> {
    async fn get_or_try_init(
        &self,
        init: impl FnOnce() -> Result<R, BoxError> + Send + 'static,
    ) -> Result<&R, BoxError> {
        if let Some(resolver) = self.ready.get() {
            return Ok(resolver);
        }

        let mut running = self.running.lock().await;
        if let Some(resolver) = self.ready.get() {
            return Ok(resolver);
        }

        // Keep the handle in shared state. Cancelling a lookup releases the
        // lock but doesn't start a second initialization on the next lookup.
        let result = running.get_or_insert_with(|| task::spawn_blocking(init)).await;
        *running = None;
        let resolver = result??;
        Ok(self.ready.get_or_init(|| resolver))
    }
}

impl Resolve for HickoryDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let resolver = self.clone();
        Box::pin(async move {
            let resolver = resolver.state.get_or_try_init(new_resolver).await?;
            let lookup = resolver.resolver.lookup_ip(name.as_str()).await?;
            Ok(Box::new(SocketAddrs::new(lookup)) as Addrs)
        })
    }

    fn resolve_mode(&self, name: Name) -> Resolution<Resolving> {
        let resolver = self.clone();
        let mut init = Some(Box::pin(async move {
            let resolver = resolver.state.get_or_try_init(new_resolver).await?;
            Ok::<_, BoxError>(Search {
                candidates: resolver.candidates(name.as_str())?,
                resolver: resolver.resolver.clone(),
                active: None,
            })
        }));
        let mut search = None;
        Resolution::Streaming(AddressBatches::from_poll_fn(move |cx| {
            if let Some(initializing) = &mut init {
                let Poll::Ready(result) = initializing.as_mut().poll(cx) else {
                    return Poll::Pending;
                };
                init = None;
                match result {
                    Ok(state) => search = Some(state),
                    Err(error) => return Poll::Ready(Some(Err(error))),
                }
            }

            let Some(state) = &mut search else {
                return Poll::Ready(None);
            };
            let result = state.poll(cx);
            if matches!(&result, Poll::Ready(None | Some(Err(_)))) {
                search = None;
            }
            result
        }))
    }
}

struct Search {
    candidates: Vec<DnsName>,
    resolver: TokioResolver,
    active: Option<Candidate>,
}

impl Search {
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Addrs, BoxError>>> {
        loop {
            if self.active.is_none() {
                let Some(name) = self.candidates.pop() else {
                    return Poll::Ready(None);
                };
                self.active = Some(Candidate::new(&self.resolver, name));
            }
            let candidate = self.active.as_mut().unwrap();
            let batch = candidate.poll(cx);
            if let Poll::Ready(result) = batch {
                if let Some(addrs) = result {
                    return Poll::Ready(Some(Ok(addrs)));
                }
                if candidate.yielded {
                    // Even if one family failed, a later search candidate
                    // cannot replace the name already chosen by the other.
                    return Poll::Ready(None);
                }
                if self.candidates.is_empty() {
                    return Poll::Ready(if candidate.had_answer {
                        None
                    } else {
                        candidate.error.take().map(Err)
                    });
                }
                self.active = None;
            } else {
                return Poll::Pending;
            }
        }
    }
}

type FamilyLookup = Pin<Box<dyn Future<Output = Result<SocketAddrs, BoxError>> + Send>>;

struct Candidate {
    lookups: [Option<FamilyLookup>; 2],
    buffered: [Option<SocketAddrs>; 2],
    had_answer: bool,
    yielded: bool,
    // Preserve Hickory's preferred IPv6 error when both lookups fail.
    error: Option<BoxError>,
}

impl Candidate {
    fn new(resolver: &TokioResolver, name: DnsName) -> Self {
        fn family_lookup(resolver: TokioResolver, name: DnsName, ty: RecordType) -> FamilyLookup {
            Box::pin(async move {
                let lookup = resolver.lookup(name, ty).await?;
                Ok(SocketAddrs::new(lookup.into()))
            })
        }

        Self {
            lookups: [
                Some(family_lookup(resolver.clone(), name.clone(), RecordType::AAAA)),
                Some(family_lookup(resolver.clone(), name, RecordType::A)),
            ],
            buffered: [None, None],
            had_answer: false,
            yielded: false,
            error: None,
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Option<Addrs>> {
        // Drive both queries even if one is immediately ready (e.g. cached).
        for (index, lookup) in self.lookups.iter_mut().enumerate() {
            if let Some(future) = lookup {
                if let Poll::Ready(result) = future.as_mut().poll(cx) {
                    *lookup = None;
                    match result {
                        Ok(addrs) => {
                            self.had_answer = true;
                            if addrs.len() != 0 {
                                self.buffered[index] = Some(addrs);
                            }
                        }
                        Err(error) if index == 0 || self.error.is_none() => {
                            self.error = Some(error);
                        }
                        Err(_) => {}
                    }
                }
            }
        }

        if let Some(batch) = self.buffered.iter_mut().find_map(Option::take) {
            self.yielded = true;
            Poll::Ready(Some(Box::new(batch)))
        } else if self.lookups.iter().all(Option::is_none) {
            Poll::Ready(None)
        } else {
            Poll::Pending
        }
    }
}

struct SocketAddrs {
    lookup: LookupIp,
    next: usize,
    remaining: usize,
}

impl SocketAddrs {
    fn new(lookup: LookupIp) -> Self {
        let remaining = lookup.iter().count();
        Self {
            lookup,
            next: 0,
            remaining,
        }
    }
}

impl Iterator for SocketAddrs {
    type Item = SocketAddr;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let records = self.lookup.as_lookup().answers();
        while let Some(record) = records.get(self.next) {
            self.next += 1;
            if let Some(ip) = record.data.ip_addr() {
                self.remaining -= 1;
                return Some(SocketAddr::new(ip, 0));
            }
        }
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for SocketAddrs {}

/// Use only the system DNS configuration. If it can't be read, report the
/// error rather than sending the lookup to an unrelated public resolver.
fn new_resolver() -> Result<SystemResolver, BoxError> {
    let (config, options) = hickory_resolver::system_conf::read_system_conf()?;
    SystemResolver::build(config, options)
}

#[cfg(all(test, windows))]
#[path = "hickory_tests.rs"]
mod loopback_tests;

#[cfg(test)]
mod tests {
    use super::{ResolverState, SocketAddrs};
    use std::time::Duration;

    #[tokio::test(flavor = "current_thread")]
    async fn init_is_off_thread_and_survives_cancellation() {
        let state = ResolverState::default();
        let runtime_thread = std::thread::current().id();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let mut first = Box::pin(state.get_or_try_init(move || {
            assert_ne!(runtime_thread, std::thread::current().id());
            started_tx.send(()).unwrap();
            finish_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(42)
        }));
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                _ = &mut first => panic!("initializer completed before release"),
                started = started_rx => started.unwrap(),
            }
        })
        .await
        .unwrap();
        drop(first);

        finish_tx.send(()).unwrap();
        let (a, b) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                state.get_or_try_init(|| panic!("duplicated initialization")),
                state.get_or_try_init(|| panic!("duplicated initialization")),
            )
        })
        .await
        .unwrap();
        assert_eq!((*a.unwrap(), *b.unwrap()), (42, 42));
    }

    #[tokio::test]
    async fn init_propagates_configuration_error_and_retries() {
        let state = ResolverState::default();
        let error = state
            .get_or_try_init(|| Err("system DNS fixture failed".into()))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "system DNS fixture failed");
        assert_eq!(*state.get_or_try_init(|| Ok(42)).await.unwrap(), 42);
    }

    #[test]
    fn lookup_iterator_keeps_only_ips_and_reports_remaining_addresses() {
        use hickory_resolver::{
            lookup::Lookup,
            proto::{
                op::Query,
                rr::{
                    rdata::{A, AAAA, CNAME},
                    Name, RData, Record, RecordType,
                },
            },
        };
        use std::net::{Ipv4Addr, Ipv6Addr};

        let name = Name::from_ascii("example.test.").unwrap();
        let lookup = Lookup::new_with_max_ttl(
            Query::query(name.clone(), RecordType::AAAA),
            [
                Record::from_rdata(name.clone(), 5, RData::CNAME(CNAME(name.clone()))),
                Record::from_rdata(name.clone(), 5, RData::AAAA(AAAA(Ipv6Addr::LOCALHOST))),
                Record::from_rdata(name, 5, RData::A(A(Ipv4Addr::LOCALHOST))),
            ],
        );

        let mut addrs = SocketAddrs::new(lookup.into());
        assert_eq!(addrs.size_hint(), (2, Some(2)));
        assert_eq!(addrs.next().unwrap(), "[::1]:0".parse().unwrap());
        assert_eq!(addrs.size_hint(), (1, Some(1)));
        assert_eq!(addrs.next().unwrap(), "127.0.0.1:0".parse().unwrap());
        assert_eq!(addrs.size_hint(), (0, Some(0)));
        assert!(addrs.next().is_none());
    }
}
