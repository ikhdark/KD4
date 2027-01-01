//! rmcp transport adapter for one MCP stdio server process.
//!
//! This module owns the byte translation after `stdio_server_launcher` has
//! started the process. It does not implement MCP lifecycle behavior. MCP
//! protocol ownership stays in `RmcpClient` and rmcp:
//!
//! 1. rmcp serializes a JSON-RPC message and calls [`Transport::send`].
//! 2. This transport appends the stdio newline delimiter and queues those bytes
//!    for the child process stdin, waiting while the queue is full.
//! 3. The child writes newline-delimited JSON-RPC messages to stdout.
//! 4. This transport takes stdout chunks from a bounded queue. A full queue
//!    makes the child wait on its pipe; no output is dropped.
//! 5. It buffers stdout until it has one full line, deserializes that line, and
//!    returns the rmcp message from [`Transport::receive`].
//!
//! Stderr is deliberately not part of the MCP byte stream. The private
//! `stderr` module drains it independently and handles its logging.

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use bytes::BytesMut;
use codex_utils_pty::MAX_STDIN_CHUNK_BYTES;
use codex_utils_pty::SpawnedProcess;
use rmcp::service::RoleClient;
use rmcp::service::RxJsonRpcMessage;
use rmcp::service::TxJsonRpcMessage;
use rmcp::transport::Transport;
use serde_json::from_slice;
use serde_json::to_vec;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::info;
use tracing::warn;

use crate::stdio_process_error::StdioProcessError;

mod line_buffer;
mod process_handle;
mod stderr;

use line_buffer::LineBuffer;
pub(super) use process_handle::StdioServerProcessHandle;
use process_handle::RootExit;
pub(super) use stderr::StderrTail;

// The path this transport has always logged under, so existing log filters
// keep matching. Child modules use it too.
const LOG_TARGET: &str = "codex_rmcp_client::executor_process_transport";

/// Longest stdout JSON-RPC message accepted before the transport closes.
///
/// Tool results routinely carry multi-megabyte base64 payloads such as
/// screenshots. Bound an unterminated stream without applying the diagnostic
/// line limit to protocol data.
const MCP_STDOUT_MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReceiveState {
    Open,
    CleanEof,
    Interrupted,
}

struct FrameWriter {
    turn: rmcp::transport::sink_stream::SendOrder,
    at_boundary: AtomicBool,
}

/// A client-side rmcp transport backed by a local pipe process.
pub(super) struct StdioProcessTransport {
    process: StdioServerProcessHandle,
    stdin_writer: Arc<FrameWriter>,

    /// Child stdout in order. It ends when the reader stops, which proves a
    /// complete stream only together with the reader's EOF receipt.
    stdout_rx: mpsc::Receiver<Vec<u8>>,

    /// Human-readable program name used only in diagnostics.
    program_name: Arc<str>,

    /// Buffered child stdout bytes that have not yet formed a complete
    /// newline-delimited JSON-RPC message.
    stdout: LineBuffer,

    /// Drains and logs stderr until it ends, whether or not rmcp is receiving.
    stderr: JoinHandle<()>,
    stderr_tail: StderrTail,

    /// Only an observed exit after complete streams is a clean end.
    receive_state: ReceiveState,
}

impl StdioProcessTransport {
    pub(super) fn new(spawned: SpawnedProcess, program_name: String) -> Self {
        let SpawnedProcess { session, stdout_rx, stderr_rx, exit_rx } = spawned;
        let program_name: Arc<str> = program_name.into();
        let stderr_tail = StderrTail::default();
        let stderr = tokio::spawn(stderr::drain(
            Arc::clone(&program_name),
            stderr_rx,
            session.output_capture(),
            stderr_tail.clone(),
        ));
        Self {
            process: StdioServerProcessHandle::new(Arc::clone(&program_name), session, exit_rx),
            stdin_writer: Arc::new(FrameWriter {
                turn: Default::default(),
                at_boundary: AtomicBool::new(true),
            }),
            stdout_rx,
            program_name,
            stdout: LineBuffer::default(),
            stderr,
            stderr_tail,
            receive_state: ReceiveState::Open,
        }
    }

    pub(super) fn process_handle(&self) -> StdioServerProcessHandle {
        self.process.clone()
    }

    pub(super) fn stderr_tail(&self) -> StderrTail {
        self.stderr_tail.clone()
    }
}

