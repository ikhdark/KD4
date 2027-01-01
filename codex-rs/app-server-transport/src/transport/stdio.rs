mod native_stdout;
mod reader;
mod writer;

use self::native_stdout::NativeStdout;
use self::reader::StdinLines;
use self::reader::spawn_stdin_line_reader;
use self::reader::spawn_stdio_reader;
use self::writer::spawn_stdio_writer;
use super::CHANNEL_CAPACITY;
use super::ConnectionOrigin;
use super::ControlReserveSender;
use super::IngressFailure;
use super::TransportEvent;
use super::next_connection_id;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::QueuedOutgoingMessage;
use codex_app_server_protocol_types::StdioConnectionRetiredNotification;
use codex_app_server_protocol_types::StdioConnectionRetiredReason;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Duration;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::info;

const STDIO_SHUTTING_DOWN: &str = "stdio transport shutting down";

const LOG_TARGET: &str = module_path!();

const STDIO_CONNECTION_OPEN_TIMEOUT: Duration = Duration::from_secs(30);
const STDIO_REATTACH_NOTICE_TIMEOUT: Duration = Duration::from_secs(30);

// The outbound router retires a connection by cancelling a token that the
// processor and shutdown cancel too. The router names its backlog retirement
// here before it cancels, so the transport can distinguish it from shutdown.
static OUTPUT_RETIRED_CONNECTION: AtomicU64 = AtomicU64::new(u64::MAX);

// Only live native stdio generations register here. The request handler knows
// the connection ID, not the transport's reader/writer state.
static STDIO_REATTACH: LazyLock<Mutex<HashMap<ConnectionId, bool>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

impl ConnectionId {
    /// Record a successfully initialized native stdio client's reattach opt-in.
    /// Other transports and already closed generations have no entry to update.
    pub fn enable_stdio_reattach(self) {
        if let Some(enabled) = STDIO_REATTACH
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(&self)
        {
            *enabled = true;
        }
    }
}

pub fn note_stdio_output_retirement(connection_id: crate::outgoing_message::ConnectionId) {
    OUTPUT_RETIRED_CONNECTION.store(connection_id.0, Ordering::Release);
}

/// Start stdio and return its fallible transport owner and a separate
/// positive-only clean EOF observation. The latter is evidence only for a
/// native stdout writer that observed no queued or reserved frames; upstream
/// delivery and supervisor completion are separate.
pub async fn start_stdio_connection(
    transport_event_tx: ControlReserveSender<TransportEvent>,
    initialize_client_name_tx: oneshot::Sender<String>,
    shutdown_token: CancellationToken,
) -> IoResult<(JoinHandle<IoResult<()>>, oneshot::Receiver<ConnectionId>)> {
    if let Err(error) = codex_utils_build_info::windows_process::initialize_stdio_peer() {
        tracing::debug!(%error, "Windows stdio peer identity is unavailable");
    }
    let stdout = NativeStdout::new()?;
    let (connection, stdin_lines) =
        open_stdio_connection(&transport_event_tx, &shutdown_token, None, spawn_stdin_line_reader)
            .await?;
    let (drain_tx, drain_rx) = oneshot::channel();
    let owner = tokio::spawn(serve_stdio_connections(
        transport_event_tx,
        initialize_client_name_tx,
        shutdown_token,
        stdin_lines,
        stdout,
        connection,
        drain_tx,
    ));
    Ok((owner, drain_rx))
}

struct OpenStdioConnection {
    connection_id: crate::outgoing_message::ConnectionId,
    cancellation: CancellationToken,
    writer_tx_for_reader: mpsc::Sender<QueuedOutgoingMessage>,
    writer_rx: mpsc::Receiver<QueuedOutgoingMessage>,
    state: Arc<StdioConnectionState>,
}

