use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::path::Path;
use std::sync::Arc;

use super::ControlReserveSender;
use super::TransportEvent;
use crate::transport::websocket::run_websocket_connection;
use codex_uds::UnixListener;
use codex_uds::UnixStream;
use codex_utils_absolute_path::AbsolutePathBuf;
use futures::StreamExt;
use tokio::task::JoinHandle;
use tokio::time::Duration;
use tokio_tungstenite::accept_async;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::error;
use tracing::info;
use tracing::warn;

const APP_SERVER_CONTROL_SOCKET_DIR_NAME: &str = "app-server-control";
const APP_SERVER_CONTROL_SOCKET_FILE_NAME: &str = "app-server-control.sock";
const APP_SERVER_STARTUP_LOCK_FILE_NAME: &str = "app-server-startup.lock";

pub fn app_server_control_socket_path(codex_home: &Path) -> std::io::Result<AbsolutePathBuf> {
    AbsolutePathBuf::from_absolute_path(
        codex_home
            .join(APP_SERVER_CONTROL_SOCKET_DIR_NAME)
            .join(APP_SERVER_CONTROL_SOCKET_FILE_NAME),
    )
}

pub fn app_server_startup_lock_path(codex_home: &Path) -> std::io::Result<AbsolutePathBuf> {
    AbsolutePathBuf::from_absolute_path(
        codex_home
            .join(APP_SERVER_CONTROL_SOCKET_DIR_NAME)
            .join(APP_SERVER_STARTUP_LOCK_FILE_NAME),
    )
}

// Local clients must finish setup promptly; idle partial HTTP requests retain a socket/task.
pub(super) const CONTROL_SOCKET_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

pub fn startup_cancelled() -> std::io::Error {
    std::io::Error::new(ErrorKind::Interrupted, "app-server startup cancelled")
}

pub async fn start_control_socket_acceptor(
    socket_path: AbsolutePathBuf,
    transport_event_tx: ControlReserveSender<TransportEvent>,
    shutdown_token: CancellationToken,
    startup_deadline: tokio::time::Instant,
    startup_signal: impl std::future::Future<Output = ()>,
) -> IoResult<JoinHandle<()>> {
    let timed_out = || {
        std::io::Error::new(ErrorKind::TimedOut, "app-server endpoint admission timed out")
    };
    let cutoff = async {
        tokio::select! {
            biased;
            _ = startup_signal => startup_cancelled(),
            _ = tokio::time::sleep_until(startup_deadline) => timed_out(),
        }
    };
    tokio::pin!(cutoff);

    let endpoint_lock = tokio::select! {
        biased;
        error = &mut cutoff => return Err(error),
        result = prepare_control_socket_endpoint(&socket_path) => result?,
    };
    if tokio::time::Instant::now() >= startup_deadline {
        return Err(timed_out());
    }

    // Keep admission through the final deadline check. The UDS blocking bind
    // job owns the second reference and rolls back its pinned generation even
    // if the awaiting future is dropped.
    let endpoint_lock = Arc::new(endpoint_lock);
    let bind = async {
        let (listener, endpoint) =
            UnixListener::bind_with_socket_file(socket_path.as_path(), Arc::clone(&endpoint_lock))
                .await?;
        Ok::<_, std::io::Error>(ControlSocketCandidate {
            listener,
            socket_guard: ControlSocketFileGuard {
                socket_path,
                endpoint: Some(endpoint),
            },
        })
    };
    tokio::pin!(bind);
    let candidate = tokio::select! {
        biased;
        error = &mut cutoff => return Err(error),
        result = &mut bind => result,
    };

    // A bind/handle-open poll can finish across the deadline. Check admission
    // again before spawning an acceptor or publishing the listening message.
    tokio::select! {
        biased;
        error = &mut cutoff => return Err(error),
        _ = std::future::ready(()) => {}
    }
    if tokio::time::Instant::now() >= startup_deadline {
        return Err(timed_out());
    }
    let candidate = candidate?;
    info!(
        socket_path = %candidate.socket_guard.socket_path.display(),
        "app-server control socket listening"
    );

    Ok(tokio::spawn(run_control_socket_acceptor(
        candidate,
        transport_event_tx,
        shutdown_token,
    )))
}

