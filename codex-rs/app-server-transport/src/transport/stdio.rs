use super::CHANNEL_CAPACITY;
use super::ConnectionOrigin;
use super::ControlReserveSender;
use super::IngressFailure;
use super::MalformedRpc;
use super::TransportEvent;
use super::count_ingress_message_bytes;
use super::enqueue_incoming_message_with_admission;
use super::inspect_malformed_rpc;
use super::next_connection_id;
use super::reject_malformed_rpc;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::OutgoingMessage;
use crate::outgoing_message::QueuedOutgoingMessage;
use codex_app_server_protocol_types::InitializeParams;
use codex_app_server_protocol_types::JSONRPCMessage;
use codex_app_server_protocol_types::JSONRPCRequest;
use codex_app_server_protocol_types::StdioConnectionRetiredNotification;
use codex_app_server_protocol_types::StdioConnectionRetiredReason;
use serde::Deserialize;
use std::collections::HashMap;
use std::io::BufRead;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Result as IoResult;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Duration;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::debug;
use tracing::error;
use tracing::info;
use tracing::warn;

// Bound allocation before JSON parsing and request-queue admission can run.
const MAX_STDIN_LINE_BYTES: usize = 32 * 1024 * 1024;
const STDIN_READ_AHEAD: usize = 1;
const STDIN_INLINE_JSON_BYTES: usize = 64 * 1024;
// Each offloaded job owns at most one MAX_STDIN_LINE_BYTES input. Acquire
// before spawning and keep the slot even if the awaiting connection cancels.
static STDIN_JSON_JOBS: Semaphore = Semaphore::const_new(2);
const MAX_STDOUT_BATCH_MESSAGES: usize = 64;
const STDOUT_BATCH_TARGET_BYTES: usize = 64 * 1024;
const STDOUT_STREAM_CHUNK_BYTES: usize = 64 * 1024;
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

/// Start stdio and return a positive-only observation for a clean native EOF
/// with an idle stdout writer that observed no queued or reserved frames.
/// Consume this after joining the transport owner; upstream delivery and
/// supervisor completion are separate from this local observation.
pub async fn start_stdio_connection(
    transport_event_tx: ControlReserveSender<TransportEvent>,
    stdio_handles: &mut Vec<JoinHandle<()>>,
    initialize_client_name_tx: oneshot::Sender<String>,
    shutdown_token: CancellationToken,
) -> IoResult<oneshot::Receiver<ConnectionId>> {
    #[cfg(windows)]
    if let Err(error) = codex_utils_build_info::windows_process::initialize_stdio_peer() {
        tracing::debug!(%error, "Windows stdio peer identity is unavailable");
    }
    let stdout = NativeStdout::new()?;
    let (connection, stdin_lines) =
        open_stdio_connection(&transport_event_tx, &shutdown_token, spawn_stdin_line_reader).await?;
    let (drain_tx, drain_rx) = oneshot::channel();
    stdio_handles.push(tokio::spawn(serve_stdio_connections(
        transport_event_tx,
        initialize_client_name_tx,
        shutdown_token,
        stdin_lines,
        stdout,
        connection,
        drain_tx,
    )));
    Ok(drain_rx)
}

enum NativeOutputOperation {
    Write(Vec<u8>),
    Flush,
}

struct PendingNativeOutput {
    completion: oneshot::Receiver<IoResult<()>>,
    length: usize,
    flush: bool,
}

/// One acknowledged native operation at a time, independent of Tokio's blocking pool.
/// Like the stdin thread, an OS write may outlive transport cancellation; process
/// exit must not wait for a peer that stopped reading its pipe.
struct NativeStdout {
    sender: std::sync::mpsc::SyncSender<(NativeOutputOperation, oneshot::Sender<IoResult<()>>)>,
    pending: Option<PendingNativeOutput>,
}