async fn open_stdio_connection<T>(
    transport_event_tx: &ControlReserveSender<TransportEvent>,
    shutdown_token: &CancellationToken,
    replaces: Option<ConnectionId>,
    prepare_native_input: impl FnOnce() -> IoResult<T>,
) -> IoResult<(OpenStdioConnection, T)> {
    let reservation = timeout(
        STDIO_CONNECTION_OPEN_TIMEOUT,
        transport_event_tx.reserve_unreserved(),
    );
    let permit = tokio::select! {
        biased;
        _ = shutdown_token.cancelled() => {
            return Err(std::io::Error::new(ErrorKind::Interrupted, STDIO_SHUTTING_DOWN));
        }
        result = reservation => result
            .map_err(|_| std::io::Error::new(ErrorKind::TimedOut, "stdio connection registration timed out"))?
            .map_err(|_| std::io::Error::new(ErrorKind::BrokenPipe, "processor unavailable"))?,
    };
    let connection_id = next_connection_id();
    let state = Arc::new(StdioConnectionState::register(connection_id));
    let cancellation = shutdown_token.child_token();
    let (writer_tx, writer_rx) = mpsc::channel::<QueuedOutgoingMessage>(CHANNEL_CAPACITY);
    let writer_tx_for_reader = writer_tx.clone();

    if cancellation.is_cancelled() {
        return Err(std::io::Error::new(
            ErrorKind::Interrupted,
            STDIO_SHUTTING_DOWN,
        ));
    }
    // Only claim native stdin once publication can succeed without another
    // await or fallible send. If thread creation fails, the reservation drops
    // without publishing an open that would need to be closed.
    let native_input = prepare_native_input()?;
    permit.send(TransportEvent::ConnectionOpened {
        connection_id,
        origin: ConnectionOrigin::Stdio,
        writer: writer_tx,
        disconnect_sender: Some(cancellation.clone()),
        replaces,
    });
    Ok((
        OpenStdioConnection {
            connection_id,
            cancellation,
            writer_tx_for_reader,
            writer_rx,
            state,
        },
        native_input,
    ))
}

/// Reattachment state shared by the two halves of one stdio connection.
struct StdioConnectionState {
    connection_id: ConnectionId,
    // A message was lost because the queue was full or the line was unreadable.
    ingress_incomplete: AtomicBool,
    // The peer or the processor is gone, or a frame failed; the pipes are not reused.
    transport_ended: AtomicBool,
}

impl StdioConnectionState {
    fn register(connection_id: ConnectionId) -> Self {
        STDIO_REATTACH
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(connection_id, false);
        Self {
            connection_id,
            ingress_incomplete: AtomicBool::new(false),
            transport_ended: AtomicBool::new(false),
        }
    }

    /// Whether this connection stops reading. One message that nobody can be
    /// answered for must not end the running turns: a client that can start over
    /// on these pipes does so, because it may wait for that message, and for any
    /// other client only this line is lost.
    fn ends_ingress(&self, failure: IngressFailure) -> bool {
        match failure {
            IngressFailure::Closed => self.transport_ended.store(true, Ordering::Release),
            IngressFailure::Saturated => self.ingress_incomplete.store(true, Ordering::Release),
            IngressFailure::InvalidFrame if self.can_reattach() => {
                self.ingress_incomplete.store(true, Ordering::Release);
            }
            IngressFailure::InvalidFrame => return false,
        }
        true
    }

    fn can_reattach(&self) -> bool {
        STDIO_REATTACH
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&self.connection_id)
            .copied()
            .unwrap_or_default()
    }

    fn overload_reason(&self) -> Option<StdioConnectionRetiredReason> {
        if self.ingress_incomplete.load(Ordering::Acquire) {
            Some(StdioConnectionRetiredReason::IngressSaturation)
        } else if OUTPUT_RETIRED_CONNECTION.load(Ordering::Acquire) == self.connection_id.0 {
            Some(StdioConnectionRetiredReason::OutputBacklog)
        } else {
            None
        }
    }

    fn retirement_reason(&self) -> Option<StdioConnectionRetiredReason> {
        if self.transport_ended.load(Ordering::Acquire) {
            return None;
        }
        self.overload_reason().filter(|_| self.can_reattach())
    }
}

impl Drop for StdioConnectionState {
    fn drop(&mut self) {
        STDIO_REATTACH
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.connection_id);
    }
}

struct StdioReaderEnd {
    // Present when the pipes are kept for a replacement connection.
    stdin_lines: Option<StdinLines>,
    initialize_client_name_tx: Option<oneshot::Sender<String>>,
    normal_eof: bool,
    error: Option<std::io::Error>,
}

struct StdioWriterEnd<W> {
    kept_stdout: Option<(W, bool)>,
    drained: bool,
    error: Option<std::io::Error>,
}

