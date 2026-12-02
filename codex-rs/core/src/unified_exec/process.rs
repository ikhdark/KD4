#![allow(clippy::module_inception)]

#[path = "process_events.rs"]
pub(super) mod events;

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::Semaphore;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::command_output_artifact::capture::RawOutputArtifactTask;
use codex_exec_server::ExecProcess;
use codex_exec_server::ExecProcessEvent;
use codex_exec_server::ProcessSignal as ExecServerProcessSignal;
use codex_exec_server::StartedExecProcess;
use codex_exec_server::WriteStatus;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::exec_output::StreamOutput;
use codex_protocol::protocol::ExecOutputStream;
use codex_protocol::protocol::TruncationPolicy;
use codex_sandboxing::SandboxType;
use codex_utils_output_truncation::formatted_truncate_text;
use codex_utils_pty::ExecCommandSession;
use codex_utils_pty::ProcessSignal as PtyProcessSignal;
use codex_utils_pty::SpawnedPty;

use super::PendingSpawnRegistration;
use super::UNIFIED_EXEC_OUTPUT_MAX_TOKENS;
use super::UnifiedExecError;
use super::async_watcher::lagged_output_marker;
use super::head_tail_buffer::HeadTailBuffer;
use super::head_tail_buffer::StreamLayout;
use super::head_tail_buffer::split_valid_utf8_prefix_with_max;
use super::process_state::ProcessState;

const EARLY_EXIT_GRACE_PERIOD: Duration = Duration::from_millis(150);
const CONFIRMED_TERMINATION_TIMEOUT: Duration = Duration::from_secs(30);
// Increasing background durability grace must not extend foreground reads.
const RAW_OUTPUT_ARTIFACT_READINESS_TIMEOUT: Duration = Duration::from_secs(2);
const RAW_OUTPUT_ARTIFACT_QUEUE_CHUNKS: usize = 8;
const MISSING_LOCAL_EXIT_STATUS_MESSAGE: &str = "local process exit status channel closed";

pub(crate) trait SpawnLifecycle: std::fmt::Debug + Send + Sync {
    /// Returns file descriptors that must stay open across the child `exec()`.
    ///
    /// The returned descriptors must already be valid in the parent process and
    /// stay valid until `after_spawn()` runs, which is the first point where
    /// the parent may release its copies.
    fn inherited_fds(&self) -> Vec<i32> {
        Vec::new()
    }

    fn after_spawn(&mut self) {}

    fn owns_execution_resources(&self) -> bool {
        false
    }
}

pub(crate) type SpawnLifecycleHandle = Box<dyn SpawnLifecycle>;

/// Records process creation, so an owner can tell a definite pre-creation
/// failure from a possible start.
#[derive(Debug)]
pub(crate) struct ObservedSpawnLifecycle {
    spawned: Arc<AtomicBool>,
    _validation_resource: Option<crate::validation_resources::ValidationResourceLease>,
}

impl ObservedSpawnLifecycle {
    pub(crate) fn new(
        spawned: Arc<AtomicBool>,
        validation_resource: Option<crate::validation_resources::ValidationResourceLease>,
    ) -> Self {
        Self { spawned, _validation_resource: validation_resource }
    }
}

impl SpawnLifecycle for ObservedSpawnLifecycle {
    fn after_spawn(&mut self) {
        self.spawned.store(true, Ordering::Release);
    }

    fn owns_execution_resources(&self) -> bool {
        self._validation_resource.is_some()
    }
}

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
    gap: Option<&ProcessOutputGap>,
) {
    let (stdout, stderr) = match gap {
        Some(ProcessOutputGap::Capture(ExecOutputStream::Stdout)) => {
            (std::mem::take(&mut decoder.stdout), Vec::new())
        }
        Some(ProcessOutputGap::Capture(ExecOutputStream::Stderr)) => {
            (Vec::new(), std::mem::take(&mut decoder.stderr))
        }
        _ => (
            std::mem::take(&mut decoder.stdout),
            std::mem::take(&mut decoder.stderr),
        ),
    };
    if gap.is_none() && stdout.is_empty() && stderr.is_empty() {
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
        match gap {
            Some(ProcessOutputGap::Evicted(skipped)) => buffer.record_lagged_chunks(*skipped),
            Some(ProcessOutputGap::Capture(_)) => {
                buffer.record_output_seam();
                buffer.record_incomplete_capture();
            }
            None => {}
        }
    }
    if let Some(ProcessOutputGap::Evicted(skipped)) = gap {
        // Polling reports its lag count as a suffix. The completion snapshot
        // is independent of polling and needs its own notice.
        completion.push_display_notice(&lagged_output_marker(*skipped));
    }
}

async fn snapshot_retained_output(buffer: &OutputBuffer) -> (Vec<u8>, bool, StreamLayout) {
    let guard = buffer.lock().await;
    let bytes = guard.to_bytes_with_loss_notice(&[]);
    (bytes, guard.output_is_exact(), guard.stream_layout())
}

enum ArtifactMessage {
    Chunk(Arc<Vec<u8>>),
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
                    ArtifactMessage::Chunk(bytes) => {
                        RawOutputArtifactTask::write_chunk_off_executor(&mut task, &bytes).await;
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
                tracing::warn!(%error, "process artifact pipeline failed");
                None
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum ProcessOutputGap {
    Evicted(u64),
    Capture(ExecOutputStream),
}

#[derive(Clone, Debug)]
pub(super) enum ProcessOutputEvent {
    Chunk(ProcessOutputChunk),
    Gap(ProcessOutputGap),
}

#[derive(Clone, Debug)]
pub(crate) struct ProcessOutputChunk {
    pub(crate) stream: ExecOutputStream,
    pub(crate) bytes: Arc<Vec<u8>>,
}

impl ProcessOutputChunk {
    async fn publish(
        self,
        output_tx: &broadcast::Sender<ProcessOutputEvent>,
        output_notify: &Notify,
        output_progress: &watch::Sender<std::time::Instant>,
        artifact: Option<&ProcessArtifactCapture>,
    ) {
        let raw = if self.bytes.is_empty() {
            None
        } else {
            output_progress.send_replace(std::time::Instant::now());
            artifact.map(|capture| (capture, Arc::clone(&self.bytes)))
        };
        let _ = output_tx.send(ProcessOutputEvent::Chunk(self));
        output_notify.notify_waiters();
        if let Some((capture, bytes)) = raw {
            capture.send(ArtifactMessage::Chunk(bytes)).await;
        }
    }
}

/// Process-owned terminal output, retained independently of polling and live-event delivery.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProcessOutputSnapshot {
    pub(crate) process_duration: Option<Duration>,
    pub(crate) aggregated_output: Vec<u8>,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) aggregated_output_is_exact: bool,
    pub(crate) streams_are_exact: bool,
    /// Output closed before the streams were read, so they hold every byte.
    pub(crate) output_closed: bool,
    pub(super) aggregated_layout: StreamLayout,
    pub(crate) stdout_layout: StreamLayout,
    pub(crate) stderr_layout: StreamLayout,
}

impl ProcessOutputSnapshot {
    pub(super) fn display_output(&self) -> [Cow<'_, [u8]>; 3] {
        [
            self.aggregated_layout
                .display_bytes(&self.aggregated_output),
            self.stdout_layout.display_bytes(&self.stdout),
            self.stderr_layout.display_bytes(&self.stderr),
        ]
    }

