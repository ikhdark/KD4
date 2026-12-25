//! Owns bounded line reads from the app-server child.

use std::io::BufRead;
use std::io::BufReader;
use std::process::ChildStdout;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;

use super::super::PROMPT_POLL_INTERVAL;

const APP_SERVER_READ_FAILED: &str = "failed to read from codex app-server";

pub(crate) struct StdioLineReader {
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
    pub(crate) fn read(&self, deadline: Option<Instant>, poll: bool) -> Result<Option<String>> {
        if poll {
            return match self.lines.recv_timeout(PROMPT_POLL_INTERVAL) {
                Ok(result) => result.map(Some).context(APP_SERVER_READ_FAILED),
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
        result.map(Some).context(APP_SERVER_READ_FAILED)
    }
}
