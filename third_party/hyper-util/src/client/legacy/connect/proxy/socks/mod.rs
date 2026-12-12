mod v5;
pub use v5::{SocksV5, SocksV5Error};

mod v4;
pub use v4::{SocksV4, SocksV4Error};

use pin_project_lite::pin_project;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use http::Uri;
use hyper::rt::{Read, Write};
use tokio::sync::{Semaphore, oneshot};

/// An error establishing a SOCKS proxy connection.
#[derive(Debug)]
pub enum SocksError<C> {
    /// The underlying connector could not reach the proxy.
    Inner(C),
    /// Reading or writing the SOCKS handshake failed.
    Io(std::io::Error),

    /// The destination could not be resolved locally.
    DnsFailure,
    /// The destination URI had no host.
    MissingHost,
    /// The destination URI had no port.
    MissingPort,

    /// The SOCKS4 exchange failed.
    V4(SocksV4Error),
    /// The SOCKS5 exchange failed.
    V5(SocksV5Error),

    /// The proxy reply could not be decoded.
    Parsing(ParsingError),
    /// The request could not be encoded.
    Serialize(SerializeError),
}

impl<C> SocksError<C> {
    /// Whether the proxy explicitly reported failure reaching this destination.
    ///
    /// Authentication, policy, transport, and ambiguous failures are not
    /// eligible for retries on another destination address.
    pub fn is_target_failure(&self) -> bool {
        match self {
            Self::V5(error) => error.is_target_failure(),
            _ => false,
        }
    }
}

#[derive(Debug)]
pub enum ParsingError {
    Incomplete,
    WouldOverflow,
    Other,
}

#[derive(Debug)]
pub enum SerializeError {
    WouldOverflow,
}

fn destination<E>(dst: &Uri) -> Result<(&str, u16), SocksError<E>> {
    let host = dst.host().ok_or(SocksError::MissingHost)?;
    // Preserve the legacy port for schemeless and non-HTTP(S) destinations.
    let port = super::destination_port(dst).unwrap_or(443);
    Ok((crate::client::strip_ipv6_brackets(host), port))
}

async fn resolve_local<T: Send + 'static>(
    lookup: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    // Bound DNS jobs before spawning to avoid filling the blocking pool's queue.
    static LOOKUPS: Semaphore = Semaphore::const_new(32);
    resolve_local_with_limit(&LOOKUPS, lookup).await
}

async fn resolve_local_with_limit<T: Send + 'static>(
    lookups: &'static Semaphore,
    lookup: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let permit = lookups.acquire().await.expect("DNS semaphore never closes");
    let (tx, rx) = oneshot::channel();
    let job = move || {
        if !tx.is_closed() {
            let _ = tx.send(lookup());
        }
        // Cancelling the caller does not free a slot while OS DNS is still running.
        drop(permit);
    };
    #[cfg(feature = "tokio")]
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn_blocking(job);
    } else {
        // Custom services can use these connectors outside a Tokio runtime.
        std::thread::Builder::new().name("socks-dns".into()).spawn(job)?;
    }
    #[cfg(not(feature = "tokio"))]
    std::thread::Builder::new().name("socks-dns".into()).spawn(job)?;

    rx.await
        .map_err(|err| io::Error::new(io::ErrorKind::Interrupted, err))?
}

// Read only the handshake frame; subsequent bytes belong to the tunnel.
async fn read_message<T, M, C>(
    conn: &mut T,
    buf: &mut [u8],
    frame_len: impl Fn(&[u8]) -> usize,
) -> Result<M, SocksError<C>>
where
    T: Read + Unpin,
    M: for<'a, 'b> TryFrom<&'a mut &'b [u8], Error = ParsingError>,
{
    let mut len = 0;
    loop {
        let mut view = &buf[..len];
        match M::try_from(&mut view) {
            Ok(res) => return Ok(res),
            Err(ParsingError::Incomplete) => (),
            Err(err) => return Err(err.into()),
        }

        let end = frame_len(&buf[..len]);
        if end <= len || end > buf.len() {
            return Err(ParsingError::WouldOverflow.into());
        }
        while len < end {
            let n = crate::rt::read(conn, &mut buf[len..end]).await?;
            if n == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
            }
            len += n;
        }
    }
}

async fn send_message<T: Write + Unpin>(conn: &mut T, buf: &[u8]) -> io::Result<()> {
    crate::rt::write_all(conn, buf).await?;
    super::flush(conn).await
}

impl<C> SocksError<C> {
    /// Borrow an underlying connector error without requiring the connector's
    /// error type to implement the standard Error trait.
    pub fn connector_error(&self) -> Option<&C> {
        match self {
            Self::Inner(err) => Some(err),
            _ => None,
        }
    }
}

impl<C> std::fmt::Display for SocksError<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SOCKS error: ")?;

        match self {
            Self::Inner(_) => f.write_str("failed to create underlying connection"),
            Self::Io(_) => f.write_str("io error during SOCKS handshake"),

            Self::DnsFailure => f.write_str("could not resolve to acceptable address type"),
            Self::MissingHost => f.write_str("missing destination host"),
            Self::MissingPort => f.write_str("missing destination port"),

            Self::Parsing(_) => f.write_str("failed parsing server response"),
            Self::Serialize(_) => f.write_str("failed serialize request"),

            Self::V4(e) => e.fmt(f),
            Self::V5(e) => e.fmt(f),
        }
    }
}

impl<C: std::fmt::Debug + std::fmt::Display> std::error::Error for SocksError<C> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::V4(err) => Some(err),
            Self::V5(err) => Some(err),
            // The wrapped connector can return a type that does not implement Error.
            _ => None,
        }
    }
}

impl<C> From<std::io::Error> for SocksError<C> {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl<C> From<ParsingError> for SocksError<C> {
    fn from(err: ParsingError) -> Self {
        Self::Parsing(err)
    }
}

impl<C> From<SerializeError> for SocksError<C> {
    fn from(err: SerializeError) -> Self {
        Self::Serialize(err)
    }
}

impl<C> From<SocksV4Error> for SocksError<C> {
    fn from(err: SocksV4Error) -> Self {
        Self::V4(err)
    }
}

impl<C> From<SocksV5Error> for SocksError<C> {
    fn from(err: SocksV5Error) -> Self {
        Self::V5(err)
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
    pub struct Handshaking<F, T, E> {
        #[pin]
        fut: BoxHandshaking<T, E>,
        _marker: std::marker::PhantomData<F>
    }
}

type BoxHandshaking<T, E> = Pin<Box<dyn Future<Output = Result<T, SocksError<E>>> + Send>>;

impl<F, T, E> Future for Handshaking<F, T, E>
where
    F: Future<Output = Result<T, E>>,
{
    type Output = Result<T, SocksError<E>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.project().fut.poll(cx)
    }
}
