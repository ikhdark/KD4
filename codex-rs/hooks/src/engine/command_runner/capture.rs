//! Bounded hook stream capture and decoding of protocol vs. diagnostic output.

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
    /// One byte more than the limit if the stream was longer. Capture stops there.
    bytes: Vec<u8>,
    eof: bool,
}

impl CapturedOutput {
    fn was_truncated(&self) -> bool {
        self.bytes.len() > HOOK_STREAM_CAPTURE_MAX_BYTES
    }

    fn is_complete(&self) -> bool {
        self.eof && !self.was_truncated()
    }

    fn into_protocol(self) -> Result<String, std::string::FromUtf8Error> {
        String::from_utf8(self.bytes)
    }

    pub(super) fn into_diagnostic(mut self) -> String {
        if self.was_truncated() {
            self.bytes.truncate(HOOK_STREAM_CAPTURE_MAX_BYTES);
            self.bytes.extend_from_slice(b"\n... at least 1 byte truncated from hook output ...\n");
        }
        String::from_utf8_lossy(&self.bytes).into_owned()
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
        let read_size = buffer
            .len()
            .min(HOOK_STREAM_CAPTURE_MAX_BYTES.saturating_sub(captured.bytes.len()) + 1);
        let bytes_read = output
            .read(&mut buffer[..read_size])
            .await
            .map_err(CommandRunError::Wait)?;
        if bytes_read == 0 {
            captured.eof = true;
            return Ok(());
        }
        captured.bytes.extend_from_slice(&buffer[..bytes_read]);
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
