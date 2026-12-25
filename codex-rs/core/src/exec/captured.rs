//! Owns running one non-interactive command to its end: launch, deadline, cancellation, live
//! deltas and the bounded copy of its output.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::exec_output::StreamOutput;
use codex_protocol::protocol::ExecOutputStream;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_pty::NativeLaunch;
use codex_utils_pty::ProcessHandle;
use codex_utils_pty::SpawnedProcess;
use codex_utils_pty::pipe::PipeSpawnError;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::EXEC_CANCELLED_EXIT_CODE;
use super::EXEC_TIMEOUT_EXIT_CODE;
use super::IO_DRAIN_TIMEOUT_MS;
use super::expiration::ExecExpirationOutcome;
use super::output_deltas::OutputDeltas;
use crate::unified_exec::head_tail_buffer::HeadTailBuffer;

const CANCELLATION_NOTICE: &[u8] = b"\nCommand cancelled.\n";
const DRAIN_DEADLINE_NOTICE: &[u8] =
    b"\n[... output capture stopped: pipe drain deadline exceeded ...]\n";

pub(crate) struct CapturedCommand<'a> {
    pub(crate) command: &'a [String],
    pub(crate) cwd: &'a AbsolutePathBuf,
    pub(crate) env: &'a HashMap<String, String>,
    /// Counted from the moment the process runs.
    pub(crate) timeout: Duration,
    pub(crate) cancellation: &'a CancellationToken,
}

impl CapturedCommand<'_> {
    /// Errors mean that the command did not start or that its end could not be observed. Dropping
    /// this future hands a live process tree to native cleanup.
    pub(crate) async fn run(self, deltas: OutputDeltas<'_>) -> Result<ExecToolCallOutput> {
        let start = Instant::now();
        let (program, args) = self.command.split_first().ok_or_else(|| {
            CodexErr::Io(io::Error::new(io::ErrorKind::InvalidInput, "command args are empty"))
        })?;
        let launch = NativeLaunch {
            program,
            args,
            cwd: self.cwd.as_path(),
            env: self.env,
            arg0: &None,
            inherited_fds: &[],
            terminal: None,
            pipe_stdin: false,
        };
        let spawned = tokio::select! {
            biased;
            // The launch owner contains a root that was created meanwhile and never lets it run.
            _ = self.cancellation.cancelled() => None,
            spawned = launch.spawn() => Some(spawned.map_err(launch_error)?),
        };
        let Some(SpawnedProcess { session, stdout_rx, stderr_rx, mut exit_rx }) = spawned else {
            let mut output = CapturedOutput::default();
            output.append_notice(CANCELLATION_NOTICE);
            return Ok(output.into_result(EXEC_CANCELLED_EXIT_CODE, start.elapsed(), false));
        };
        let session = Arc::new(session);
        let mut reader = CapturedReader {
            stdout: Some(stdout_rx),
            stderr: Some(stderr_rx),
            output: CapturedOutput::default(),
            deltas,
        };
        let timeout = tokio::time::sleep(self.timeout);
        tokio::pin!(timeout);
        let ended = loop {
            tokio::select! {
                exit = &mut exit_rx => {
                    let code = exit.ok().or_else(|| session.exit_code()).ok_or_else(|| {
                        CodexErr::Io(io::Error::other("the exit of the command could not be observed"))
                    })?;
                    // From here on background descendants belong to the user, not to this run.
                    session.prepare_replay();
                    break Ok(code);
                }
                outcome = async {
                    tokio::select! {
                        biased;
                        _ = self.cancellation.cancelled() => ExecExpirationOutcome::Cancelled,
                        _ = &mut timeout => ExecExpirationOutcome::TimedOut,
                    }
                } => {
                    terminate(&session).await?;
                    break Err(outcome);
                }
                true = reader.receive() => {}
            }
        };
        reader.drain(&session).await;
        let mut output = reader.output;
        let (exit_code, timed_out) = match ended {
            Ok(code) => (code, false),
            Err(ExecExpirationOutcome::TimedOut) => (EXEC_TIMEOUT_EXIT_CODE, true),
            Err(ExecExpirationOutcome::Cancelled) => {
                output.append_notice(CANCELLATION_NOTICE);
                (EXEC_CANCELLED_EXIT_CODE, false)
            }
        };
        Ok(output.into_result(exit_code, start.elapsed(), timed_out))
    }
}