/// Serves one connection at a time on the process's stdio. A connection that the
/// server retired for overload is replaced on the same pipes when its client
/// negotiated recovery; every other end closes the transport as before.
async fn serve_stdio_connections<W>(
    transport_event_tx: ControlReserveSender<TransportEvent>,
    initialize_client_name_tx: oneshot::Sender<String>,
    shutdown_token: CancellationToken,
    mut stdin_lines: StdinLines,
    mut stdout: W,
    mut connection: OpenStdioConnection,
    drain_tx: oneshot::Sender<ConnectionId>,
) -> IoResult<()>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut initialize_client_name_tx = Some(initialize_client_name_tx);
    let mut reattached = false;
    let mut discard_until_initialize = false;
    loop {
        let OpenStdioConnection {
            connection_id,
            cancellation,
            writer_tx_for_reader,
            writer_rx,
            state,
        } = connection;
        // Aborting this owner must stop both halves, as when they were tracked directly.
        let mut reader = AbortOnDropHandle::new(spawn_stdio_reader(
            stdin_lines,
            initialize_client_name_tx,
            transport_event_tx.clone(),
            writer_tx_for_reader,
            cancellation.clone(),
            Arc::clone(&state),
            discard_until_initialize,
        ));
        let mut writer = AbortOnDropHandle::new(spawn_stdio_writer(
            stdout,
            writer_rx,
            cancellation.clone(),
            Arc::clone(&state),
        ));
        let ends = tokio::select! {
            result = &mut reader => match result {
                Ok(reader_end) => writer.await.map(|writer_end| (reader_end, writer_end)),
                Err(error) => {
                    cancellation.cancel();
                    writer.abort();
                    let _ = writer.await;
                    Err(error)
                }
            },
            result = &mut writer => match result {
                Ok(writer_end) => reader.await.map(|reader_end| (reader_end, writer_end)),
                Err(error) => {
                    cancellation.cancel();
                    reader.abort();
                    let _ = reader.await;
                    Err(error)
                }
            },
        };
        let (reader_end, writer_end) = match ends {
            Ok(ends) => ends,
            Err(error) => {
                // A fatal transport failure must reach supervision even if the
                // processor is no longer reading its full ingress queue.
                shutdown_token.cancel();
                close_stdio_connection(
                    &transport_event_tx,
                    connection_id,
                    &cancellation,
                    &shutdown_token,
                )
                .await;
                return Err(std::io::Error::other(error));
            }
        };
        initialize_client_name_tx = reader_end.initialize_client_name_tx;
        let (Some(kept_stdin_lines), Some((kept_stdout, frame_interrupted)), Some(reason)) = (
            reader_end.stdin_lines,
            writer_end.kept_stdout,
            state.retirement_reason(),
        ) else {
            let failure = reader_end.error.or(writer_end.error).or_else(|| {
                state.overload_reason().map(|reason| {
                    std::io::Error::new(
                        ErrorKind::WouldBlock,
                        format!("stdio connection retired without replacement: {reason:?}"),
                    )
                })
            });
            if failure.is_some() {
                shutdown_token.cancel();
            }
            close_stdio_connection(
                &transport_event_tx,
                connection_id,
                &cancellation,
                &shutdown_token,
            )
            .await;
            if let Some(error) = failure {
                return Err(error);
            }
            if reader_end.normal_eof && writer_end.drained && !reattached {
                let _ = drain_tx.send(connection_id);
            }
            return Ok(());
        };
        // Overload retirement can discard output. A later clean generation
        // cannot retroactively certify the entire lifetime of these pipes.
        reattached = true;
        discard_until_initialize = reason == StdioConnectionRetiredReason::IngressSaturation;
        stdin_lines = kept_stdin_lines;
        stdout = kept_stdout;
        // Register the replacement before the retired connection closes, so a
        // server whose only client is this one never counts zero connections.
        let replacement =
            open_stdio_connection(&transport_event_tx, &shutdown_token, Some(connection_id), || Ok(()))
                .await;
        let replacement = match replacement {
            Ok((replacement, ())) => replacement,
            Err(error) => {
                let failure = reattachment_failed(&shutdown_token, error, "register");
                drop(stdin_lines);
                drop(stdout);
                close_stdio_connection(
                    &transport_event_tx,
                    connection_id,
                    &cancellation,
                    &shutdown_token,
                )
                .await;
                return failure;
            }
        };
        let mut retired_close_finished = false;
        let announce = async {
            // Preserve open -> old close -> notice order, but a full ingress queue
            // must not keep the pipes alive past replacement cancellation or timeout.
            close_stdio_connection(
                &transport_event_tx,
                connection_id,
                &cancellation,
                &shutdown_token,
            )
            .await;
            retired_close_finished = true;
            write_stdio_retired_notice(&mut stdout, frame_interrupted, reason).await
        };
        let notice = tokio::select! {
            biased;
            _ = replacement.cancellation.cancelled() => {
                Err(std::io::Error::new(ErrorKind::Interrupted, "replacement stdio connection cancelled"))
            }
            result = timeout(STDIO_REATTACH_NOTICE_TIMEOUT, announce) => result.unwrap_or_else(|_| {
                Err(std::io::Error::new(ErrorKind::TimedOut, "stdio reattachment notice timed out"))
            }),
        };
        if let Err(error) = notice {
            let failure = reattachment_failed(&shutdown_token, error, "announce");
            let replacement_id = replacement.connection_id;
            let replacement_cancellation = replacement.cancellation.clone();
            replacement_cancellation.cancel();
            drop(replacement);
            drop(stdin_lines);
            drop(stdout);
            if !retired_close_finished {
                // The interrupted channel send cannot have published its event.
                // Try to notify the dispatcher after releasing the pipes, but
                // failed recovery cannot wait on a stalled ingress queue.
                close_stdio_connection(
                    &transport_event_tx,
                    connection_id,
                    &cancellation,
                    &shutdown_token,
                )
                .await;
            }
            close_stdio_connection(
                &transport_event_tx,
                replacement_id,
                &replacement_cancellation,
                &shutdown_token,
            )
            .await;
            return failure;
        }
        let retirement_message = match reason {
            StdioConnectionRetiredReason::OutputBacklog => {
                "stdio connection replaced on the same pipes after output retirement"
            }
            StdioConnectionRetiredReason::IngressSaturation => {
                "stdio connection replaced on the same pipes after ingress retirement"
            }
        };
        info!(
            retired = ?connection_id,
            replacement = ?replacement.connection_id,
            ?reason,
            "{retirement_message}"
        );
        connection = replacement;
    }
}

