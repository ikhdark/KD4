//! rmcp transport adapter for an executor-managed MCP stdio process.
//!
//! This module owns the lower-level byte translation after
//! `stdio_server_launcher` has already started a process through
//! `ExecBackend::start_before`. It does not choose where the MCP server runs and it
//! does not implement MCP lifecycle behavior. MCP protocol ownership stays in
//! `RmcpClient` and rmcp:
//!
//! 1. rmcp serializes a JSON-RPC message and calls [`Transport::send`].
//! 2. This transport appends the stdio newline delimiter and writes those bytes
//!    to executor `process/write`.
//! 3. The executor writes the bytes to the child process stdin.
//! 4. The child writes newline-delimited JSON-RPC messages to stdout.
//! 5. The executor reports stdout bytes through pushed process events.
//! 6. This transport buffers stdout until it has one full line, deserializes
//!    that line, and returns the rmcp message from [`Transport::receive`].
//!
//! Stderr is deliberately not part of the MCP byte stream. It is logged for
//! diagnostics only.

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::BytesMut;
use codex_exec_server::ExecOutputStream;
use codex_exec_server::ExecProcess;
use codex_exec_server::ExecProcessEvent;
use codex_exec_server::ExecProcessEventReceiver;
use codex_exec_server::MAX_STDIN_CHUNK_BYTES;
use codex_exec_server::ProcessId;
use codex_exec_server::ProcessOutputChunk;
use codex_exec_server::WriteStatus;
use codex_utils_pty::WINDOWS_PROCESS_OPERATION_TIMEOUT;
use memchr::memchr;
use rmcp::service::RoleClient;
use rmcp::service::RxJsonRpcMessage;
use rmcp::service::TxJsonRpcMessage;
use rmcp::transport::Transport;
use serde_json::from_slice;
use serde_json::to_vec;
use tokio::sync::Semaphore;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio::time::timeout_at;
use tracing::info;
use tracing::warn;

static PROCESS_COUNTER: AtomicUsize = AtomicUsize::new(1);
/// Longest stderr diagnostic line retained for logging; longer lines are dropped.
const MCP_STDERR_MAX_LINE_BYTES: usize = 1024 * 1024;
const MCP_STDERR_LOG_QUEUE_CAPACITY: usize = 16;
/// Longest stdout JSON-RPC message accepted before the transport closes.
///
/// Tool results routinely carry multi-megabyte base64 payloads such as
/// screenshots. Bound an unterminated stream without applying the diagnostic
/// line limit to protocol data. This matches the
/// exec-server's own 64 MiB JSON-RPC message limit rather than the diagnostic
/// line limit.
const MCP_STDOUT_MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
/// Observation budget for one gap repair, not for ordinary pushed output.
const OUTPUT_RECOVERY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Default)]
struct LineBuffer {
    bytes: BytesMut,
    /// Prefix already scanned and known not to contain a newline.
    scanned_len: usize,
    /// Length of the unterminated line at the end of `bytes`.
    trailing_line_len: usize,
}

impl LineBuffer {
    fn extend_from_slice(
        &mut self,
        bytes: &[u8],
        max_line_bytes: usize,
    ) -> Result<(), LineLimitExceeded> {
        let mut trailing_line_len = self.trailing_line_len;
        let mut remaining = bytes;
        while let Some(newline_index) = memchr(b'\n', remaining) {
            if trailing_line_len.saturating_add(newline_index) > max_line_bytes {
                return Err(LineLimitExceeded);
            }
            trailing_line_len = 0;
            remaining = &remaining[newline_index + 1..];
        }
        trailing_line_len = trailing_line_len.saturating_add(remaining.len());
        if trailing_line_len > max_line_bytes {
            return Err(LineLimitExceeded);
        }

        self.bytes.extend_from_slice(bytes);
        self.trailing_line_len = trailing_line_len;
        Ok(())
    }

    fn take_line(&mut self) -> Option<BytesMut> {
        let Some(relative_index) = memchr(b'\n', &self.bytes[self.scanned_len..]) else {
            self.scanned_len = self.bytes.len();
            return None;
        };

        let newline_index = self.scanned_len + relative_index;
        let mut line = self.bytes.split_to(newline_index + 1);
        line.truncate(newline_index);
        self.scanned_len = 0;
        Some(line)
    }

