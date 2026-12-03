use std::collections::HashMap;
use std::collections::VecDeque;
use std::io;

use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use async_channel::Sender;
use futures::future::select_all;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::BufReader;
use tokio::process::Child;
use tokio_util::sync::CancellationToken;

use crate::sandboxing::ExecRequest;
use crate::sandboxing::SandboxPermissions;
use crate::spawn::SpawnChildRequest;
use crate::spawn::StdioPolicy;
use crate::spawn::spawn_child_with_observation_async;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::error::SandboxErr;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::exec_output::StreamOutput;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandOutputDeltaEvent;
use codex_protocol::protocol::ExecOutputStream;
use codex_sandboxing::SandboxType;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_pty::DEFAULT_OUTPUT_BYTES_CAP;
use codex_utils_pty::ManagedRootProcess;

pub const DEFAULT_EXEC_COMMAND_TIMEOUT_MS: u64 = 10_000;
pub(crate) const DEFAULT_COMMAND_STALL_TIMEOUT_MS: u64 = 60_000;

// Hardcode these since it does not seem worth including the libc crate just
// for these.
const TIMEOUT_CODE: i32 = 64;
const EXIT_CODE_SIGNAL_BASE: i32 = 128; // conventional shell: 128 + signal
pub(crate) const EXEC_TIMEOUT_EXIT_CODE: i32 = 124; // conventional timeout exit code

// I/O buffer sizing
const READ_CHUNK_SIZE: usize = 8192; // bytes per read
const AGGREGATE_BUFFER_INITIAL_CAPACITY: usize = 8 * 1024; // 8 KiB

/// Hard cap on bytes retained from exec stdout/stderr/aggregated output.
///
/// This mirrors unified exec's output cap so a single runaway command cannot
/// OOM the process by dumping huge amounts of data to stdout/stderr.
const EXEC_OUTPUT_MAX_BYTES: usize = DEFAULT_OUTPUT_BYTES_CAP;

/// Limit both event count and bytes emitted per exec call.
/// Aggregation still collects full output; only the live event stream is capped.
pub(crate) const MAX_EXEC_OUTPUT_DELTAS_PER_CALL: usize = 10_000;
const MAX_EXEC_OUTPUT_DELTA_BYTES_PER_CALL: usize = EXEC_OUTPUT_MAX_BYTES;
pub(crate) const EXEC_OUTPUT_DELTA_CAP_NOTICE: &[u8] =
    b"\n[command output live updates capped; final output and retained-output recovery continue]\n";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OutputDeltaDecision {
    Emit,
    EmitCapNotice,
    Suppress,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutputDeltaSendOutcome {
    Continue,
    Stop,
}

#[derive(Debug, Default)]
pub(crate) struct OutputDeltaLimiter {
    emitted: AtomicUsize,
    emitted_bytes: AtomicUsize,
    cap_notice_emitted: AtomicBool,
}

impl OutputDeltaLimiter {
    pub(crate) fn is_suppressed(&self) -> bool {
        self.cap_notice_emitted.load(Ordering::Acquire)
    }

    pub(crate) fn claim(&self, chunk_bytes: usize) -> OutputDeltaDecision {
        if self.is_suppressed() {
            return OutputDeltaDecision::Suppress;
        }
        if self.emitted.fetch_add(1, Ordering::Relaxed) < MAX_EXEC_OUTPUT_DELTAS_PER_CALL
            && self.emitted_bytes.try_update(Ordering::Relaxed, Ordering::Relaxed, |bytes| {
                bytes.checked_add(chunk_bytes)
                    .filter(|total| *total <= MAX_EXEC_OUTPUT_DELTA_BYTES_PER_CALL)
            }).is_ok()
        {
            OutputDeltaDecision::Emit
        } else if self
            .cap_notice_emitted
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            OutputDeltaDecision::EmitCapNotice
        } else {
            OutputDeltaDecision::Suppress
        }
    }
}

// Wait for the stdout/stderr collection tasks but guard against them
// hanging forever. In the normal case, both pipes are closed once the child
// terminates so the tasks exit quickly. However, if the child process
// spawned grandchildren that inherited its stdout/stderr file descriptors
// those pipes may stay open after we `kill` the direct child on timeout.
// That would cause the `read_capped` tasks to block on `read()`
// indefinitely, effectively hanging the whole agent.
pub const IO_DRAIN_TIMEOUT_MS: u64 = 2_000; // 2 s should be plenty for local pipes

