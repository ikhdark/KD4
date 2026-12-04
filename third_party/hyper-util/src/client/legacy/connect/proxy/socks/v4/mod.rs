mod errors;
pub use errors::*;

mod messages;
use messages::*;

use std::net::{IpAddr, SocketAddr, SocketAddrV4, ToSocketAddrs};
use std::task::{Context, Poll};

use http::Uri;
use hyper::rt::{Read, Write};
use tower_service::Service;

use bytes::BytesMut;

use super::{Handshaking, SocksError, destination, read_message, resolve_local, send_message};

/// Tunnel Proxy via SOCKSv4
///
/// This is a connector that can be used by the `legacy::Client`. It wraps
/// another connector, and after getting an underlying connection, it establishes
/// a TCP tunnel over it using SOCKSv4.
#[derive(Debug, Clone)]
pub struct SocksV4<C> {
    inner: C,
    config: SocksConfig,
}

#[derive(Debug, Clone)]
struct SocksConfig {
    proxy: Uri,
    local_dns: bool,
}

impl<C> SocksV4<C> {
    /// Create a new SOCKSv4 handshake service
    ///
    /// Wraps an underlying connector and stores the address of a tunneling
    /// proxying server.
    ///
    /// A `SocksV4` can then be called with any destination. The `dst` passed to
    /// `call` will not be used to create the underlying connection, but will
    /// be used in a SOCKS handshake with the proxy destination.
    pub fn new(proxy_dst: Uri, connector: C) -> Self {
        Self {
            inner: connector,
            config: SocksConfig::new(proxy_dst),
        }
    }

    /// Resolve domain names locally on the client, rather than on the proxy server.
    ///
    /// Disabled by default as local resolution of domain names can be detected as a
    /// DNS leak. Uses the first IPv4 answer, without retrying other addresses.
    pub fn local_dns(mut self, local_dns: bool) -> Self {
        self.config.local_dns = local_dns;
        self
    }
}

impl SocksConfig {
    pub fn new(proxy: Uri) -> Self {
        Self {
            proxy,
            local_dns: false,
        }
    }
}

impl Address {
    fn from_uri<E>(dst: &Uri) -> Result<Self, SocksError<E>> {
        let (host, port) = destination(dst)?;
        match host.parse::<IpAddr>() {
            Ok(IpAddr::V6(_)) => Err(SocksV4Error::IpV6.into()),
            Ok(IpAddr::V4(ip)) => Ok(Self::Socket(SocketAddrV4::new(ip, port))),
            Err(_) => Ok(Self::Domain(host.to_owned(), port)),
        }
    }
}

async fn execute<T, E>(mut conn: T, mut address: Address, local_dns: bool) -> Result<T, SocksError<E>>
where
    T: Read + Write + Unpin,
{
    if local_dns {
        if let Address::Domain(host, port) = address {
            let socket = resolve_local(move || {
                Ok((host, port).to_socket_addrs()?.find_map(|addr| match addr {
                    SocketAddr::V4(v4) => Some(v4),
                    SocketAddr::V6(_) => None,
                }))
            })
            .await?
            .ok_or(SocksError::DnsFailure)?;
            address = Address::Socket(socket);
        }
    }

    let req = Request(&address);
    let mut send_buf = BytesMut::with_capacity(req.len());
    req.write_to_buf(&mut send_buf)?;
    send_message(&mut conn, &send_buf).await?;

    let res: Response = read_message(&mut conn, &mut [0; 8], |_| 8).await?;
    if res.0 == Status::Success {
        Ok(conn)
    } else {
        Err(SocksV4Error::Command(res.0).into())
    }
}

impl<C> Service<Uri> for SocksV4<C>
where
    C: Service<Uri>,
    C::Future: Send + 'static,
    C::Response: Read + Write + Unpin + Send + 'static,
    C::Error: Send + 'static,
{
    type Response = C::Response;
    type Error = SocksError<C::Error>;
    type Future = Handshaking<C::Future, C::Response, C::Error>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(SocksError::Inner)
    }

    fn call(&mut self, dst: Uri) -> Self::Future {
        let validated = Address::from_uri(&dst).map(|address| {
            let connecting = self.inner.call(self.config.proxy.clone());
            (address, connecting)
        });
        let local_dns = self.config.local_dns;

        let fut = async move {
            let (address, connecting) = validated?;
            let conn = connecting.await.map_err(SocksError::Inner)?;
            execute(conn, address, local_dns).await
        };

        Handshaking {
            fut: Box::pin(fut),
            _marker: Default::default(),
        }
    }
}
