//! Owns draining, bounded framing and logging of server stderr, separate from the JSON-RPC stream.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use codex_utils_pty::OutputCapture;
use memchr::memchr;
use tokio::sync::mpsc;
use tracing::info;
use tracing::warn;

/// Longest stderr diagnostic line retained for logging; longer lines are dropped.
const MCP_STDERR_MAX_LINE_BYTES: usize = 1024 * 1024;
const MCP_STDERR_LOG_QUEUE_CAPACITY: usize = 16;

enum StderrDiagnostic {
    Line(Vec<u8>),
    Oversized,
}

/// Read stderr to its end. This never waits for stdout or for logging, so a
/// server that writes much stderr cannot block itself.
pub(super) async fn drain(
    program_name: Arc<str>,
    mut stderr_rx: mpsc::Receiver<Vec<u8>>,
    capture: OutputCapture,
) {
    let mut diagnostics = StderrDiagnostics::new(Arc::clone(&program_name));
    while let Some(bytes) = stderr_rx.recv().await {
        diagnostics.push(&bytes);
    }
    if capture.stderr_complete() {
        diagnostics.finish();
    } else {
        warn!(target: super::LOG_TARGET, "MCP stderr capture failed ({program_name})");
    }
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
                            target: super::LOG_TARGET,
                            "MCP server stderr ({program_name}): {}",
                            String::from_utf8_lossy(&line)
                        ),
                        StderrDiagnostic::Oversized => warn!(
                            target: super::LOG_TARGET,
                            "MCP server stderr line exceeded the {MCP_STDERR_MAX_LINE_BYTES}-byte limit ({program_name}); discarding diagnostic"
                        ),
                    }
                }
                if dropped_count != 0 {
                    warn!(
                        target: super::LOG_TARGET,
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