async fn prepare_control_socket_endpoint(
    socket_path: &AbsolutePathBuf,
) -> IoResult<AppServerStartupLock> {
    // Endpoint admission is independent of CODEX_HOME. Lock ordering is home
    // (caller), then endpoint; no path takes these in the opposite order.
    let parent = socket_path
        .parent()
        .ok_or_else(|| std::io::Error::other("socket has no parent"))?;
    codex_uds::prepare_private_socket_directory(parent.clone()).await?;
    let mut lock_name = socket_path
        .as_path()
        .file_name()
        .ok_or_else(|| std::io::Error::other("socket has no filename"))?
        .to_os_string();
    lock_name.push(".startup.lock");
    let endpoint_lock_path =
        AbsolutePathBuf::from_absolute_path(parent.canonicalize()?.join(lock_name))?;
    let endpoint_lock = acquire_app_server_startup_lock(endpoint_lock_path).await?;
    recover_stale_control_socket(socket_path.as_path(), &endpoint_lock).await?;
    Ok(endpoint_lock)
}

struct ControlSocketCandidate {
    // Field drop order closes the listener before removing the pinned file.
    listener: UnixListener,
    socket_guard: ControlSocketFileGuard,
}

async fn run_control_socket_acceptor(
    mut candidate: ControlSocketCandidate,
    transport_event_tx: ControlReserveSender<TransportEvent>,
    shutdown_token: CancellationToken,
) {
    // Keep the listener and its pinned file in their drop-ordered owner
    // even after startup, so abort closes the socket before pathname cleanup.
    let connection_tasks = TaskTracker::new();
    let connections = std::sync::Arc::new(tokio::sync::Semaphore::new(128));
    loop {
        // Bound both unfinished handshakes and established idle connections.
        // Further clients wait in the listener's backlog instead of being dropped.
        let permit = tokio::select! {
            _ = shutdown_token.cancelled() => break,
            permit = connections.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => break,
            },
        };
        let stream = tokio::select! {
            _ = shutdown_token.cancelled() => {
                break;
            }
            result = candidate.listener.accept() => {
                match result {
                    Ok(stream) => stream,
                    Err(err) => {
                        if matches!(
                            err.kind(),
                            ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset | ErrorKind::Interrupted
                        ) {
                            warn!("recoverable control socket accept error: {err}");
                            continue;
                        }
                        error!("control socket accept error: {err}");
                        tokio::select! {
                            biased;
                            _ = shutdown_token.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                        }
                        continue;
                    }
                }
            }
        };

        let transport_event_tx = transport_event_tx.clone();
        let connection_shutdown = shutdown_token.clone();
        connection_tasks.spawn(async move {
            let _permit = permit;
            run_control_socket_connection(stream, transport_event_tx, connection_shutdown).await;
        });
    }
    connection_tasks.close();
    connection_tasks.wait().await;
    drop(candidate);
    info!("control socket acceptor shutting down");
}

async fn run_control_socket_connection(
    stream: UnixStream,
    transport_event_tx: ControlReserveSender<TransportEvent>,
    shutdown_token: CancellationToken,
) {
    let handshake = tokio::select! {
        biased;
        _ = shutdown_token.cancelled() => return,
        result = tokio::time::timeout(CONTROL_SOCKET_HANDSHAKE_TIMEOUT, accept_async(stream)) => result,
    };
    let websocket_stream = match handshake {
        Ok(Ok(websocket_stream)) => websocket_stream,
        Ok(Err(err)) => {
            warn!("failed to upgrade control socket websocket connection: {err}");
            return;
        }
        Err(_) => {
            warn!("control socket websocket handshake timed out");
            return;
        }
    };
    let (websocket_writer, websocket_reader) = websocket_stream.split();
    run_websocket_connection(
        websocket_writer,
        websocket_reader,
        transport_event_tx,
        shutdown_token,
    )
    .await;
}

