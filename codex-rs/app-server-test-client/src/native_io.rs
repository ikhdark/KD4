use super::PROMPT_POLL_INTERVAL;
use std::collections::VecDeque;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::process::ChildStdout;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;
use anyhow::Context;
use anyhow::Result;

// Keep native writes outside the protocol/command caller. An in-flight OS
// write may not be interruptible (e.g. a descendant retains the pipe), so do
// not join its owner on deadline expiry and never retry an uncertain write.
pub(super) struct WriteWorker {
    jobs: mpsc::SyncSender<WriteJob>,
}

type WriteReceipt = mpsc::Receiver<std::io::Result<()>>;

struct WriteJob {
    bytes: Vec<u8>,
    deadline: Instant,
    completed: mpsc::Sender<std::io::Result<()>>,
}

impl WriteWorker {
    pub(super) fn new(mut writer: impl Write + Send + 'static, capacity: usize) -> Self {
        let (jobs, incoming) = mpsc::sync_channel::<WriteJob>(capacity);
        thread::spawn(move || {
            for WriteJob {
                bytes,
                deadline,
                completed,
            } in incoming
            {
                let result = write_before_deadline(&mut writer, &bytes, deadline);
                let failed = result.is_err();
                if completed.send(result).is_err() || failed {
                    break;
                }
            }
        });
        Self { jobs }
    }

    fn submit(&self, bytes: Vec<u8>, deadline: Instant) -> Result<WriteReceipt> {
        anyhow::ensure!(Instant::now() < deadline, "write deadline expired before IO");
        let (completed, receipt) = mpsc::channel();
        self.jobs
            .try_send(WriteJob { bytes, deadline, completed })
            .map_err(|_| anyhow::anyhow!("write worker unavailable"))?;
        Ok(receipt)
    }

    pub(super) fn write(&self, bytes: Vec<u8>, deadline: Instant) -> Result<()> {
        wait_for_write(self.submit(bytes, deadline)?, deadline)
    }
}

fn write_before_deadline(
    writer: &mut impl Write,
    mut bytes: &[u8],
    deadline: Instant,
) -> std::io::Result<()> {
    let check = || {
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "write deadline expired before IO",
            ));
        }
        Ok(())
    };
    while !bytes.is_empty() {
        check()?;
        match writer.write(bytes) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    check()?;
    writer.flush()
}

fn wait_for_write(receipt: WriteReceipt, deadline: Instant) -> Result<()> {
    receipt
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .context("write deadline expired or writer stopped")?
        .context("write or flush failed")
}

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
                    result.context("write or flush failed")?;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(error) => return Err(error).context("command display worker stopped"),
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
                None => receipt.recv().context("command display worker stopped")?
                    .context("write or flush failed")?,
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
pub(super) struct CommandOutput {
    buffered: std::rc::Rc<BufferedOutput>,
    deadline: Option<Instant>,
}

impl CommandOutput {
    pub(super) fn new(deadline: Option<Instant>) -> Self {
        Self { deadline, ..Self::default() }
    }

    pub(super) fn with_deadline(&self, deadline: Option<Instant>) -> Self {
        Self { buffered: self.buffered.clone(), deadline }
    }

    pub(super) fn write(&self, args: std::fmt::Arguments<'_>) -> Result<()> {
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

    pub(super) fn line(&self, args: std::fmt::Arguments<'_>) -> Result<()> {
        self.write(format_args!("{args}\n"))
    }

    pub(super) fn lines(&self, prefix: &str, payload: &str) -> Result<()> {
        for line in payload.lines() {
            self.write(format_args!("{prefix}{line}\n"))?;
        }
        Ok(())
    }

    pub(super) fn finish(&self) -> Result<()> {
        self.buffered.guard(|| self.buffered.finish(self.deadline))
            .context("finish command display to stdout")
    }
}

pub(super) struct StdioLineReader {
    lines: mpsc::Receiver<std::io::Result<String>>,
}

impl From<BufReader<ChildStdout>> for StdioLineReader {
    fn from(mut stdout: BufReader<ChildStdout>) -> Self {
        let (sender, lines) = mpsc::sync_channel(1);
        // A descendant can retain the pipe after the direct child is killed.
        // Keep native reads detached, but bound read-ahead and caller waiting.
        thread::spawn(move || {
            loop {
                let mut line = String::new();
                let result = std::io::Read::take(&mut stdout, 32 * 1024 * 1024 + 1)
                    .read_line(&mut line)
                    .and_then(|bytes| {
                        if bytes == 0 {
                            Err(std::io::Error::new(
                                std::io::ErrorKind::UnexpectedEof,
                                "codex app-server closed stdout",
                            ))
                        } else if line.len() > 32 * 1024 * 1024 {
                            Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "codex app-server stdout line exceeds 32 MiB",
                            ))
                        } else {
                            Ok(line)
                        }
                    });
                let failed = result.is_err();
                if sender.send(result).is_err() || failed {
                    break;
                }
            }
        });
        Self { lines }
    }
}

impl StdioLineReader {
    pub(super) fn read(&self, deadline: Option<Instant>, poll: bool) -> Result<Option<String>> {
        if poll {
            return match self.lines.recv_timeout(PROMPT_POLL_INTERVAL) {
                Ok(result) => result.map(Some).context("failed to read from codex app-server"),
                Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
                Err(error) => Err(error).context("stdio reader stopped"),
            };
        }
        let result = match deadline {
            Some(deadline) => self
                .lines
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .context("stdio read operation deadline expired or reader stopped")?,
            None => self.lines.recv().context("stdio reader stopped")?,
        };
        result.map(Some).context("failed to read from codex app-server")
    }
}