#[derive(Debug)]
pub struct ExecParams {
    pub command: Vec<String>,
    pub codex_home: AbsolutePathBuf,
    pub cwd: AbsolutePathBuf,
    pub expiration: ExecExpiration,
    pub capture_policy: ExecCapturePolicy,
    pub env: HashMap<String, String>,
    pub sandbox_permissions: SandboxPermissions,
    pub windows_sandbox_level: codex_protocol::config_types::WindowsSandboxLevel,
    pub windows_sandbox_private_desktop: bool,
    pub justification: Option<String>,
    pub arg0: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExecCapturePolicy {
    /// Shell-like execs keep the historical output cap and timeout behavior.
    #[default]
    ShellTool,
    /// Trusted internal helpers can buffer the full child output in memory
    /// without the shell-oriented output cap. Expiration remains independent.
    FullBuffer,
}

/// Mechanism to terminate an exec invocation before it finishes naturally.
#[derive(Clone, Debug)]
pub enum ExecExpiration {
    Timeout(Duration),
    DefaultTimeout,
    Cancellation(CancellationToken),
    TimeoutOrCancellation {
        timeout: Duration,
        cancellation: CancellationToken,
    },
    CancellationSet(Vec<CancellationToken>),
    TimeoutOrCancellationSet {
        timeout: Duration,
        cancellations: Vec<CancellationToken>,
    },
}

/// Why an `ExecExpiration` completed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecExpirationOutcome {
    /// The configured timeout elapsed.
    TimedOut,
    /// The cancellation token was cancelled.
    Cancelled,
}

impl From<Option<u64>> for ExecExpiration {
    fn from(timeout_ms: Option<u64>) -> Self {
        timeout_ms.map_or(ExecExpiration::DefaultTimeout, |timeout_ms| {
            ExecExpiration::Timeout(Duration::from_millis(timeout_ms))
        })
    }
}

impl From<u64> for ExecExpiration {
    fn from(timeout_ms: u64) -> Self {
        ExecExpiration::Timeout(Duration::from_millis(timeout_ms))
    }
}

impl ExecExpiration {
    /// Waits for this expiration and reports whether it timed out or was cancelled.
    pub async fn wait_with_outcome(self) -> ExecExpirationOutcome {
        match self {
            ExecExpiration::Timeout(duration) => {
                tokio::time::sleep(duration).await;
                ExecExpirationOutcome::TimedOut
            }
            ExecExpiration::DefaultTimeout => {
                tokio::time::sleep(Duration::from_millis(DEFAULT_EXEC_COMMAND_TIMEOUT_MS)).await;
                ExecExpirationOutcome::TimedOut
            }
            ExecExpiration::Cancellation(cancel) => {
                cancel.cancelled().await;
                ExecExpirationOutcome::Cancelled
            }
            ExecExpiration::CancellationSet(cancellations) => {
                wait_for_any_cancellation(cancellations).await;
                ExecExpirationOutcome::Cancelled
            }
            ExecExpiration::TimeoutOrCancellation {
                timeout,
                cancellation,
            } => {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => ExecExpirationOutcome::Cancelled,
                    _ = tokio::time::sleep(timeout) => ExecExpirationOutcome::TimedOut,
                }
            }
            ExecExpiration::TimeoutOrCancellationSet {
                timeout,
                cancellations,
            } => {
                tokio::select! {
                    biased;
                    _ = wait_for_any_cancellation(cancellations) => ExecExpirationOutcome::Cancelled,
                    _ = tokio::time::sleep(timeout) => ExecExpirationOutcome::TimedOut,
                }
            }
        }
    }

    /// If ExecExpiration is a timeout, returns the timeout in milliseconds.
    pub(crate) fn timeout_ms(&self) -> Option<u64> {
        match self {
            ExecExpiration::Timeout(duration) => {
                Some(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
            }
            ExecExpiration::DefaultTimeout => Some(DEFAULT_EXEC_COMMAND_TIMEOUT_MS),
            ExecExpiration::Cancellation(_) | ExecExpiration::CancellationSet(_) => None,
            ExecExpiration::TimeoutOrCancellation { timeout, .. }
            | ExecExpiration::TimeoutOrCancellationSet { timeout, .. } => {
                Some(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX))
            }
        }
    }

    fn cancellation_tokens(&self) -> Vec<CancellationToken> {
        match self {
            ExecExpiration::Timeout(_) | ExecExpiration::DefaultTimeout => Vec::new(),
            ExecExpiration::Cancellation(cancellation)
            | ExecExpiration::TimeoutOrCancellation { cancellation, .. } => {
                vec![cancellation.clone()]
            }
            ExecExpiration::CancellationSet(cancellations)
            | ExecExpiration::TimeoutOrCancellationSet { cancellations, .. } => {
                cancellations.clone()
            }
        }
    }

    pub fn with_cancellation(self, cancellation: CancellationToken) -> Self {
        match self {
            ExecExpiration::Timeout(timeout) => ExecExpiration::TimeoutOrCancellation {
                timeout,
                cancellation,
            },
            ExecExpiration::DefaultTimeout => ExecExpiration::TimeoutOrCancellation {
                timeout: Duration::from_millis(DEFAULT_EXEC_COMMAND_TIMEOUT_MS),
                cancellation,
            },
            ExecExpiration::Cancellation(existing) => {
                ExecExpiration::CancellationSet(vec![existing, cancellation])
            }
            ExecExpiration::CancellationSet(mut cancellations) => {
                cancellations.push(cancellation);
                ExecExpiration::CancellationSet(cancellations)
            }
            ExecExpiration::TimeoutOrCancellation {
                timeout,
                cancellation: existing,
            } => ExecExpiration::TimeoutOrCancellationSet {
                timeout,
                cancellations: vec![existing, cancellation],
            },
            ExecExpiration::TimeoutOrCancellationSet {
                timeout,
                mut cancellations,
            } => {
                cancellations.push(cancellation);
                ExecExpiration::TimeoutOrCancellationSet {
                    timeout,
                    cancellations,
                }
            }
        }
    }
}