impl NativeStdout {
    fn new() -> IoResult<Self> {
        let (sender, operations) = std::sync::mpsc::sync_channel::<(
            NativeOutputOperation,
            oneshot::Sender<IoResult<()>>,
        )>(1);
        std::thread::Builder::new()
            .name("codex-app-server-stdout".to_string())
            .spawn(move || {
                use std::io::Write as _;
                let mut stdout = std::io::stdout();
                while let Ok((operation, completion)) = operations.recv() {
                    let result = match operation {
                        NativeOutputOperation::Write(bytes) => stdout.write_all(&bytes),
                        NativeOutputOperation::Flush => stdout.flush(),
                    };
                    let failed = result.is_err();
                    // Success is acknowledged only after the physical operation.
                    let _ = completion.send(result);
                    if failed {
                        break;
                    }
                }
            })?;
        Ok(Self {
            sender,
            pending: None,
        })
    }

    fn submit(
        &mut self,
        operation: NativeOutputOperation,
        length: usize,
        flush: bool,
    ) -> IoResult<()> {
        let (completion, receiver) = oneshot::channel();
        self.sender.try_send((operation, completion)).map_err(|_| {
            std::io::Error::new(ErrorKind::BrokenPipe, "native stdout worker unavailable")
        })?;
        self.pending = Some(PendingNativeOutput {
            completion: receiver,
            length,
            flush,
        });
        Ok(())
    }

