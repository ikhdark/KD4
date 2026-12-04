use std::error::Error as StdError;
use std::io::{self, IoSlice};
use std::marker::PhantomData;
use std::pin::Pin;
use std::task::{self, Poll, ready};

use bytes::{Buf, Bytes};
use http::{HeaderMap, HeaderValue, Uri};
use hyper::rt::{Read, ReadBufCursor, Write};
use pin_project_lite::pin_project;
use tower_service::Service;

use crate::client::legacy::connect::{Connected, Connection};

/// Tunnel Proxy via HTTP CONNECT
///
/// This is a connector that can be used by the `legacy::Client`. It wraps
/// another connector, and after getting an underlying connection, it creates
/// an HTTP CONNECT tunnel over it.
#[derive(Debug, Clone)]
pub struct Tunnel<C> {
    headers: Headers,
    inner: C,
    proxy_dst: Uri,
}

#[derive(Clone, Debug)]
enum Headers {
    Empty,
    Auth(HeaderValue),
    Extra(HeaderMap),
}

#[derive(Debug)]
pub enum TunnelError {
    ConnectFailed(Box<dyn StdError + Send + Sync>),
    Io(std::io::Error),
    MissingHost,
    MissingPort,
    ProxyAuthRequired,
    ProxyHeadersTooLong,
    TunnelUnexpectedEof,
    TunnelUnsuccessful,
}

pin_project! {
    // Not publicly exported (so missing_docs doesn't trigger).
    //
    // We return this `Future` instead of the `Pin<Box<dyn Future>>` directly
    // so that users don't rely on it fitting in a `Pin<Box<dyn Future>>` slot
    // (and thus we can change the type in the future).
    #[must_use = "futures do nothing unless polled"]
    #[allow(missing_debug_implementations)]
    pub struct Tunneling<F, T> {
        #[pin]
        fut: BoxTunneling<T>,
        _marker: PhantomData<F>,
    }
}

type BoxTunneling<T> = Pin<Box<dyn Future<Output = Result<T, TunnelError>> + Send>>;

/// A transport established by an HTTP CONNECT tunnel.
///
/// Any destination bytes read along with the proxy response are delivered before
/// reading from the underlying transport.
#[derive(Debug)]
pub struct TunnelIo<T> {
    inner: T,
    read_ahead: Bytes,
}

impl<T: Read + Unpin> Read for TunnelIo<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
        mut buf: ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.read_ahead.is_empty() {
            return Pin::new(&mut this.inner).poll_read(cx, buf);
        }
        let len = buf.remaining().min(this.read_ahead.len());
        buf.put_slice(&this.read_ahead[..len]);
        this.read_ahead.advance(len);
        Poll::Ready(Ok(()))
    }
}

impl<T: Write + Unpin> Write for TunnelIo<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }
}

impl<T: Connection> Connection for TunnelIo<T> {
    fn connected(&self) -> Connected {
        self.inner.connected()
    }
}

impl<C> Tunnel<C> {
    /// Create a new Tunnel service.
    ///
    /// This wraps an underlying connector, and stores the address of a
    /// tunneling proxy server.
    ///
    /// A `Tunnel` can then be called with any destination. The `dst` passed to
    /// `call` will not be used to create the underlying connection, but will
    /// be used in an HTTP CONNECT request sent to the proxy destination.
    pub fn new(proxy_dst: Uri, connector: C) -> Self {
        Self {
            headers: Headers::Empty,
            inner: connector,
            proxy_dst,
        }
    }

    /// Add `proxy-authorization` header value to the CONNECT request.
    pub fn with_auth(mut self, mut auth: HeaderValue) -> Self {
        // just in case the user forgot
        auth.set_sensitive(true);
        match self.headers {
            Headers::Empty => {
                self.headers = Headers::Auth(auth);
            }
            Headers::Auth(ref mut existing) => {
                *existing = auth;
            }
            Headers::Extra(ref mut extra) => {
                extra.insert(http::header::PROXY_AUTHORIZATION, auth);
            }
        }

        self
    }

