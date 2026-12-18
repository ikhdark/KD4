use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::BufReader;
use tokio::process::Child;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::exec_output::StreamOutput;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandOutputDeltaEvent;
use codex_protocol::protocol::ExecOutputStream;
use codex_utils_pty::ManagedRootProcess;

use super::EXEC_OUTPUT_DELTA_CAP_NOTICE;
use super::EXIT_CODE_SIGNAL_BASE;
use super::ExecCapturePolicy;
use super::ExecExpiration;
use super::ExecExpirationOutcome;
use super::IO_DRAIN_TIMEOUT_MS;
use super::OutputDeltaDecision;
use super::OutputDeltaLimiter;
use super::RawExecToolCallOutput;
use super::StdoutStream;
use super::TIMEOUT_CODE;
use super::synthetic_exit_status;

// I/O buffer sizing
const READ_CHUNK_SIZE: usize = 8192; // bytes per read
const AGGREGATE_BUFFER_INITIAL_CAPACITY: usize = 8 * 1024; // 8 KiB

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutputDeltaSendOutcome {
    Continue,
    Stop,
}

#[derive(Debug)]
struct OutputCapture {
    text: Vec<u8>,
    tail: VecDeque<u8>,
    max_bytes: Option<usize>,
    truncated: bool,
    omitted_bytes: usize,
    drain_timed_out: bool,
    raw: Option<crate::tools::command_output_artifact::capture::SharedLegacyRawCapture>,
    raw_gap: Option<Arc<AtomicBool>>,
}

impl OutputCapture {
    fn new(max_bytes: Option<usize>) -> Self {
        Self {
            text: Vec::with_capacity(
                max_bytes.map_or(AGGREGATE_BUFFER_INITIAL_CAPACITY, |limit| {
                    AGGREGATE_BUFFER_INITIAL_CAPACITY.min(limit)
                }),
            ),
            tail: VecDeque::new(),
            max_bytes,
            truncated: false,
            omitted_bytes: 0,
            drain_timed_out: false,
            raw: None,
            raw_gap: None,
        }
    }

    fn aggregate(max_bytes: Option<usize>) -> Self {
        let mut capture = Self::new(max_bytes);
        capture.raw = crate::tools::command_output_artifact::capture::current_legacy_capture();
        capture.raw_gap = capture.raw.as_ref().map(|raw| {
            raw.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .output_gap_flag()
        });
        capture
    }