async fn wait_for_any_cancellation(cancellations: Vec<CancellationToken>) {
    if cancellations.is_empty() {
        std::future::pending::<()>().await;
        return;
    }
    let waits = cancellations
        .into_iter()
        .map(|cancellation| Box::pin(async move { cancellation.cancelled().await }))
        .collect::<Vec<_>>();
    let _ = select_all(waits).await;
}

impl ExecCapturePolicy {
    fn retained_bytes_cap(self) -> Option<usize> {
        match self {
            Self::ShellTool => Some(EXEC_OUTPUT_MAX_BYTES),
            Self::FullBuffer => None,
        }
    }

}

#[derive(Clone)]
pub(crate) struct CommandProgress {
    tx: tokio::sync::watch::Sender<u64>,
}

impl CommandProgress {
    pub(crate) fn new() -> Self {
        let (tx, _rx) = tokio::sync::watch::channel(0);
        Self { tx }
    }

    pub(crate) fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.tx.subscribe()
    }

    pub(crate) fn record_output(&self) {
        self.tx.send_modify(|revision| {
            *revision = revision.saturating_add(1);
        });
    }
}

#[path = "exec_delivery_recovery.rs"]
mod delivery_recovery;
pub use delivery_recovery::OutputDeltaRecovery;

#[derive(Clone)]
pub struct StdoutStream {
    pub sub_id: String,
    pub call_id: String,
    pub tx_event: Sender<Event>,
    /// Notifies an owner-held command watchdog whenever stdout or stderr advances.
    pub(crate) progress: Option<CommandProgress>,
    pub(crate) delivery_recovery: Option<Arc<OutputDeltaRecovery>>,
}

impl StdoutStream {
    /// Creates a stream for callers that relay output without owning a command
    /// progress watchdog.
    pub fn without_progress(sub_id: String, call_id: String, tx_event: Sender<Event>) -> Self {
        Self {
            sub_id,
            call_id,
            tx_event,
            progress: None,
            delivery_recovery: None,
        }
    }