    /// Add extra headers to be sent with the CONNECT request.
    ///
    /// If existing headers have been set, these will be merged. The Host header
    /// is always generated from the CONNECT destination.
    pub fn with_headers(mut self, mut headers: HeaderMap) -> Self {
        headers.remove(http::header::HOST);
        for (name, value) in &mut headers {
            if name == http::header::PROXY_AUTHORIZATION {
                value.set_sensitive(true);
            }
        }
        match self.headers {
            Headers::Empty => {
                self.headers = Headers::Extra(headers);
            }
            Headers::Auth(auth) => {
                headers
                    .entry(http::header::PROXY_AUTHORIZATION)
                    .or_insert(auth);
                self.headers = Headers::Extra(headers);
            }
            Headers::Extra(ref mut extra) => {
                extra.extend(headers);
            }
        }

        self
    }
}

impl<C> Service<Uri> for Tunnel<C>
where
    C: Service<Uri>,
    C::Future: Send + 'static,
    C::Response: Read + Write + Unpin + Send + 'static,
    C::Error: Into<Box<dyn StdError + Send + Sync>>,
{
    type Response = TunnelIo<C::Response>;
    type Error = TunnelError;
    type Future = Tunneling<C::Future, TunnelIo<C::Response>>;

    fn poll_ready(&mut self, cx: &mut task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        ready!(self.inner.poll_ready(cx)).map_err(|e| TunnelError::ConnectFailed(e.into()))?;
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, dst: Uri) -> Self::Future {
        let connecting = self.inner.call(self.proxy_dst.clone());
        let headers = self.headers.clone();

        Tunneling {
            fut: Box::pin(async move {
                let conn = connecting
                    .await
                    .map_err(|e| TunnelError::ConnectFailed(e.into()))?;
                tunnel(
                    conn,
                    dst.host().ok_or(TunnelError::MissingHost)?,
                    super::destination_port(&dst).ok_or(TunnelError::MissingPort)?,
                    &headers,
                )
                .await
            }),
            _marker: PhantomData,
        }
    }
}

impl<F, T, E> Future for Tunneling<F, TunnelIo<T>>
where
    F: Future<Output = Result<T, E>>,
{
    type Output = Result<TunnelIo<T>, TunnelError>;

    fn poll(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        self.project().fut.poll(cx)
    }
}

async fn tunnel<T>(
    mut conn: T,
    host: &str,
    port: u16,
    headers: &Headers,
) -> Result<TunnelIo<T>, TunnelError>
where
    T: Read + Write + Unpin,
{
    let mut buf = format!(
        "\
         CONNECT {host}:{port} HTTP/1.1\r\n\
         Host: {host}:{port}\r\n\
         "
    )
    .into_bytes();

    match headers {
        Headers::Auth(auth) => {
            buf.extend_from_slice(b"Proxy-Authorization: ");
            buf.extend_from_slice(auth.as_bytes());
            buf.extend_from_slice(b"\r\n");
        }
        Headers::Extra(extra) => {
            for (name, value) in extra {
                buf.extend_from_slice(name.as_str().as_bytes());
                buf.extend_from_slice(b": ");
                buf.extend_from_slice(value.as_bytes());
                buf.extend_from_slice(b"\r\n");
            }
        }
        Headers::Empty => (),
    }

    // headers end
    buf.extend_from_slice(b"\r\n");

    crate::rt::write_all(&mut conn, &buf)
        .await
        .map_err(TunnelError::Io)?;

    super::flush(&mut conn).await.map_err(TunnelError::Io)?;

    let mut buf = [0; 8192];
    let mut pos = 0;
    let mut start = 0;
    let mut scanned = 0;
    let mut line_start = 0;
    let mut saw_status = false;

    loop {
        while let Some(relative) = buf[scanned..pos].iter().position(|&byte| byte == b'\n') {
            scanned += relative + 1;
            let line = &buf[line_start..scanned - 1];
            line_start = scanned;
            // httparse accepts CRLF and LF, including empty lines before the status line.
            if !line.is_empty() && line != b"\r" {
                saw_status = true;
                continue;
            }
            if !saw_status {
                continue;
            }

            let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
            let mut res = httparse::Response::new(&mut headers);
            #[cfg(test)]
            PARSED_BYTES.with(|bytes| bytes.set(bytes.get() + scanned - start));
            match res.parse(&buf[start..scanned]) {
                Ok(httparse::Status::Complete(end)) => match res.code {
                    Some(200..=299) => {
                        return Ok(TunnelIo {
                            inner: conn,
                            read_ahead: Bytes::copy_from_slice(&buf[start + end..pos]),
                        });
                    }
                    Some(407) => return Err(TunnelError::ProxyAuthRequired),
                    Some(100..=199) if res.code != Some(101) => {
                        start += end;
                        saw_status = false;
                    }
                    _ => return Err(TunnelError::TunnelUnsuccessful),
                },
                _ => return Err(TunnelError::TunnelUnsuccessful),
            }
        }
        scanned = pos;

        if pos == buf.len() {
            return Err(TunnelError::ProxyHeadersTooLong);
        }
        let n = crate::rt::read(&mut conn, &mut buf[pos..])
            .await
            .map_err(TunnelError::Io)?;
        if n == 0 {
            return Err(TunnelError::TunnelUnexpectedEof);
        }
        pos += n;
    }
}

