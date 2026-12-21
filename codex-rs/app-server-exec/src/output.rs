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

pub(crate) struct OutputByteCap {
    limit: Option<usize>,
    retained: usize,
    truncated: bool,
}

impl OutputByteCap {
    pub(crate) fn new(limit: Option<usize>) -> Self {
        Self {
            limit,
            retained: 0,
            truncated: false,
        }
    }

    pub(crate) fn accept<'a>(&mut self, chunk: &'a [u8]) -> (&'a [u8], bool) {
        let Some(limit) = self.limit else {
            self.retained = self.retained.saturating_add(chunk.len());
            return (chunk, false);
        };
        let retained_len = limit.saturating_sub(self.retained).min(chunk.len());
        self.retained = self.retained.saturating_add(retained_len);
        let observed_excess = retained_len < chunk.len();
        let newly_truncated = observed_excess && !self.truncated;
        self.truncated |= observed_excess;
        (&chunk[..retained_len], newly_truncated)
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