    fn mark_raw_gap(&self) {
        if let Some(gap) = &self.raw_gap {
            gap.store(true, Ordering::Release);
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        let Some(max_bytes) = self.max_bytes else {
            self.text.extend_from_slice(bytes);
            return;
        };
        let head_limit = max_bytes / 2;
        let take = head_limit.saturating_sub(self.text.len()).min(bytes.len());
        self.text.extend_from_slice(&bytes[..take]);
        let bytes = &bytes[take..];
        let tail_limit = max_bytes - head_limit;
        let overflow = self
            .tail
            .len()
            .saturating_add(bytes.len())
            .saturating_sub(tail_limit);
        self.omitted_bytes = self.omitted_bytes.saturating_add(overflow);
        self.truncated |= overflow > 0;
        if bytes.len() >= tail_limit {
            self.tail.clear();
            self.tail.extend(&bytes[bytes.len() - tail_limit..]);
        } else {
            self.tail.drain(..overflow);
            self.tail.extend(bytes);
        }
    }

    fn mark_drain_timeout(&mut self) {
        self.mark_raw_gap();
        self.truncated = true;
        if !self.drain_timed_out {
            self.drain_timed_out = true;
            self.append(b"\n[... output capture stopped: pipe drain deadline exceeded ...]\n");
        }
    }

    fn take_output(&mut self) -> StreamOutput<Vec<u8>> {
        let mut text = std::mem::take(&mut self.text);
        const MARKER: &[u8] = b"\n[... output truncated ...]\n";
        let mut tail_start = 0;
        if self.omitted_bytes > 0 {
            let include_marker = text.len() >= MARKER.len();
            if include_marker {
                text.truncate(text.len() - MARKER.len());
            }
            // The retained head and tail can split an otherwise valid UTF-8
            // character. Drop only those partial characters at the cut.
            if let Err(error) = std::str::from_utf8(&text)
                && error.error_len().is_none()
            {
                text.truncate(error.valid_up_to());
            }
            tail_start = self
                .tail
                .iter()
                .take(3)
                .take_while(|byte| **byte & 0xc0 == 0x80)
                .count();
            if include_marker {
                text.extend_from_slice(MARKER);
            }
        }
        text.extend(std::mem::take(&mut self.tail).into_iter().skip(tail_start));
        StreamOutput {
            text,
            truncated_after_lines: None,
            truncated: self.truncated,
        }
    }
}

type SharedOutputCapture = Arc<Mutex<OutputCapture>>;

struct RawCaptureChunk {
    bytes: Vec<u8>,
    retained: SharedOutputCapture,
    returned: tokio::sync::oneshot::Sender<Vec<u8>>,
}

fn raw_capture_worker(
    aggregate: &SharedOutputCapture,
) -> Option<tokio::sync::mpsc::Sender<RawCaptureChunk>> {
    let raw = aggregate.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .raw.clone()?;
    let aggregate = Arc::clone(aggregate);
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<RawCaptureChunk>(2);
    tokio::task::spawn_blocking(move || {
        while let Some(chunk) = receiver.blocking_recv() {
            let mut raw = raw.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if aggregate.lock().unwrap_or_else(std::sync::PoisonError::into_inner).drain_timed_out {
                raw.mark_output_gap();
                continue;
            }
            raw.write_chunk(&chunk.bytes);
            let mut display = aggregate.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !display.drain_timed_out {
                display.append(&chunk.bytes);
            }
            drop(display);
            let mut display = chunk.retained.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !display.drain_timed_out {
                display.append(&chunk.bytes);
            }
            // Each pipe waits for its reusable buffer. The bounded receiver
            // orders both streams identically for raw and aggregate output.
            let _ = chunk.returned.send(chunk.bytes);
        }
    });
    Some(sender)
}

/// Consumes the output of a child process according to the configured capture
/// policy.
pub(super) async fn consume_output(
    mut child: Child,
    expiration: ExecExpiration,
    capture_policy: ExecCapturePolicy,
    stdout_stream: Option<StdoutStream>,
    managed_root: ManagedRootProcess,
) -> Result<RawExecToolCallOutput> {
    // Both stdout and stderr were configured with `Stdio::piped()`
    // above, therefore `take()` should normally return `Some`.  If it doesn't
    // we treat it as an exceptional I/O error

    let stdout_reader = child.stdout.take().ok_or_else(|| {
        CodexErr::Io(io::Error::other(
            "stdout pipe was unexpectedly not available",
        ))
    })?;
    let stderr_reader = child.stderr.take().ok_or_else(|| {
        CodexErr::Io(io::Error::other(
            "stderr pipe was unexpectedly not available",
        ))
    })?;

    let retained_bytes_cap = capture_policy.retained_bytes_cap();
    let output_delta_limiter = Arc::new(OutputDeltaLimiter::default());
    let stdout_capture = Arc::new(Mutex::new(OutputCapture::new(retained_bytes_cap)));
    let stderr_capture = Arc::new(Mutex::new(OutputCapture::new(retained_bytes_cap)));
    let aggregate_capture = Arc::new(Mutex::new(OutputCapture::aggregate(retained_bytes_cap)));
    let raw_capture = raw_capture_worker(&aggregate_capture);
    let stdout_handle = tokio::spawn(read_output_into_capture(
        BufReader::new(stdout_reader),
        stdout_stream.clone(),
        /*is_stderr*/ false,
        Arc::clone(&stdout_capture),
        Arc::clone(&aggregate_capture),
        output_delta_limiter.clone(),
        raw_capture.clone(),
    ));
    let stderr_handle = tokio::spawn(read_output_into_capture(
        BufReader::new(stderr_reader),
        stdout_stream.clone(),
        /*is_stderr*/ true,
        Arc::clone(&stderr_capture),
        Arc::clone(&aggregate_capture),
        output_delta_limiter,
        raw_capture,
    ));

    let stdout_handle = tokio_util::task::AbortOnDropHandle::new(stdout_handle);
    let stderr_handle = tokio_util::task::AbortOnDropHandle::new(stderr_handle);
    let expiration_wait = expiration.wait_with_outcome();
    tokio::pin!(expiration_wait);
    let (exit_status, timed_out, cancelled) = tokio::select! {
        status_result = child.wait() => {
            let exit_status = status_result?;
            crate::tools::tool_dispatch_trace::mark_exec_process_exited();
            if let Err(err) = managed_root.preserve_descendants() {
                tracing::warn!(target: "codex_core::exec",
                    "Windows direct exec failed to preserve descendants after root exit: {err}"
                );
            }
            (exit_status, false, false)
        }
        outcome = &mut expiration_wait => {
            let timing = crate::tools::tool_dispatch_trace::active_tool_dispatch_timing();
            managed_root
                .terminate_and_reap_with_exit_observer(child, move |_| {
                    if let Some(timing) = timing {
                        timing.mark_exec_process_exited();
                    }
                })
                .await?;
            match outcome {
                ExecExpirationOutcome::TimedOut => {
                    (
                        synthetic_exit_status(EXIT_CODE_SIGNAL_BASE + TIMEOUT_CODE),
                        true,
                        false,
                    )
                }
                ExecExpirationOutcome::Cancelled => {
                    (synthetic_exit_status(/*code*/ 130), false, true)
                }
            }
        }
    };

    let drain_deadline = tokio::time::Instant::now() + Duration::from_millis(IO_DRAIN_TIMEOUT_MS);
    await_captured_output_until_deadline(
        stdout_handle.detach(),
        stderr_handle.detach(),
        Arc::clone(&stdout_capture),
        Arc::clone(&stderr_capture),
        Arc::clone(&aggregate_capture),
        drain_deadline,
    )
    .await;
    if cancelled {
        const CANCELLATION_NOTICE: &[u8] = b"\nCommand cancelled.\n";
        let mut capture = stderr_capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        capture.append(CANCELLATION_NOTICE);
        aggregate_capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .append(CANCELLATION_NOTICE);
    }
    let stdout = stdout_capture.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner).take_output();
    let stderr = stderr_capture.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner).take_output();
    let aggregated_output = aggregate_capture
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take_output();

    Ok(RawExecToolCallOutput {
        exit_status,
        stdout,
        stderr,
        aggregated_output,
        timed_out,
    })
}

