//! TCP permits cover the full socket lifetime, including HTTP probes and upgrades.
//! The header deadline applies only until an upgrade succeeds.

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::extract::connect_info::Connected;
use http::Request;
use axum::middleware::Next;
use axum::response::Response;
use axum::serve::IncomingStream;
use axum::serve::Listener;
use std::future::Future;
use std::io::IoSlice;
use std::io::Result as IoResult;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio::time::Sleep;
use tracing::warn;

const WEBSOCKET_HTTP_HEADER_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct AdmittedTcpListener {
    pub(super) listener: TcpListener,
    pub(super) sockets: Arc<Semaphore>,
}

impl Listener for AdmittedTcpListener {
    type Io = AdmittedTcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        // Saturation leaves new connections in the kernel backlog, not in
        // unbounded HTTP tasks. Axum can still cancel this wait on shutdown.
        let permit = Arc::clone(&self.sockets)
            .acquire_owned()
            .await
            .unwrap_or_else(|_| unreachable!("TCP admission semaphore is never closed"));
        let (stream, addr) = Listener::accept(&mut self.listener).await;
        // Nagle would hold a small frame until the client acknowledges the one before it.
        if let Err(error) = stream.set_nodelay(true) {
            warn!(target: super::LOG_TARGET, %addr, "failed to set TCP_NODELAY: {error}");
        }
        (
            AdmittedTcpStream {
                stream,
                _permit: permit,
                http: Arc::new(HttpHeaderActivity::default()),
                header_deadline: Some(Box::pin(tokio::time::sleep(WEBSOCKET_HTTP_HEADER_TIMEOUT))),
            },
            addr,
        )
    }

    fn local_addr(&self) -> IoResult<Self::Addr> {
        self.listener.local_addr()
    }
}

#[derive(Default)]
pub(super) struct HttpHeaderActivity {
    complete_request: AtomicBool,
    pub(super) upgraded: AtomicBool,
}

pub(super) struct AdmittedTcpStream {
    stream: TcpStream,
    // Hyper transfers this IO to the upgraded WebSocket, keeping the permit
    // alive until the socket actually closes, including on failed upgrades.
    _permit: OwnedSemaphorePermit,
    http: Arc<HttpHeaderActivity>,
    header_deadline: Option<Pin<Box<Sleep>>>,
}

impl AsyncRead for AdmittedTcpStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<IoResult<()>> {
        let io = self.get_mut();
        if let Some(deadline) = &mut io.header_deadline {
            if io.http.upgraded.load(Ordering::Relaxed) {
                io.header_deadline = None;
            } else {
                // Rearm only after Hyper parsed a complete HTTP request. A
                // partial header cannot extend the deadline by trickling bytes.
                if io.http.complete_request.swap(false, Ordering::Relaxed) {
                    deadline
                        .as_mut()
                        .reset(Instant::now() + WEBSOCKET_HTTP_HEADER_TIMEOUT);
                }
                if deadline.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "websocket HTTP header deadline exceeded",
                    )));
                }
            }
        }
        Pin::new(&mut io.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for AdmittedTcpStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<IoResult<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<IoResult<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<IoResult<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<IoResult<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

#[derive(Clone)]
pub(super) struct WebSocketPeer {
    pub(super) addr: SocketAddr,
    pub(super) http: Arc<HttpHeaderActivity>,
}

impl Connected<IncomingStream<'_, AdmittedTcpListener>> for WebSocketPeer {
    fn connect_info(stream: IncomingStream<'_, AdmittedTcpListener>) -> Self {
        Self {
            addr: *stream.remote_addr(),
            http: Arc::clone(&stream.io().http),
        }
    }
}

pub(super) async fn note_complete_http_request(
    ConnectInfo(peer): ConnectInfo<WebSocketPeer>,
    request: Request<Body>,
    next: Next,
) -> Response {
    peer.http.complete_request.store(true, Ordering::Relaxed);
    next.run(request).await
}
