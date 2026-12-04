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

#[cfg(test)]
mod framing_tests {
    use super::*;
    use bytes::{Buf, Bytes};

    struct Reader(Bytes);

    impl Read for Reader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            mut buf: hyper::rt::ReadBufCursor<'_>,
        ) -> Poll<std::io::Result<()>> {
            let count = buf.remaining().min(self.0.len());
            buf.put_slice(&self.0[..count]);
            self.0.advance(count);
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Debug)]
    struct Message;

    impl TryFrom<&mut &[u8]> for Message {
        type Error = ParsingError;

        fn try_from(bytes: &mut &[u8]) -> Result<Self, Self::Error> {
            if bytes.len() < 2 {
                Err(ParsingError::Incomplete)
            } else {
                bytes.advance(2);
                Ok(Self)
            }
        }
    }

    #[tokio::test]
    async fn eof_reports_io_source_for_empty_or_truncated_frames() {
        use std::error::Error;
        for incoming in [&b""[..], &b"x"[..]] {
            let mut reader = Reader(Bytes::from_static(incoming));
            let err = read_message::<_, Message, std::io::Error>(&mut reader, &mut [0; 2], |_| 2)
                .await
                .unwrap_err();
            let source = err.source().unwrap().downcast_ref::<std::io::Error>().unwrap();
            assert_eq!(source.kind(), std::io::ErrorKind::UnexpectedEof);
        }
    }

    #[tokio::test]
    async fn handshake_frame_leaves_following_tunnel_bytes_on_inner_transport() {
        let mut reader = Reader(Bytes::from_static(b"OKhello"));
        read_message::<_, Message, std::io::Error>(&mut reader, &mut [0; 2], |_| 2)
            .await
            .unwrap();
        assert_eq!(reader.0, &b"hello"[..]);
    }
}

impl<F, T, E> Future for Handshaking<F, T, E>
where
    F: Future<Output = Result<T, E>>,
{
    type Output = Result<T, SocksError<E>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.project().fut.poll(cx)
    }
}

#[cfg(all(test, feature = "tokio"))]
mod tests {
    use super::{SocksError, SocksV4, SocksV5, resolve_local, v4, v5};
    use crate::rt::TokioIo;

