//! Owns the captured output of one process.

use codex_protocol::protocol::ExecOutputStream;
use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::command_output_artifact::capture::RawOutputArtifactTask;
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use super::UnifiedExecProcess;
use super::super::head_tail_buffer::HeadTailBuffer;
use super::super::head_tail_buffer::StreamLayout;
use crate::unified_exec::utf8_chunks::split_valid_utf8_prefix_with_max;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;

// Increasing background durability grace must not extend foreground reads.
const RAW_OUTPUT_ARTIFACT_READINESS_TIMEOUT: Duration = Duration::from_secs(2);
const RAW_OUTPUT_ARTIFACT_QUEUE_CHUNKS: usize = 8;

pub(crate) type OutputBuffer = Arc<Mutex<HeadTailBuffer>>;

/// Only incomplete scalars are delayed; raw streams and artifacts bypass this projection.
#[derive(Default)]
struct AggregateOutputDecoder {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl AggregateOutputDecoder {
    fn decode<'a>(
        &mut self,
        stream: &ExecOutputStream,
        chunk: &'a [u8],
    ) -> (Cow<'a, [u8]>, bool) {
        let (tail, other_tail) = match stream {
            ExecOutputStream::Stdout => (&mut self.stdout, &self.stderr),
            ExecOutputStream::Stderr => (&mut self.stderr, &self.stdout),
        };
        let mut decoded = if tail.is_empty() {
            Cow::Borrowed(chunk)
        } else {
            let mut joined = std::mem::take(tail);
            joined.extend_from_slice(chunk);
            Cow::Owned(joined)
        };
        let max_bytes = decoded.len();
        let mut remaining = decoded.as_ref();
        while split_valid_utf8_prefix_with_max(&mut remaining, max_bytes, false).is_some() {}
        let complete_len = decoded.len() - remaining.len();
        // The shared live-delta decoder leaves at most three incomplete bytes.
        tail.extend_from_slice(remaining);
        match &mut decoded {
            Cow::Borrowed(bytes) => *bytes = &bytes[..complete_len],
            Cow::Owned(bytes) => bytes.truncate(complete_len),
        }
        (decoded, other_tail.is_empty() || complete_len == 0)
    }
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "Acquire every output copy in a fixed order before mutating any of them"
)]
async fn append_output_chunk(
    pending: &OutputBuffer,
    completion: &OutputBuffer,
    stream: &OutputBuffer,
    decoder: &mut AggregateOutputDecoder,
    output_stream: &ExecOutputStream,
    chunk: &[u8],
) {
    // Acquire in pending/completion/stream order before mutating anything. There
    // must be no cancellation point between the three copies of a chunk.
    let mut pending = pending.lock().await;
    let mut completion = completion.lock().await;
    let mut stream = stream.lock().await;
    let (decoded, raw_order_preserved) = decoder.decode(output_stream, chunk);
    if !raw_order_preserved {
        pending.invalidate_output_ranges();
        completion.invalidate_output_ranges();
    }
    pending.push_stream_chunk(match output_stream {
        ExecOutputStream::Stdout => 0,
        ExecOutputStream::Stderr => 1,
    }, &decoded);
    completion.push_chunk(&decoded);
    stream.push_chunk(chunk);
    let observed_ranges = tracing::enabled!(target: "codex_unicode_output", tracing::Level::DEBUG)
        .then(|| pending.output_ranges().is_some());
    drop(stream);
    drop(completion);
    drop(pending);
    if let Some(aggregate_ranges_known) = observed_ranges {
        tracing::debug!(target: "codex_unicode_output", phase = "aggregate_chunk",
            stream = ?output_stream, raw_bytes = chunk.len(), emitted_bytes = decoded.len(),
            pending_stdout_bytes = decoder.stdout.len(), pending_stderr_bytes = decoder.stderr.len(),
            raw_order_preserved, aggregate_ranges_known);
    }
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "Acquire both aggregate copies in producer lock order before flushing decoder tails"
)]
async fn flush_aggregate_output(
    pending: &OutputBuffer,
    completion: &OutputBuffer,
    decoder: &mut AggregateOutputDecoder,
) {
    let stdout = std::mem::take(&mut decoder.stdout);
    let stderr = std::mem::take(&mut decoder.stderr);
    if stdout.is_empty() && stderr.is_empty() {
        return;
    }
    let mut pending = pending.lock().await;
    let mut completion = completion.lock().await;

    for buffer in [&mut *pending, &mut *completion] {
        if !stdout.is_empty() && !stderr.is_empty() {
            buffer.invalidate_output_ranges();
        }
        buffer.push_stream_chunk(0, &stdout);
        buffer.push_stream_chunk(1, &stderr);
    }
}