    fn take_remaining(&mut self) -> Option<BytesMut> {
        if self.bytes.is_empty() {
            return None;
        }

        self.scanned_len = 0;
        self.trailing_line_len = 0;
        Some(self.bytes.split())
    }

    fn clear(&mut self) {
        self.bytes.clear();
        self.scanned_len = 0;
        self.trailing_line_len = 0;
    }
}

#[derive(Debug)]
struct LineLimitExceeded;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReceiveState {
    Open,
    CleanEof,
    Interrupted,
}

enum OutputRecovery {
    // A cancelled receive keeps the consumed trigger and the original deadline.
    Pending {
        deadline: Instant,
        trigger: Option<ExecProcessEvent>,
    },
    // The observed snapshot has been validated. Keep its unconsumed suffix
    // across receive calls and do not admit pushed events ahead of it.
    Replaying(std::vec::IntoIter<ExecProcessEvent>),
}

enum StderrDiagnostic {
    Line(Vec<u8>),
    Oversized,
}

struct StderrDiagnostics {
    line: Vec<u8>,
    discarding: bool,
    sender: mpsc::Sender<StderrDiagnostic>,
    dropped: Arc<AtomicUsize>,
}

impl StderrDiagnostics {
    fn new(program_name: Arc<str>) -> Self {
        let (sender, receiver) = mpsc::channel(MCP_STDERR_LOG_QUEUE_CAPACITY);
        let dropped = Arc::new(AtomicUsize::new(0));
        tokio::spawn(Self::log(receiver, program_name, Arc::clone(&dropped)));
        Self {
            line: Vec::new(),
            discarding: false,
            sender,
            dropped,
        }
    }

