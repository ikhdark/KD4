use tokio::sync::mpsc;

pub(crate) const OUTPUT_CHUNK_SIZE_HINT: usize = 64 * 1024;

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