    fn poll_pending(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<IoResult<(usize, bool)>> {
        let Some(pending) = self.pending.as_mut() else {
            unreachable!("native operation is pending")
        };
        let result = match std::pin::Pin::new(&mut pending.completion).poll(cx) {
            std::task::Poll::Pending => return std::task::Poll::Pending,
            std::task::Poll::Ready(result) => result,
        };
        let length = pending.length;
        let flush = pending.flush;
        self.pending = None;
        std::task::Poll::Ready(
            result
                .unwrap_or_else(|_| {
                    Err(std::io::Error::new(
                        ErrorKind::BrokenPipe,
                        "native stdout worker stopped",
                    ))
                })
                .map(|()| (length, flush)),
        )
    }
}

impl AsyncWrite for NativeStdout {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<IoResult<usize>> {
        loop {
            if self.pending.is_some() {
                match self.poll_pending(cx) {
                    std::task::Poll::Pending => return std::task::Poll::Pending,
                    std::task::Poll::Ready(Err(error)) => {
                        return std::task::Poll::Ready(Err(error));
                    }
                    std::task::Poll::Ready(Ok((length, false))) => {
                        return std::task::Poll::Ready(Ok(length));
                    }
                    std::task::Poll::Ready(Ok((_, true))) => {}
                }
            }
            if bytes.is_empty() {
                return std::task::Poll::Ready(Ok(0));
            }
            if let Err(error) = self.submit(
                NativeOutputOperation::Write(bytes.to_vec()),
                bytes.len(),
                false,
            ) {
                return std::task::Poll::Ready(Err(error));
            }
        }
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<IoResult<()>> {
        loop {
            if self.pending.is_some() {
                match self.poll_pending(cx) {
                    std::task::Poll::Pending => return std::task::Poll::Pending,
                    std::task::Poll::Ready(Err(error)) => {
                        return std::task::Poll::Ready(Err(error));
                    }
                    std::task::Poll::Ready(Ok((_, true))) => return std::task::Poll::Ready(Ok(())),
                    std::task::Poll::Ready(Ok((_, false))) => {}
                }
            }
            if let Err(error) = self.submit(NativeOutputOperation::Flush, 0, true) {
                return std::task::Poll::Ready(Err(error));
            }
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<IoResult<()>> {
        self.poll_flush(cx)
    }
}

struct StdinLines {
    receiver: mpsc::Receiver<IoResult<String>>,
    normal_eof: Arc<AtomicBool>,
}

fn spawn_stdin_line_reader() -> IoResult<StdinLines> {
    // Tokio's stdin reader uses an uncancellable blocking read that runtime shutdown waits for.
    // Keep that read on a detached OS thread so closing the async receiver lets this transport and
    // its runtime finish even when the client deliberately leaves stdin open.
    // One queued line plus the native reader's current line bounds staging to
    // two frames, rather than CHANNEL_CAPACITY potentially 32-MiB messages.
    let (line_tx, line_rx) = mpsc::channel(STDIN_READ_AHEAD);
    let normal_eof = Arc::new(AtomicBool::new(false));
    let reader_eof = Arc::clone(&normal_eof);
    std::thread::Builder::new()
        .name("codex-app-server-stdin".to_string())
        .spawn(move || {
            let stdin = std::io::stdin();
            read_stdin_lines(stdin.lock(), line_tx, MAX_STDIN_LINE_BYTES, &reader_eof);
        })?;
    Ok(StdinLines {
        receiver: line_rx,
        normal_eof,
    })
}

fn read_stdin_lines(
    mut stdin: impl BufRead,
    line_tx: mpsc::Sender<IoResult<String>>,
    max_line_bytes: usize,
    normal_eof: &AtomicBool,
) {
    let mut complete_frames = true;
    loop {
        let mut bytes = Vec::new();
        // Read at most one byte beyond the cap, even if the peer never sends a newline.
        match stdin
            .by_ref()
            .take(max_line_bytes as u64 + 1)
            .read_until(b'\n', &mut bytes)
        {
            Ok(0) => {
                normal_eof.store(complete_frames, Ordering::Release);
                break;
            }
            Ok(length) if length > max_line_bytes => {
                let _ = line_tx.blocking_send(Err(std::io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("stdin message exceeds the {max_line_bytes}-byte line limit"),
                )));
                break;
            }
            Ok(_) => {
                // Keep handling a final, unterminated line as before, but do
                // not certify it as a normally framed transport drain.
                complete_frames &= bytes.last() == Some(&b'\n');
                while matches!(bytes.last(), Some(b'\n' | b'\r')) {
                    bytes.pop();
                }
                let line = String::from_utf8(bytes)
                    .map_err(|error| std::io::Error::new(ErrorKind::InvalidData, error));
                if line_tx.blocking_send(line).is_err() {
                    break;
                }
            }
            Err(error) => {
                let _ = line_tx.blocking_send(Err(error));
                break;
            }
        }
    }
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
    prepare_native_input: impl FnOnce() -> IoResult<T>,
) -> IoResult<(OpenStdioConnection, T)> {
    let reservation = timeout(
        STDIO_CONNECTION_OPEN_TIMEOUT,
        transport_event_tx.reserve_unreserved(),
    );
    let permit = tokio::select! {
        biased;
        _ = shutdown_token.cancelled() => {
            return Err(std::io::Error::new(ErrorKind::Interrupted, "stdio transport shutting down"));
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
            "stdio transport shutting down",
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
    ingress_saturated: AtomicBool,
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
            ingress_saturated: AtomicBool::new(false),
            transport_ended: AtomicBool::new(false),
        }
    }

    fn end_ingress(&self, failure: IngressFailure) {
        match failure {
            IngressFailure::Saturated => self.ingress_saturated.store(true, Ordering::Release),
            IngressFailure::Closed | IngressFailure::InvalidFrame => {
                self.transport_ended.store(true, Ordering::Release);
            }
        }
    }

    fn retirement_reason(&self) -> Option<StdioConnectionRetiredReason> {
        if self.transport_ended.load(Ordering::Acquire) {
            return None;
        }
        let reason = if self.ingress_saturated.load(Ordering::Acquire) {
            StdioConnectionRetiredReason::IngressSaturation
        } else if OUTPUT_RETIRED_CONNECTION.load(Ordering::Acquire) == self.connection_id.0 {
            StdioConnectionRetiredReason::OutputBacklog
        } else {
            return None;
        };
        STDIO_REATTACH
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&self.connection_id)
            .copied()
            .unwrap_or_default()
            .then_some(reason)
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
}

struct StdioWriterEnd<W> {
    kept_stdout: Option<(W, bool)>,
    drained: bool,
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
) where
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
                warn!(?connection_id, %error, "stdio transport task failed");
                close_stdio_connection(
                    &transport_event_tx,
                    connection_id,
                    &cancellation,
                    &shutdown_token,
                )
                .await;
                return;
            }
        };
        initialize_client_name_tx = reader_end.initialize_client_name_tx;
        let (Some(kept_stdin_lines), Some((kept_stdout, frame_interrupted)), Some(reason)) = (
            reader_end.stdin_lines,
            writer_end.kept_stdout,
            state.retirement_reason(),
        ) else {
            close_stdio_connection(
                &transport_event_tx,
                connection_id,
                &cancellation,
                &shutdown_token,
            )
            .await;
            if reader_end.normal_eof
                && writer_end.drained
                && !reattached
                && OUTPUT_RETIRED_CONNECTION.load(Ordering::Acquire) != connection_id.0
            {
                let _ = drain_tx.send(connection_id);
            }
            return;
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
            open_stdio_connection(&transport_event_tx, &shutdown_token, || Ok(())).await;
        let replacement = match replacement {
            Ok((replacement, ())) => replacement,
            Err(error) => {
                warn!(?connection_id, %error, "failed to register replacement stdio connection");
                drop(stdin_lines);
                drop(stdout);
                close_stdio_connection(
                    &transport_event_tx,
                    connection_id,
                    &cancellation,
                    &shutdown_token,
                )
                .await;
                return;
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
            warn!(%error, "failed to announce replacement stdio connection");
            let replacement_id = replacement.connection_id;
            let replacement_cancellation = replacement.cancellation.clone();
            replacement_cancellation.cancel();
            drop(replacement);
            drop(stdin_lines);
            drop(stdout);
            if !retired_close_finished {
                // The interrupted channel send cannot have published its event.
                // Keep normal dispatcher cleanup ordered after releasing the pipes.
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
            return;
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

fn spawn_stdio_reader(
    mut stdin_lines: StdinLines,
    mut initialize_client_name_tx: Option<oneshot::Sender<String>>,
    transport_event_tx_for_reader: ControlReserveSender<TransportEvent>,
    writer_tx_for_reader: mpsc::Sender<QueuedOutgoingMessage>,
    cancellation_for_reader: CancellationToken,
    state: Arc<StdioConnectionState>,
    mut discard_until_initialize: bool,
) -> JoinHandle<StdioReaderEnd> {
    tokio::spawn(async move {
        let connection_id = state.connection_id;
        let mut faulted = false;
        let mut normal_eof = false;
        loop {
            let line = tokio::select! {
                _ = cancellation_for_reader.cancelled() => break,
                line = stdin_lines.receiver.recv() => line,
            };
            match line {
                Some(Ok(line)) => {
                    let prepared = tokio::select! {
                        biased;
                        _ = cancellation_for_reader.cancelled() => break,
                        prepared = prepare_stdio_frame(line) => prepared,
                    };
                    if cancellation_for_reader.is_cancelled() {
                        break;
                    }
                    let (message, bytes, client_name) = match prepared {
                        // Old frames can still be buffered in the native pipe after
                        // ingress saturation. Only a new initialize starts a generation.
                        Ok(ref frame)
                            if discard_until_initialize
                                && !matches!(
                                    frame,
                                    PreparedStdioFrame::Message {
                                        message: JSONRPCMessage::Request(request),
                                        ..
                                    } if request.method == "initialize"
                                ) =>
                        {
                            continue;
                        }
                        Ok(PreparedStdioFrame::Message {
                            message,
                            bytes,
                            client_name,
                        }) => (message, bytes, client_name),
                        Ok(PreparedStdioFrame::Separator) => {
                            faulted = true;
                            // Empty separators do not have an RPC caller.
                            continue;
                        }
                        Ok(PreparedStdioFrame::Malformed(malformed)) => {
                            faulted = true;
                            match reject_malformed_rpc(
                                &transport_event_tx_for_reader,
                                connection_id,
                                malformed,
                            ) {
                                Ok(()) => continue,
                                Err(failure) => {
                                    state.end_ingress(failure);
                                    break;
                                }
                            }
                        }
                        Err(err) => {
                            warn!(?connection_id, %err, "stdio JSON preparation failed");
                            state.transport_ended.store(true, Ordering::Release);
                            break;
                        }
                    };
                    match enqueue_incoming_message_with_admission(
                        &transport_event_tx_for_reader,
                        &writer_tx_for_reader,
                        connection_id,
                        message,
                        bytes,
                    ) {
                        Ok(true) => {
                            if let Some(client_name) = client_name {
                                // Invalid initialize params still go through RPC validation, but
                                // cannot admit buffered requests to the replacement generation.
                                discard_until_initialize = false;
                                if let Some(sender) = initialize_client_name_tx.take() {
                                    let _ = sender.send(client_name);
                                }
                            }
                        }
                        Ok(false) => {}
                        Err(failure) => {
                            state.end_ingress(failure);
                            break;
                        }
                    }
                }
                Some(Err(err)) => {
                    error!("Failed reading stdin: {err}");
                    // Invalid UTF-8 cannot supply a safely correlatable RPC ID.
                    state.transport_ended.store(true, Ordering::Release);
                    break;
                }
                None => {
                    normal_eof = !faulted
                        && stdin_lines.normal_eof.load(Ordering::Acquire)
                        && !cancellation_for_reader.is_cancelled();
                    state.transport_ended.store(true, Ordering::Release);
                    break;
                }
            }
        }

        cancellation_for_reader.cancel();
        if state.retirement_reason().is_some() {
            // The owner publishes this close once the replacement is registered.
            return StdioReaderEnd {
                stdin_lines: Some(stdin_lines),
                initialize_client_name_tx,
                normal_eof: false,
            };
        }
        debug!("stdin reader finished (EOF)");
        StdioReaderEnd {
            stdin_lines: None,
            initialize_client_name_tx,
            normal_eof,
        }
    })
}

enum PreparedStdioFrame {
    Message {
        message: JSONRPCMessage,
        bytes: usize,
        client_name: Option<String>,
    },
    Separator,
    Malformed(MalformedRpc),
}

async fn prepare_stdio_frame(line: String) -> IoResult<PreparedStdioFrame> {
    if line.len() <= STDIN_INLINE_JSON_BYTES {
        return Ok(decode_stdio_frame(&line));
    }

    let slot = STDIN_JSON_JOBS
        .acquire()
        .await
        .map_err(std::io::Error::other)?;
    AbortOnDropHandle::new(tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let prepared = decode_stdio_frame(&line);
        drop(line);
        prepared
    }))
    .await
    .map_err(std::io::Error::other)
}

fn decode_stdio_frame(line: &str) -> PreparedStdioFrame {
    match serde_json::from_str::<JSONRPCMessage>(line) {
        Ok(message) => {
            let bytes = count_ingress_message_bytes(&message);
            let client_name =
                stdio_initialize_params(&message).map(|params| params.client_info.name);
            PreparedStdioFrame::Message {
                message,
                bytes,
                client_name,
            }
        }
        Err(_) if line.trim_matches([' ', '\t', '\r', '\n']).is_empty() => {
            PreparedStdioFrame::Separator
        }
        Err(err) => PreparedStdioFrame::Malformed(inspect_malformed_rpc(line, &err)),
    }
}

/// Retains stdout and the cut-frame flag only for reattachment.
fn spawn_stdio_writer<W>(
    mut stdout: W,
    mut writer_rx: mpsc::Receiver<QueuedOutgoingMessage>,
    cancellation_for_writer: CancellationToken,
    state: Arc<StdioConnectionState>,
) -> JoinHandle<StdioWriterEnd<W>>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut batch = Vec::new();
        let mut pending_message = None;
        let mut frame_interrupted = false;
        let mut faulted = false;
        let mut drained = false;
        'writer: loop {
            let queued_message = if pending_message.is_some() {
                pending_message.take()
            } else {
                tokio::select! {
                    _ = cancellation_for_writer.cancelled() => {
                        // Only an idle exit with no queued messages or reserved
                        // slots can count. Close admission before sampling:
                        // existing reservations still charge channel capacity.
                        // Cancellation inside a write or flush leaves this false.
                        writer_rx.close();
                        drained = writer_rx.capacity() == writer_rx.max_capacity();
                        break;
                    }
                    queued_message = writer_rx.recv() => queued_message,
                }
            };
            let Some(mut queued_message) = queued_message else {
                drained = true;
                break;
            };
            let flush_boundary = !queued_message.message.can_batch();
            if let Some(streamed_len) = queued_message
                .encoded_json
                .as_ref()
                .and_then(|encoded| encoded.streamed_len)
            {
                // Hold the exclusive admission credit through the physical
                // write/flush. Never mix a streamed frame into a buffered batch.
                let encoded = queued_message.encoded_json.take();
                batch = Vec::new();
                let write_result = tokio::select! {
                    _ = cancellation_for_writer.cancelled() => {
                        // Chunks of this frame may already be on the pipe.
                        frame_interrupted = true;
                        break 'writer;
                    }
                    result = write_streamed_message(
                        &mut stdout,
                        queued_message.message,
                        streamed_len,
                    ) => result,
                };
                if let Err(err) = write_result {
                    error!("Failed to stream outgoing message to stdout: {err}");
                    state.transport_ended.store(true, Ordering::Release);
                    break;
                }
                if flush_boundary || queued_message.write_complete_tx.is_some() {
                    let flush_result = tokio::select! {
                        _ = cancellation_for_writer.cancelled() => break 'writer,
                        result = stdout.flush() => result,
                    };
                    if let Err(err) = flush_result {
                        error!("Failed to flush stdout: {err}");
                        state.transport_ended.store(true, Ordering::Release);
                        break;
                    }
                }
                drop(encoded);
                if let Some(write_complete_tx) = queued_message.write_complete_tx {
                    let _ = write_complete_tx.send(std::time::Instant::now());
                }
                continue;
            }
            batch.clear();
            let mut byte_credits = Vec::new();
            let mut write_complete_tx = None;
            let mut flush_boundary = false;
            for index in 0..MAX_STDOUT_BATCH_MESSAGES {
                flush_boundary = !queued_message.message.can_batch();
                let frame_start = batch.len();
                let encoded = if let Some(mut encoded) = queued_message.encoded_json.take() {
                    batch.extend_from_slice(&encoded.bytes);
                    byte_credits.extend(encoded.delivery_credit.take());
                    Ok(())
                } else {
                    serde_json::to_writer(&mut batch, &queued_message.message)
                };
                match encoded {
                    Ok(()) => {
                        batch.push(b'\n');
                        write_complete_tx = queued_message.write_complete_tx;
                    }
                    Err(err) => {
                        faulted = true;
                        batch.truncate(frame_start);
                        error!("Failed to serialize OutgoingMessage: {err}");
                    }
                }
                // Never wait to fill a batch. Lifecycle/control events and receipts
                // end it before later output can delay their delivery.
                if flush_boundary
                    || write_complete_tx.is_some()
                    || batch.len() >= STDOUT_BATCH_TARGET_BYTES
                    || index + 1 == MAX_STDOUT_BATCH_MESSAGES
                {
                    break;
                }
                match writer_rx.try_recv() {
                    Ok(next)
                        if next
                            .encoded_json
                            .as_ref()
                            .is_some_and(|encoded| encoded.streamed_len.is_some()) =>
                    {
                        pending_message = Some(next);
                        break;
                    }
                    Ok(next) => queued_message = next,
                    Err(_) => break,
                }
            }
            if batch.is_empty() {
                continue;
            }
            let write_result = tokio::select! {
                _ = cancellation_for_writer.cancelled() => break 'writer,
                result = stdout.write_all(&batch) => result,
            };
            if let Err(err) = write_result {
                error!("Failed to write to stdout: {err}");
                state.transport_ended.store(true, Ordering::Release);
                break;
            }
            if flush_boundary || write_complete_tx.is_some() {
                let flush_result = tokio::select! {
                    _ = cancellation_for_writer.cancelled() => break 'writer,
                    result = stdout.flush() => result,
                };
                if let Err(err) = flush_result {
                    error!("Failed to flush stdout: {err}");
                    state.transport_ended.store(true, Ordering::Release);
                    break;
                }
            }
            drop(byte_credits);
            if let Some(write_complete_tx) = write_complete_tx {
                let _ = write_complete_tx.send(std::time::Instant::now());
            }
        }
        // Release blocked router sends before close publication waits on ingress.
        // The processor may itself be waiting for that router to consume output.
        drop(writer_rx);
        cancellation_for_writer.cancel();
        if state.retirement_reason().is_some() {
            // The owner publishes this close once the replacement is registered.
            return StdioWriterEnd {
                kept_stdout: Some((stdout, frame_interrupted)),
                drained: false,
            };
        }
        info!("stdout writer exited (channel closed)");
        StdioWriterEnd {
            kept_stdout: None,
            drained: drained && !faulted,
        }
    })
}