impl Transport<RoleClient> for StdioProcessTransport {
    type Error = io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = std::result::Result<(), Self::Error>> + Send + 'static {
        let stdin = self.process.stdin();
        let writer = Arc::clone(&self.stdin_writer);
        // Preserve send order even if a later frame is polled first.
        let turn = writer.turn.enqueue();
        async move {
            let mut bytes = to_vec(&item).map_err(io::Error::other)?;
            bytes.push(b'\n');

            // The stdin queue admits bounded chunks, not JSON-RPC messages.
            // Serialize whole frames and never send another after a cancelled
            // partial write.
            turn.wait().await;
            if !writer.at_boundary.swap(false, Ordering::AcqRel) {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "MCP stdin is not at a confirmed frame boundary",
                ));
            }
            for chunk in bytes.chunks(MAX_STDIN_CHUNK_BYTES) {
                stdin
                    .send_slice(chunk)
                    .await
                    .map_err(|_| io::Error::other(StdioProcessError::StdinClosed))?;
            }
            writer.at_boundary.store(true, Ordering::Release);
            Ok(())
        }
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleClient>>> + Send {
        self.receive_message()
    }

    async fn close(&mut self) -> std::result::Result<(), Self::Error> {
        self.process.terminate().await
    }
}

impl StdioProcessTransport {
    /// Dropping an unfinished receive loses nothing: a chunk is buffered as soon
    /// as it leaves the queue, and every other wait can be repeated.
    async fn receive_message(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        loop {
            // rmcp stdio framing is line-oriented JSON. We first drain any
            // complete line already buffered from an earlier chunk.
            if let Some(message) = self.take_stdout_message() {
                return Some(message);
            }
            if self.receive_state != ReceiveState::Open {
                // Complete lines have been drained. Never decode an
                // unterminated suffix after an interrupted stream.
                self.stdout.clear();
                return None;
            }

            tokio::select! {
                biased;
                chunk = self.stdout_rx.recv() => match chunk {
                    Some(bytes) => self.push_stdout(&bytes),
                    None => self.receive_state = self.stdout_ended().await,
                },
                _ = self.process.root_exit_lost() => {
                    self.receive_state = ReceiveState::Interrupted;
                }
            }
        }
    }

    /// Stdout produced its last chunk. The server is gone cleanly only once
    /// both streams have ended and the exit of its root was observed.
    async fn stdout_ended(&mut self) -> ReceiveState {
        if !self.process.stdout_complete() {
            // A JSON-RPC byte stream cannot safely resume through a missing
            // frame. Report transport loss, not process death.
            warn!(target: LOG_TARGET, "MCP output ended before it was complete ({})", self.program_name);
            return ReceiveState::Interrupted;
        }
        if self.process.root_exit().await == RootExit::Lost {
            return ReceiveState::Interrupted;
        }
        if !self.stderr.is_finished() {
            let _ = (&mut self.stderr).await;
        }
        self.process.release_completed_root();
        ReceiveState::CleanEof
    }

    fn push_stdout(&mut self, bytes: &[u8]) {
        if self
            .stdout
            .extend_from_slice(bytes, MCP_STDOUT_MAX_MESSAGE_BYTES)
            .is_err()
        {
            warn!(
                target: LOG_TARGET,
                "MCP server stdout message exceeded the {MCP_STDOUT_MAX_MESSAGE_BYTES}-byte limit ({}); closing transport",
                self.program_name
            );
            self.receive_state = ReceiveState::Interrupted;
        }
    }
    fn take_stdout_message(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        // A normal MCP stdio server emits one JSON-RPC message per newline.
        // At a clean EOF, preserve acceptance of a final unterminated message.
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
            if is_plain_text(&line) {
                info!(target: LOG_TARGET, "MCP server stdout text ({}): {}", self.program_name, String::from_utf8_lossy(&line));
                continue;
            }
            match from_slice::<RxJsonRpcMessage<RoleClient>>(&line) {
                Ok(message) => return Some(message),
                Err(error) => {
                    // An unparseable frame cannot be correlated to a pending
                    // request. End the receive stream instead of inventing a
                    // response or retrying an operation that might have run.
                    warn!(
                        target: LOG_TARGET,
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

/// A banner or a log line (also `[info] ...`) that a server printed between its messages.
/// It cannot be a reply. A message behind such a text on the same line can be one, and a
/// broken object can be a cut one: neither is skipped.
fn is_plain_text(line: &[u8]) -> bool {
    line.trim_ascii_start().first() != Some(&b'{')
        && memchr::memmem::find(line, b"\"jsonrpc\"").is_none()
}