/// Prepare a control path before initializing other app-server state. Use
/// the same endpoint admission as bind: another CODEX_HOME may already have
/// bound this pathname without reaching listen yet.
pub async fn prepare_control_socket_path(socket_path: &Path) -> IoResult<()> {
    let socket_path = AbsolutePathBuf::relative_to_current_dir(socket_path)?;
    prepare_control_socket_endpoint(&socket_path).await.map(drop)
}

async fn recover_stale_control_socket(
    socket_path: &Path,
    _endpoint_admission: &AppServerStartupLock,
) -> IoResult<()> {
    match UnixStream::connect(socket_path).await {
        Ok(_stream) => {
            return Err(std::io::Error::new(
                ErrorKind::AddrInUse,
                format!(
                    "app-server control socket is already in use at {}",
                    socket_path.display()
                ),
            ));
        }
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) if err.kind() == ErrorKind::ConnectionRefused => {}
        Err(err) => {
            // Only a successful probe may prove absence. A failed probe (access,
            // I/O or path error) says nothing about the pathname, so surface it
            // instead of treating the endpoint as clean and binding over it.
            return match tokio::fs::try_exists(socket_path).await {
                Ok(false) => Ok(()),
                Ok(true) => Err(err),
                Err(probe_err) => Err(std::io::Error::new(
                    probe_err.kind(),
                    format!(
                        "could not determine whether control socket {} exists after connect failed ({err}): {probe_err}",
                        socket_path.display()
                    ),
                )),
            };
        }
    }

    if !tokio::fs::try_exists(socket_path).await? {
        return Ok(());
    }

    let endpoint = match codex_uds::SocketFile::open(socket_path) {
        Ok(endpoint) => endpoint,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    // Recheck liveness while the inspected generation is protected. The first
    // probe alone cannot authorize deletion: its pathname may have changed.
    match UnixStream::connect(socket_path).await {
        Ok(_) => Err(std::io::Error::new(
            ErrorKind::AddrInUse,
            "control socket became active during stale recovery",
        )),
        Err(err) if err.kind() == ErrorKind::ConnectionRefused => endpoint.remove(),
        Err(err) => Err(err),
    }
}

pub struct AppServerStartupLock {
    _file: std::fs::File,
}

pub async fn acquire_app_server_startup_lock(
    startup_lock_path: AbsolutePathBuf,
) -> IoResult<AppServerStartupLock> {
    if let Some(parent) = startup_lock_path.as_path().parent() {
        codex_uds::prepare_private_socket_directory(parent).await?;
    }
    let file = tokio::task::spawn_blocking(move || {
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(startup_lock_path.as_path())
    })
    .await
    .map_err(|err| std::io::Error::other(format!("startup lock task failed: {err}")))??;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut retrying = false;
    loop {
        match file.try_lock() {
            Ok(()) if !retrying || tokio::time::Instant::now() < deadline => {
                return Ok(AppServerStartupLock { _file: file });
            }
            // If the retry itself crossed the deadline, drop the acquired file.
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    break;
                }
                retrying = true;
                tokio::time::sleep_until((now + Duration::from_millis(50)).min(deadline)).await;
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        ErrorKind::TimedOut,
        "app-server startup lock contention exceeded 10 seconds",
    ))
}

struct ControlSocketFileGuard {
    socket_path: AbsolutePathBuf,
    endpoint: Option<codex_uds::SocketFile>,
}

impl Drop for ControlSocketFileGuard {
    fn drop(&mut self) {
        if let Some(endpoint) = self.endpoint.take()
            && let Err(err) = endpoint.remove()
            && err.kind() != ErrorKind::NotFound
        {
            warn!(
                socket_path = %self.socket_path.display(),
                %err,
                "failed to remove app-server control socket file"
            );
        }
    }
}