    fn push(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let newline = memchr(b'\n', bytes);
            let len = newline.unwrap_or(bytes.len());
            if !self.discarding {
                if len > MCP_STDERR_MAX_LINE_BYTES - self.line.len() {
                    self.line.clear();
                    self.discarding = true;
                    self.enqueue();
                } else {
                    self.line.extend_from_slice(&bytes[..len]);
                }
            }
            let Some(newline) = newline else { break };
            if self.discarding {
                self.discarding = false;
            } else {
                if self.line.last() == Some(&b'\r') {
                    self.line.pop();
                }
                self.enqueue();
            }
            bytes = &bytes[newline + 1..];
        }
    }

    fn finish(mut self) {
        if !self.line.is_empty() {
            self.enqueue();
        }
    }

    fn enqueue(&mut self) {
        match self.sender.try_reserve() {
            Ok(permit) => permit.send(if self.discarding {
                StderrDiagnostic::Oversized
            } else {
                StderrDiagnostic::Line(std::mem::take(&mut self.line))
            }),
            Err(error) => {
                self.line.clear();
                if matches!(error, mpsc::error::TrySendError::Full(())) {
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    async fn log(
        mut receiver: mpsc::Receiver<StderrDiagnostic>,
        program_name: Arc<str>,
        dropped: Arc<AtomicUsize>,
    ) {
        let mut batch = Vec::new();
        loop {
            let closed = receiver
                .recv_many(&mut batch, MCP_STDERR_LOG_QUEUE_CAPACITY)
                .await
                == 0;
            let dropped_count = dropped.swap(0, Ordering::Relaxed);
            if closed && dropped_count == 0 {
                return;
            }
            let program_name = Arc::clone(&program_name);
            // Subscriber I/O and rendering run off the protocol executor.
            // Only one bounded batch can be in flight in addition to the queue.
            let Ok(drained) = tokio::task::spawn_blocking(move || {
                for diagnostic in batch.drain(..) {
                    match diagnostic {
                        StderrDiagnostic::Line(line) => info!(
                            "MCP server stderr ({program_name}): {}",
                            String::from_utf8_lossy(&line)
                        ),
                        StderrDiagnostic::Oversized => warn!(
                            "MCP server stderr line exceeded the {MCP_STDERR_MAX_LINE_BYTES}-byte limit ({program_name}); discarding diagnostic"
                        ),
                    }
                }
                if dropped_count != 0 {
                    warn!(
                        "Dropped {dropped_count} MCP server stderr diagnostics ({program_name}); logging queue was full"
                    );
                }
                batch
            })
            .await
            else {
                return;
            };
            if closed {
                return;
            }
            batch = drained;
        }
    }
}

struct FrameWriter {
    turn: Semaphore,
    at_boundary: AtomicBool,
}

/// A client-side rmcp transport backed by an executor-managed process.
pub(super) struct ExecutorProcessTransport {
    process: StdioServerProcessHandle,
    stdin_writer: Arc<FrameWriter>,

    /// Pushed output/lifecycle stream for the process.
    ///
    /// The executor process API still supports retained-output reads, but MCP
    /// stdio is naturally streaming. This receiver lets rmcp wait for stdout
    /// chunks without issuing `process/read` after each output notification.
    events: ExecProcessEventReceiver,

    /// Human-readable program name used only in diagnostics.
    program_name: Arc<str>,

    /// Buffered child stdout bytes that have not yet formed a complete
    /// newline-delimited JSON-RPC message.
    stdout: LineBuffer,

    /// Optional stderr framing and nonblocking diagnostic delivery until EOF.
    stderr: Option<StderrDiagnostics>,

    /// Only an ordered process close proves that stdout ended without loss.
    receive_state: ReceiveState,

    /// Highest executor process event sequence observed by this transport.
    ///
    /// When the pushed event stream lags, use this as the retained-output read
    /// cursor to recover missed stdout/stderr chunks from the executor.
    last_seq: u64,
    exit_known: bool,

    output_recovery: Option<OutputRecovery>,
}

impl ExecutorProcessTransport {
    pub(super) fn new(process: Arc<dyn ExecProcess>, program_name: String) -> Self {
        // Subscribe before returning the transport to rmcp. Some test servers
        // can emit output or exit quickly after `process/start`, and the
        // process event log will replay anything that landed before this
        // subscriber was attached.
        let events = process.subscribe_events();
        let program_name: Arc<str> = program_name.into();
        let stderr = Some(StderrDiagnostics::new(Arc::clone(&program_name)));
        Self {
            process: StdioServerProcessHandle::new(Arc::clone(&program_name), process),
            stdin_writer: Arc::new(FrameWriter {
                turn: Semaphore::new(1),
                at_boundary: AtomicBool::new(true),
            }),
            events,
            program_name,
            stdout: LineBuffer::default(),
            stderr,
            receive_state: ReceiveState::Open,
            last_seq: 0,
            exit_known: false,
            output_recovery: None,
        }
    }

    pub(super) fn process_handle(&self) -> StdioServerProcessHandle {
        self.process.clone()
    }

    pub(super) fn next_process_id() -> ProcessId {
        // Process IDs are logical handles scoped to the executor connection,
        // not OS pids. A monotonic client-side id is enough to avoid
        // collisions between MCP servers started in the same session.
        let index = PROCESS_COUNTER.fetch_add(1, Ordering::Relaxed);
        ProcessId::from(format!("mcp-stdio-{index}"))
    }
}

impl Transport<RoleClient> for ExecutorProcessTransport {
    type Error = io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = std::result::Result<(), Self::Error>> + Send + 'static {
        let process = Arc::clone(&self.process.inner.process);
        let writer = Arc::clone(&self.stdin_writer);
        async move {
            let mut bytes = to_vec(&item).map_err(io::Error::other)?;
            bytes.push(b'\n');

            // The backend admits bounded writes, not JSON-RPC messages.
            // Serialize whole frames and never send another after ambiguous
            // admission or a cancelled partial write.
            let _turn = writer.turn.acquire().await.map_err(io::Error::other)?;
            if !writer.at_boundary.swap(false, Ordering::AcqRel) {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "MCP stdin is not at a confirmed frame boundary",
                ));
            }
            for chunk in bytes.chunks(MAX_STDIN_CHUNK_BYTES) {
                let response = process.write(chunk.to_vec()).await.map_err(io::Error::other)?;
                match response.status {
                    WriteStatus::Accepted => {}
                    WriteStatus::UnknownProcess => {
                        return Err(io::Error::new(io::ErrorKind::BrokenPipe, "unknown process"));
                    }
                    WriteStatus::StdinClosed => {
                        return Err(io::Error::new(io::ErrorKind::BrokenPipe, "stdin closed"));
                    }
                    WriteStatus::Starting => {
                        return Err(io::Error::new(io::ErrorKind::WouldBlock, "process is starting"));
                    }
                }
            }
            writer.at_boundary.store(true, Ordering::Release);
            Ok(())
        }
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleClient>>> + Send {
        self.receive_message()
    }

    async fn close(&mut self) -> std::result::Result<(), Self::Error> {
        self.process.terminate().await?;
        self.stderr = None;
        Ok(())
    }
}

impl ExecutorProcessTransport {
    async fn receive_message(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        loop {
            // rmcp stdio framing is line-oriented JSON. We first drain any
            // complete line already buffered from an earlier process event.
            if let Some(message) = self.take_stdout_message() {
                return Some(message);
            }
            if self.receive_state != ReceiveState::Open {
                // Complete lines have been drained. Never decode an
                // unterminated suffix after an interrupted stream.
                self.stdout.clear();
                self.output_recovery = None;
                if let Some(stderr) = self.stderr.take() {
                    stderr.finish();
                }
                return None;
            }

            match &mut self.output_recovery {
                Some(OutputRecovery::Pending { deadline, trigger }) => {
                    let deadline = *deadline;
                    let failure_context = if trigger.is_some() {
                        "Failed to recover MCP output sequence"
                    } else {
                        "Failed to recover MCP server output stream"
                    };
                    if let Err(error) = self.recover_events(deadline).await {
                        warn!("{failure_context} ({}): {error}", self.program_name);
                        self.output_recovery = None;
                        self.receive_state = ReceiveState::Interrupted;
                    }
                    continue;
                }
                Some(OutputRecovery::Replaying(events)) => {
                    // Cooperate before removing an event so cancellation
                    // cannot consume it without advancing the replay cursor.
                    tokio::task::consume_budget().await;
                    if let Some(event) = events.next() {
                        self.handle_process_event(event);
                    } else {
                        self.output_recovery = None;
                    }
                    // Inspect stdout before consuming the next recovered event.
                    continue;
                }
                None => {}
            }

            match self.events.recv().await {
                Ok(event) if self.has_forward_gap(&event) => {
                    self.begin_output_recovery(Some(event));
                }
                Ok(event) => self.handle_process_event(event),
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(
                        "MCP server output stream lagged ({}): skipped {skipped} events",
                        self.program_name
                    );
                    self.begin_output_recovery(None);
                }
                Err(broadcast::error::RecvError::Closed) => {
                    warn!(
                        "MCP server output receiver closed before process closure ({})",
                        self.program_name
                    );
                    self.receive_state = ReceiveState::Interrupted;
                }
            }
        }
    }

    fn handle_process_event(&mut self, event: ExecProcessEvent) {
        match event {
            ExecProcessEvent::OutputGap {
                through_seq,
                capture_incomplete: Some(ExecOutputStream::Stderr),
            } => {
                if self.should_accept_seq(through_seq) {
                    self.stderr = None;
                    warn!("MCP stderr capture failed ({})", self.program_name);
                }
            }
            ExecProcessEvent::OutputGap { through_seq, .. } => {
                if through_seq <= self.last_seq {
                    return;
                }
                // A JSON-RPC byte stream cannot safely resume through a
                // missing frame. Report transport loss, not process death.
                warn!(
                    "MCP output lost through sequence {through_seq} ({})",
                    self.program_name
                );
                self.receive_state = ReceiveState::Interrupted;
            }
            ExecProcessEvent::Output(chunk) => self.push_process_output_if_new(chunk),
            ExecProcessEvent::Exited { seq, .. } => {
                self.note_seq(seq);
                self.exit_known = true;
                // Wait for `Closed` so shutdown output can still be decoded.
            }
            ExecProcessEvent::Closed { seq, .. } => {
                self.note_seq(seq);
                self.receive_state = ReceiveState::CleanEof;
            }
            ExecProcessEvent::Failed(message) => {
                warn!(
                    "MCP server process failed ({}): {message}",
                    self.program_name
                );
                self.receive_state = ReceiveState::Interrupted;
            }
        }
    }

    fn note_seq(&mut self, seq: u64) {
        self.last_seq = self.last_seq.max(seq);
    }

    fn has_forward_gap(&self, event: &ExecProcessEvent) -> bool {
        let seq = match event {
            ExecProcessEvent::Output(chunk) => Some(chunk.seq),
            ExecProcessEvent::Exited { seq, .. } | ExecProcessEvent::Closed { seq, .. } => {
                Some(*seq)
            }
            // A producer capture loss occupies one sequence. Initial
            // subscriber history can be truncated before it, so recover any
            // retained prefix just as for a sequenced output event.
            ExecProcessEvent::OutputGap {
                through_seq,
                capture_incomplete: Some(_),
            } => Some(*through_seq),
            _ => None,
        };
        seq.is_some_and(|seq| seq > self.last_seq.saturating_add(1))
    }

    fn should_accept_seq(&mut self, seq: u64) -> bool {
        if seq <= self.last_seq {
            return false;
        }
        self.last_seq = seq;
        true
    }

    fn begin_output_recovery(&mut self, trigger: Option<ExecProcessEvent>) {
        self.output_recovery = Some(OutputRecovery::Pending {
            deadline: Instant::now() + OUTPUT_RECOVERY_TIMEOUT,
            trigger,
        });
    }

    async fn recover_events(&mut self, deadline: Instant) -> io::Result<()> {
        Self::check_output_recovery_deadline(deadline)?;
        // wait_ms=0 only skips the server's long poll; queueing and reply
        // delivery can still stall. The replay interpreter needs an uncapped
        // read: for a capped read, lifecycle flags describe the whole process,
        // not the output prefix named by next_seq.
        let response = timeout_at(
            deadline,
            self.process.inner.process.read(
                Some(self.last_seq),
                /*max_bytes*/ None,
                /*wait_ms*/ Some(0),
            ),
        )
        .await
        .map_err(|_| Self::output_recovery_timeout())?
        .map_err(io::Error::other)?;
        Self::check_output_recovery_deadline(deadline)?;
        let Some(OutputRecovery::Pending { trigger, .. }) = self.output_recovery.take() else {
            unreachable!("reading output recovery without a pending trigger state");
        };
        // A retained read can include valid output before its first gap.
        // Replay in sequence order and stop at that gap rather than dropping
        // the entire validated prefix or interpreting a later close as EOF.
        let recovered = codex_exec_server::replay_process_events(
            self.last_seq,
            self.exit_known,
            response,
            trigger,
        )
        .map_err(io::Error::other)?;
        // The deadline bounds acquisition and validation. A validated
        // snapshot does not become late while rmcp consumes its messages.
        Self::check_output_recovery_deadline(deadline)?;
        self.output_recovery = Some(OutputRecovery::Replaying(recovered.into_iter()));
        Ok(())
    }

    fn check_output_recovery_deadline(deadline: Instant) -> io::Result<()> {
        if Instant::now() >= deadline {
            return Err(Self::output_recovery_timeout());
        }
        Ok(())
    }

    fn output_recovery_timeout() -> io::Error {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("MCP output recovery timed out after {OUTPUT_RECOVERY_TIMEOUT:?}"),
        )
    }

    fn push_process_output_if_new(&mut self, chunk: ProcessOutputChunk) {
        if !self.should_accept_seq(chunk.seq) {
            return;
        }
        self.push_process_output(chunk);
    }

    fn push_process_output(&mut self, chunk: ProcessOutputChunk) {
        let bytes = chunk.chunk.into_inner();
        match chunk.stream {
            ExecOutputStream::Stdout => {
                if self
                    .stdout
                    .extend_from_slice(&bytes, MCP_STDOUT_MAX_MESSAGE_BYTES)
                    .is_err()
                {
                    warn!(
                        "MCP server stdout message exceeded the {MCP_STDOUT_MAX_MESSAGE_BYTES}-byte limit ({}); closing transport",
                        self.program_name
                    );
                    self.receive_state = ReceiveState::Interrupted;
                }
            }
            ExecOutputStream::Pty => {
                warn!("Unexpected PTY output from MCP stdio server ({})", self.program_name);
                self.receive_state = ReceiveState::Interrupted;
            }
            // Stderr is intentionally out-of-band. It should help debug server
            // startup failures without entering rmcp framing.
            ExecOutputStream::Stderr => {
                if let Some(stderr) = &mut self.stderr {
                    stderr.push(&bytes);
                }
            }
        }
    }

    fn take_stdout_message(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        // A normal MCP stdio server emits one JSON-RPC message per newline.
        // At an ordered clean EOF, preserve acceptance
        // of a final unterminated message.
        loop {
            let line = match self.stdout.take_line() {
                Some(line) => line,
                None if self.receive_state == ReceiveState::CleanEof => {
                    self.stdout.take_remaining()?
                }
                None => return None,
            };
            let line = Self::trim_trailing_carriage_return(line);
            // Blank lines are harmless stdio padding, not protocol frames.
            if line
                .iter()
                .all(|byte| matches!(*byte, b' ' | b'\t' | b'\r'))
            {
                continue;
            }
            match from_slice::<RxJsonRpcMessage<RoleClient>>(&line) {
                Ok(message) => return Some(message),
                Err(error) => {
                    // An unparseable frame cannot be correlated to a pending
                    // request. End the receive stream instead of inventing a
                    // response or retrying an operation that might have run.
                    warn!(
                        "Malformed MCP server message ({}): {error}; closing transport",
                        self.program_name
                    );
                    self.receive_state = ReceiveState::Interrupted;
                    return None;
                }
            }
        }
    }

    fn trim_trailing_carriage_return(mut line: BytesMut) -> BytesMut {
        if line.last() == Some(&b'\r') {
            line.truncate(line.len() - 1);
        }
        line
    }
}