async fn snapshot_retained_output(buffer: &OutputBuffer) -> (Vec<u8>, bool, StreamLayout) {
    let guard = buffer.lock().await;
    let bytes = guard.to_bytes_with_loss_notice();
    (bytes, guard.raw_snapshot_is_exact(), guard.stream_layout())
}

enum ArtifactMessage {
    Chunk(ProcessOutputChunk),
    Gap,
    Drain,
}

/// One FIFO owner bridges prompt observation and slower artifact I/O. A full
/// queue applies producer backpressure; normal closure waits for accepted bytes.
struct ProcessArtifactCapture {
    tx: mpsc::Sender<ArtifactMessage>,
    worker: JoinHandle<Option<RawOutputArtifactTask>>,
}

impl ProcessArtifactCapture {
    fn spawn(
        state: Option<Arc<Mutex<RawOutputArtifact>>>,
        ready: CancellationToken,
        target: Option<RawOutputArtifact>,
        tty: bool,
    ) -> Option<Self> {
        if state.is_none() {
            ready.cancel();
            return None;
        }

        let (tx, mut rx) = mpsc::channel(RAW_OUTPUT_ARTIFACT_QUEUE_CHUNKS);
        let worker = tokio::spawn(async move {
            let mut task =
                RawOutputArtifactTask::spawn_with_target_off_executor(state, ready, target).await;
            task.as_ref()?;
            while let Some(message) = rx.recv().await {
                match message {
                    ArtifactMessage::Chunk(chunk) => {
                        // A PTY presents merged output on the stdout channel.
                        RawOutputArtifactTask::write_stream_chunk_off_executor(
                            &mut task, &chunk.bytes, (!tty).then_some(&chunk.stream),
                        ).await;
                    }
                    ArtifactMessage::Gap => {
                        if let Some(task) = task.as_mut() {
                            task.mark_output_gap();
                        }
                    }
                    ArtifactMessage::Drain => return task,
                }
            }
            // The reader disappeared without normal drain. Dropping the sink
            // publishes abandoned capture, not a falsely complete log.
            None
        });
        Some(Self { tx, worker })
    }

    async fn send(&self, message: ArtifactMessage) {
        // Setup and writer failures are owned by the artifact sink.
        let _ = self.tx.send(message).await;
    }

