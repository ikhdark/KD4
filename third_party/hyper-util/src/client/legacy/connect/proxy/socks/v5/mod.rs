mod errors;
pub use errors::*;

pub(super) mod messages;
use messages::*;

use std::fmt;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::task::{Context, Poll};

use http::Uri;
use hyper::rt::{Read, Write};
use tower_service::Service;

use bytes::BytesMut;

use super::{Handshaking, SocksError, destination, read_message, resolve_local, send_message};

/// Tunnel Proxy via SOCKSv5
///
/// This is a connector that can be used by the `legacy::Client`. It wraps
/// another connector, and after getting an underlying connection, it establishes
/// a TCP tunnel over it using SOCKSv5.
#[derive(Debug, Clone)]
pub struct SocksV5<C> {
    inner: C,
    config: SocksConfig,
}

#[derive(Clone)]
struct SocksConfig {
    proxy: Uri,
    proxy_auth: Option<Arc<(String, String)>>,

    local_dns: bool,
    optimistic: bool,
}

impl fmt::Debug for SocksConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SocksConfig")
            .field("proxy_host", &self.proxy.host())
            .field("proxy_port", &self.proxy.port_u16())
            .field("has_proxy_auth", &self.proxy_auth.is_some())
            .field("local_dns", &self.local_dns)
            .field("optimistic", &self.optimistic)
            .finish()
    }
}

impl<C> SocksV5<C> {
    /// Create a new SOCKSv5 handshake service.
    ///
    /// Wraps an underlying connector and stores the address of a tunneling
    /// proxying server.
    ///
    /// A `SocksV5` can then be called with any destination. The `dst` passed to
    /// `call` will not be used to create the underlying connection, but will
    /// be used in a SOCKS handshake with the proxy destination.
    pub fn new(proxy_dst: Uri, connector: C) -> Self {
        Self {
            inner: connector,
            config: SocksConfig::new(proxy_dst),
        }
    }

    /// Use User/Pass authentication method during handshake.
    ///
    /// Each field may contain at most 255 bytes. Oversized credentials
    /// cause the connector to return an authentication error before opening a connection.
    /// 0 length strings are allowed despite RFC prohibiting it. This is done for
    /// compatibility with server implementations that use empty credentials
    /// to allow returning error codes during IP authentication.
    pub fn with_auth(mut self, user: String, pass: String) -> Self {
        self.config.proxy_auth = Some(Arc::new((user, pass)));
        self
    }

    /// Resolve domain names locally on the client, rather than on the proxy server.
    ///
    /// Disabled by default as local resolution of domain names can be detected as a
    /// DNS leak. Uses the first answer, without retrying other addresses.
    pub fn local_dns(mut self, local_dns: bool) -> Self {
        self.config.local_dns = local_dns;
        self
    }

    /// Send all messages of the handshake optimistically (without waiting for server response).
    ///
    /// A typical SOCKS handshake with user/pass authentication takes 3 round trips Optimistic sending
    /// can reduce round trip times and dramatically increase speed of handshake at the cost of
    /// reduced portability; many server implementations do not support optimistic sending as it
    /// is not defined in the RFC.
    ///
    /// Recommended to ensure connector works correctly without optimistic sending before trying
    /// with optimistic sending.
    pub fn send_optimistically(mut self, optimistic: bool) -> Self {
        self.config.optimistic = optimistic;
        self
    }
}

impl SocksConfig {
    fn new(proxy: Uri) -> Self {
        Self {
            proxy,
            proxy_auth: None,

            local_dns: false,
            optimistic: false,
        }
    }

    fn authentication(&self) -> Option<AuthenticationReq<'_>> {
        self.proxy_auth
            .as_deref()
            .map(|(user, pass)| AuthenticationReq(user, pass))
    }

    async fn execute<T, E>(self, mut conn: T, mut address: Address) -> Result<T, SocksError<E>>
    where
        T: Read + Write + Unpin,
    {
        if self.local_dns {
            if let Address::Domain(host, port) = address {
                let socket = resolve_local(move || Ok((host, port).to_socket_addrs()?.next()))
                    .await?
                    .ok_or(SocksError::DnsFailure)?;
                address = Address::Socket(socket);
            }
        }

        let auth = self.authentication();
        let method = if auth.is_some() {
            AuthMethod::UserPass
        } else {
            AuthMethod::NoAuth
        };
        let request = ProxyReq(&address);
        let auth_len = auth.as_ref().map_or(0, AuthenticationReq::len);
        let capacity = if self.optimistic {
            3 + auth_len + request.len()
        } else {
            3.max(auth_len).max(request.len())
        };
        let mut send_buf = BytesMut::with_capacity(capacity);
        // The largest server reply carries a 255-byte domain plus framing.
        let mut recv_buf = [0; 262];

        NegotiationReq(&method).write_to_buf(&mut send_buf);
        if self.optimistic {
            if let Some(auth) = &auth {
                auth.write_to_buf(&mut send_buf).map_err(SocksV5Error::from)?;
            }
            request.write_to_buf(&mut send_buf)?;
        }
        send_message(&mut conn, &send_buf).await?;

        let negotiation: NegotiationRes = read_message(&mut conn, &mut recv_buf, |_| 2).await?;
        if negotiation.0 == AuthMethod::NoneAcceptable {
            return Err(SocksV5Error::Auth(AuthError::Unsupported).into());
        }
        if negotiation.0 != method {
            return Err(SocksV5Error::Auth(AuthError::MethodMismatch).into());
        }

        if let Some(auth) = auth {
            if !self.optimistic {
                send_buf.clear();
                auth.write_to_buf(&mut send_buf).map_err(SocksV5Error::from)?;
                send_message(&mut conn, &send_buf).await?;
            }

            let authentication: AuthenticationRes = read_message(&mut conn, &mut recv_buf, |_| 2).await?;
            if !authentication.0 {
                return Err(SocksV5Error::Auth(AuthError::Failed).into());
            }
        }

        if !self.optimistic {
            send_buf.clear();
            request.write_to_buf(&mut send_buf)?;
            send_message(&mut conn, &send_buf).await?;
        }

        let response: ProxyRes = read_message(&mut conn, &mut recv_buf, ProxyRes::frame_len).await?;
        if response.0 == Status::Success {
            Ok(conn)
        } else {
            Err(SocksV5Error::Command(response.0).into())
        }
    }
}

impl Address {
    fn from_uri<E>(dst: &Uri) -> Result<Self, SocksError<E>> {
        let (host, port) = destination(dst)?;
        match host.parse::<IpAddr>() {
            Ok(ip) => Ok(Self::Socket(SocketAddr::new(ip, port))),
            Err(_) if host.len() <= 255 => Ok(Self::Domain(host.to_owned(), port)),
            Err(_) => Err(SocksV5Error::HostTooLong.into()),
        }
    }
}

impl<C> Service<Uri> for SocksV5<C>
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
        let validated = (|| {
            let address = Address::from_uri(&dst)?;
            if let Some(auth) = self.config.authentication() {
                auth.lengths().map_err(SocksV5Error::from)?;
            }
            let connecting = self.inner.call(self.config.proxy.clone());
            Ok::<_, SocksError<C::Error>>((address, connecting, self.config.clone()))
        })();

        let fut = async move {
            let (address, connecting, config) = validated?;
            let conn = connecting.await.map_err(SocksError::Inner)?;
            config.execute(conn, address).await
        };

        Handshaking {
            fut: Box::pin(fut),
            _marker: Default::default(),
        }
    }
}