// This handle coordinates MCP close, retirement, and drop. All native process
// control and reaping remain with the same executor process identity.
#[derive(Clone)]
pub(super) struct StdioServerProcessHandle {
    inner: Arc<StdioServerProcessHandleInner>,
}

struct StdioServerProcessHandleInner {
    program_name: Arc<str>,
    process: Arc<dyn ExecProcess>,
    terminated: AtomicBool,
    termination_gate: Arc<Semaphore>,
}

impl StdioServerProcessHandle {
    fn new(program_name: Arc<str>, process: Arc<dyn ExecProcess>) -> Self {
        Self {
            inner: Arc::new(StdioServerProcessHandleInner {
                program_name,
                process,
                terminated: AtomicBool::new(false),
                termination_gate: Arc::new(Semaphore::new(1)),
            }),
        }
    }

    pub(super) async fn terminate(&self) -> io::Result<()> {
        let inner = &self.inner;
        if inner.terminated.load(Ordering::Acquire) {
            return Ok(());
        }

        let deadline = Instant::now() + WINDOWS_PROCESS_OPERATION_TIMEOUT;
        let permit = timeout_at(deadline, Arc::clone(&inner.termination_gate).acquire_owned())
            .await
            .map_err(|_| termination_timeout())?
            .map_err(io::Error::other)?;
        if inner.terminated.load(Ordering::Acquire) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(termination_timeout());
        }