    async fn drain(self) -> Option<RawOutputArtifactTask> {
        self.send(ArtifactMessage::Drain).await;
        match self.worker.await {
            Ok(task) => task,
            Err(error) => {
                tracing::warn!(target: "codex_core::unified_exec::process", %error, "process artifact pipeline failed");
                None
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ProcessOutputChunk {
    pub(crate) stream: ExecOutputStream,
    pub(crate) bytes: Arc<Vec<u8>>,
}

impl ProcessOutputChunk {
    async fn publish(
        self,
        output_tx: &broadcast::Sender<ProcessOutputChunk>,
        output_notify: &Notify,
        output_progress: &watch::Sender<std::time::Instant>,
        artifact: Option<&ProcessArtifactCapture>,
    ) {
        let raw = if self.bytes.is_empty() {
            None
        } else {
            output_progress.send_replace(std::time::Instant::now());
            artifact.map(|capture| (capture, self.clone()))
        };
        let _ = output_tx.send(self);
        output_notify.notify_waiters();
        if let Some((capture, chunk)) = raw {
            capture.send(ArtifactMessage::Chunk(chunk)).await;
        }
    }
}

/// Process-owned terminal output, retained independently of polling and live-event delivery.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProcessOutputSnapshot {
    pub(crate) process_resources: Option<codex_utils_pty::ProcessResources>,
    /// Cumulative native receipts are independent of head/tail retention.
    pub(crate) stream_digests: Option<[codex_utils_pty::pipe::StreamDigest; 2]>,
    pub(crate) process_duration: Option<Duration>,
    pub(crate) aggregated_output: Vec<u8>,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) aggregated_output_is_exact: bool,
    pub(crate) streams_are_exact: bool,
    /// Output closed before the streams were read, so they hold every byte.
    pub(crate) output_closed: bool,
    pub(in crate::unified_exec) aggregated_layout: StreamLayout,
    pub(crate) stdout_layout: StreamLayout,
    pub(crate) stderr_layout: StreamLayout,
}

impl ProcessOutputSnapshot {
    pub(in crate::unified_exec) fn display_output(&self) -> [Cow<'_, [u8]>; 3] {
        [
            self.aggregated_layout
                .display_bytes(&self.aggregated_output),
            self.stdout_layout.display_bytes(&self.stdout),
            self.stderr_layout.display_bytes(&self.stderr),
        ]
    }

    /// Every byte of both pipes in arrival order, with Windows line ends shown
    /// as LF like any other command display.
    pub(crate) fn transcript(&self) -> Option<String> {
        if !self.output_closed || !self.aggregated_output_is_exact { return None; }
        Some(std::str::from_utf8(&self.aggregated_output).ok()?.replace("\r\n", "\n"))
    }

    pub(crate) fn stream_chunks(&self, ranges: Option<&[std::ops::Range<u64>; 2]>) -> Option<[String; 2]> {
        if !self.streams_are_exact { return None; }
        let ranges = ranges?;
        if ranges.iter().try_fold(0u64, |total, range| total.checked_add(range.end.checked_sub(range.start)?))?
            > crate::unified_exec::UNIFIED_EXEC_OUTPUT_MAX_BYTES as u64 { return None; }
        let slice = |bytes: &[u8], range: &std::ops::Range<u64>| {
            Some(std::str::from_utf8(bytes.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)?).ok()?.to_string())
        };
        Some([slice(&self.stdout, &ranges[0])?, slice(&self.stderr, &ranges[1])?])
    }
}

/// Shared output state exposed to polling and streaming consumers.
pub(crate) struct OutputHandles {
    pub(crate) output_buffer: OutputBuffer,
    pub(crate) completion_output_buffer: OutputBuffer,
    pub(crate) stdout_buffer: OutputBuffer,
    pub(crate) stderr_buffer: OutputBuffer,
    pub(crate) output_notify: Arc<Notify>,
    pub(crate) output_closed: Arc<AtomicBool>,
    pub(crate) output_closed_notify: Arc<Notify>,
    pub(crate) cancellation_token: CancellationToken,
}

impl UnifiedExecProcess {
    pub(in crate::unified_exec) fn output_handles(&self) -> OutputHandles {
        OutputHandles {
            output_buffer: Arc::clone(&self.output_buffer),
            completion_output_buffer: Arc::clone(&self.completion_output_buffer),
            stdout_buffer: Arc::clone(&self.stdout_buffer),
            stderr_buffer: Arc::clone(&self.stderr_buffer),
            output_notify: Arc::clone(&self.output_notify),
            output_closed: Arc::clone(&self.output_closed),
            output_closed_notify: Arc::clone(&self.output_closed_notify),
            cancellation_token: self.cancellation_token.clone(),
        }
    }

    pub(in crate::unified_exec) fn output_is_closed(&self) -> bool {
        self.output_closed.load(Ordering::Acquire)
    }