/// Termination waits for the process tree to empty, so it must not hold a runtime worker.
async fn terminate(session: &Arc<ProcessHandle>) -> Result<()> {
    let session = Arc::clone(session);
    tokio::task::spawn_blocking(move || session.request_terminate())
        .await
        .map_err(|error| CodexErr::Io(io::Error::other(error)))?
        .map_err(CodexErr::Io)
}

fn launch_error(error: anyhow::Error) -> CodexErr {
    let error = match error.downcast::<PipeSpawnError>() {
        Ok(PipeSpawnError(error)) => return CodexErr::Io(error),
        Err(error) => error,
    };
    CodexErr::Io(error.downcast::<io::Error>().unwrap_or_else(|error| io::Error::other(error.to_string())))
}

struct CapturedReader<'a> {
    /// A stream is gone once its producer ended.
    stdout: Option<mpsc::Receiver<Vec<u8>>>,
    stderr: Option<mpsc::Receiver<Vec<u8>>>,
    output: CapturedOutput,
    deltas: OutputDeltas<'a>,
}

impl CapturedReader<'_> {
    /// Takes the next chunk or end of either stream; false once both have ended.
    async fn receive(&mut self) -> bool {
        let (stream, chunk) = tokio::select! {
            Some(chunk) = next_chunk(&mut self.stdout) => (ExecOutputStream::Stdout, chunk),
            Some(chunk) = next_chunk(&mut self.stderr) => (ExecOutputStream::Stderr, chunk),
            else => return false,
        };
        self.output.append(&stream, &chunk);
        self.deltas.push(stream, &chunk);
        true
    }

    /// Reads on until both streams end or a descendant has held them open for too long.
    async fn drain(&mut self, session: &ProcessHandle) {
        let drained = tokio::time::timeout(
            Duration::from_millis(IO_DRAIN_TIMEOUT_MS),
            async { while self.receive().await {} },
        )
        .await
        .is_ok();
        self.deltas.flush();
        let capture = session.output_capture();
        let mut incomplete = false;
        for (open, complete, stream) in [
            (self.stdout.is_some(), capture.stdout_complete(), &mut self.output.stdout),
            (self.stderr.is_some(), capture.stderr_complete(), &mut self.output.stderr),
        ] {
            if open {
                stream.stop_at_drain_deadline();
            } else if !complete {
                stream.buffer.record_incomplete_capture();
                incomplete = true;
            }
        }
        if !drained {
            self.output.aggregated.stop_at_drain_deadline();
        }
        if incomplete {
            self.output.aggregated.buffer.record_incomplete_capture();
        }
    }
}

/// None once the stream has ended, also when it is asked again.
async fn next_chunk(stream: &mut Option<mpsc::Receiver<Vec<u8>>>) -> Option<Vec<u8>> {
    let chunk = stream.as_mut()?.recv().await;
    if chunk.is_none() {
        *stream = None;
    }
    chunk
}

#[derive(Default)]
struct CapturedStream {
    buffer: HeadTailBuffer,
    drain_stopped: bool,
}

impl CapturedStream {
    fn stop_at_drain_deadline(&mut self) {
        self.drain_stopped = true;
        self.buffer.push_display_notice(DRAIN_DEADLINE_NOTICE);
    }

    fn into_text(self) -> StreamOutput<String> {
        StreamOutput {
            text: self.buffer.to_text_bytes(),
            truncated_after_lines: None,
            truncated: self.drain_stopped || !self.buffer.output_is_exact(),
        }
        .from_utf8_lossy()
    }
}

#[derive(Default)]
struct CapturedOutput {
    stdout: CapturedStream,
    stderr: CapturedStream,
    aggregated: CapturedStream,
}

impl CapturedOutput {
    fn append(&mut self, stream: &ExecOutputStream, chunk: &[u8]) {
        self.aggregated.buffer.push_chunk(chunk);
        match stream {
            ExecOutputStream::Stdout => &mut self.stdout,
            ExecOutputStream::Stderr => &mut self.stderr,
        }
        .buffer
        .push_chunk(chunk);
    }

    fn append_notice(&mut self, notice: &[u8]) {
        self.stderr.buffer.push_display_notice(notice);
        self.aggregated.buffer.push_display_notice(notice);
    }

    fn into_result(self, exit_code: i32, duration: Duration, timed_out: bool) -> ExecToolCallOutput {
        ExecToolCallOutput {
            exit_code,
            stdout: self.stdout.into_text(),
            stderr: self.stderr.into_text(),
            aggregated_output: self.aggregated.into_text(),
            duration,
            timed_out,
        }
    }
}