async fn await_captured_output_until_deadline(
    stdout_handle: tokio::task::JoinHandle<io::Result<()>>,
    stderr_handle: tokio::task::JoinHandle<io::Result<()>>,
    stdout_capture: SharedOutputCapture,
    stderr_capture: SharedOutputCapture,
    aggregate_capture: SharedOutputCapture,
    deadline: tokio::time::Instant,
) {
    let mut stdout_handle = tokio_util::task::AbortOnDropHandle::new(stdout_handle);
    let mut stderr_handle = tokio_util::task::AbortOnDropHandle::new(stderr_handle);
    async fn await_output(
        handle: &mut tokio_util::task::AbortOnDropHandle<io::Result<()>>,
        capture: &SharedOutputCapture,
        aggregate_capture: &SharedOutputCapture,
        deadline: tokio::time::Instant,
    ) {
        match tokio::time::timeout_at(deadline, &mut *handle).await {
            Ok(join_result) => {
                let failure = match join_result {
                    Ok(Ok(())) => None,
                    Ok(Err(error)) => Some(error.to_string()),
                    Err(error) => Some(error.to_string()),
                };
                if let Some(error) = failure {
                    let notice = format!("\n[output capture incomplete: {error}]\n");
                    for retained in [capture, aggregate_capture] {
                        let mut retained = retained
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        retained.truncated = true;
                        retained.mark_raw_gap();
                        retained.append(notice.as_bytes());
                    }
                }
            }
            Err(_) => {
                handle.abort();
                let _ = handle.await;
                capture
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .mark_drain_timeout();
                aggregate_capture
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .mark_drain_timeout();
            }
        }
    }

    tokio::join!(
        await_output(
            &mut stdout_handle,
            &stdout_capture,
            &aggregate_capture,
            deadline,
        ),
        await_output(
            &mut stderr_handle,
            &stderr_capture,
            &aggregate_capture,
            deadline,
        ),
    );
}

async fn read_output_into_capture<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    stream: Option<StdoutStream>,
    is_stderr: bool,
    capture: SharedOutputCapture,
    aggregate_capture: SharedOutputCapture,
    output_delta_limiter: Arc<OutputDeltaLimiter>,
    raw_capture: Option<tokio::sync::mpsc::Sender<RawCaptureChunk>>,
) -> io::Result<()> {
    let mut tmp = [0u8; READ_CHUNK_SIZE];
    let mut live_output_enabled = true;
    let mut pending_delta = Vec::with_capacity(READ_CHUNK_SIZE);
    let mut raw_buffer = Vec::new();

    loop {
        let n = reader.read(&mut tmp).await?;
        if n == 0 {
            break;
        }

        if let Some(raw) = &raw_capture {
            raw_buffer.clear();
            raw_buffer.extend_from_slice(&tmp[..n]);
            let (returned, receive) = tokio::sync::oneshot::channel();
            raw.send(RawCaptureChunk {
                bytes: raw_buffer,
                retained: Arc::clone(&capture),
                returned,
            }).await.map_err(|_| io::Error::other("raw capture worker stopped"))?;
            raw_buffer = receive.await.map_err(|_| io::Error::other("raw capture worker stopped"))?;
        } else {
            aggregate_capture
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .append(&tmp[..n]);
            capture
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .append(&tmp[..n]);
        }

        if let Some(stream) = &stream
            && live_output_enabled
        {
            pending_delta.extend_from_slice(&tmp[..n]);
            while let Some(chunk) =
                take_utf8_safe_output_chunk(&mut pending_delta, /*flush_incomplete*/ false)
            {
                live_output_enabled =
                    try_send_limited_output_delta(stream, is_stderr, chunk, &output_delta_limiter)
                        == OutputDeltaSendOutcome::Continue;
                if !live_output_enabled {
                    if let Some(recovery) = &stream.delivery_recovery {
                        recovery.record_unretained(is_stderr, pending_delta.len());
                    }
                    pending_delta.clear();
                    break;
                }
            }
        } else if let Some(recovery) = stream.as_ref().and_then(|stream| stream.delivery_recovery.as_ref()) {
            recovery.record_unretained(is_stderr, n);
        }

        // Continue reading to EOF to avoid back-pressure
    }

    if let Some(stream) = &stream
        && live_output_enabled
    {
        while let Some(chunk) =
            take_utf8_safe_output_chunk(&mut pending_delta, /*flush_incomplete*/ true)
        {
            if try_send_limited_output_delta(stream, is_stderr, chunk, &output_delta_limiter)
                == OutputDeltaSendOutcome::Stop
            {
                if let Some(recovery) = &stream.delivery_recovery {
                    recovery.record_unretained(is_stderr, pending_delta.len());
                }
                break;
            }
        }
    }

    Ok(())
}