    pub(in crate::unified_exec) fn take_output_receiver(&self) -> Option<broadcast::Receiver<ProcessOutputChunk>> {
        self.initial_output_rx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    pub(in crate::unified_exec) async fn raw_output_artifact(&self) -> Option<RawOutputArtifact> {
        match &self.raw_output_artifact {
            Some(artifact) => {
                // EOF requires finalized plain-log metadata before returning
                // its recovery handle, including small but display-truncated output.
                if self.output_closed.load(Ordering::Acquire) {
                    let _ = tokio::time::timeout(
                        RAW_OUTPUT_ARTIFACT_READINESS_TIMEOUT,
                        self.artifact_ready.cancelled(),
                    ).await;
                }
                let artifact = artifact.lock().await.clone();
                (!artifact.is_pending()).then_some(artifact)
            }
            None => None,
        }
    }

    /// Optional recovery reference for a deadline handback; never wait for the
    /// output writer or claim pending artifact bytes are already recoverable.
    pub(in crate::unified_exec) fn try_raw_output_artifact(&self) -> Option<RawOutputArtifact> {
        let artifact = self.raw_output_artifact.as_ref()?.try_lock().ok()?;
        (!artifact.is_pending()).then(|| artifact.clone())
    }

    pub(in crate::unified_exec) fn output_reference(&self) -> serde_json::Value {
        let artifact = self.raw_output_artifact.as_ref().and_then(|artifact| artifact.try_lock().ok());
        let mut reference = RawOutputArtifact::output_reference(artifact.as_deref());
        if artifact.is_none() {
            reference["retrieval_availability"] = codex_tool_artifacts::RetrievalAvailability::Unknown.as_str().into();
        }
        reference
    }


    pub(in crate::unified_exec) async fn snapshot_completion_output(&self) -> ProcessOutputSnapshot {
        // Only closure observed before the reads proves no byte is still due.
        let output_closed = self.output_is_closed();
        let (aggregated_output, aggregated_output_is_exact, aggregated_layout) =
            snapshot_retained_output(&self.completion_output_buffer).await;
        let (stdout, stdout_exact, stdout_layout) =
            snapshot_retained_output(&self.stdout_buffer).await;
        let (stderr, stderr_exact, stderr_layout) =
            snapshot_retained_output(&self.stderr_buffer).await;
        ProcessOutputSnapshot {
            process_resources: self.process_handle.exit_resources(),
            stream_digests: if output_closed { self.process_handle.stream_digests() } else { None },
            process_duration: self.observed_lifetime(),
            aggregated_output,
            stdout,
            stderr,
            aggregated_output_is_exact,
            streams_are_exact: stdout_exact && stderr_exact,
            output_closed,
            aggregated_layout,
            stdout_layout,
            stderr_layout,
        }
    }

    pub(in crate::unified_exec) async fn snapshot_tool_output(&self, tty: bool) -> Arc<ProcessOutputSnapshot> {
        let mut snapshot = self.snapshot_completion_output().await;
        // A PTY merges both streams; pipes keep them apart.
        snapshot.streams_are_exact &= !tty
            && snapshot.output_closed
            && self.state_rx.borrow().failure_message.is_none();
        Arc::new(snapshot)
    }

    pub(in crate::unified_exec) async fn stream_chunks(&self, ranges: Option<&[std::ops::Range<u64>; 2]>, tty: bool) -> Option<[String; 2]> {
        if tty { return None; }
        let ranges = ranges?;
        if ranges.iter().try_fold(0u64, |total, range| total.checked_add(range.end.checked_sub(range.start)?))?
            > crate::unified_exec::UNIFIED_EXEC_OUTPUT_MAX_BYTES as u64 { return None; }
        let stdout = self.stdout_buffer.lock().await.stream_text(&ranges[0])?;
        let stderr = self.stderr_buffer.lock().await.stream_text(&ranges[1])?;
        Some([stdout, stderr])
    }

    /// Ready-only terminal observation for packet emission. A busy owner,
    /// unfinished writer or failed terminal receipt remains on the polling path.
    pub(in crate::unified_exec) fn try_terminal_output(
        &self,
        tty: bool,
    ) -> Option<(Arc<ProcessOutputSnapshot>, Option<RawOutputArtifact>)> {
        let state = self.state_rx.borrow().clone();
        if !state.has_exited || self.shutdown_is_pending() || !self.output_is_closed() {
            return None;
        }
        let terminal = self.terminal_completion.try_lock().ok()?;
        if terminal.as_ref().is_some_and(|receiver| {
            !matches!(receiver.borrow().as_ref(), Some(Ok(())))
        }) {
            return None;
        }
        let artifact = match &self.raw_output_artifact {
            Some(artifact) => {
                let artifact = artifact.try_lock().ok()?;
                if artifact.is_pending() { return None; }
                Some(artifact.clone())
            }
            None => None,
        };
        let aggregated = self.completion_output_buffer.try_lock().ok()?;
        let stdout = self.stdout_buffer.try_lock().ok()?;
        let stderr = self.stderr_buffer.try_lock().ok()?;
        let exact = |buffer: &HeadTailBuffer| buffer.raw_snapshot_is_exact();
        Some((Arc::new(ProcessOutputSnapshot {
            process_resources: self.process_handle.exit_resources(),
            stream_digests: self.process_handle.stream_digests(),
            process_duration: state.exit_observed_at.map(|at| at.saturating_duration_since(self.launch_observed_at)),
            aggregated_output: aggregated.to_bytes_with_loss_notice(),
            stdout: stdout.to_bytes_with_loss_notice(),
            stderr: stderr.to_bytes_with_loss_notice(),
            aggregated_output_is_exact: exact(&aggregated),
            streams_are_exact: !tty && exact(&stdout) && exact(&stderr) && state.failure_message.is_none(),
            output_closed: true,
            aggregated_layout: aggregated.stream_layout(),
            stdout_layout: stdout.stream_layout(),
            stderr_layout: stderr.stream_layout(),
        }), artifact))
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::unified_exec) fn spawn_local_output_task(
        mut stdout_rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
        mut stderr_rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
        capture: codex_utils_pty::OutputCapture,
        tty: bool,
        output_handles: OutputHandles,
        output_tx: broadcast::Sender<ProcessOutputChunk>,
        output_progress: watch::Sender<std::time::Instant>,
        raw_output_artifact: Option<Arc<Mutex<RawOutputArtifact>>>,
        artifact_ready: CancellationToken,
        raw_output_target: Option<RawOutputArtifact>,
    ) -> JoinHandle<()> {
        let OutputHandles {
            output_buffer,
            completion_output_buffer,
            stdout_buffer,
            stderr_buffer,
            output_notify,
            output_closed,
            output_closed_notify,
            cancellation_token: _,
        } = output_handles;
        tokio::spawn(async move {
            let artifact = ProcessArtifactCapture::spawn(
                raw_output_artifact,
                artifact_ready,
                raw_output_target,
                tty,
            );
            let mut stdout_open = true;
            let mut stderr_open = true;
            let mut decoder = AggregateOutputDecoder::default();
            loop {
                let output = tokio::select! {
                    chunk = stdout_rx.recv(), if stdout_open => match chunk {
                        Some(bytes) => Some(ProcessOutputChunk {
                            stream: ExecOutputStream::Stdout,
                            bytes: Arc::new(bytes),
                        }),
                        None => {
                            stdout_open = false;
                            None
                        }
                    },
                    chunk = stderr_rx.recv(), if stderr_open => match chunk {
                        Some(bytes) => Some(ProcessOutputChunk {
                            stream: ExecOutputStream::Stderr,
                            bytes: Arc::new(bytes),
                        }),
                        None => {
                            stderr_open = false;
                            None
                        }
                    },
                    else => break,
                };
                if let Some(output) = output {
                    let stream_buffer = match &output.stream {
                        ExecOutputStream::Stdout => &stdout_buffer,
                        ExecOutputStream::Stderr => &stderr_buffer,
                    };
                    append_output_chunk(
                        &output_buffer,
                        &completion_output_buffer,
                        stream_buffer,
                        &mut decoder,
                        &output.stream,
                        &output.bytes,
                    )
                    .await;
                    output
                        .publish(&output_tx, &output_notify, &output_progress, artifact.as_ref())
                        .await;
                }
            }
            flush_aggregate_output(
                &output_buffer,
                &completion_output_buffer,
                &mut decoder,
            )
            .await;
            let capture_complete = capture.complete();
            if !capture_complete {
                for buffer in [&output_buffer, &completion_output_buffer] {
                    buffer.lock().await.record_incomplete_capture();
                }
                if !capture.stdout_complete() {
                    stdout_buffer.lock().await.record_incomplete_capture();
                }
                if !capture.stderr_complete() {
                    stderr_buffer.lock().await.record_incomplete_capture();
                }
            }
            let artifact_task = if let Some(artifact) = artifact {
                if !capture_complete {
                    artifact.send(ArtifactMessage::Gap).await;
                }
                artifact.drain().await
            } else {
                None
            };
            output_closed.store(true, Ordering::Release);
            output_closed_notify.notify_waiters();
            // This worker owns finalization after consumers observe EOF.
            if let Some(task) = artifact_task {
                task.finish().await;
            }
        })
    }
}
