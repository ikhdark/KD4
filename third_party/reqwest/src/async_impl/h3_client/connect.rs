use crate::async_impl::h3_client::dns::resolve;
use crate::dns::resolve::{apply_resolver_port, single_batch};
use crate::dns::DynResolver;
use crate::error::BoxError;
use crate::tls::{TlsInfo, Version};
use bytes::Bytes;
use h3::client::SendRequest;
use h3_quinn::{Connection, OpenStreams};
use http::Uri;
use hyper_util::client::legacy::connect::dns::{AddressBatches, Name};
use quinn::crypto::rustls::QuicClientConfig;
use quinn::{ClientConfig, Endpoint, TransportConfig};
use std::collections::VecDeque;
use std::future::{self, Future};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

pub(super) struct H3Connection {
    pub(super) driver: h3::client::Connection<Connection, Bytes>,
    pub(super) sender: SendRequest<OpenStreams, Bytes>,
    pub(super) quinn: quinn::Connection,
    pub(super) tls_info: Option<TlsInfo>,
    pub(super) stream_stops: h3_quinn::StreamStops,
}

const HAPPY_EYEBALLS_DELAY: Duration = Duration::from_millis(250);
const MAX_CONCURRENT_ATTEMPTS: usize = 4;

/// H3 Client Config
#[derive(Clone, Default)]
pub(crate) struct H3ClientConfig {
    /// Set the maximum HTTP/3 header size this client is willing to accept.
    ///
    /// See [header size constraints] section of the specification for details.
    ///
    /// [header size constraints]: https://www.rfc-editor.org/rfc/rfc9114.html#name-header-size-constraints
    ///
    /// Please see docs in [`Builder`] in [`h3`].
    ///
    /// [`Builder`]: https://docs.rs/h3/latest/h3/client/struct.Builder.html#method.max_field_section_size
    pub(crate) max_field_section_size: Option<u64>,

    /// Enable whether to send HTTP/3 protocol grease on the connections.
    ///
    /// Just like in HTTP/2, HTTP/3 also uses the concept of "grease"
    ///
    /// to prevent potential interoperability issues in the future.
    /// In HTTP/3, the concept of grease is used to ensure that the protocol can evolve
    /// and accommodate future changes without breaking existing implementations.
    ///
    /// Please see docs in [`Builder`] in [`h3`].
    ///
    /// [`Builder`]: https://docs.rs/h3/latest/h3/client/struct.Builder.html#method.send_grease
    pub(crate) send_grease: Option<bool>,
    pub(crate) connect_timeout: Option<Duration>,
    pub(crate) tls_info: bool,
}

#[derive(Clone)]
pub(crate) struct H3Connector {
    resolver: DynResolver,
    endpoints: Arc<Endpoints>,
    client_config: H3ClientConfig,
}

enum Endpoints {
    Bound(IpAddr, Endpoint),
    Default {
        ipv6: Option<Endpoint>,
        ipv4: Mutex<Option<Endpoint>>,
        config: ClientConfig,
    },
}

impl Endpoints {
    fn new(local_addr: Option<IpAddr>, config: ClientConfig) -> io::Result<Self> {
        if let Some(addr) = local_addr {
            return Ok(Self::Bound(addr, Self::bind(addr, &config)?));
        }

        // Don't depend on the IPv6 socket accepting mapped IPv4 addresses.
        // Bind IPv4 only on demand, except when it is the only available family.
        let (ipv6, ipv4) = match Self::bind(Ipv6Addr::UNSPECIFIED.into(), &config) {
            Ok(endpoint) => (Some(endpoint), None),
            Err(_) => (
                None,
                Some(Self::bind(Ipv4Addr::UNSPECIFIED.into(), &config)?),
            ),
        };

        Ok(Self::Default {
            ipv6,
            ipv4: Mutex::new(ipv4),
            config,
        })
    }

