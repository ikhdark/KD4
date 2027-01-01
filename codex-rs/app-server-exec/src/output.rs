use std::time::Duration;

use codex_core::exec::IO_DRAIN_TIMEOUT_MS;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::task::JoinError;
use tokio::task::JoinHandle;

pub(crate) const OUTPUT_CHUNK_SIZE_HINT: usize = 64 * 1024;

/// Stop stdin before starting the shared post-exit grace period. Both readers
/// drain their admitted bytes; each RPC decides how to report capture failures.
pub(crate) async fn drain_stdio<T>(
    stdin_writer: JoinHandle<()>,
    timeout_tx: watch::Sender<bool>,
    stdout: JoinHandle<T>,
    stderr: JoinHandle<T>,
) -> (Result<T, JoinError>, Result<T, JoinError>) {
    stdin_writer.abort();
    let _ = stdin_writer.await;
    let timeout = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(IO_DRAIN_TIMEOUT_MS)).await;
        let _ = timeout_tx.send(true);
    });
    let stdout = stdout.await;
    let stderr = stderr.await;
    timeout.abort();
    (stdout, stderr)
}

/// The prefix advances only after admission to the endpoint's delivery lane.
/// A cap notification may be pending even when the byte suffix is empty.
#[derive(Default)]
pub(crate) struct OutputSpool {
    bytes: Vec<u8>,
    delivered: usize,
    cap_signal: bool,
}

impl OutputSpool {
    pub(crate) fn pending(&self) -> bool {
        self.delivered < self.bytes.len() || self.cap_signal
    }

    pub(crate) fn append(&mut self, bytes: &[u8], cap_reached: bool) {
        self.bytes.extend_from_slice(bytes);
        self.cap_signal |= cap_reached;
    }

    pub(crate) fn next(&self) -> (&[u8], bool) {
        let end = self.delivered.saturating_add(OUTPUT_CHUNK_SIZE_HINT).min(self.bytes.len());
        (&self.bytes[self.delivered..end], self.cap_signal && end == self.bytes.len())
    }

    /// Returns how many bytes that were.
    pub(crate) fn admitted(&mut self) -> usize {
        let sent = self.next().0.len();
        self.delivered += sent;
        if self.delivered == self.bytes.len() {
            self.bytes.clear();
            self.delivered = 0;
            self.cap_signal = false;
        } else if self.delivered >= self.bytes.len() - self.delivered {
            // Bound consumed-prefix retention by the pending suffix.
            self.bytes.drain(..self.delivered);
            self.delivered = 0;
        }
        sent
    }

    pub(crate) fn into_suffix(mut self) -> Vec<u8> {
        if self.delivered > 0 {
            self.bytes.drain(..self.delivered);
        }
        self.bytes
    }
}

#[derive(Default)]
pub(crate) struct Capture {
    pub(crate) reached_eof: bool,
    pub(crate) cap_reached: bool,
    pub(crate) drain_timed_out: bool,
}

impl Capture {
    pub(crate) fn state(&self, native_complete: bool) -> codex_app_server_protocol_types::ProcessOutputCaptureState {
        codex_app_server_protocol_types::ProcessOutputCaptureState {
            reached_eof: self.reached_eof && native_complete,
            cap_reached: self.cap_reached,
            drain_timed_out: self.drain_timed_out,
        }
    }
}

/// How much output of one stream a process may leave here.
#[derive(Clone, Copy, Debug)]
pub(crate) enum OutputLimit {
    Unlimited,
    /// The client asked for no more than this.
    Total(usize),
    /// The default. Streamed bytes that the client was sent are not held any more.
    Undelivered(usize),
}

pub(crate) struct OutputByteCap {
    limit: OutputLimit,
    retained: usize,
    truncated: bool,
}

impl OutputByteCap {
    pub(crate) fn new(limit: OutputLimit) -> Self {
        Self {
            limit,
            retained: 0,
            truncated: false,
        }
    }

    pub(crate) fn accept<'a>(&mut self, chunk: &'a [u8]) -> (&'a [u8], bool) {
        let (OutputLimit::Total(limit) | OutputLimit::Undelivered(limit)) = self.limit else {
            return (chunk, false);
        };
        let retained_len = limit.saturating_sub(self.retained).min(chunk.len());
        self.retained = self.retained.saturating_add(retained_len);
        let observed_excess = retained_len < chunk.len();
        let newly_truncated = observed_excess && !self.truncated;
        self.truncated |= observed_excess;
        (&chunk[..retained_len], newly_truncated)
    }

    /// The client was sent these bytes.
    pub(crate) fn delivered(&mut self, bytes: usize) {
        if matches!(self.limit, OutputLimit::Undelivered(_)) {
            self.retained = self.retained.saturating_sub(bytes);
        }
    }

    pub(crate) fn truncated(&self) -> bool {
        self.truncated
    }
}

pub(crate) fn coalesce_output_batch(
    mut chunk: Vec<u8>,
    output_rx: &mut mpsc::Receiver<Vec<u8>>,
    discard: bool,
) -> Vec<u8> {
    let mut batch_bytes = chunk.len();
    while batch_bytes < OUTPUT_CHUNK_SIZE_HINT && let Ok(next_chunk) = output_rx.try_recv() {
        batch_bytes = batch_bytes.saturating_add(next_chunk.len());
        if !discard {
            chunk.extend_from_slice(&next_chunk);
        }
    }
    chunk
}