fn reattachment_failed(
    shutdown: &CancellationToken,
    error: std::io::Error,
    phase: &str,
) -> IoResult<()> {
    // A planned shutdown can cancel the replacement while its open or notice
    // is pending. Any other failure ends the primary transport unsuccessfully.
    if error.kind() == ErrorKind::Interrupted && shutdown.is_cancelled() {
        return Ok(());
    }
    shutdown.cancel();
    Err(std::io::Error::new(
        error.kind(),
        format!("failed to {phase} replacement stdio connection: {error}"),
    ))
}

async fn write_stdio_retired_notice<W: AsyncWrite + Unpin>(
    stdout: &mut W,
    frame_interrupted: bool,
    reason: StdioConnectionRetiredReason,
) -> IoResult<()> {
    // A cancelled write can still be completing on the native worker. Wait for
    // it first, so this notice is not taken for that write's completion.
    stdout.flush().await?;
    let mut notice = Vec::new();
    if frame_interrupted {
        // End the cut frame; the client drops that malformed line.
        notice.push(b'\n');
    }
    serde_json::to_writer(
        &mut notice,
        &StdioConnectionRetiredNotification::Retired { reason },
    )
    .map_err(std::io::Error::other)?;
    notice.push(b'\n');
    stdout.write_all(&notice).await?;
    stdout.flush().await
}

async fn close_stdio_connection(
    transport_event_tx: &ControlReserveSender<TransportEvent>,
    connection_id: crate::outgoing_message::ConnectionId,
    cancellation: &CancellationToken,
    shutdown_token: &CancellationToken,
) {
    cancellation.cancel();
    // Only the owner publishes close, after the pipes are released or the
    // replacement is registered.
    let _ = transport_event_tx
        .send_connection_closed(connection_id, shutdown_token)
        .await;
}