    fn bind(addr: IpAddr, config: &ClientConfig) -> io::Result<Endpoint> {
        let mut endpoint = Endpoint::client(SocketAddr::new(addr, 0))?;
        endpoint.set_default_client_config(config.clone());
        Ok(endpoint)
    }

    fn allows(&self, addr: &SocketAddr) -> bool {
        match self {
            Self::Bound(local_addr, _) => local_addr.is_ipv6() == addr.is_ipv6(),
            Self::Default { ipv6, .. } => !addr.is_ipv6() || ipv6.is_some(),
        }
    }

    fn for_address(&self, addr: SocketAddr) -> io::Result<Endpoint> {
        match self {
            Self::Bound(_, endpoint) => Ok(endpoint.clone()),
            Self::Default { ipv6, .. } if addr.is_ipv6() => ipv6.clone().ok_or_else(|| {
                io::Error::new(io::ErrorKind::AddrNotAvailable, "IPv6 endpoint unavailable")
            }),
            Self::Default { ipv4, config, .. } => {
                let mut endpoint = ipv4.lock().unwrap();
                if let Some(endpoint) = &*endpoint {
                    return Ok(endpoint.clone());
                }
                let bound = Self::bind(Ipv4Addr::UNSPECIFIED.into(), config)?;
                *endpoint = Some(bound.clone());
                Ok(bound)
            }
        }
    }
}

impl H3Connector {
    pub(crate) fn validate_tls(tls: rustls::ClientConfig) -> Result<(), BoxError> {
        QuicClientConfig::try_from(tls)?;
        Ok(())
    }

    pub fn new(
        resolver: DynResolver,
        tls: rustls::ClientConfig,
        local_addr: Option<IpAddr>,
        transport_config: TransportConfig,
        client_config: H3ClientConfig,
    ) -> Result<H3Connector, BoxError> {
        let quic_client_config = Arc::new(QuicClientConfig::try_from(tls)?);
        let mut config = ClientConfig::new(quic_client_config);
        config.transport_config(Arc::new(transport_config));

        Ok(Self {
            resolver,
            endpoints: Arc::new(Endpoints::new(local_addr, config)?),
            client_config,
        })
    }

    pub(super) fn connect_timeout(&self) -> Option<Duration> {
        self.client_config.connect_timeout
    }

    pub(super) async fn connect(
        &mut self,
        dest: Uri,
        budget: Option<&tokio::sync::Semaphore>,
    ) -> Result<H3Connection, BoxError> {
        // Budgeted callers time the whole acquisition, including checkout.
        if let Some(timeout) = self.connect_timeout().filter(|_| budget.is_none()) {
            match tokio::time::timeout(timeout, self.connect_inner(dest, budget)).await {
                Ok(result) => result,
                Err(err) => Err(io::Error::new(io::ErrorKind::TimedOut, err).into()),
            }
        } else {
            self.connect_inner(dest, budget).await
        }
    }

    async fn connect_inner(
        &mut self,
        dest: Uri,
        budget: Option<&tokio::sync::Semaphore>,
    ) -> Result<H3Connection, BoxError> {
        let host = dest
            .host()
            .ok_or("destination must have a host")?
            .trim_start_matches('[')
            .trim_end_matches(']');
        let explicit_port = dest.port_u16();

        let addrs = if let Ok(addr) = IpAddr::from_str(host) {
            single_batch(Box::new(std::iter::once(SocketAddr::new(addr, 0))))
        } else {
            resolve(&self.resolver, Name::from_str(host)?).await?
        };

        staggered_connect(addrs, budget, |addr| self.endpoints.allows(addr), |addr| {
            self.connect_address(apply_resolver_port(addr, explicit_port, 443), host)
        })
        .await
    }

