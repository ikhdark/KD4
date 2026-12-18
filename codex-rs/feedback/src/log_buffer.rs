//! Bounded log capture for feedback snapshots. The dropped-byte marker lives outside the ring.

use std::collections::VecDeque;
use std::io;
use std::io::Write;
use std::sync::Arc;

use tracing_subscriber::fmt::writer::MakeWriter;

use crate::FeedbackInner;

#[derive(Clone)]
pub struct FeedbackMakeWriter {
    pub(super) inner: Arc<FeedbackInner>,
}

impl<'a> MakeWriter<'a> for FeedbackMakeWriter {
    type Writer = FeedbackWriter;

    fn make_writer(&'a self) -> Self::Writer {
        FeedbackWriter {
            inner: self.inner.clone(),
        }
    }
}

pub struct FeedbackWriter {
    inner: Arc<FeedbackInner>,
}

impl Write for FeedbackWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.inner.ring.lock().map_err(|_| io::ErrorKind::Other)?;
        guard.push_bytes(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) struct RingBuffer {
    max: usize,
    buf: VecDeque<u8>,
    dropped_bytes: usize,
}

impl RingBuffer {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            max: capacity,
            buf: VecDeque::with_capacity(capacity),
            dropped_bytes: 0,
        }
    }

    fn len(&self) -> usize {
        self.buf.len()
    }

    fn push_bytes(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }

        let dropped = data.len().saturating_sub(self.max - self.len());
        self.dropped_bytes = self.dropped_bytes.saturating_add(dropped);

        // If the incoming chunk is larger than capacity, keep only the trailing bytes.
        if data.len() >= self.max {
            self.buf.clear();
            let start = data.len() - self.max;
            self.buf.extend(data[start..].iter().copied());
            return;
        }

        // Evict from the front if we would exceed capacity.
        let needed = self.len() + data.len();
        if needed > self.max {
            let to_drop = needed - self.max;
            self.buf.drain(..to_drop);
        }

        self.buf.extend(data.iter().copied());
    }

    pub(super) fn copy_snapshot_to(&self, bytes: &mut Vec<u8>) {
        if self.dropped_bytes != 0 {
            // The marker is outside the ring so it cannot evict useful bytes.
            let _ = writeln!(
                bytes,
                "[codex-feedback: log truncated; {} earlier bytes discarded]",
                self.dropped_bytes
            );
        }
        let (head, tail) = self.buf.as_slices();
        bytes.extend_from_slice(head);
        bytes.extend_from_slice(tail);
    }
}