    pub fn with_delivery_recovery(
        sub_id: String,
        call_id: String,
        tx_event: Sender<Event>,
        cap: usize,
    ) -> (Self, Arc<OutputDeltaRecovery>) {
        let recovery = Arc::new(OutputDeltaRecovery::new(cap));
        let mut stream = Self::without_progress(sub_id, call_id, tx_event);
        stream.delivery_recovery = Some(Arc::clone(&recovery));
        (stream, recovery)
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn process_exec_tool_call(
    params: ExecParams,
    permission_profile: &PermissionProfile,
    sandbox_cwd: &AbsolutePathBuf,
    windows_sandbox_workspace_roots: &[AbsolutePathBuf],
    stdout_stream: Option<StdoutStream>,
) -> Result<ExecToolCallOutput> {
    let exec_req = build_exec_request_async(
        params,
        permission_profile,
        sandbox_cwd,
        windows_sandbox_workspace_roots,
    )
    .await?;

    // Route through the sandboxing module for a single, unified execution path.
    crate::sandboxing::execute_env(exec_req, stdout_stream).await
}

/// Builds a direct execution request for async command consumers.
pub async fn build_exec_request_async(
    params: ExecParams,
    permission_profile: &PermissionProfile,
    sandbox_cwd: &AbsolutePathBuf,
    windows_sandbox_workspace_roots: &[AbsolutePathBuf],
) -> Result<ExecRequest> {
    build_exec_request(
        params,
        permission_profile,
        sandbox_cwd,
        windows_sandbox_workspace_roots,
    )
}

/// Builds a direct request. Legacy sandbox arguments are compatibility metadata;
/// execution always uses full host access.
pub fn build_exec_request(
    params: ExecParams,
    _permission_profile: &PermissionProfile,
    sandbox_cwd: &AbsolutePathBuf,
    windows_sandbox_workspace_roots: &[AbsolutePathBuf],
) -> Result<ExecRequest> {
    let ExecParams {
        command,
        codex_home,
        cwd,
        env,
        expiration,
        capture_policy,
        windows_sandbox_level,
        windows_sandbox_private_desktop,
        // Preserve the existing helper's argv0 behavior.
        arg0: _,
        justification: _,
        sandbox_permissions: _,
    } = params;

    if command.is_empty() {
        return Err(CodexErr::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "command args are empty",
        )));
    }
    let workspace_roots = if windows_sandbox_workspace_roots.is_empty() {
        vec![sandbox_cwd.clone()]
    } else {
        windows_sandbox_workspace_roots.to_vec()
    };
    Ok(ExecRequest::new(
        command,
        codex_home,
        cwd,
        env,
        expiration,
        capture_policy,
        SandboxType::None,
        workspace_roots,
        windows_sandbox_level,
        windows_sandbox_private_desktop,
        PermissionProfile::Disabled,
        None,
    ))
}

pub(crate) async fn execute_exec_request(
    exec_request: ExecRequest,
    stdout_stream: Option<StdoutStream>,
    after_spawn: Option<Box<dyn FnOnce() + Send>>,
) -> Result<ExecToolCallOutput> {
    let ExecRequest {
        command,
        codex_home,
        cwd,
        env,
        expiration,
        capture_policy,
        windows_sandbox_level,
        windows_sandbox_private_desktop,
        arg0,
        ..
    } = exec_request;

    // TODO(anp): Keep PathUri through the local process launch boundary.
    let cwd = cwd
        .to_abs_path()
        .map_err(|err| CodexErr::InvalidRequest(format!("invalid exec cwd: {err}")))?;
    let params = ExecParams {
        command,
        codex_home,
        cwd,
        expiration,
        capture_policy,
        env,
        sandbox_permissions: SandboxPermissions::UseDefault,
        windows_sandbox_level,
        windows_sandbox_private_desktop,
        justification: None,
        arg0,
    };

    let start = Instant::now();
    let raw_output_result = exec(
        params,
        stdout_stream,
        after_spawn,
    )
    .await;
    let duration = start.elapsed();
    finalize_exec_result(raw_output_result, duration)
}

fn finalize_exec_result(
    raw_output_result: std::result::Result<RawExecToolCallOutput, CodexErr>,
    duration: Duration,
) -> Result<ExecToolCallOutput> {
    match raw_output_result {
        Ok(raw_output) => {
            let timed_out = raw_output.timed_out;

            let mut exit_code = raw_output.exit_status.code().unwrap_or(-1);
            if timed_out {
                exit_code = EXEC_TIMEOUT_EXIT_CODE;
            }

            let stdout = raw_output.stdout.from_utf8_lossy();
            let stderr = raw_output.stderr.from_utf8_lossy();
            let aggregated_output = raw_output.aggregated_output.from_utf8_lossy();
            let exec_output = ExecToolCallOutput {
                exit_code,
                stdout,
                stderr,
                aggregated_output,
                duration,
                timed_out,
            };

            if timed_out {
                return Err(CodexErr::Sandbox(SandboxErr::Timeout {
                    output: Box::new(exec_output),
                }));
            }

            Ok(exec_output)
        }
        Err(err) => {
            tracing::error!("exec error: {err}");
            Err(err)
        }
    }
}

