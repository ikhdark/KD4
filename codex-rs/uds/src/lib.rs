//! Async Unix domain socket helpers for Windows.

use std::io::Result as IoResult;
use std::path::Path;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;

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
        platform::open_socket_file(path).map(Self)
    }

    pub fn remove(self) -> IoResult<()> {
        platform::remove_socket_file(&self.0)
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

mod platform {
    use std::io;
    use std::io::Result as IoResult;
    use std::net::Shutdown;
    use std::ops::Deref;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::io::AsRawSocket;
    use std::os::windows::io::AsSocket;
    use std::os::windows::io::BorrowedSocket;
    use std::os::windows::io::FromRawHandle;
    use std::os::windows::io::FromRawSocket;
    use std::path::Path;
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::sync::OnceLock;
    use std::task::Context;
    use std::task::Poll;
    use std::task::ready;

    use async_io::Async;
    use tokio::io::AsyncRead;
    use tokio::io::AsyncWrite;
    use tokio::io::ReadBuf;
    use tokio::task;
    use tokio_util::compat::Compat;
    use tokio_util::compat::FuturesAsyncReadCompatExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Networking::WinSock;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_TAG_INFO;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    use windows_sys::Win32::Storage::FileSystem::FileAttributeTagInfo;
    use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandleEx;
    use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_AF_UNIX;

    pub(super) struct Stream(Compat<Async<WindowsUnixStream>>);

    pub(super) async fn prepare_private_socket_directory(socket_dir: &Path) -> IoResult<()> {
        tokio::fs::create_dir_all(socket_dir).await
    }

    pub(super) struct Listener(Async<WindowsUnixListener>);

    pub(super) async fn bind_listener(
        socket_path: &Path,
        admission_guard: impl Send + 'static,
    ) -> IoResult<(Listener, Option<super::SocketFile>)> {
        let socket_path = socket_path.to_path_buf();
        let (pending, _admission_guard) = spawn_blocking_io(move || {
            // Keep admission through rollback, including when the job's result
            // is dropped instead of delivered. Tuple fields drop in order.
            Ok((
                PendingListener::bind(&socket_path)?,
                admission_guard,
            ))
        })
        .await?;
        Ok(pending.into_parts())
    }

    struct PendingListener {
        // On abandonment close the listener before removing its rendezvous file.
        listener: Async<WindowsUnixListener>,
        endpoint: BindRollback,
    }

    impl PendingListener {
        fn bind(socket_path: &Path) -> IoResult<Self> {
            let (address, len) = socket_address(socket_path)?;
            let named = !socket_path.as_os_str().is_empty();
            if named {
                check_socket_directory_cleanup(socket_path)?;
            }
            let socket = new_socket()?;
            // SAFETY: new_socket returned a fresh socket and transfers its ownership here.
            let listener = unsafe { uds_windows::UnixListener::from_raw_socket(socket as _) };
            // SAFETY: listener owns the socket and address is initialized for len bytes.
            let result = unsafe {
                WinSock::bind(
                    listener.as_raw_socket() as _,
                    std::ptr::from_ref(&address).cast(),
                    len,
                )
            };
            if result == WinSock::SOCKET_ERROR {
                return Err(winsock_error());
            }

            // While the caller's admission is held, capture this generation
            // independently of DELETE access. If upgrading to a cleanup pin
            // fails, rollback can retry after closing Winsock, using this
            // exact object rather than opening the public pathname again.
            let mut endpoint = if named {
                match BoundSocketFile::capture(socket_path) {
                    Ok(endpoint) => BindRollback(Some(endpoint)),
                    Err(error) => {
                        drop(listener);
                        return Err(bind_rollback_error(socket_path, "capture socket generation", error, None));
                    }
                }
            } else {
                BindRollback(None)
            };

            if let Err(error) = endpoint.pin() {
                drop(listener);
                return Err(endpoint.fail(socket_path, "pin socket generation", error));
            }
            // SAFETY: listener still owns the bound socket. Preserve uds_windows' backlog.
            if unsafe { WinSock::listen(listener.as_raw_socket() as _, 128) } == WinSock::SOCKET_ERROR {
                let error = winsock_error();
                drop(listener);
                return Err(endpoint.fail(socket_path, "listen", error));
            }
            // Async::new takes ownership and closes its socket if registration fails.
            let listener = Async::new(WindowsUnixListener::from(listener))
                .map_err(|error| endpoint.fail(socket_path, "register async listener", error))?;
            Ok(Self { listener, endpoint })
        }

        fn into_parts(self) -> (Listener, Option<super::SocketFile>) {
            let Self {
                listener,
                mut endpoint,
            } = self;
            // Successful bind transfers pathname cleanup to the caller.
            (Listener(listener), endpoint.0.take().and_then(|file| file.pin))
        }
    }

    fn bind_rollback_error(
        path: &Path,
        stage: &str,
        original: io::Error,
        cleanup: Option<io::Error>,
    ) -> io::Error {
        let detail = cleanup.map_or_else(
            || "no generation could be captured; the rendezvous may remain".to_string(),
            |error| format!("generation-owned removal also failed; the rendezvous may remain: {error}"),
        );
        io::Error::new(original.kind(), format!(
            "AF_UNIX {stage} failed for {}: {original}; {detail}",
            path.display()
        ))
    }

    struct BoundSocketFile {
        // Drop the metadata handle before the DELETE pin so delete-pending
        // changes settle as the final handle closes.
        generation: std::fs::File,
        pin: Option<super::SocketFile>,
    }

    impl BoundSocketFile {
        fn capture(path: &Path) -> IoResult<Self> {
            let generation = std::fs::OpenOptions::new()
                .access_mode(0)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)?;
            if reparse_tag_for_file(&generation)? != Some(IO_REPARSE_TAG_AF_UNIX) {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "bound path does not name an AF_UNIX endpoint"));
            }
            Ok(Self { generation, pin: None })
        }

        fn pin(&mut self) -> IoResult<&super::SocketFile> {
            use windows_sys::Win32::Storage::FileSystem::{
                DELETE, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, ReOpenFile,
            };
            if self.pin.is_none() {
                // SAFETY: the original handle remains live. ReOpenFile opens
                // that filesystem object, not whatever now occupies its name.
                let handle = unsafe {
                    ReOpenFile(
                        self.generation.as_raw_handle(),
                        DELETE | FILE_READ_ATTRIBUTES,
                        FILE_SHARE_READ | FILE_SHARE_WRITE,
                        FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                    )
                };
                if handle == INVALID_HANDLE_VALUE {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: ReOpenFile returned a fresh, owned file handle.
                let file = unsafe { std::fs::File::from_raw_handle(handle) };
                if reparse_tag_for_file(&file)? != Some(IO_REPARSE_TAG_AF_UNIX) {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "socket generation is no longer an AF_UNIX endpoint"));
                }
                self.pin = Some(super::SocketFile(file));
            }
            self.pin.as_ref().ok_or_else(|| io::Error::other("socket generation was not pinned"))
        }
    }

    fn check_socket_directory_cleanup(socket_path: &Path) -> IoResult<()> {
        use std::sync::atomic::AtomicU64;
        use std::sync::atomic::Ordering;
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_FLAG_DELETE_ON_CLOSE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_DATA,
        };

        static NEXT_PROBE: AtomicU64 = AtomicU64::new(0);
        let parent = socket_path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "socket path has no directory")
        })?;
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        for _ in 0..8 {
            let ordinal = NEXT_PROBE.fetch_add(1, Ordering::Relaxed);
            let probe = parent.join(format!(".codex-uds-{}-{ordinal}.tmp", std::process::id()));
            // The first handle controls cleanup even when a later open cannot
            // obtain DELETE on the inherited ACL; never delete a looked-up path.
            let _cleanup = match std::fs::OpenOptions::new()
                .write(true)
                .access_mode(FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | DELETE)
                .share_mode(share)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
                .create_new(true)
                .open(&probe)
            {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            };
            let _reopened = std::fs::OpenOptions::new()
                .access_mode(DELETE | FILE_READ_ATTRIBUTES)
                .share_mode(share)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&probe)
                .map_err(|error| io::Error::new(error.kind(), format!(
                    "socket directory {} does not permit reopening a newly created entry for cleanup: {error}",
                    parent.display()
                )))?;
            return Ok(());
        }
        Err(io::Error::new(io::ErrorKind::AlreadyExists, "could not reserve a socket cleanup probe"))
    }

    struct BindRollback(Option<BoundSocketFile>);

    impl BindRollback {
        fn pin(&mut self) -> IoResult<()> {
            if let Some(endpoint) = self.0.as_mut() {
                endpoint.pin()?;
            }
            Ok(())
        }

        fn clean(&mut self) -> IoResult<()> {
            if let Some(endpoint) = self.0.as_mut() {
                remove_socket_file(&endpoint.pin()?.0)?;
                self.0 = None;
            }
            Ok(())
        }

        fn fail(&mut self, path: &Path, stage: &str, original: io::Error) -> io::Error {
            // Retry once through the same captured generation: closing the
            // Winsock socket or a transient sharing conflict can unblock pinning.
            match self.clean().or_else(|_| self.clean()) {
                Ok(()) => original,
                Err(cleanup) => {
                    self.0 = None;
                    bind_rollback_error(path, stage, original, Some(cleanup))
                }
            }
        }
    }

    impl Drop for BindRollback {
        fn drop(&mut self) {
            // A cancelled observer cannot receive an error. Record any residual
            // failure while the blocking worker still owns admission.
            if let Err(error) = self.clean().or_else(|_| self.clean()) {
                tracing::warn!(%error, "could not roll back abandoned AF_UNIX socket generation");
            }
        }
    }

    impl Listener {
        pub(super) async fn accept(&mut self) -> IoResult<Stream> {
            let (stream, _addr) = self.0.read_with(|listener| listener.accept()).await?;
            Async::new(WindowsUnixStream::from(stream))
                .map(FuturesAsyncReadCompatExt::compat)
                .map(Stream)
        }
    }

    pub(super) async fn connect_stream(socket_path: &Path) -> IoResult<Stream> {
        let (address, len) = socket_address(socket_path)?;
        let socket = new_socket()?;
        // SAFETY: new_socket returned a fresh socket and transfers its ownership here.
        let stream = unsafe { uds_windows::UnixStream::from_raw_socket(socket as _) };
        stream.set_nonblocking(true)?;
        // SAFETY: stream owns the socket and address is initialized for len bytes.
        let result = unsafe {
            WinSock::connect(
                stream.as_raw_socket() as _,
                std::ptr::from_ref(&address).cast(),
                len,
            )
        };
        let pending = result == WinSock::SOCKET_ERROR;
        if pending {
            let error = winsock_error();
            if error.raw_os_error() != Some(WinSock::WSAEWOULDBLOCK) {
                return Err(error);
            }
        }

        // Start the connection before registering interest, as async-io does
        // for TCP. The registered socket is owned by this future until success.
        let stream = Async::new_nonblocking(WindowsUnixStream::from(stream))?;
        if pending {
            // Winsock signals both successful and failed connections.
            stream.writable().await?;
            if let Some(error) = stream.get_ref().take_error()? {
                return Err(error);
            }
        }
        Ok(Stream(stream.compat()))
    }

    fn socket_address(path: &Path) -> IoResult<(WinSock::SOCKADDR_UN, i32)> {
        // Match uds_windows: Winsock AF_UNIX paths are NUL-terminated UTF-8,
        // with the special zero-length path passed as an unnamed address.
        let mut address = WinSock::SOCKADDR_UN {
            sun_family: WinSock::AF_UNIX,
            sun_path: [0; 108],
        };
        let bytes = path
            .to_str()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "path contains invalid characters")
            })?
            .as_bytes();
        if bytes.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "paths may not contain interior null bytes",
            ));
        }
        if bytes.len() >= address.sun_path.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path must be shorter than SUN_LEN",
            ));
        }
        for (dst, byte) in address.sun_path.iter_mut().zip(bytes) {
            *dst = *byte as i8;
        }
        let len = std::mem::offset_of!(WinSock::SOCKADDR_UN, sun_path)
            + bytes.len()
            + usize::from(!bytes.is_empty());
        Ok((address, len as i32))
    }

    fn new_socket() -> IoResult<WinSock::SOCKET> {
        // Keep a process-lifetime Winsock reference, as uds_windows does.
        static STARTED: OnceLock<()> = OnceLock::new();
        static STARTING: Mutex<()> = Mutex::new(());
        if STARTED.get().is_none() {
            let _starting = STARTING
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if STARTED.get().is_none() {
                let mut data = std::mem::MaybeUninit::<WinSock::WSADATA>::uninit();
                // SAFETY: WSAStartup writes to the supplied WSADATA storage.
                let result = unsafe { WinSock::WSAStartup(0x0202, data.as_mut_ptr()) };
                if result != 0 {
                    return Err(io::Error::from_raw_os_error(result));
                }
                STARTED.get_or_init(|| ());
            }
        }
        // SAFETY: Winsock is initialized. A null protocol pointer selects the default.
        let socket = unsafe {
            WinSock::WSASocketW(
                i32::from(WinSock::AF_UNIX),
                WinSock::SOCK_STREAM,
                0,
                std::ptr::null(),
                0,
                WinSock::WSA_FLAG_OVERLAPPED | WinSock::WSA_FLAG_NO_HANDLE_INHERIT,
            )
        };
        if socket == WinSock::INVALID_SOCKET {
            Err(winsock_error())
        } else {
            Ok(socket)
        }
    }

    fn winsock_error() -> io::Error {
        // SAFETY: WSAGetLastError reads the error of the calling thread.
        io::Error::from_raw_os_error(unsafe { WinSock::WSAGetLastError() })
    }

    pub(super) async fn is_stale_socket_path(socket_path: &Path) -> IoResult<bool> {
        let socket_path = socket_path.to_path_buf();
        spawn_blocking_io(move || match reparse_tag(&socket_path) {
            Ok(tag) => Ok(tag == Some(IO_REPARSE_TAG_AF_UNIX)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        })
        .await
    }

    /// Reads the reparse tag of `path` itself, without following the reparse point.
    fn reparse_tag(path: &Path) -> IoResult<Option<u32>> {
        let file = std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        reparse_tag_for_file(&file)
    }

    pub(super) fn open_socket_file(path: &Path) -> IoResult<std::fs::File> {
        use windows_sys::Win32::Storage::FileSystem::DELETE;
        use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE;
        let file = std::fs::OpenOptions::new()
            .access_mode(DELETE | FILE_READ_ATTRIBUTES)
            // Omitting SHARE_DELETE prevents replacement for the entire probe /
            // deletion transaction, including by noncooperating pathname users.
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        if reparse_tag_for_file(&file)? != Some(IO_REPARSE_TAG_AF_UNIX) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "control socket path is not an AF_UNIX endpoint",
            ));
        }
        Ok(file)
    }

    pub(super) fn remove_socket_file(file: &std::fs::File) -> IoResult<()> {
        use windows_sys::Win32::Storage::FileSystem::FILE_DISPOSITION_INFO;
        use windows_sys::Win32::Storage::FileSystem::FileDispositionInfo;
        use windows_sys::Win32::Storage::FileSystem::SetFileInformationByHandle;
        let info = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: file owns the inspected DELETE-capable handle; the struct is
        // live and sized for FileDispositionInfo. No path is resolved here.
        let result = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileDispositionInfo,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        };
        if result == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn reparse_tag_for_file(file: &std::fs::File) -> IoResult<Option<u32>> {
        let mut info = FILE_ATTRIBUTE_TAG_INFO {
            FileAttributes: 0,
            ReparseTag: 0,
        };
        // SAFETY: `file` owns a live handle for the duration of the call, and `info` is
        // writable storage whose size matches the FileAttributeTagInfo class.
        let succeeded = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileAttributeTagInfo,
                std::ptr::from_mut(&mut info).cast(),
                std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        };
        if succeeded == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0).then_some(info.ReparseTag))
    }

    async fn spawn_blocking_io<T>(
        operation: impl FnOnce() -> IoResult<T> + Send + 'static,
    ) -> IoResult<T>
    where
        T: Send + 'static,
    {
        task::spawn_blocking(operation)
            .await
            .map_err(|err| io::Error::other(format!("blocking socket task failed: {err}")))?
    }

    pub(super) struct WindowsUnixListener(uds_windows::UnixListener);

    impl From<uds_windows::UnixListener> for WindowsUnixListener {
        fn from(listener: uds_windows::UnixListener) -> Self {
            Self(listener)
        }
    }

    impl Deref for WindowsUnixListener {
        type Target = uds_windows::UnixListener;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl AsSocket for WindowsUnixListener {
        fn as_socket(&self) -> BorrowedSocket<'_> {
            // SAFETY: The wrapper owns this socket, and the returned borrow cannot
            // outlive the shared borrow of its owner.
            unsafe { BorrowedSocket::borrow_raw(self.as_raw_socket()) }
        }
    }

    pub(super) struct WindowsUnixStream(uds_windows::UnixStream);

    impl From<uds_windows::UnixStream> for WindowsUnixStream {
        fn from(stream: uds_windows::UnixStream) -> Self {
            Self(stream)
        }
    }

    impl Deref for WindowsUnixStream {
        type Target = uds_windows::UnixStream;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl AsSocket for WindowsUnixStream {
        fn as_socket(&self) -> BorrowedSocket<'_> {
            // SAFETY: The wrapper owns this socket, and the returned borrow cannot
            // outlive the shared borrow of its owner.
            unsafe { BorrowedSocket::borrow_raw(self.as_raw_socket()) }
        }
    }

    impl io::Read for WindowsUnixStream {
        fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
            io::Read::read(&mut self.0, buf)
        }
    }

    impl io::Write for WindowsUnixStream {
        fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
            io::Write::write(&mut self.0, buf)
        }

        fn flush(&mut self) -> IoResult<()> {
            io::Write::flush(&mut self.0)
        }
    }

    impl AsyncRead for Stream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<IoResult<()>> {
            Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for Stream {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<IoResult<usize>> {
            Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<IoResult<()>> {
            Pin::new(&mut self.get_mut().0).poll_flush(cx)
        }

        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<IoResult<()>> {
            let stream = &mut self.get_mut().0;
            ready!(Pin::new(&mut *stream).poll_flush(cx))?;
            // `Compat<Async<_>>` maps shutdown to `poll_close()`, which only
            // flushes for `async_io::Async`; call the socket shutdown directly.
            stream.get_ref().get_ref().shutdown(Shutdown::Write)?;
            Poll::Ready(Ok(()))
        }
    }

    // SAFETY: This listener owns its socket and has no I/O trait implementation
    // that can drop or replace the underlying I/O source.
    unsafe impl async_io::IoSafe for WindowsUnixListener {}
    // SAFETY: Read and Write delegate to the owned stream without dropping or
    // replacing its socket, including on error.
    unsafe impl async_io::IoSafe for WindowsUnixStream {}
}