async fn write_streamed_message<W: AsyncWrite + Unpin>(
    stdout: &mut W,
    message: OutgoingMessage,
    expected_len: usize,
) -> IoResult<()> {
    struct ChunkWriter {
        sender: mpsc::Sender<IoResult<Vec<u8>>>,
        buffer: Vec<u8>,
    }

    impl std::io::Write for ChunkWriter {
        fn write(&mut self, mut bytes: &[u8]) -> IoResult<usize> {
            let len = bytes.len();
            while !bytes.is_empty() {
                let count = bytes.len().min(STDOUT_STREAM_CHUNK_BYTES - self.buffer.len());
                self.buffer.extend_from_slice(&bytes[..count]);
                bytes = &bytes[count..];
                if self.buffer.len() == STDOUT_STREAM_CHUNK_BYTES {
                    self.flush()?;
                }
            }
            Ok(len)
        }

        fn flush(&mut self) -> IoResult<()> {
            if !self.buffer.is_empty() {
                let chunk = std::mem::replace(
                    &mut self.buffer,
                    Vec::with_capacity(STDOUT_STREAM_CHUNK_BYTES),
                );
                self.sender.blocking_send(Ok(chunk)).map_err(|_| {
                    std::io::Error::new(ErrorKind::BrokenPipe, "stdio streaming cancelled")
                })?;
            }
            Ok(())
        }
    }

    // serde's writer is synchronous. A single frame-owned native worker and
    // one queued chunk keep blocking serialization off the async runtime. When
    // cancellation drops the receiver, even a backpressured worker can exit;
    // it is not a Tokio blocking task that runtime shutdown must wait for.
    let (sender, mut chunks) = mpsc::channel(1);
    std::thread::Builder::new()
        .name("codex-app-server-json".to_string())
        .spawn(move || {
            let mut writer = ChunkWriter {
                sender,
                buffer: Vec::with_capacity(STDOUT_STREAM_CHUNK_BYTES),
            };
            let result = serde_json::to_writer(&mut writer, &message)
                .map_err(std::io::Error::other)
                .and_then(|()| std::io::Write::flush(&mut writer));
            if let Err(error) = result {
                let _ = writer.sender.blocking_send(Err(error));
            }
        })?;

    let mut remaining = expected_len;
    while let Some(chunk) = chunks.recv().await {
        let chunk = chunk?;
        if chunk.len() > remaining {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "streamed stdio message exceeded its validated length",
            ));
        }
        stdout.write_all(&chunk).await?;
        remaining -= chunk.len();
    }
    if remaining != 0 {
        return Err(std::io::Error::new(
            ErrorKind::UnexpectedEof,
            "streamed stdio message ended before its validated length",
        ));
    }
    stdout.write_all(b"\n").await
}

async fn close_stdio_connection(
    transport_event_tx: &ControlReserveSender<TransportEvent>,
    connection_id: crate::outgoing_message::ConnectionId,
    cancellation: &CancellationToken,
    shutdown_token: &CancellationToken,
) {
    cancellation.cancel();
    // Only the owner publishes close, after the pipes are released or the
    // replacement is registered. Keep normal cleanup reliable under pressure,
    // but do not wait for ingress once the host may have stopped consuming it.
    if let Err(mpsc::error::TrySendError::Full(event)) =
        transport_event_tx.try_send_unreserved(TransportEvent::ConnectionClosed { connection_id })
    {
        tokio::select! {
            biased;
            _ = shutdown_token.cancelled() => {}
            _ = transport_event_tx.send_unreserved(event) => {}
        }
    }
}

fn stdio_initialize_params(message: &JSONRPCMessage) -> Option<InitializeParams> {
    let JSONRPCMessage::Request(JSONRPCRequest { method, params, .. }) = message else {
        return None;
    };
    if method != "initialize" {
        return None;
    }
    InitializeParams::deserialize(params.as_ref()?).ok()
}