    async fn connect_address(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<H3Connection, BoxError> {
        let endpoint = self.endpoints.for_address(addr)?;
        let quinn = endpoint.connect(addr, server_name)?.await?;
        let mut builder = h3::client::builder();
        if let Some(max_size) = self.client_config.max_field_section_size {
            builder.max_field_section_size(max_size);
        }
        if let Some(grease) = self.client_config.send_grease {
            builder.send_grease(grease);
        }
        let (adapter, stream_stops) = Connection::new_with_stream_stops(quinn.clone());
        let (driver, sender) = builder.build(adapter).await?;
        let tls_info = self.client_config.tls_info.then(|| TlsInfo {
            peer_certificate: quinn
                .peer_identity()
                .and_then(|identity| {
                    identity
                        .downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>()
                        .ok()
                })
                .and_then(|certs| certs.first().map(|cert| cert.as_ref().to_vec())),
            version: Some(Version::TLS_1_3),
        });
        Ok(H3Connection {
            driver,
            sender,
            quinn,
            tls_info,
            stream_stops,
        })
    }
}

async fn staggered_connect<F, C>(
    mut addrs: AddressBatches,
    budget: Option<&tokio::sync::Semaphore>,
    allows: impl Fn(&SocketAddr) -> bool,
    mut start: impl FnMut(SocketAddr) -> F,
) -> Result<C, BoxError>
where
    F: Future<Output = Result<C, BoxError>>,
{
    let mut v6 = VecDeque::new();
    let mut v4 = VecDeque::new();
    let mut try_v6 = true;
    let mut more_dns = true;
    let mut start_now = true;
    let mut last_error = None;
    // The acquisition permit covers one active dial. Hold one spare per
    // additional concurrent dial and drop attempts before releasing permits.
    let mut spare_permits = Vec::new();
    let mut attempts = Vec::new();
    let delay = tokio::time::sleep(HAPPY_EYEBALLS_DELAY);
    tokio::pin!(delay);

    loop {
        let has_permit = budget.is_none() || spare_permits.len() == attempts.len();
        if start_now && has_permit && attempts.len() < MAX_CONCURRENT_ATTEMPTS {
            let (first, second) = if try_v6 { (&mut v6, &mut v4) } else { (&mut v4, &mut v6) };
            if let Some(addr) = first.pop_front().or_else(|| second.pop_front()) {
                try_v6 = !SocketAddr::is_ipv6(&addr);
                attempts.push(Box::pin(start(addr)));
                start_now = false;
                delay.as_mut().reset(tokio::time::Instant::now() + HAPPY_EYEBALLS_DELAY);
            }
        }

        let active = !attempts.is_empty();
        let queued = !v6.is_empty() || !v4.is_empty();
        if !active && !queued && !more_dns {
            return Err(last_error.unwrap_or_else(|| "no addresses to connect to".into()));
        }

        let can_start = attempts.len() < MAX_CONCURRENT_ATTEMPTS && queued;
        let completion = future::poll_fn(|cx| {
            for (index, attempt) in attempts.iter_mut().enumerate() {
                if let Poll::Ready(result) = attempt.as_mut().poll(cx) {
                    return Poll::Ready((index, result));
                }
            }
            Poll::Pending
        });
        tokio::select! {
            biased;
            (index, result) = completion, if active => match result {
                Ok(connection) => return Ok(connection),
                Err(error) => {
                    drop(attempts.swap_remove(index));
                    drop(spare_permits.pop());
                    last_error = Some(error);
                    start_now = true;
                }
            },
            batch = addrs.next(), if more_dns => match batch {
                Some(batch) => {
                    for addr in batch?.filter(&allows) {
                        if addr.is_ipv6() {
                            v6.push_back(addr);
                        } else {
                            v4.push_back(addr);
                        }
                    }
                }
                None => more_dns = false,
            },
            _ = &mut delay, if can_start && !start_now => start_now = true,
            // Keep polling in-flight attempts while waiting for spare capacity.
            Ok(permit) = async { budget.expect("budgeted dial").acquire().await },
                if can_start && start_now && !has_permit => spare_permits.push(permit),
        }
    }
}