        // Caller cancellation or deadline does not release termination custody.
        let inner = Arc::clone(inner);
        let termination = tokio::spawn(async move {
            let _permit = permit;
            match inner.process.terminate().await {
                Ok(()) => {
                    inner.terminated.store(true, Ordering::Release);
                    Ok(())
                }
                Err(error) => {
                    // The original waiter may no longer be observing this task.
                    warn!(program_name = %inner.program_name, %error,
                        "MCP stdio process termination was not confirmed");
                    Err(io::Error::other(error))
                }
            }
        });

        timeout_at(deadline, termination)
            .await
            .map_err(|_| termination_timeout())?
            .map_err(io::Error::other)?
    }
}

fn termination_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "MCP stdio process termination was not confirmed before the deadline",
    )
}

impl Drop for StdioServerProcessHandleInner {
    fn drop(&mut self) {
        if self.terminated.load(Ordering::Acquire) {
            return;
        }

        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            warn!(program_name = %self.program_name, "Could not schedule MCP stdio process termination on drop");
            return;
        };
        let process = Arc::clone(&self.process);
        let program_name = Arc::clone(&self.program_name);
        drop(runtime.spawn(async move {
            if let Err(error) = process.terminate().await {
                warn!(%program_name, %error, "MCP stdio process termination on drop was not confirmed");
            }
        }));
    }
}