fn take_utf8_safe_output_chunk(pending: &mut Vec<u8>, flush_incomplete: bool) -> Option<Vec<u8>> {
    if pending.is_empty() {
        return None;
    }

    // Keep only a trailing sequence that could become valid after the next read.
    // Definitively invalid bytes stay in the emitted chunk so downstream lossy
    // decoding retains its existing behavior.
    let max_len = pending.len().min(READ_CHUNK_SIZE);
    let split = complete_utf8_prefix_len(&pending[..max_len]);
    if split > 0 {
        return Some(pending.drain(..split).collect());
    }
    if flush_incomplete && pending.len() <= READ_CHUNK_SIZE {
        return Some(std::mem::take(pending));
    }
    None
}

fn complete_utf8_prefix_len(bytes: &[u8]) -> usize {
    let mut offset = 0;
    while offset < bytes.len() {
        match std::str::from_utf8(&bytes[offset..]) {
            Ok(_) => return bytes.len(),
            Err(error) => {
                offset += error.valid_up_to();
                let Some(error_len) = error.error_len() else {
                    return offset;
                };
                offset += error_len;
            }
        }
    }
    bytes.len()
}

pub(super) fn output_delta_event(stream: &StdoutStream, is_stderr: bool, chunk: Vec<u8>) -> Event {
    let msg = EventMsg::ExecCommandOutputDelta(ExecCommandOutputDeltaEvent {
        call_id: stream.call_id.clone(),
        stream: if is_stderr {
            ExecOutputStream::Stderr
        } else {
            ExecOutputStream::Stdout
        },
        chunk,
    });
    Event {
        id: stream.sub_id.clone(),
        msg,
    }
}

fn try_send_limited_output_delta(
    stream: &StdoutStream,
    is_stderr: bool,
    chunk: Vec<u8>,
    limiter: &OutputDeltaLimiter,
) -> OutputDeltaSendOutcome {
    if let Some(recovery) = &stream.delivery_recovery {
        let admit = matches!(limiter.claim(chunk.len()), OutputDeltaDecision::Emit);
        return if recovery.publish(stream, is_stderr, chunk, admit) {
            OutputDeltaSendOutcome::Continue
        } else {
            OutputDeltaSendOutcome::Stop
        };
    }
    let (chunk, outcome) = match limiter.claim(chunk.len()) {
        OutputDeltaDecision::Emit => (chunk, OutputDeltaSendOutcome::Continue),
        OutputDeltaDecision::EmitCapNotice => (
            EXEC_OUTPUT_DELTA_CAP_NOTICE.to_vec(),
            OutputDeltaSendOutcome::Stop,
        ),
        OutputDeltaDecision::Suppress => return OutputDeltaSendOutcome::Stop,
    };
    let event = output_delta_event(stream, is_stderr, chunk);
    // Live deltas are best-effort; the end event carries the aggregated output.
    // An oversized delta ends this command's live output. A momentarily full
    // queue drops only this delta. Neither closes the session channel that
    // later required events share.
    if !codex_mcp::event_queue::event_fits_budget(&event) {
        return OutputDeltaSendOutcome::Stop;
    }
    match stream.tx_event.try_send(event) {
        Ok(()) | Err(async_channel::TrySendError::Full(_)) => outcome,
        Err(async_channel::TrySendError::Closed(_)) => OutputDeltaSendOutcome::Stop,
    }
}
