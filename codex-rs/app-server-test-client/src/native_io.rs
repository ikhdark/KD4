//! Native writes that a caller can abandon at a deadline.

mod command_output;
mod line_reader;

use std::io::Write;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;
use anyhow::Context;
use anyhow::Result;
pub(super) use command_output::CommandOutput;
pub(super) use line_reader::StdioLineReader;

const WRITE_DEADLINE_EXPIRED: &str = "write deadline expired before IO";
const WRITE_FAILED: &str = "write or flush failed";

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
        anyhow::ensure!(Instant::now() < deadline, "{WRITE_DEADLINE_EXPIRED}");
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
                WRITE_DEADLINE_EXPIRED,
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
        .context(WRITE_FAILED)
}
