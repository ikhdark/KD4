//! Async Unix domain socket helpers for Windows.

use std::io::Result as IoResult;
use std::path::Path;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;

mod platform;
mod socket_file;

/// Creates `socket_dir` if needed. The caller must choose a parent directory
/// whose Windows access controls provide the required privacy.
pub async fn prepare_private_socket_directory(socket_dir: impl AsRef<Path>) -> IoResult<()> {
    platform::prepare_private_socket_directory(socket_dir.as_ref()).await
}

/// Returns whether `socket_path` is an AF_UNIX socket rendezvous file.
///
/// Regular files, directories, links and other reparse points return `false`,
/// as does a missing path. Despite the historical name, this does not establish
/// that the listener is dead; callers must check liveness before removing it.
pub async fn is_stale_socket_path(socket_path: impl AsRef<Path>) -> IoResult<bool> {
    platform::is_stale_socket_path(socket_path.as_ref()).await
}

/// An AF_UNIX rendezvous generation pinned against rename/unlink on Windows.
/// Deletion is authorized on this handle, never on a subsequently resolved path.
pub struct SocketFile(std::fs::File);

impl SocketFile {
    pub fn open(path: &Path) -> IoResult<Self> {
        socket_file::open_socket_file(path).map(Self)
    }

    pub fn remove(self) -> IoResult<()> {
        socket_file::remove_socket_file(&self.0)
    }
}

/// Async Unix domain socket listener.
pub struct UnixListener {
    inner: platform::Listener,
}

impl UnixListener {
    /// Binds a new listener at `socket_path`.
    ///
    /// Use a private pathname, serialized against other writers during bind.
    /// On success the caller takes responsibility for pathname cleanup.
    /// Named binds require usable cleanup access before publishing a listener;
    /// this also protects callers that cancel before receiving the listener.
    pub async fn bind(socket_path: impl AsRef<Path>) -> IoResult<Self> {
        platform::bind_listener(socket_path.as_ref(), ())
            .await
            .map(|(inner, _)| Self { inner })
    }

    /// Binds a named listener and returns the pinned file for pathname cleanup.
    ///
    /// The caller must hold admission against competing writers in the socket
    /// directory. The blocking bind worker retains `admission_guard` until it
    /// finishes initialization or rolls back an abandoned bind, so cancellation
    /// cannot release admission while the worker is still claiming the path.
    pub async fn bind_with_socket_file(
        socket_path: impl AsRef<Path>,
        admission_guard: impl Send + 'static,
    ) -> IoResult<(Self, SocketFile)> {
        let path = socket_path.as_ref();
        if path.as_os_str().is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "a named socket path is required",
            ));
        }
        let (inner, endpoint) = platform::bind_listener(path, admission_guard).await?;
        let endpoint = endpoint.ok_or_else(|| std::io::Error::other("socket file was not pinned"))?;
        Ok((Self { inner }, endpoint))
    }

    /// Accepts the next incoming stream.
    pub async fn accept(&mut self) -> IoResult<UnixStream> {
        self.inner.accept().await.map(|inner| UnixStream { inner })
    }
}

/// Async Unix domain socket stream.
pub struct UnixStream {
    inner: platform::Stream,
}

impl UnixStream {
    /// Connects to `socket_path`.
    pub async fn connect(socket_path: impl AsRef<Path>) -> IoResult<Self> {
        platform::connect_stream(socket_path.as_ref())
            .await
            .map(|inner| Self { inner })
    }
}

impl AsyncRead for UnixStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<IoResult<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for UnixStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<IoResult<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<IoResult<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<IoResult<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}