    pub(crate) fn stream_chunks(&self, ranges: Option<&[std::ops::Range<u64>; 2]>) -> Option<[String; 2]> {
        if !self.streams_are_exact { return None; }
        let ranges = ranges?;
        if ranges.iter().try_fold(0u64, |total, range| total.checked_add(range.end.checked_sub(range.start)?))?
            > super::UNIFIED_EXEC_OUTPUT_MAX_BYTES as u64 { return None; }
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

/// Transport-specific process handle used by unified exec.
enum ProcessHandle {
    Local(Arc<ExecCommandSession>),
    ExecServer(Arc<dyn ExecProcess>),
}

#[derive(Clone)]
pub(super) struct ProcessTerminationOwner {
    pub(super) tasks: tokio_util::task::TaskTracker,
    pub(super) runtime: tokio::runtime::Handle,
}

type TerminalCompletionReceiver = watch::Receiver<Option<Result<(), String>>>;

#[derive(Clone, Copy)]
enum ValidationInterruption {
    ExplicitCancellation,
    ExecutorCancellation,
    LocalExitObservationLost,
}

/// Dropping a confirmation future is not a successful shutdown receipt.
struct TerminationAttempt<'a>(&'a UnifiedExecProcess);

impl Drop for TerminationAttempt<'_> {
    fn drop(&mut self) {
        self.0.state_tx.send_modify(|state| {
            if state.shutdown == Some(crate::tools::context::ExecShutdownStatus::CancellationRequested) {
                state.shutdown = Some(crate::tools::context::ExecShutdownStatus::ShutdownUncertain);
                state.shutdown_error = Some("shutdown confirmation was interrupted; process owner and recovery handles remain retained".into());
            }
        });
    }
}

/// Unified wrapper over directly spawned PTY sessions and exec-server-backed
/// processes.
pub(crate) struct UnifiedExecProcess {
    launch_observation: Option<codex_utils_pty::process_observation::ProcessObservationContext>,
    pub(crate) environment: std::sync::OnceLock<crate::session::turn_context::TurnEnvironment>,
    // Host-observed launch acknowledgement, before output readers or startup
    // reporting can wait. This is not an exact remote OS start timestamp.
    launch_observed_at: std::time::Instant,
    incarnation: std::sync::OnceLock<uuid::Uuid>,
    validation: std::sync::OnceLock<crate::validation::CommandValidation>,
    process_handle: ProcessHandle,
    termination_owner: std::sync::OnceLock<ProcessTerminationOwner>,
    output_tx: broadcast::Sender<ProcessOutputEvent>,
    output_progress: watch::Sender<std::time::Instant>,
    initial_output_rx: StdMutex<Option<broadcast::Receiver<ProcessOutputEvent>>>,
    output_buffer: OutputBuffer,
    completion_output_buffer: OutputBuffer,
    stdout_buffer: OutputBuffer,
    stderr_buffer: OutputBuffer,
    output_notify: Arc<Notify>,
    output_closed: Arc<AtomicBool>,
    output_closed_notify: Arc<Notify>,
    cancellation_token: CancellationToken,
    termination_requested: AtomicBool,
    validation_interruption: std::sync::OnceLock<ValidationInterruption>,
    silent_for_ms: AtomicU64,
    silence_notice_at: StdMutex<Option<std::time::Instant>>,
    stdin_closed: AtomicBool,
    termination_lock: Semaphore,
    output_drained: CancellationToken,
    interaction_lock: Arc<Mutex<()>>,
    interaction_requested: Arc<Notify>,
    state_tx: watch::Sender<ProcessState>,
    state_rx: watch::Receiver<ProcessState>,
    terminal_completion: StdMutex<Option<TerminalCompletionReceiver>>,
    native_validation_proof: std::sync::OnceLock<crate::validation_task::ExecCompilationProof>,
    output_shutdown: CancellationToken,
    raw_output_artifact: Option<Arc<Mutex<RawOutputArtifact>>>,
    raw_output_target: Option<RawOutputArtifact>,
    artifact_ready: CancellationToken,
    sandbox_type: SandboxType,
    _spawn_lifecycle: Arc<StdMutex<Option<SpawnLifecycleHandle>>>,
}

impl std::fmt::Debug for UnifiedExecProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnifiedExecProcess")
            .field("has_exited", &self.has_exited())
            .field("exit_code", &self.exit_code())
            .field("sandbox_type", &self.sandbox_type)
            .finish_non_exhaustive()
    }
}

impl UnifiedExecProcess {