const MAX_HEADERS: usize = 100;

#[cfg(test)]
std::thread_local! {
    static PARSED_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl std::fmt::Display for TunnelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("tunnel error: ")?;

        f.write_str(match self {
            TunnelError::MissingHost => "missing destination host",
            TunnelError::MissingPort => "missing destination port",
            TunnelError::ProxyAuthRequired => "proxy authorization required",
            TunnelError::ProxyHeadersTooLong => "proxy response headers too long",
            TunnelError::TunnelUnexpectedEof => "unexpected end of file",
            TunnelError::TunnelUnsuccessful => "unsuccessful",
            TunnelError::ConnectFailed(_) => "failed to create underlying connection",
            TunnelError::Io(_) => "io error establishing tunnel",
        })
    }
}

impl std::error::Error for TunnelError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            TunnelError::Io(e) => Some(e),
            TunnelError::ConnectFailed(e) => Some(&**e),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Buffered<'a> {
        output: Vec<u8>,
        input: &'a [u8],
        max_read: usize,
        flushed: bool,
    }

    impl<'a> Buffered<'a> {
        fn new(input: &'a [u8], max_read: usize) -> Self {
            Self { output: Vec::new(), input, max_read, flushed: false }
        }
    }

    impl Read for Buffered<'_> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut task::Context<'_>,
            mut cursor: ReadBufCursor<'_>,
        ) -> Poll<io::Result<()>> {
            assert!(self.flushed, "the proxy cannot respond before it sees the request");
            let count = cursor.remaining().min(self.max_read).min(self.input.len());
            cursor.put_slice(&self.input[..count]);
            self.input = &self.input[count..];
            Poll::Ready(Ok(()))
        }
    }

    impl Write for Buffered<'_> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut task::Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.output.extend_from_slice(bytes);
            Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(mut self: Pin<&mut Self>, _: &mut task::Context<'_>) -> Poll<io::Result<()>> {
            self.flushed = true;
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut task::Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Connection for Buffered<'_> {
        fn connected(&self) -> Connected {
            Connected::new().negotiated_h2()
        }
    }

    #[tokio::test]
    async fn passes_through_tunnel_data_after_interim_and_final_responses() {
        const REPLY: &[u8] = b"\r\nHTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\n\nHTTP/1.1 204 No Content\r\n\r\nserver hello";
        for chunk in [1, 7, REPLY.len()] {
            let mut io = tunnel(Buffered::new(REPLY, chunk), "[::1]", 80, &Headers::Empty)
                .await
                .unwrap();
            assert!(io.connected().is_negotiated_h2());
            let mut bytes = Vec::new();
            let mut buf = [0; 4];
            loop {
                let count = crate::rt::read(&mut io, &mut buf).await.unwrap();
                if count == 0 {
                    break;
                }
                bytes.extend_from_slice(&buf[..count]);
            }
            assert_eq!(bytes, b"server hello");
            crate::rt::write_all(&mut io, b"client hello").await.unwrap();
            assert_eq!(
                io.inner.output,
                b"CONNECT [::1]:80 HTTP/1.1\r\nHost: [::1]:80\r\n\r\nclient hello"
            );
        }
    }

    #[tokio::test]
    async fn recognizes_success_and_preserves_failure_diagnostics() {
        for code in [200, 201, 204, 299] {
            let response = format!("HTTP/1.1 {code} Valid\r\n\r\n");
            assert!(
                tunnel(Buffered::new(response.as_bytes(), 16), "localhost", 443, &Headers::Empty)
                    .await
                    .is_ok()
            );
        }

        for response in [
            &b"HTTP/1.1 101 Switching Protocols\r\n\r\n"[..],
            &b"HTTP/1.1 429 Too Many Requests\r\n\r\n"[..],
            &b"HTTP/1.1 503 Service Unavailable\r\n\r\n"[..],
        ] {
            let result = tunnel(Buffered::new(response, 16), "localhost", 443, &Headers::Empty).await;
            assert!(matches!(result, Err(TunnelError::TunnelUnsuccessful)));
        }
        let auth = b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n";
        let result = tunnel(Buffered::new(auth, 1), "localhost", 443, &Headers::Empty).await;
        assert!(matches!(result, Err(TunnelError::ProxyAuthRequired)));
    }

    #[tokio::test]
    async fn parses_a_complete_fragmented_header_only_once() {
        let mut reply = b"HTTP/1.1 200 OK\r\nExample: ".to_vec();
        reply.resize(8192 - 4, b'a');
        reply.extend_from_slice(b"\r\n\r\n");
        for chunk in [1, 16, 8192] {
            PARSED_BYTES.set(0);
            assert!(
                tunnel(Buffered::new(&reply, chunk), "localhost", 443, &Headers::Empty)
                    .await
                    .is_ok()
            );
            let baseline = reply.chunks(chunk).scan(0, |total, next| {
                *total += next.len();
                Some(*total)
            }).sum::<usize>();
            assert_eq!(PARSED_BYTES.get(), reply.len());
            assert_eq!(baseline, match chunk { 1 => 33_558_528, 16 => 2_101_248, _ => 8192 });
        }

        reply[8191] = b'a';
        let result = tunnel(Buffered::new(&reply, 16), "localhost", 443, &Headers::Empty).await;
        assert!(matches!(result, Err(TunnelError::ProxyHeadersTooLong)));
    }

    #[tokio::test]
    async fn retains_one_generated_host_and_redacts_all_proxy_authorization_values() {
        let mut extras = HeaderMap::new();
        extras.append(http::header::HOST, HeaderValue::from_static("wrong.example"));
        extras.append(http::header::HOST, HeaderValue::from_static("also-wrong.example"));
        extras.append(http::header::PROXY_AUTHORIZATION, HeaderValue::from_static("fixture-one"));
        extras.append(http::header::PROXY_AUTHORIZATION, HeaderValue::from_static("fixture-two"));
        let service = Tunnel::new(Uri::from_static("http://localhost"), ());
        let service = service.with_auth(HeaderValue::from_static("fixture-replaced"));
        assert!(!format!("{service:?}").contains("fixture-"));
        let service = service.with_headers(extras);
        assert!(!format!("{service:?}").contains("fixture-"));

        let result = tunnel(
            Buffered::new(b"HTTP/1.1 200 OK\r\n\r\n", 8192),
            "localhost",
            443,
            &service.headers,
        ).await.unwrap();
        let sent = std::str::from_utf8(&result.inner.output).unwrap();
        assert_eq!(sent.to_ascii_lowercase().matches("\r\nhost: ").count(), 1);
        assert!(sent.contains("\r\nHost: localhost:443\r\n"));
        assert!(sent.contains("fixture-one"));
        assert!(sent.contains("fixture-two"));
    }
}


