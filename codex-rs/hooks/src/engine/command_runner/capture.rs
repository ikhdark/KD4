//! Bounded hook stream capture and decoding of protocol vs. diagnostic output.

use std::collections::VecDeque;
use std::process::ExitStatus;
use std::time::Instant;

use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;

use super::CommandOutputFailure;
use super::CommandRunCompletion;
use super::CommandRunError;
use super::CommandRunResult;
use super::finish_command_run;

const HOOK_STREAM_CAPTURE_MAX_BYTES: usize = 1024 * 1024;
const HOOK_STREAM_READ_BUFFER_BYTES: usize = 16 * 1024;

#[derive(Default)]
pub(super) struct CapturedOutput {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total_bytes: u64,
    eof: bool,
}

impl CapturedOutput {
    fn push(&mut self, bytes: &[u8]) {
        self.total_bytes = self
            .total_bytes
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));

        let head_limit = HOOK_STREAM_CAPTURE_MAX_BYTES / 2;
        let head_bytes = bytes.len().min(head_limit.saturating_sub(self.head.len()));
        self.head.extend_from_slice(&bytes[..head_bytes]);

        let tail_bytes = &bytes[head_bytes..];
        let tail_limit = HOOK_STREAM_CAPTURE_MAX_BYTES.saturating_sub(head_limit);
        if tail_bytes.len() >= tail_limit {
            self.tail.clear();
            self.tail
                .extend(&tail_bytes[tail_bytes.len().saturating_sub(tail_limit)..]);
            return;
        }

        let overflow = self
            .tail
            .len()
            .saturating_add(tail_bytes.len())
            .saturating_sub(tail_limit);
        self.tail.drain(..overflow);
        self.tail.extend(tail_bytes);
    }

    fn was_truncated(&self) -> bool {
        self.total_bytes > u64::try_from(HOOK_STREAM_CAPTURE_MAX_BYTES).unwrap_or(u64::MAX)
    }

    fn is_complete(&self) -> bool {
        self.eof && !self.was_truncated()
    }

    fn into_protocol(self) -> Result<String, std::string::FromUtf8Error> {
        let mut bytes = self.head;
        bytes.extend(self.tail);
        String::from_utf8(bytes)
    }

    pub(super) fn into_diagnostic(self) -> String {
        let retained_bytes = self.head.len().saturating_add(self.tail.len());
        let was_truncated = self.was_truncated();
        let omitted_bytes = self
            .total_bytes
            .saturating_sub(u64::try_from(retained_bytes).unwrap_or(u64::MAX));
        let mut bytes = self.head;
        if was_truncated {
            let quantity = if self.eof { "" } else { "at least " };
            bytes.extend_from_slice(
                format!("\n... {quantity}{omitted_bytes} bytes truncated from hook output ...\n")
                    .as_bytes(),
            );
        }
        bytes.extend(self.tail);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

pub(super) async fn capture_output(
    mut output: impl AsyncRead + Unpin,
    captured: &mut CapturedOutput,
) -> Result<(), CommandRunError> {
    let mut buffer = [0_u8; HOOK_STREAM_READ_BUFFER_BYTES];
    loop {
        // Read at most one byte beyond the retained limit, to distinguish
        // an exact-cap stream followed by EOF from an overflow.
        let consumed = usize::try_from(captured.total_bytes).unwrap_or(usize::MAX);
        let read_size = buffer
            .len()
            .min(HOOK_STREAM_CAPTURE_MAX_BYTES.saturating_sub(consumed) + 1);
        let bytes_read = output
            .read(&mut buffer[..read_size])
            .await
            .map_err(CommandRunError::Wait)?;
        if bytes_read == 0 {
            captured.eof = true;
            return Ok(());
        }
        captured.push(&buffer[..bytes_read]);
        if captured.was_truncated() {
            return Err(CommandRunError::OutputLimit);
        }
    }
}

pub(super) fn finish_captured_command(
    started_at: i64,
    started: Instant,
    status: Option<ExitStatus>,
    stdout_capture: CapturedOutput,
    stderr_capture: CapturedOutput,
    overflow: bool,
) -> CommandRunResult {
    let exit_code = status.and_then(|status| status.code());
    let mut output_failure = None;
    let stdout = if exit_code == Some(0) {
        if !stdout_capture.is_complete() {
            output_failure = Some(CommandOutputFailure::OutputLimit);
            String::new()
        } else {
            match stdout_capture.into_protocol() {
                Ok(stdout) => stdout,
                Err(_) => {
                    output_failure = Some(CommandOutputFailure::InvalidStdoutUtf8);
                    String::new()
                }
            }
        }
    } else {
        stdout_capture.into_diagnostic()
    };
    let stderr = if exit_code == Some(2) {
        if !stderr_capture.is_complete() {
            output_failure = Some(CommandOutputFailure::UnavailableBlockingInstruction);
            String::new()
        } else {
            match stderr_capture.into_protocol() {
                Ok(stderr) => stderr,
                Err(_) => {
                    output_failure = Some(CommandOutputFailure::UnavailableBlockingInstruction);
                    String::new()
                }
            }
        }
    } else {
        stderr_capture.into_diagnostic()
    };
    if overflow && exit_code.is_none() {
        output_failure = Some(CommandOutputFailure::OutputLimit);
    }
    finish_command_run(
        started_at,
        started,
        CommandRunCompletion {
            exit_code,
            stdout,
            stderr,
            error: output_failure.map(|failure| failure.message().to_string()),
            output_failure,
            outcome: match output_failure {
                Some(CommandOutputFailure::OutputLimit) => "output_limit",
                Some(CommandOutputFailure::InvalidStdoutUtf8) => "invalid_output_encoding",
                Some(CommandOutputFailure::UnavailableBlockingInstruction) => {
                    "unavailable_blocking_instruction"
                }
                None if overflow => "completed_with_output_limit",
                None => "completed",
            },
        },
    )
}