    pub(super) fn start_stall_watchdog(self: &Arc<Self>, stall_timeout_ms: Option<u64>) {
        let Some(stall_timeout_ms) = stall_timeout_ms.filter(|timeout| *timeout != 0) else {
            return;
        };
        let mut progress = self.output_progress.subscribe();
        let cancelled = self.cancellation_token.clone();
        let process = Arc::downgrade(self);
        let watchdog = async move {
            let mut last_output_at = *progress.borrow_and_update();
            let timeout = Duration::from_millis(stall_timeout_ms);
            let deadline = tokio::time::sleep_until(tokio::time::Instant::from_std(last_output_at) + timeout);
            tokio::pin!(deadline);
            let mut notice_armed = true;
            loop {
                tokio::select! {
                    biased;
                    _ = cancelled.cancelled() => return,
                    changed = progress.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        last_output_at = *progress.borrow_and_update();
                        if let Some(process) = process.upgrade() {
                            process.silent_for_ms.store(0, Ordering::Release);
                            *process.silence_notice_at.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                        }
                        deadline.as_mut().reset(tokio::time::Instant::from_std(last_output_at) + timeout);
                        notice_armed = true;
                    }
                    _ = &mut deadline, if notice_armed => {
                        let Some(process) = process.upgrade() else {
                            return;
                        };
                        if process.has_exited() || process.termination_was_requested() {
                            return;
                        }
                        let mut output_buffer = process.output_buffer.lock().await;
                        if cancelled.is_cancelled() {
                            return;
                        }
                        if progress.has_changed().unwrap_or(true) {
                            continue;
                        }
                        notice_armed = false;
                        // One notice per silent interval; only real output re-arms it.
                        // Keep diagnostics out of stdout/stderr and the retained artifact.
                        process.silent_for_ms.store(stall_timeout_ms, Ordering::Release);
                        *process.silence_notice_at.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(last_output_at);
                        let message = format!(
                            "\n[harness: no output observed for {stall_timeout_ms} milliseconds; process exit not observed, termination not requested. Resume this session; do not restart the command.]\n"
                        );
                        output_buffer.push_display_notice(message.as_bytes());
                        drop(output_buffer);
                        process.output_notify.notify_waiters();
                        process.interaction_requested.notify_waiters();
                    }
                }
            }
        };
        // An idle observer owns no shutdown-barrier slot.
        if let Some(owner) = self.termination_owner.get() {
            owner.runtime.spawn(watchdog);
        } else {
            tokio::spawn(watchdog);
        }
    }


    pub(super) fn set_termination_owner(&self, owner: ProcessTerminationOwner) {
        let _ = self.termination_owner.set(owner);
    }

    pub(super) fn set_validation(&self, context: Option<crate::validation::CommandValidation>) {
        if let Some(context) = context {
            let _ = self.validation.set(context);
        }
    }

    pub(super) fn validation(&self) -> Option<crate::validation::CommandValidation> {
        self.validation.get().cloned()
    }
    pub(super) fn environment_receipt(&self) -> Option<codex_utils_pty::process_observation::ProcessStartSnapshot> {
        self.launch_observation.as_ref().map(|context| context.snapshot())
    }

    fn new(
        process_handle: ProcessHandle,
        sandbox_type: SandboxType,
        spawn_lifecycle: Option<SpawnLifecycleHandle>,
        raw_output_artifact: Option<RawOutputArtifact>,
    ) -> Self {
        let launch_observed_at = std::time::Instant::now();
        let output_buffer = Arc::new(Mutex::new(HeadTailBuffer::streamed()));
        let completion_output_buffer = Arc::new(Mutex::new(HeadTailBuffer::default()));
        let stdout_buffer = Arc::new(Mutex::new(HeadTailBuffer::default()));
        let stderr_buffer = Arc::new(Mutex::new(HeadTailBuffer::default()));
        let output_notify = Arc::new(Notify::new());
        let output_closed = Arc::new(AtomicBool::new(false));
        let output_closed_notify = Arc::new(Notify::new());
        let cancellation_token = CancellationToken::new();
        let output_drained = CancellationToken::new();
        let (output_tx, output_rx) = broadcast::channel(64);
        let (output_progress, _) = watch::channel(launch_observed_at);
        let (state_tx, state_rx) = watch::channel(ProcessState::default());
        let owns_execution_resources = spawn_lifecycle.as_ref()
            .is_some_and(|lifecycle| lifecycle.owns_execution_resources());
        let spawn_lifecycle = Arc::new(StdMutex::new(spawn_lifecycle));
        if owns_execution_resources {
            let lifecycle = Arc::clone(&spawn_lifecycle);
            let mut state = state_rx.clone();
            let closed = Arc::clone(&output_closed);
            let closed_notify = Arc::clone(&output_closed_notify);
            // Retained process handles outlive execution for output recovery.
            // Release only after native exit AND output custody have settled,
            // without waiting for those retained handles to be dropped.
            tokio::spawn(async move {
                loop {
                    let output_ready = closed_notify.notified();
                    tokio::pin!(output_ready);
                    output_ready.as_mut().enable();
                    let exited = {
                        let state = state.borrow();
                        state.has_exited && !matches!(state.shutdown,
                            Some(crate::tools::context::ExecShutdownStatus::CancellationRequested
                                | crate::tools::context::ExecShutdownStatus::ShutdownUncertain))
                    };
                    let drained = closed.load(Ordering::Acquire);
                    if exited && drained {
                        let released = lifecycle.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner).take();
                        drop(released);
                        break;
                    }
                    tokio::select! {
                        _ = output_ready, if !drained => {},
                        changed = state.changed(), if !exited => {
                            if changed.is_err() {
                                // Lost observation is not a proven child exit.
                                // Keep resource custody rather than admit an
                                // overlapping test with an unknown live owner.
                                std::future::pending::<()>().await;
                            }
                        },
                    }
                }
            });
        }

        Self {
            launch_observed_at,
            launch_observation: codex_utils_pty::process_observation::ProcessObservationContext::current(),
            environment: std::sync::OnceLock::new(),
            validation: std::sync::OnceLock::new(),
            incarnation: std::sync::OnceLock::new(),
            process_handle,
            termination_owner: std::sync::OnceLock::new(),
            output_tx,
            output_progress,
            initial_output_rx: StdMutex::new(Some(output_rx)),
            output_buffer,
            completion_output_buffer,
            stdout_buffer,
            stderr_buffer,
            output_notify,
            output_closed,
            output_closed_notify,
            cancellation_token,
            termination_requested: AtomicBool::new(false),
            validation_interruption: std::sync::OnceLock::new(),
            silent_for_ms: AtomicU64::new(0),
            silence_notice_at: StdMutex::new(None),
            stdin_closed: AtomicBool::new(false),
            termination_lock: Semaphore::new(1),
            output_drained,
            interaction_lock: Arc::new(Mutex::new(())),
            interaction_requested: Arc::new(Notify::new()),
            state_tx,
            state_rx,
            terminal_completion: StdMutex::new(None),
            native_validation_proof: std::sync::OnceLock::new(),
            output_shutdown: CancellationToken::new(),
            raw_output_target: raw_output_artifact.clone(),
            raw_output_artifact: raw_output_artifact.map(|artifact| Arc::new(Mutex::new(artifact))),
            artifact_ready: CancellationToken::new(),
            sandbox_type,
            _spawn_lifecycle: spawn_lifecycle,
        }
    }

    pub(super) fn register_terminal_completion(&self) -> watch::Sender<Option<Result<(), String>>> {
        let (sender, receiver) = watch::channel(None);
        let previous = self
            .terminal_completion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(receiver);
        assert!(previous.is_none(), "a process has only one exit watcher");
        sender
    }

    pub(super) fn terminal_completion_is_ready(&self) -> bool {
        self.terminal_completion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_none_or(|receiver| receiver.borrow().is_some())
    }

    pub(super) async fn wait_for_terminal_completion(&self) -> Result<(), String> {
        self.release_finished_execution_resources();
        let receiver = self
            .terminal_completion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(mut receiver) = receiver else {
            // A short-lived process is finalized directly by process_manager.
            return Ok(());
        };
        let result = receiver.wait_for(Option::is_some).await.map_err(|_| {
            "unified exec exit watcher closed before terminal finalization".to_string()
        })?;
        self.release_finished_execution_resources();
        result
            .clone()
            .ok_or_else(|| "unified exec terminal completion is missing".to_string())?
    }

    fn release_finished_execution_resources(&self) {
        // An exited root cannot release its execution lease while tree cleanup
        // is still pending or uncertain; match the background lifecycle owner.
        if self.has_exited() && !self.shutdown_is_pending() && self.output_closed.load(Ordering::Acquire) {
            let released = self._spawn_lifecycle.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner).take();
            drop(released);
        }
    }

    pub(super) fn set_stdin_enabled(&self, enabled: bool) {
        self.stdin_closed.store(!enabled, Ordering::Release);
    }

    pub(super) async fn close_stdin(&self) -> Result<(), UnifiedExecError> {
        // Commit before awaiting: cancellation must not reopen input or permit
        // later writes while an already-requested close continues at its owner.
        self.stdin_closed.store(true, Ordering::Release);
        match &self.process_handle {
            ProcessHandle::Local(handle) => handle.close_stdin_ordered().await
                .map_err(|error| UnifiedExecError::CloseStdin { message: error.to_string() }),
            ProcessHandle::ExecServer(handle) => match handle.close_stdin().await {
                Ok(response) if matches!(response.status, WriteStatus::Accepted | WriteStatus::StdinClosed) => Ok(()),
                Ok(response) => Err(UnifiedExecError::CloseStdin {
                    message: format!("executor returned {:?}; EOF is unconfirmed", response.status),
                }),
                Err(error) => Err(UnifiedExecError::CloseStdin { message: error.to_string() }),
            },
        }
    }

    pub(super) async fn write(&self, data: &[u8]) -> Result<(), UnifiedExecError> {
        if self.stdin_closed.load(Ordering::Acquire) {
            return Err(UnifiedExecError::StdinClosed);
        }
        match &self.process_handle {
            ProcessHandle::Local(process_handle) => process_handle
                .writer_sender()
                .send_slice(data)
                .await
                .map_err(|error| match error {
                    codex_utils_pty::StdinSendError::Closed(()) => {
                        self.stdin_closed.store(true, Ordering::Release);
                        UnifiedExecError::StdinClosed
                    }
                    codex_utils_pty::StdinSendError::TooLarge { actual, limit, .. } => {
                        UnifiedExecError::StdinInputTooLarge { actual, limit }
                    }
                }),
            ProcessHandle::ExecServer(process_handle) => {
                match process_handle.write(data.to_vec()).await {
                    Ok(response) => match response.status {
                        WriteStatus::Accepted => Ok(()),
                        WriteStatus::StdinClosed => {
                            self.stdin_closed.store(true, Ordering::Release);
                            Err(UnifiedExecError::StdinClosed)
                        }
                        WriteStatus::UnknownProcess => Err(UnifiedExecError::process_failed(
                            "remote executor no longer recognizes the process; exit is unconfirmed"
                                .to_string(),
                        )),
                        WriteStatus::Starting => Err(UnifiedExecError::WriteToStdin),
                    },
                    Err(err) => Err(UnifiedExecError::process_failed(err.to_string())),
                }
            }
        }
    }

    /// Whether an abandoned `write` is known to have queued nothing.
    pub(super) fn cancelled_write_is_unsent(&self) -> bool {
        match &self.process_handle {
            // Local write has no await after queue admission. Cancelling a
            // pending mpsc send cannot have delivered any of this message.
            ProcessHandle::Local(_) => true,
            ProcessHandle::ExecServer(process) => process.cancelled_write_is_unsent(),
        }
    }

    pub(super) fn output_handles(&self) -> OutputHandles {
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

    pub(super) fn output_is_closed(&self) -> bool {
        self.output_closed.load(Ordering::Acquire)
    }

    pub(super) fn take_output_receiver(&self) -> Option<broadcast::Receiver<ProcessOutputEvent>> {
        self.initial_output_rx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    pub(super) fn cancellation_token(&self) -> CancellationToken {
        self.cancellation_token.clone()
    }

    pub(super) fn output_drained_token(&self) -> CancellationToken {
        self.output_drained.clone()
    }

    pub(super) fn interaction_lock(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.interaction_lock)
    }

    pub(super) fn interaction_requested(&self) -> Arc<Notify> {
        Arc::clone(&self.interaction_requested)
    }



    pub(super) async fn raw_output_artifact(&self) -> Option<RawOutputArtifact> {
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
    pub(super) fn try_raw_output_artifact(&self) -> Option<RawOutputArtifact> {
        let artifact = self.raw_output_artifact.as_ref()?.try_lock().ok()?;
        (!artifact.is_pending()).then(|| artifact.clone())
    }

    pub(super) fn output_reference(&self) -> serde_json::Value {
        let artifact = self.raw_output_artifact.as_ref().and_then(|artifact| artifact.try_lock().ok());
        let mut reference = RawOutputArtifact::output_reference(artifact.as_deref());
        if artifact.is_none() {
            reference["retrieval_availability"] = "unknown".into();
        }
        reference
    }


    pub(super) async fn snapshot_completion_output(&self) -> ProcessOutputSnapshot {
        // Only closure observed before the reads proves no byte is still due.
        let output_closed = self.output_is_closed();
        let (aggregated_output, aggregated_output_is_exact, aggregated_layout) =
            snapshot_retained_output(&self.completion_output_buffer).await;
        let (stdout, stdout_exact, stdout_layout) =
            snapshot_retained_output(&self.stdout_buffer).await;
        let (stderr, stderr_exact, stderr_layout) =
            snapshot_retained_output(&self.stderr_buffer).await;
        ProcessOutputSnapshot {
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

    pub(super) async fn snapshot_tool_output(&self, tty: bool) -> Arc<ProcessOutputSnapshot> {
        let mut snapshot = self.snapshot_completion_output().await;
        // A PTY merges streams; pipe-backed local and exec-server processes do not.
        snapshot.streams_are_exact &= !tty
            && snapshot.output_closed
            && self.state_rx.borrow().failure_message.is_none();
        Arc::new(snapshot)
    }

    pub(super) async fn stream_chunks(&self, ranges: Option<&[std::ops::Range<u64>; 2]>, tty: bool) -> Option<[String; 2]> {
        if tty { return None; }
        let ranges = ranges?;
        if ranges.iter().try_fold(0u64, |total, range| total.checked_add(range.end.checked_sub(range.start)?))?
            > super::UNIFIED_EXEC_OUTPUT_MAX_BYTES as u64 { return None; }
        let stdout = self.stdout_buffer.lock().await.stream_text(&ranges[0])?;
        let stderr = self.stderr_buffer.lock().await.stream_text(&ranges[1])?;
        Some([stdout, stderr])
    }

    /// Bind the manager-issued identity before making the process observable as
    /// a managed handle. An already observed identity must never change.
    pub(super) fn bind_managed_incarnation(&self, incarnation: uuid::Uuid) {
        assert!(
            self.incarnation.set(incarnation).is_ok(),
            "managed process incarnation must be bound before its first observation"
        );
    }

    pub(super) fn incarnation(&self) -> uuid::Uuid {
        // Unmanaged processes, including short-lived commands, retain a v4 UUID.
        *self.incarnation.get_or_init(uuid::Uuid::new_v4)
    }

    /// Ready-only terminal observation for packet emission. A busy owner,
    /// unfinished writer or failed terminal receipt remains on the polling path.
    pub(super) fn try_terminal_output(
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
        let exact = |buffer: &HeadTailBuffer| buffer.output_is_exact();
        Some((Arc::new(ProcessOutputSnapshot {
            process_duration: state.exit_observed_at.map(|at| at.saturating_duration_since(self.launch_observed_at)),
            aggregated_output: aggregated.to_bytes_with_loss_notice(&[]),
            stdout: stdout.to_bytes_with_loss_notice(&[]),
            stderr: stderr.to_bytes_with_loss_notice(&[]),
            aggregated_output_is_exact: exact(&aggregated),
            streams_are_exact: !tty && exact(&stdout) && exact(&stderr) && state.failure_message.is_none(),
            output_closed: true,
            aggregated_layout: aggregated.stream_layout(),
            stdout_layout: stdout.stream_layout(),
            stderr_layout: stderr.stream_layout(),
        }), artifact))
    }

    pub(super) fn has_exited(&self) -> bool {
        let state = self.state_rx.borrow().clone();
        let exited = match &self.process_handle {
            ProcessHandle::Local(process_handle) => state.has_exited || process_handle.has_exited(),
            ProcessHandle::ExecServer(_) => state.has_exited,
        };
        if exited && state.exit_observed_at.is_none() {
            self.state_tx.send_if_modified(|state| {
                if state.exit_observed_at.is_some() {
                    return false;
                }
                state.exit_observed_at = Some(std::time::Instant::now());
                true
            });
        }
        exited
    }

    pub(super) fn observed_lifetime(&self) -> Option<Duration> {
        self.has_exited();
        self.state_rx
            .borrow()
            .exit_observed_at
            .map(|exited_at| exited_at.saturating_duration_since(self.launch_observed_at))
    }

    pub(super) fn exit_code(&self) -> Option<i32> {
        let state = self.state_rx.borrow().clone();
        match &self.process_handle {
            ProcessHandle::Local(process_handle) => {
                state.exit_code.or_else(|| process_handle.exit_code())
            }
            ProcessHandle::ExecServer(_) => state.exit_code,
        }
    }

    pub(super) fn finish_termination(&self) {
        match &self.process_handle {
            ProcessHandle::Local(process_handle) => {
                // Closing the PTY helpers drops the output senders. Let the output task observe
                // that closure so it can finalize the raw-output artifact before publishing the
                // output-closed lifecycle signal.
                if process_handle.termination_is_confirmed() {
                    process_handle.finish();
                } else {
                    // Root exit and the output grace deadline do not prove
                    // that the native tree is empty. Keep cleanup control for
                    // stored-process shutdown, releasing it only on the native
                    // empty-tree observation used by replay retirement.
                    process_handle.finish_for_replay();
                }
            }
            ProcessHandle::ExecServer(_) => {
                // The output worker owns artifact finalization and publishes
                // output closure only after the retained bytes are durable.
                self.output_shutdown.cancel();
            }
        }
        self.cancellation_token.cancel();
    }

    pub(super) fn terminate(&self) {
        self.termination_requested.store(true, Ordering::Release);
        match &self.process_handle {
            ProcessHandle::Local(process_handle) => {
                process_handle.schedule_termination();
                self.cancellation_token.cancel();
            }
            ProcessHandle::ExecServer(process_handle) => {
                let process_handle = Arc::clone(process_handle);
                let termination = async move {
                    if let Err(error) = process_handle.terminate().await {
                        process_handle.record_unresolved_termination(&error.to_string());
                        tracing::warn!(%error, "failed to terminate remote unified-exec process");
                    }
                };
                if let Some(owner) = self.termination_owner.get() {
                    owner.tasks.spawn_on(termination, &owner.runtime);
                } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    // Standalone processes have no session cleanup owner.
                    runtime.spawn(termination);
                } else {
                    tracing::warn!("remote process termination has no runtime owner");
                }
            }
        }
    }

    pub(super) async fn terminate_confirmed(&self) -> Result<(), UnifiedExecError> {
        self.request_cancellation();
        tokio::time::timeout(CONFIRMED_TERMINATION_TIMEOUT, async {
            let _termination_permit = self.termination_lock.acquire().await.map_err(|_| {
                UnifiedExecError::process_failed("termination gate is closed".to_string())
            })?;
            if self.shutdown_status() == Some(crate::tools::context::ExecShutdownStatus::ShutdownConfirmed) {
                return Ok(());
            }
            self.termination_requested.store(true, Ordering::Release);
            self.state_tx.send_modify(|state| {
                state.shutdown = Some(crate::tools::context::ExecShutdownStatus::CancellationRequested);
                state.shutdown_error = None;
            });
            let _attempt = TerminationAttempt(self);
            let result = self.terminate_confirmed_inner().await;
            self.state_tx.send_modify(|state| {
                state.shutdown = Some(if result.is_ok() {
                    crate::tools::context::ExecShutdownStatus::ShutdownConfirmed
                } else {
                    crate::tools::context::ExecShutdownStatus::ShutdownUncertain
                });
                state.shutdown_error = result.as_ref().err().map(ToString::to_string);
            });
            result
        }).await.map_err(|_| UnifiedExecError::process_failed(format!(
            "shutdown uncertain: timed out confirming process-tree termination after {CONFIRMED_TERMINATION_TIMEOUT:?}; owner and recovery handles retained"
        )))?
    }

    async fn terminate_confirmed_inner(&self) -> Result<(), UnifiedExecError> {
        // Even an exited root can leave live descendants in the retained job.
        match &self.process_handle {
            ProcessHandle::Local(process_handle) => {
                let termination_handle = Arc::clone(process_handle);
                tokio::task::spawn_blocking(move || termination_handle.request_terminate())
                    .await
                    .map_err(|err| {
                        UnifiedExecError::process_failed(format!(
                            "process termination worker failed: {err}"
                        ))
                    })?
                    .map_err(|err| UnifiedExecError::process_failed(err.to_string()))?;

                let mut state_rx = self.state_rx.clone();
                while !self.has_exited() {
                    if process_handle.exit_observation_lost() {
                        return Err(UnifiedExecError::process_failed(
                            MISSING_LOCAL_EXIT_STATUS_MESSAGE.to_string(),
                        ));
                    }
                    state_rx.changed().await.map_err(|_| {
                        UnifiedExecError::process_failed(
                            "process state channel closed before termination was confirmed"
                                .to_string(),
                        )
                    })?;
                }
                if !process_handle.termination_is_confirmed() {
                    self.finish_termination();
                    return Err(UnifiedExecError::process_failed(
                        "shutdown uncertain: native cancellation and root exit do not confirm tree shutdown".to_string(),
                    ));
                }
            }
            ProcessHandle::ExecServer(process_handle) => {
                process_handle
                    .terminate()
                    .await
                    .map_err(|err| UnifiedExecError::process_failed(err.to_string()))?;
            }
        }
        self.signal_exit(self.exit_code());
        self.finish_termination();
        Ok(())
    }

    /// An interrupt is not a termination request: the process may handle it and
    /// keep running, so stall notices and observations stay live.
    pub(super) async fn interrupt(&self) -> Result<(), UnifiedExecError> {
        match &self.process_handle {
            ProcessHandle::Local(process_handle) => {
                let process_handle = Arc::clone(process_handle);
                tokio::task::spawn_blocking(move || {
                    process_handle.signal(PtyProcessSignal::Interrupt)
                })
                .await
                .map_err(|err| {
                    UnifiedExecError::process_failed(format!(
                        "process interrupt worker failed: {err}"
                    ))
                })?
                .map_err(|err| UnifiedExecError::process_failed(err.to_string()))
            }
            ProcessHandle::ExecServer(process_handle) => process_handle
                .signal(ExecServerProcessSignal::Interrupt)
                .await
                .map_err(|err| UnifiedExecError::process_failed(err.to_string())),
        }
    }

    pub(super) fn session_capabilities(
        &self,
        tty: bool,
    ) -> crate::tools::context::ExecSessionCapabilities {
        let running = !self.has_exited();
        // Non-PTY Windows and remote backends do not guarantee interrupt
        // delivery. Never advertise a speculative Ctrl-C operation.
        let interrupt =
            tty || matches!(&self.process_handle, ProcessHandle::Local(_)) && !cfg!(windows);
        let silent_for_ms = self.silent_for_ms.load(Ordering::Acquire);
        let silent_for_ms = if silent_for_ms == 0 { 0 } else {
            self.silence_notice_at.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                .map_or(silent_for_ms, |at| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX))
        };
        crate::tools::context::ExecSessionCapabilities {
            incarnation: self.incarnation(),
            output_drained: self.output_is_closed(),
            stdin: running && !self.shutdown_is_pending() && !self.stdin_closed.load(Ordering::Acquire),
            close_stdin: !tty,
            interrupt: running && !self.shutdown_is_pending() && interrupt,
            cancellation: running || self.shutdown_is_pending() || !self.output_closed.load(Ordering::Acquire),
            polling: true,
            shutdown: self.shutdown_status(),
            observation: (silent_for_ms != 0).then_some(
                crate::tools::context::ExecSilenceObservation {
                    silent_for_ms,
                    reason: crate::tools::context::ExecObservationReason::NoOutputObserved,
                    process_exited: !running,
                    termination_requested: self.termination_was_requested(),
                },
            ),
        }
    }

    pub(super) fn termination_was_requested(&self) -> bool {
        self.termination_requested.load(Ordering::Acquire)
    }

    /// Called while the manager still holds its store gate, before handing
    /// confirmation to an async worker. Retirement cannot race that handoff.
    pub(super) fn request_cancellation(&self) {
        self.request_cancellation_inner(None);
    }

    pub(super) fn request_validation_cancellation(&self) {
        self.request_cancellation_inner(Some(ValidationInterruption::ExplicitCancellation));
    }

    pub(super) fn request_executor_cancellation(&self) {
        self.request_cancellation_inner(Some(ValidationInterruption::ExecutorCancellation));
    }

    fn request_cancellation_inner(&self, interruption: Option<ValidationInterruption>) {
        let was_live = interruption.is_some() && !self.has_exited();
        self.termination_requested.store(true, Ordering::Release);
        self.state_tx.send_if_modified(|state| {
            if state.shutdown.is_some() { return false; }
            if was_live && !state.has_exited && !state.sandbox_denied
                && state.failure_message.is_none()
                && let Some(interruption) = interruption
            {
                let _ = self.validation_interruption.set(interruption);
            }
            state.shutdown = Some(crate::tools::context::ExecShutdownStatus::CancellationRequested);
            true
        });
    }

    /// A root exit, a cancellation request or a failed observer alone is not
    /// retry authority. Wait briefly for the native process-tree owner when its
    /// output can close just before it publishes the verified shutdown.
    pub(super) async fn confirmed_validation_interruption(&self) -> bool {
        use crate::tools::context::ExecShutdownStatus;
        let Some(interruption) = self.validation_interruption.get().copied() else {
            return false;
        };
        let mut state = self.state_rx.clone();
        tokio::time::timeout(CONFIRMED_TERMINATION_TIMEOUT, async {
            let Ok(state) = state
                .wait_for(|state| state.shutdown != Some(ExecShutdownStatus::CancellationRequested))
                .await
            else {
                return false;
            };
            state.shutdown == Some(ExecShutdownStatus::ShutdownConfirmed)
                && state.has_exited
                && !state.sandbox_denied
                && match interruption {
                    ValidationInterruption::ExplicitCancellation => {
                        state.exit_code != Some(0) && state.failure_message.is_none()
                    }
                    // The executor's typed cancellation branch also sets its
                    // existing compatibility failure message.
                    ValidationInterruption::ExecutorCancellation => state.exit_code != Some(0),
                    ValidationInterruption::LocalExitObservationLost => {
                        state.exit_code.is_none()
                    }
                }
        }).await.unwrap_or(false)
    }

    pub(super) fn native_validation_passed(&self) -> bool {
        let state = self.state_rx.borrow();
        state.has_exited && state.exit_code == Some(0) && state.shutdown.is_none()
            && state.failure_message.is_none() && !state.sandbox_denied
    }

    pub(super) fn retain_native_validation_proof(
        &self,
        proof: crate::validation_task::ExecCompilationProof,
    ) {
        let inserted = self.native_validation_proof.set(proof).is_ok();
        debug_assert!(inserted, "only the original exit watcher can publish validation proof");
    }

    pub(super) fn attach_native_validation_proof(
        &self,
        response: &mut crate::tools::context::ExecCommandToolOutput,
    ) {
        if self.native_validation_passed() && response.process_id.is_none()
            && response.process_exited && response.exit_code == Some(0) && response.error.is_none()
            && response.process_output.as_ref().is_some_and(|output| {
                output.output_closed && output.aggregated_output_is_exact && output.streams_are_exact
            })
            && let Some(proof) = self.native_validation_proof.get()
        {
            proof.attach(response);
        }
    }

    pub(super) fn shutdown_status(&self) -> Option<crate::tools::context::ExecShutdownStatus> {
        self.state_rx.borrow().shutdown
    }

    pub(super) fn shutdown_error(&self) -> Option<String> {
        self.state_rx.borrow().shutdown_error.clone()
    }

    pub(super) fn shutdown_is_pending(&self) -> bool {
        matches!(self.shutdown_status(), Some(
            crate::tools::context::ExecShutdownStatus::CancellationRequested
                | crate::tools::context::ExecShutdownStatus::ShutdownUncertain
        ))
    }

    pub(super) async fn fail_and_terminate(&self, message: String) -> Result<(), UnifiedExecError> {
        self.state_tx.send_if_modified(|state| {
            if state.failure_message.is_some() {
                return false;
            }
            state.failure_message = Some(message);
            true
        });
        self.terminate_confirmed().await
    }

    pub(super) async fn snapshot_output(&self) -> Vec<u8> {
        let buffer = self.output_buffer.lock().await;
        let raw = buffer.to_bytes_with_loss_notice(&[]);
        match buffer.display_bytes(&raw) {
            Cow::Borrowed(_) => raw,
            Cow::Owned(projected) => projected,
        }
    }


    pub(super) fn failure_message(&self) -> Option<String> {
        self.state_rx.borrow().failure_message.clone()
    }

    async fn check_for_executor_sandbox_denial(&self) -> Result<(), UnifiedExecError> {
        if self.has_exited() {
            let closed = self.output_closed_notify.notified();
            tokio::pin!(closed);
            closed.as_mut().enable();
            if !self.output_is_closed() {
                let _ = tokio::time::timeout(
                    Duration::from_millis(crate::exec::IO_DRAIN_TIMEOUT_MS),
                    closed,
                )
                .await;
            }
        } else {
            let _ = tokio::time::timeout(Duration::from_millis(20), self.output_notify.notified())
                .await;
        }

        let aggregated = self.snapshot_output().await;
        let aggregated_text = String::from_utf8_lossy(&aggregated);
        self.check_for_sandbox_denial_with_text(&aggregated_text)
            .await?;

        Ok(())
    }

    pub(super) async fn check_for_sandbox_denial_with_text(
        &self,
        text: &str,
    ) -> Result<(), UnifiedExecError> {
        // KD4 never sandboxes local processes; only an executor peer that
        // explicitly reports a denial can produce this compatibility error.
        let executor_reported_denial = self.state_rx.borrow().sandbox_denied;
        if !self.has_exited() || !executor_reported_denial {
            return Ok(());
        }

        let exit_code = self.exit_code().unwrap_or(-1);
        let exec_output = ExecToolCallOutput {
            exit_code,
            stderr: StreamOutput::new(text.to_string()),
            aggregated_output: StreamOutput::new(text.to_string()),
            ..Default::default()
        };
        let snippet = formatted_truncate_text(
            text,
            TruncationPolicy::Tokens(UNIFIED_EXEC_OUTPUT_MAX_TOKENS),
        );
        let message = if snippet.is_empty() {
            format!("Process exited with code {exit_code}")
        } else {
            snippet
        };
        Err(UnifiedExecError::sandbox_denied_with_artifact(
            message,
            exec_output,
            self.raw_output_artifact().await,
        ))
    }

    pub(super) async fn from_spawned(
        spawned: SpawnedPty,
        sandbox_type: SandboxType,
        spawn_lifecycle: SpawnLifecycleHandle,
        raw_output_artifact: Option<RawOutputArtifact>,
        pending_spawns: &PendingSpawnRegistration,
    ) -> Result<Arc<Self>, UnifiedExecError> {
        let SpawnedPty {
            session: process_handle,
            stdout_rx,
            stderr_rx,
            mut exit_rx,
        } = spawned;
        let capture = process_handle.output_capture();
        let managed = Self::new(
            ProcessHandle::Local(Arc::new(process_handle)),
            sandbox_type,
            Some(spawn_lifecycle),
            raw_output_artifact,
        );
        let output_handles = managed.output_handles();
        // Output completion is tracked by closure/drain signals; detach the task.
        drop(Self::spawn_local_output_task(
            stdout_rx,
            stderr_rx,
            capture,
            output_handles,
            managed.output_tx.clone(),
            managed.output_progress.clone(),
            managed.raw_output_artifact.clone(),
            managed.artifact_ready.clone(),
            managed.raw_output_target.clone(),
        ));
        let managed = Arc::new(managed);
        pending_spawns.register(Arc::clone(&managed));

        match exit_rx.try_recv() {
            Ok(exit_code) => {
                managed.signal_exit(Some(exit_code));
                managed.finish_termination();
                // Only remote executors report typed denials. The manager
                // owns ordinary local output observation, including fast exits.
                return Ok(managed);
            }
            Err(TryRecvError::Closed) => {
                managed.signal_exit_failure(MISSING_LOCAL_EXIT_STATUS_MESSAGE.to_string());
                // Observation loss is not root exit. Keep native termination
                // custody with pending startup cleanup instead of releasing it.
                return Err(UnifiedExecError::process_failed(
                    MISSING_LOCAL_EXIT_STATUS_MESSAGE.to_string(),
                ));
            }
            Err(TryRecvError::Empty) => {}
        }

        let mut state_rx = managed.state_rx.clone();
        tokio::spawn({
            let managed = Arc::clone(&managed);
            async move {
                match exit_rx.await {
                    Ok(exit_code) => {
                        managed.signal_exit(Some(exit_code));
                        // The waiter independently owns the native console.
                        // Session release closes input and schedules native close
                        // without waiting on the blocking pool.
                        #[cfg(windows)]
                        if let ProcessHandle::Local(process_handle) = &managed.process_handle {
                            process_handle.release_pty_after_exit();
                        }
                    }
                    Err(_) => {
                        managed.signal_exit_failure(MISSING_LOCAL_EXIT_STATUS_MESSAGE.to_string())
                    }
                }
            }
        });

        // Ordinary commands are observed by the manager's output/deadline
        // wait. Keep the early exit-status grace only for sandboxed launches.
        if sandbox_type == SandboxType::None {
            return Ok(managed);
        }

        match tokio::time::timeout(EARLY_EXIT_GRACE_PERIOD, async {
            state_rx
                .wait_for(|state| state.has_exited)
                .await
                .map(|_| ())
        })
        .await
        {
            Ok(Ok(())) => {
                managed.finish_termination();
                if let Some(message) = managed.failure_message() {
                    return Err(UnifiedExecError::process_failed(message));
                }
                return Ok(managed);
            }
            Ok(Err(_)) => {
                managed.finish_termination();
                return Err(UnifiedExecError::process_failed(
                    MISSING_LOCAL_EXIT_STATUS_MESSAGE.to_string(),
                ));
            }
            Err(_) => {}
        }

        Ok(managed)
    }

    pub(super) async fn from_exec_server_started(
        started: StartedExecProcess,
        raw_output_artifact: Option<RawOutputArtifact>,
        pending_spawns: &PendingSpawnRegistration,
    ) -> Result<Arc<Self>, UnifiedExecError> {
        let process_handle = ProcessHandle::ExecServer(Arc::clone(&started.process));
        let managed = Self::new(
            process_handle,
            SandboxType::None,
            /*spawn_lifecycle*/ None,
            raw_output_artifact,
        );
        let output_handles = managed.output_handles();
        // Shutdown and output closure remain owned by their existing signals.
        drop(Self::spawn_exec_server_output_task(
            started,
            output_handles,
            managed.output_tx.clone(),
            managed.output_progress.clone(),
            managed.state_tx.clone(),
            managed.raw_output_artifact.clone(),
            managed.artifact_ready.clone(),
            managed.raw_output_target.clone(),
            managed.output_shutdown.clone(),
        ));
        let managed = Arc::new(managed);
        pending_spawns.register(Arc::clone(&managed));

        let state = managed.state_rx.borrow().clone();
        if state.has_exited || state.failure_message.is_some() {
            managed.check_for_executor_sandbox_denial().await?;
        }

        Ok(managed)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_exec_server_output_task(
        started: StartedExecProcess,
        output_handles: OutputHandles,
        output_tx: broadcast::Sender<ProcessOutputEvent>,
        output_progress: watch::Sender<std::time::Instant>,
        state_tx: watch::Sender<ProcessState>,
        raw_output_artifact: Option<Arc<Mutex<RawOutputArtifact>>>,
        artifact_ready: CancellationToken,
        raw_output_target: Option<RawOutputArtifact>,
        output_shutdown: CancellationToken,
    ) -> JoinHandle<()> {
        let OutputHandles {
            output_buffer,
            completion_output_buffer,
            stdout_buffer,
            stderr_buffer,
            output_notify,
            output_closed,
            output_closed_notify,
            cancellation_token,
        } = output_handles;
        let process = started.process;
        let mut events = process.subscribe_events();
        tokio::spawn(async move {
            let artifact = ProcessArtifactCapture::spawn(
                raw_output_artifact,
                artifact_ready,
                raw_output_target,
            );
            let mut last_seq: u64 = 0;
            let mut exit_known = false;
            let mut replay = std::collections::VecDeque::new();
            let mut capture_closed = false;
            let mut decoder = AggregateOutputDecoder::default();
            loop {
                let replayed = !replay.is_empty();
                let received = if let Some(event) = replay.pop_front() {
                    Ok(event)
                } else {
                    tokio::select! {
                        biased;
                        _ = output_shutdown.cancelled() => break,
                        received = events.recv() => received,
                    }
                };
                let event = match received {
                    Ok(event) => Some(event),
                    Err(broadcast::error::RecvError::Lagged(_)) => None,
                    Err(broadcast::error::RecvError::Closed) => {
                        state_tx.send_modify(|state| {
                            *state =
                                state.failed("exec-server process event stream closed".to_string());
                        });
                        break;
                    }
                };
                let event_seq = event.as_ref().and_then(|event| match event {
                    ExecProcessEvent::Output(chunk) => Some(chunk.seq),
                    ExecProcessEvent::Exited { seq, .. } | ExecProcessEvent::Closed { seq, .. } => {
                        Some(*seq)
                    }
                    ExecProcessEvent::OutputGap {
                        through_seq,
                        capture_incomplete: Some(_),
                    } => Some(*through_seq),
                    ExecProcessEvent::Failed(_) => None,
                    ExecProcessEvent::OutputGap { .. } => None,
                });
                let missing_sandbox_denial = matches!(
                    event.as_ref(),
                    Some(ExecProcessEvent::Exited {
                        sandbox_denied: None,
                        ..
                    })
                );
                if !replayed
                    && (event.is_none()
                        || event_seq.is_some_and(|seq| seq > last_seq.saturating_add(1))
                        || missing_sandbox_denial)
                {
                    let response = tokio::select! {
                        biased;
                        _ = output_shutdown.cancelled() => break,
                        response = process.read(
                            Some(last_seq),
                            /*max_bytes*/ None,
                            /*wait_ms*/ Some(0),
                        ) => response,
                    };
                    let response = match response {
                        Ok(response) => response,
                        Err(err) => {
                            state_tx.send_modify(|state| *state = state.failed(err.to_string()));
                            break;
                        }
                    };
                    match codex_exec_server::replay_process_events(
                        last_seq, exit_known, response, event,
                    ) {
                        Ok(recovered) => replay.extend(recovered),
                        Err(error) => {
                            state_tx.send_modify(|state| *state = state.failed(error.to_string()));
                            break;
                        }
                    }
                    continue;
                }

                let Some(event) = event else {
                    continue;
                };
                match event {
                    ExecProcessEvent::OutputGap {
                        through_seq,
                        capture_incomplete,
                    } => {
                        let skipped = through_seq.saturating_sub(last_seq);
                        // A producer capture loss occupies its own position; it is not receiver lag.
                        let lagged = skipped.saturating_sub(u64::from(capture_incomplete.is_some()));
                        if skipped == 0 {
                            continue;
                        }
                        let capture_gap = capture_incomplete.map(|stream| match stream {
                            codex_exec_server::ExecOutputStream::Stderr => ExecOutputStream::Stderr,
                            _ => ExecOutputStream::Stdout,
                        });
                        let gaps = [
                            (lagged > 0).then_some(ProcessOutputGap::Evicted(lagged)),
                            capture_gap.map(ProcessOutputGap::Capture),
                        ];
                        for gap in gaps.into_iter().flatten() {
                            flush_aggregate_output(
                                &output_buffer,
                                &completion_output_buffer,
                                &mut decoder,
                                Some(&gap),
                            )
                            .await;
                            match &gap {
                                ProcessOutputGap::Evicted(skipped) => {
                                    for buffer in [&stdout_buffer, &stderr_buffer] {
                                        buffer.lock().await.record_lagged_chunks(*skipped);
                                    }
                                }
                                ProcessOutputGap::Capture(stream) => {
                                    let buffer = match stream {
                                        ExecOutputStream::Stdout => &stdout_buffer,
                                        ExecOutputStream::Stderr => &stderr_buffer,
                                    };
                                    let mut buffer = buffer.lock().await;
                                    buffer.record_output_seam();
                                    buffer.record_incomplete_capture();
                                }
                            }
                            let _ = output_tx.send(ProcessOutputEvent::Gap(gap));
                        }
                        last_seq = through_seq;
                        output_notify.notify_waiters();
                        if let Some(capture) = &artifact {
                            capture.send(ArtifactMessage::Gap).await;
                        }
                    }
                    ExecProcessEvent::Output(chunk) => {
                        if chunk.seq <= last_seq {
                            continue;
                        }
                        last_seq = chunk.seq;
                        let (stream, stream_buffer) = match chunk.stream {
                            codex_exec_server::ExecOutputStream::Stderr => {
                                (ExecOutputStream::Stderr, &stderr_buffer)
                            }
                            _ => (ExecOutputStream::Stdout, &stdout_buffer),
                        };
                        let bytes = Arc::new(chunk.chunk.into_inner());
                        append_output_chunk(
                            &output_buffer,
                            &completion_output_buffer,
                            stream_buffer,
                            &mut decoder,
                            &stream,
                            &bytes,
                        )
                        .await;
                        ProcessOutputChunk { stream, bytes }
                            .publish(&output_tx, &output_notify, &output_progress, artifact.as_ref())
                            .await;
                    }
                    ExecProcessEvent::Exited {
                        seq,
                        exit_code,
                        sandbox_denied,
                    } => {
                        if seq <= last_seq {
                            continue;
                        }
                        last_seq = seq;
                        exit_known = true;
                        state_tx.send_modify(|state| {
                            state.sandbox_denied |= sandbox_denied.unwrap_or(false);
                            *state = state.exited(Some(exit_code));
                        });
                        cancellation_token.cancel();
                    }
                    ExecProcessEvent::Closed {
                        seq,
                        sandbox_denied,
                    } => {
                        if seq <= last_seq {
                            continue;
                        }
                        state_tx.send_modify(|state| {
                            state.sandbox_denied |= sandbox_denied.unwrap_or(false);
                        });
                        capture_closed = true;
                        break;
                    }
                    ExecProcessEvent::Failed(message) => {
                        state_tx.send_modify(|state| *state = state.failed(message));
                        break;
                    }
                }
            }
            // Without a terminal Closed event, neither stream's EOF is confirmed.
            if !capture_closed {
                for buffer in [&output_buffer, &completion_output_buffer, &stdout_buffer, &stderr_buffer] {
                    buffer.lock().await.record_incomplete_capture();
                }
            }
            flush_aggregate_output(
                &output_buffer,
                &completion_output_buffer,
                &mut decoder,
                None,
            )
            .await;
            let artifact_task = if let Some(capture) = artifact {
                // Stopping the reader (including transport failure) is not
                // evidence that every producer byte reached the artifact.
                if !capture_closed {
                    capture.send(ArtifactMessage::Gap).await;
                }
                capture.drain().await
            } else {
                None
            };
            output_closed.store(true, Ordering::Release);
            output_closed_notify.notify_waiters();
            cancellation_token.cancel();
            if let Some(task) = artifact_task {
                task.finish().await;
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_local_output_task(
        mut stdout_rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
        mut stderr_rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
        capture: codex_utils_pty::OutputCapture,
        output_handles: OutputHandles,
        output_tx: broadcast::Sender<ProcessOutputEvent>,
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
                None,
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

    fn signal_exit(&self, exit_code: Option<i32>) {
        self.state_tx
            .send_modify(|state| *state = state.exited(exit_code));
        self.cancellation_token.cancel();
    }

    fn signal_exit_failure(&self, message: String) {
        // This private path is fed only by a closed local exit-status channel.
        // Cleanup must independently confirm termination before enabling retry.
        let _ = self.validation_interruption.set(ValidationInterruption::LocalExitObservationLost);
        self.state_tx
            .send_modify(|state| *state = state.failed(message));
        self.cancellation_token.cancel();
    }

}

impl Drop for UnifiedExecProcess {
    fn drop(&mut self) {
        if !self.has_exited() {
            self.terminate();
        }
    }
}
