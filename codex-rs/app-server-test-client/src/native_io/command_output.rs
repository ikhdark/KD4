//! Owns command output on stdout.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::mpsc;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;

use super::WRITE_FAILED;
use super::WriteReceipt;
use super::WriteWorker;
use super::wait_for_write;

const DISPLAY_WORKER_STOPPED: &str = "command display worker stopped";

const DISPLAY_CHUNK_BYTES: usize = 16 * 1024;

const DISPLAY_QUEUE_CHUNKS: usize = 8;

#[derive(Default)]
struct BufferedOutput {
    writer: std::cell::OnceCell<WriteWorker>,
    pending: std::cell::RefCell<VecDeque<WriteReceipt>>,
    failed: std::cell::Cell<bool>,
}

impl BufferedOutput {
    fn enqueue(&self, text: String, deadline: Instant) -> Result<()> {
        let mut pending = self.pending.borrow_mut();
        while let Some(receipt) = pending.front() {
            match receipt.try_recv() {
                Ok(result) => {
                    pending.pop_front();
                    result.context(WRITE_FAILED)?;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(error) => return Err(error).context(DISPLAY_WORKER_STOPPED),
            }
        }
        if pending.len() == DISPLAY_QUEUE_CHUNKS {
            let Some(receipt) = pending.pop_front() else {
                unreachable!("the display queue is full");
            };
            wait_for_write(receipt, deadline)?;
        }
        let writer = self.writer.get_or_init(|| WriteWorker::new(std::io::stdout(), DISPLAY_QUEUE_CHUNKS));
        pending.push_back(writer.submit(text.into_bytes(), deadline)?);
        Ok(())
    }

    fn finish(&self, deadline: Option<Instant>) -> Result<()> {
        for receipt in self.pending.borrow_mut().drain(..) {
            match deadline {
                Some(deadline) => wait_for_write(receipt, deadline)?,
                None => receipt.recv().context(DISPLAY_WORKER_STOPPED)?
                    .context(WRITE_FAILED)?,
            }
        }
        Ok(())
    }

    fn guard(&self, operation: impl FnOnce() -> Result<()>) -> Result<()> {
        anyhow::ensure!(!self.failed.get(), "command display failed; not retrying stdout");
        let result = operation();
        if result.is_err() {
            // An uncertain native write must not be followed by a new writer
            // or a synchronous fallback on the same stream.
            self.failed.set(true);
        }
        result
    }
}

struct DisplayChunk<'a> {
    output: &'a BufferedOutput,
    deadline: Instant,
    text: String,
    error: Option<anyhow::Error>,
}

impl DisplayChunk<'_> {
    fn enqueue(&mut self) -> Result<()> {
        if !self.text.is_empty() {
            self.output.enqueue(std::mem::take(&mut self.text), self.deadline)?;
        }
        Ok(())
    }
}

impl std::fmt::Write for DisplayChunk<'_> {
    fn write_str(&mut self, mut text: &str) -> std::fmt::Result {
        while !text.is_empty() {
            let room = DISPLAY_CHUNK_BYTES - self.text.len();
            let end = text.floor_char_boundary(room);
            if end == 0 {
                if let Err(error) = self.enqueue() {
                    self.error = Some(error);
                    return Err(std::fmt::Error);
                }
            } else {
                self.text.push_str(&text[..end]);
                text = &text[end..];
            }
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub(crate) struct CommandOutput {
    buffered: std::rc::Rc<BufferedOutput>,
    deadline: Option<Instant>,
}

impl CommandOutput {
    pub(crate) fn new(deadline: Option<Instant>) -> Self {
        Self { deadline, ..Self::default() }
    }

    pub(crate) fn with_deadline(&self, deadline: Option<Instant>) -> Self {
        Self { buffered: self.buffered.clone(), deadline }
    }

    pub(crate) fn write(&self, args: std::fmt::Arguments<'_>) -> Result<()> {
        self.buffered.guard(|| {
            if let Some(deadline) = self.deadline {
                // Render without waiting for each native write. Once bounded
                // staging is full, backpressure lasts at most until the deadline.
                let mut chunk = DisplayChunk {
                    output: &self.buffered,
                    deadline,
                    text: String::new(),
                    error: None,
                };
                std::fmt::Write::write_fmt(&mut chunk, args)
                    .map_err(|error| chunk.error.take().unwrap_or_else(|| error.into()))?;
                return chunk.enqueue().context("write command display to stdout");
            }
            let mut stdout = std::io::stdout().lock();
            stdout.write_fmt(args)?;
            stdout.flush()?;
            Ok(())
        })
    }

    pub(crate) fn line(&self, args: std::fmt::Arguments<'_>) -> Result<()> {
        self.write(format_args!("{args}\n"))
    }

    pub(crate) fn lines(&self, prefix: &str, payload: &str) -> Result<()> {
        for line in payload.lines() {
            self.write(format_args!("{prefix}{line}\n"))?;
        }
        Ok(())
    }

    pub(crate) fn finish(&self) -> Result<()> {
        self.buffered.guard(|| self.buffered.finish(self.deadline))
            .context("finish command display to stdout")
    }
}