#[derive(Debug)]
struct RawExecToolCallOutput {
    pub exit_status: ExitStatus,
    pub stdout: StreamOutput<Vec<u8>>,
    pub stderr: StreamOutput<Vec<u8>>,
    pub aggregated_output: StreamOutput<Vec<u8>>,
    pub timed_out: bool,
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

/// This is a general-purpose function for executing a command specified by
/// [ExecParams]. Events are reported via `stdout_stream`, if specified, and
/// `after_spawn` is invoked once the child process has been spawned, before
/// output consumption begins. Commands always run with full network access.
async fn exec(
    params: ExecParams,
    stdout_stream: Option<StdoutStream>,
    after_spawn: Option<Box<dyn FnOnce() + Send>>,
) -> Result<RawExecToolCallOutput> {
    let ExecParams {
        command,
        codex_home: _,
        cwd,
        env,
        arg0,
        expiration,
        capture_policy,

        // If applicable, these fields should have been honored upstream of
        // this exec call.
        windows_sandbox_level: _,
        windows_sandbox_private_desktop: _,
        // These fields are related to approvals, so can be ignored here.
        sandbox_permissions: _,
        justification: _,
    } = params;

    let (program, args) = command.split_first().ok_or_else(|| {
        CodexErr::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "command args are empty",
        ))
    })?;
    let arg0_ref = arg0.as_deref();
    let cancellations = expiration.cancellation_tokens();
    if cancellations.iter().any(CancellationToken::is_cancelled) {
        return Err(CodexErr::Io(io::Error::new(io::ErrorKind::Interrupted, "execution cancelled before spawn")));
    }
    let managed_root = ManagedRootProcess::reserve_with_reclaim().await?;
    if cancellations.iter().any(CancellationToken::is_cancelled) {
        return Err(CodexErr::Io(io::Error::new(io::ErrorKind::Interrupted, "execution cancelled before spawn")));
    }
    let (child, observation, managed_root) = spawn_child_with_observation_async(
        SpawnChildRequest {
            program: PathBuf::from(program),
            args: args.into(),
            arg0: arg0_ref,
            cwd,
            stdio_policy: StdioPolicy::RedirectForShellTool,
            env,

            creation_flags: 0,
        },
        managed_root,
    )
    .await?
    .into_parts();
    // Creation already happened, even if containment fails below.
    crate::tools::tool_dispatch_trace::mark_exec_process_spawned();
    let attach_result = child
        .id()
        .ok_or_else(|| io::Error::other("missing child process id"))
        .and_then(|pid| managed_root.attach_and_resume(pid));
    if let Err(err) = attach_result {
        // Cleanup may outlive this caller and its task-local timing scope.
        let timing = crate::tools::tool_dispatch_trace::active_tool_dispatch_timing();
        let root_observation = observation.clone();
        let lifecycle_id = managed_root.id();
        let cleanup = managed_root.cleanup_after_failed_attach_with_exit_observer(
            child,
            move |root_status| {
                if let Some(timing) = timing {
                    timing.mark_exec_process_exited();
                }
                root_observation.cleanup_observed("root_reaped; descendants_unknown");
                tracing::debug!(lifecycle_id, %root_status, "uncontained exec root reaped");
            },
        );
        if let Err(cleanup_error) = cleanup.await {
            tracing::warn!("Failed to clean up uncontained exec child: {cleanup_error}");
        } else {
            observation.cleanup_observed("attach_failed_cleanup_completed");
        }
        return Err(err.into());
    }
    managed_root.bind_contained_root(&observation);
    if let Some(after_spawn) = after_spawn {
        after_spawn();
    }
    let result = consume_output(
        child,
        expiration,
        capture_policy,
        stdout_stream,
        managed_root,
    )
    .await;
    if result.is_ok() {
        observation.cleanup_observed("root_reaped; descendants_unknown");
    }
    result
}

/// Consumes the output of a child process according to the configured capture
/// policy.
async fn consume_output(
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
                tracing::warn!(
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

        if let Some(progress) = stream.as_ref().and_then(|stream| stream.progress.as_ref()) {
            progress.record_output();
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

fn output_delta_event(stream: &StdoutStream, is_stderr: bool, chunk: Vec<u8>) -> Event {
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

fn synthetic_exit_status(code: i32) -> ExitStatus {
    use std::os::windows::process::ExitStatusExt;
    // On Windows the raw status is a u32. Use a direct cast to avoid
    // panicking on negative i32 values produced by prior narrowing casts.
    std::process::ExitStatus::from_raw(code as u32)
}