    use http::Uri;
    use hyper::rt::{Read, ReadBuf, ReadBufCursor, Write};
    use std::future::{Ready, ready};
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll, ready};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
    use tower_service::Service;

    const GREETING: &[u8] = b"entire tunneled greeting";
    const V4_OK: &[u8] = &[0, 90, 0, 0, 0, 0, 0, 0];
    const V5_OK: &[u8] = &[5, 0, 0, 1, 0, 0, 0, 0, 0, 0];

    #[derive(Debug)]
    struct Connector<T>(Option<T>);

    impl<T> Service<Uri> for Connector<T> {
        type Response = T;
        type Error = io::Error;
        type Future = Ready<io::Result<T>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, uri: Uri) -> Self::Future {
            assert_eq!(uri, proxy());
            ready(Ok(self.0.take().expect("unexpected proxy connection")))
        }
    }

    // Unlike a bare TCP stream, this transport emits no bytes until flushed.
    struct Buffered {
        io: TokioIo<DuplexStream>,
        pending: Vec<u8>,
        flushes: usize,
        writes: usize,
        until_split: Option<usize>,
        write_closed: bool,
    }

    impl Buffered {
        fn new(io: DuplexStream, until_split: Option<usize>) -> Self {
            Self {
                io: TokioIo::new(io),
                pending: Vec::new(),
                flushes: 0,
                writes: 0,
                until_split,
                write_closed: false,
            }
        }
    }

    impl Read for Buffered {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            mut buf: ReadBufCursor<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            match this.until_split {
                None => Pin::new(&mut this.io).poll_read(cx, buf),
                Some(0) => {
                    this.until_split = None;
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
                Some(left) => {
                    let mut tmp = [0; 262];
                    let n = left.min(buf.remaining()).min(tmp.len());
                    let mut limited = ReadBuf::new(&mut tmp[..n]);
                    ready!(Pin::new(&mut this.io).poll_read(cx, limited.unfilled()))?;
                    let received = limited.filled();
                    this.until_split = Some(left - received.len());
                    buf.put_slice(received);
                    Poll::Ready(Ok(()))
                }
            }
        }
    }

    impl Write for Buffered {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            if self.write_closed {
                return Poll::Ready(Ok(0));
            }
            self.pending.extend_from_slice(bytes);
            self.writes += 1;
            Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            while !this.pending.is_empty() {
                let n = ready!(Pin::new(&mut this.io).poll_write(cx, &this.pending))?;
                assert_ne!(n, 0);
                this.pending.drain(..n);
            }
            this.flushes += 1;
            Pin::new(&mut this.io).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.io).poll_shutdown(cx)
        }
    }

    fn proxy() -> Uri {
        "http://127.0.0.1:1080".parse().unwrap()
    }

    async fn expect_bytes(server: &mut DuplexStream, expected: &[u8]) {
        let mut bytes = vec![0; expected.len()];
        server.read_exact(&mut bytes).await.unwrap();
        assert!(
            bytes == expected,
            "unexpected wire frame ({} bytes)",
            expected.len()
        );
    }

    async fn within<T>(fut: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(3), fut)
            .await
            .expect("loopback handshake fixture stalled")
    }

    async fn check_v4(dst: &str, request: &[u8], split: Option<usize>) {
        let (client, mut server) = tokio::io::duplex(1024);
        let client = Buffered::new(client, split);
        let mut connector = SocksV4::new(proxy(), Connector(Some(client)));
        let connect = connector.call(dst.parse().unwrap());
        within(async {
            let (result, ()) = tokio::join!(connect, async {
                expect_bytes(&mut server, request).await;
                server.write_all(&[V4_OK, GREETING].concat()).await.unwrap();
            });
            let mut client = result.unwrap();
            assert_eq!(client.writes, 1);
            assert_eq!(client.flushes, 1);
            expect_bytes(client.io.inner_mut(), GREETING).await;
        })
        .await;
    }

    async fn check_v5(
        dst: &str,
        request: &[u8],
        auth: Option<(&str, &str)>,
        optimistic: bool,
        response: &[u8],
        split: Option<usize>,
    ) {
        let (client, mut server) = tokio::io::duplex(1024);
        let mut connector = SocksV5::new(
            proxy(),
            Connector(Some(Buffered::new(
                client,
                split.map(|at| at + 2 + 2 * usize::from(auth.is_some())),
            ))),
        )
        .send_optimistically(optimistic);
        let method = if let Some((user, pass)) = auth {
            connector = connector.with_auth(user.to_owned(), pass.to_owned());
            2
        } else {
            0
        };
        let mut frames = vec![vec![5, 1, method]];
        if let Some((user, pass)) = auth {
            let mut frame = vec![1, user.len() as u8];
            frame.extend_from_slice(user.as_bytes());
            frame.push(pass.len() as u8);
            frame.extend_from_slice(pass.as_bytes());
            frames.push(frame);
        }
        frames.push(request.to_vec());
        let connect = connector.call(dst.parse().unwrap());
        within(async {
            let (result, ()) = tokio::join!(connect, async {
                let negotiation = [5, method];
                let authentication = [1, 0];
                if optimistic {
                    expect_bytes(&mut server, &frames.concat()).await;
                    let auth_reply = if auth.is_some() {
                        &authentication[..]
                    } else {
                        &[]
                    };
                    server
                        .write_all(&[&negotiation, auth_reply, response, GREETING].concat())
                        .await
                        .unwrap();
                } else {
                    expect_bytes(&mut server, &frames[0]).await;
                    server.write_all(&negotiation).await.unwrap();
                    if auth.is_some() {
                        expect_bytes(&mut server, &frames[1]).await;
                        server.write_all(&authentication).await.unwrap();
                    }
                    expect_bytes(&mut server, request).await;
                    server
                        .write_all(&[response, GREETING].concat())
                        .await
                        .unwrap();
                }
            });
            let mut client = result.unwrap();
            let steps = if optimistic { 1 } else { frames.len() };
            assert_eq!(client.writes, steps);
            assert_eq!(client.flushes, steps);
            expect_bytes(client.io.inner_mut(), GREETING).await;
        })
        .await;
    }

    #[tokio::test]
    async fn destination_defaults_and_exact_reply_boundaries() {
        let cases = [
            ("http://127.0.0.1/", 80u16),
            ("https://127.0.0.1/", 443),
            ("http://127.0.0.1:8443/", 8443),
            ("custom://127.0.0.1/", 443),
            ("127.0.0.1:1081", 1081),
        ];
        for (uri, port) in cases {
            let [high, low] = port.to_be_bytes();
            check_v4(uri, &[4, 1, high, low, 127, 0, 0, 1, 0], None).await;
            check_v5(
                uri,
                &[5, 1, 0, 1, 127, 0, 0, 1, high, low],
                None,
                false,
                V5_OK,
                None,
            )
            .await;
        }

        // SOCKS4a sends the name to the proxy, using an empty user ID.
        let request = [&[4, 1, 0, 80, 0, 0, 0, 255, 0][..], b"fixture.test\0"].concat();
        check_v4("http://fixture.test/", &request, None).await;

        for split in 1..V4_OK.len() {
            check_v4(
                "http://127.0.0.1/",
                &[4, 1, 0, 80, 127, 0, 0, 1, 0],
                Some(split),
            )
            .await;
        }
        let mut response_ipv6 = [0; 22];
        response_ipv6[..4].copy_from_slice(&[5, 0, 0, 4]);
        let response_domain = [&[5, 0, 0, 3, 255][..], &vec![b'x'; 255], &[0, 0]].concat();
        let mut request = [0; 22];
        request[..4].copy_from_slice(&[5, 1, 0, 4]);
        request[19] = 1;
        request[21] = 80;
        for reply in [V5_OK, &response_ipv6, &response_domain] {
            for split in 1..reply.len() {
                check_v5("http://[::1]/", &request, None, false, reply, Some(split)).await;
            }
        }
    }

    #[tokio::test]
    async fn longest_requests_and_batching() {
        let long_domain = [63, 63, 63, 63].map(|n| "x".repeat(n)).join(".");
        assert_eq!(long_domain.len(), 255);
        let url = format!("http://{long_domain}/");
        let mut request = vec![5, 1, 0, 3, 255];
        request.extend_from_slice(long_domain.as_bytes());
        request.extend_from_slice(&[0, 80]);
        let user = "ü".repeat(127) + "x";
        let pass = "p".repeat(255);
        for optimistic in [false, true] {
            for auth in [None, Some((&user[..], &pass[..])), Some(("", ""))] {
                check_v5(&url, &request, auth, optimistic, V5_OK, None).await;
            }
        }
    }

    #[tokio::test]
    async fn invalid_destination_and_credentials_do_not_contact_proxy() {
        let mut v4 = SocksV4::new(proxy(), Connector::<Buffered>(None));
        assert!(matches!(
            v4.call("http://[::1]/".parse().unwrap()).await,
            Err(SocksError::V4(v4::SocksV4Error::IpV6))
        ));
        assert!(matches!(
            v4.call("/".parse().unwrap()).await,
            Err(SocksError::MissingHost)
        ));

        let mut v5 = SocksV5::new(proxy(), Connector::<Buffered>(None));
        let uri = format!("http://{}/", "a".repeat(256)).parse().unwrap();
        assert!(matches!(
            v5.call(uri).await,
            Err(SocksError::V5(v5::SocksV5Error::HostTooLong))
        ));
        for optimistic in [false, true] {
            use v5::{AuthError, SocksV5Error};
            for oversized in ["x".repeat(256), "ü".repeat(128)] {
                let mut username = SocksV5::new(proxy(), Connector::<Buffered>(None))
                    .with_auth(oversized.clone(), String::new())
                    .send_optimistically(optimistic);
                assert!(matches!(
                    username.call("http://127.0.0.1/".parse().unwrap()).await,
                    Err(SocksError::V5(SocksV5Error::Auth(
                        AuthError::UsernameTooLong
                    )))
                ));
                let mut password = SocksV5::new(proxy(), Connector::<Buffered>(None))
                    .with_auth(String::new(), oversized)
                    .send_optimistically(optimistic);
                assert!(matches!(
                    password.call("http://127.0.0.1/".parse().unwrap()).await,
                    Err(SocksError::V5(SocksV5Error::Auth(
                        AuthError::PasswordTooLong
                    )))
                ));
            }
        }
    }

    #[tokio::test]
    async fn closed_writer_is_an_io_error() {
        let (client, _server) = tokio::io::duplex(1024);
        let mut client = Buffered::new(client, None);
        client.write_closed = true;
        let mut connector = SocksV5::new(proxy(), Connector(Some(client)));
        let result = within(connector.call("http://fixture.test/".parse().unwrap())).await;
        assert!(matches!(
            result,
            Err(SocksError::Io(err)) if err.kind() == io::ErrorKind::WriteZero
        ));
    }

    #[tokio::test]
    async fn redaction_and_auth_rejection() {
        const USER: &str = "fixture-user-sentinel";
        const PASS: &str = "fixture-pass-sentinel";
        for auth in [false, true] {
            let (client, mut server) = tokio::io::duplex(1024);
            let mut connector = SocksV5::new(proxy(), Connector(Some(TokioIo::new(client))));
            if auth {
                connector = connector.with_auth(USER.into(), PASS.into());
            }
            for formatted in [
                format!("{connector:?}"),
                format!("{:?}", v5::messages::AuthenticationReq(USER, PASS)),
            ] {
                assert!(!formatted.contains(USER) && !formatted.contains(PASS));
            }
            let connect = connector.call("http://127.0.0.1/".parse().unwrap());
            within(async {
                let (result, ()) = tokio::join!(connect, async {
                    expect_bytes(&mut server, &[5, 1, if auth { 2 } else { 0 }]).await;
                    server.write_all(&[5, 255]).await.unwrap();
                });
                let Err(err) = result else {
                    panic!("method refusal unexpectedly succeeded")
                };
                assert!(matches!(
                    err,
                    SocksError::V5(v5::SocksV5Error::Auth(v5::AuthError::Unsupported))
                ));
                assert!(err.to_string().contains("offered authentication method"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn async_resolution_and_caller_cancellation() {
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        within(async {
            let (resolved, ()) = tokio::join!(
                resolve_local(move || {
                    ready_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    Ok(42)
                }),
                async {
                    ready_rx.await.unwrap();
                    release_tx.send(()).unwrap();
                }
            );
            assert_eq!(resolved.unwrap(), 42);
        })
        .await;

        // A caller's timeout cancels a pending negotiation and drops its transport.
        let (client, mut server) = tokio::io::duplex(1024);
        let mut connector = SocksV5::new(proxy(), Connector(Some(TokioIo::new(client))));
        let connect = connector.call("http://127.0.0.1/".parse().unwrap());
        within(async {
            let (result, ()) = tokio::join!(
                tokio::time::timeout(Duration::from_millis(100), connect),
                async {
                    expect_bytes(&mut server, &[5, 1, 0]).await;
                    let mut byte = [0];
                    assert_eq!(server.read(&mut byte).await.unwrap(), 0);
                }
            );
            assert!(result.is_err());
        })
        .await;
    }

    #[tokio::test]
    async fn cancelled_resolution_holds_capacity_until_blocking_work_finishes() {
        static LOOKUPS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        within(async {
            let first = tokio::spawn(super::resolve_local_with_limit(&LOOKUPS, move || {
                started_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                Ok(())
            }));
            started_rx.await.unwrap();
            first.abort();
            assert!(first.await.unwrap_err().is_cancelled());
            assert_eq!(LOOKUPS.available_permits(), 0);
            release_tx.send(()).unwrap();
            assert_eq!(
                super::resolve_local_with_limit(&LOOKUPS, || Ok(42))
                    .await
                    .unwrap(),
                42
            );
        })
        .await;
    }

    #[test]
    fn local_resolution_does_not_require_a_tokio_runtime() {
        use std::sync::Arc;
        use std::task::{Wake, Waker};
        use std::thread;
        use std::time::Instant;

        struct Notify(thread::Thread);

        impl Wake for Notify {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }

        assert!(tokio::runtime::Handle::try_current().is_err());
        let waker = Waker::from(Arc::new(Notify(thread::current())));
        let mut cx = Context::from_waker(&waker);
        let mut resolution = std::pin::pin!(resolve_local(|| Ok(42)));
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match resolution.as_mut().poll(&mut cx) {
                Poll::Ready(resolved) => {
                    assert_eq!(resolved.unwrap(), 42);
                    break;
                }
                Poll::Pending => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    assert!(!remaining.is_zero(), "local DNS outside Tokio stalled");
                    thread::park_timeout(remaining);
                }
            }
        }
    }

    #[tokio::test]
    async fn local_dns_sends_socket_addresses() {
        let (client, mut server) = tokio::io::duplex(1024);
        let mut v4 = SocksV4::new(proxy(), Connector(Some(TokioIo::new(client)))).local_dns(true);
        within(async {
            let (result, ()) = tokio::join!(v4.call("http://localhost/".parse().unwrap()), async {
                expect_bytes(&mut server, &[4, 1, 0, 80, 127, 0, 0, 1, 0]).await;
                server.write_all(V4_OK).await.unwrap();
            });
            assert!(result.is_ok());
        })
        .await;

        let (client, mut server) = tokio::io::duplex(1024);
        let mut v5 = SocksV5::new(proxy(), Connector(Some(TokioIo::new(client)))).local_dns(true);
        within(async {
            let (result, ()) = tokio::join!(v5.call("https://localhost/".parse().unwrap()), async {
                expect_bytes(&mut server, &[5, 1, 0]).await;
                server.write_all(&[5, 0]).await.unwrap();
                expect_bytes(&mut server, &[5, 1, 0]).await;
                match server.read_u8().await.unwrap() {
                    1 => expect_bytes(&mut server, &[127, 0, 0, 1]).await,
                    4 => expect_bytes(&mut server, &std::net::Ipv6Addr::LOCALHOST.octets()).await,
                    _ => panic!("expected an IP address from local DNS"),
                }
                expect_bytes(&mut server, &443u16.to_be_bytes()).await;
                server.write_all(V5_OK).await.unwrap();
            });
            assert!(result.is_ok());
        })
        .await;
    }
}
