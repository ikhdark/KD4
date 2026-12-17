use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_protocol::shell_environment;
use codex_utils_pty::ExecCommandSession;
use codex_utils_pty::ProcessSignal as PtyProcessSignal;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::ExecBackend;
use crate::ExecBackendFuture;
use crate::ExecProcess;
use crate::ExecProcessEvent;
use crate::ExecProcessEventReceiver;
use crate::ExecProcessFuture;
use crate::ExecServerError;
use crate::ProcessId;
use crate::StartedExecProcess;
use crate::process::ExecProcessEventLog;
use crate::process_sandbox::prepare_exec_request_cancellable;
use crate::protocol::ExecOutputStream;
use crate::protocol::ExecParams;
use crate::protocol::ProcessCaptureGap;
use crate::protocol::ProcessOutputChunk;
use crate::protocol::ProcessOutputGap;
use crate::protocol::ProcessSignal;
use crate::protocol::ReadResponse;
use crate::protocol::WriteResponse;
use crate::protocol::WriteStatus;
use crate::error::internal_error;
use crate::error::invalid_params;
use crate::error::invalid_request;

const RETAINED_OUTPUT_BYTES_PER_PROCESS: usize = 1024 * 1024;
// Keep replay metadata bounded independently of the advertised payload budget.
const RETAINED_OUTPUT_CHUNKS_PER_PROCESS: usize = 4096;
const PROCESS_EVENT_CHANNEL_CAPACITY: usize = 256;
const RETAINED_STDIN_WRITE_IDS_PER_PROCESS: usize = 4096;
// Accepted but unwritten stdin is bounded by the writer's byte custody in
// `codex_utils_pty` (8 MiB per process, 32 MiB across processes), not by the
// writer queue length.
/// Maximum bytes admitted by one executor process write.
pub const MAX_STDIN_CHUNK_BYTES: usize = 1024 * 1024;
const PENDING_STDIN_BYTES: usize = 32 * 1024 * 1024;
static PENDING_STDIN: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(PENDING_STDIN_BYTES);

/// Charge executor-owned pre-admission payload retention, separately from
/// the PTY's accepted bytes. Never block an ingress/control task on capacity.
fn reserve_pending_stdin(
    bytes: usize,
) -> Result<tokio::sync::SemaphorePermit<'static>, ExecServerError> {
    let rejected = || {
        invalid_request("stdin staging capacity is busy; input was not accepted".to_string())
    };
    let bytes = u32::try_from(bytes).map_err(|_| rejected())?;
    PENDING_STDIN.try_acquire_many(bytes).map_err(|_| rejected())
}
const PROCESS_TERMINATION_TIMEOUT: Duration = Duration::from_secs(30);
static NEXT_LOCAL_STDIN_WRITE_ID: AtomicU64 = AtomicU64::new(1);
const EXITED_PROCESS_RETENTION: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct RetainedOutputChunk {
    seq: u64,
    event: Arc<ExecProcessEvent>,
}

impl RetainedOutputChunk {
    fn bytes(&self) -> &[u8] {
        let ExecProcessEvent::Output(output) = self.event.as_ref() else {
            unreachable!("retained output contains only output events");
        };
        &output.chunk.0
    }
}

struct RunningProcess {
    start_generation: Arc<ProcessStart>,
    session: Arc<ExecCommandSession>,
    tty: bool,
    pipe_stdin: bool,
    accepted_stdin_write_ids: Arc<Mutex<AcceptedStdinWriteIds>>,
    output: VecDeque<RetainedOutputChunk>,
    retained_bytes: usize,
    last_evicted_seq: u64,
    capture_gaps: Vec<ProcessCaptureGap>,
    next_seq: u64,
    exit_seq: Option<u64>,
    exit_code: Option<i32>,
    wake_tx: watch::Sender<u64>,
    events: ExecProcessEventLog,
    output_notify: Arc<Notify>,
    open_streams: usize,
    signals_in_flight: usize,
    closed: bool,
    failure: Option<String>,
    sandbox_denied: bool,
}

/// Bounded cache and retirement floor for local stdin write IDs.
#[derive(Default)]
struct AcceptedStdinWriteIds {
    closed: bool,
    ids: HashSet<u64>,
    order: VecDeque<u64>,
    retired_through: Option<u64>,
}

impl AcceptedStdinWriteIds {
    fn already_accepted(&self, write_id: u64) -> Result<bool, ExecServerError> {
        if self.ids.contains(&write_id) {
            return Ok(true);
        }
        if self.retired_through.is_some_and(|floor| write_id <= floor) {
            // Do not acknowledge an unknown gap or turn an expired retry into
            // a new write. The caller must reconcile, not retry with a new ID.
            return Err(invalid_params(
                "writeId has expired from the stdin retry window; input was not written"
                    .to_string(),
            ));
        }
        Ok(false)
    }

    fn remember(&mut self, write_id: u64) {
        if !self.ids.insert(write_id) {
            return;
        }

        self.order.push_back(write_id);
        while self.order.len() > RETAINED_STDIN_WRITE_IDS_PER_PROCESS {
            let Some(evicted) = self.order.pop_front() else {
                break;
            };
            self.ids.remove(&evicted);
            self.retired_through = Some(self.retired_through.map_or(evicted, |floor| floor.max(evicted)));
        }
    }
}

#[derive(Default)]
struct ProcessStart {
    preparation_cancelled: tokio_util::sync::CancellationToken,
}

// Release the exact provisional entry if a caller drops an unfinished start.
// Capture the runtime at admission: an already-polled start future can be
// dropped outside an entered runtime. Cleanup still requires that runtime alive.
struct ProcessStartReservation {
    inner: Arc<Inner>,
    process_id: ProcessId,
    start: Arc<ProcessStart>,
    runtime: tokio::runtime::Handle,
    active: bool,
}

#[derive(Clone)]
struct ProcessStartIdentity(Arc<ProcessStart>);

impl ProcessStartIdentity {
    fn matches(&self, entry: &ProcessEntry) -> bool {
        let current = match entry {
            ProcessEntry::Starting(start) => start,
            ProcessEntry::Running(process) => &process.start_generation,
        };
        Arc::ptr_eq(current, &self.0)
    }

}

impl ProcessStartReservation {
    fn identity(&self) -> ProcessStartIdentity {
        ProcessStartIdentity(Arc::clone(&self.start))
    }
}

impl Drop for ProcessStartReservation {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.start.preparation_cancelled.cancel();
        let inner = Arc::clone(&self.inner);
        let process_id = self.process_id.clone();
        let start = Arc::clone(&self.start);
        self.runtime.spawn(async move {
            let mut processes = inner.processes.lock().await;
            if matches!(
                processes.get(&process_id),
                Some(ProcessEntry::Starting(current)) if Arc::ptr_eq(current, &start)
            ) {
                processes.remove(&process_id);
            }
        });
    }
}

enum ProcessEntry {
    Starting(Arc<ProcessStart>),
    Running(Box<RunningProcess>),
}

struct Inner {
    processes: Mutex<HashMap<ProcessId, ProcessEntry>>,
}

#[derive(Clone)]
pub(crate) struct LocalProcess {
    inner: Arc<Inner>,
}

struct LocalExecProcess {
    identity: ProcessStartIdentity,
    process_id: ProcessId,
    backend: LocalProcess,
    wake_tx: watch::Sender<u64>,
    events: ExecProcessEventLog,
}

impl LocalProcess {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                processes: Mutex::new(HashMap::new()),
            }),
        }
    }

    async fn reserve_start(
        &self,
        process_id: &ProcessId,
    ) -> Result<ProcessStartReservation, ExecServerError> {
        let process_id = process_id.clone();
        let start = Arc::new(ProcessStart::default());
        let mut reservation = ProcessStartReservation {
            inner: Arc::clone(&self.inner),
            process_id: process_id.clone(),
            start: Arc::clone(&start),
            runtime: tokio::runtime::Handle::current(),
            active: false,
        };
        {
            let mut process_map = self.inner.processes.lock().await;
            if process_map.contains_key(&process_id) {
                return Err(crate::error::process_start_refused(format!(
                    "process {process_id} already exists"
                )));
            }
            process_map.insert(
                process_id.clone(),
                ProcessEntry::Starting(Arc::clone(&start)),
            );
            reservation.active = true;
        }

        Ok(reservation)
    }

    async fn start_process_reserved(
        &self,
        params: ExecParams,
        mut reservation: ProcessStartReservation,
        deadline: Option<Instant>,
    ) -> Result<(ProcessId, watch::Sender<u64>, ExecProcessEventLog), ExecServerError> {
        let start_expired = || deadline.is_some_and(|deadline| Instant::now() >= deadline);
        let process_id = params.process_id.clone();
        let start = Arc::clone(&reservation.start);
        if process_id != reservation.process_id || !Arc::ptr_eq(&self.inner, &reservation.inner) {
            return Err(invalid_request(
                "process start reservation does not match its owner".into(),
            ));
        }
        // Sandbox preparation can walk filesystem trees to resolve deny globs.
        // Reserve the process ID first so termination can cancel queued preparation.
        let preparation_cancelled = start.preparation_cancelled.clone();
        let preparation = tokio::task::spawn_blocking(move || {
            if preparation_cancelled.is_cancelled() {
                return Err(crate::error::process_start_cancelled_before_launch(format!(
                    "process {} start was cancelled", params.process_id,
                )));
            }
            prepare_exec_request_cancellable(&params, child_env(&params), &preparation_cancelled)
                .map(|prepared| (prepared, params.tty, params.pipe_stdin))
        })
        .await
        .map_err(|err| internal_error(format!("process preparation task failed: {err}")))
        .and_then(std::convert::identity);
        let (prepared, tty, pipe_stdin) = match preparation {
            Ok(prepared) => prepared,
            Err(err) => {
                let mut process_map = self.inner.processes.lock().await;
                if matches!(
                    process_map.get(&process_id),
                    Some(ProcessEntry::Starting(current)) if Arc::ptr_eq(current, &start)
                ) {
                    process_map.remove(&process_id);
                }
                reservation.active = false;
                return Err(err);
            }
        };
        {
            let process_map = self.inner.processes.lock().await;
            if !matches!(
                process_map.get(&process_id),
                Some(ProcessEntry::Starting(current)) if Arc::ptr_eq(current, &start)
            ) {
                return Err(crate::error::process_start_cancelled_before_launch(format!(
                    "process {process_id} start was cancelled"
                )));
            }
        }

        if start_expired() {
            return Err(crate::error::process_start_cancelled_before_launch(format!(
                "process {process_id} start deadline expired before launch"
            )));
        }
        let spawned_result = prepared.spawn(tty, pipe_stdin).await;
        let spawned = match spawned_result {
            Ok(spawned) => spawned,
            Err(err) => {
                let mut process_map = self.inner.processes.lock().await;
                if matches!(
                    process_map.get(&process_id),
                    Some(ProcessEntry::Starting(current)) if Arc::ptr_eq(current, &start)
                ) {
                    process_map.remove(&process_id);
                }
                reservation.active = false;
                return Err(err);
            }
        };

        let output_notify = Arc::new(Notify::new());
        let (wake_tx, _wake_rx) = watch::channel(0);
        let events = ExecProcessEventLog::new(
            PROCESS_EVENT_CHANNEL_CAPACITY,
            RETAINED_OUTPUT_BYTES_PER_PROCESS,
        );
        let cleanup = 'publish: {
            let mut process_map = self.inner.processes.lock().await;
            if start_expired() {
                // The unpublished session still owns native cleanup on drop;
                // the reservation removes only its own provisional entry.
                return Err(invalid_request(format!(
                    "process {process_id} start deadline expired before publication"
                )));
            }
            if !matches!(
                process_map.get(&process_id),
                Some(ProcessEntry::Starting(current)) if Arc::ptr_eq(current, &start)
            ) {
                drop(process_map);
                reservation.active = false;
                let cleanup_process_id = process_id.clone();
                let cleanup = tokio::task::spawn_blocking(move || {
                    // This exact never-published session owns native custody.
                    // Running cleanup remains owned if the awaiting caller is dropped.
                    if let Err(error) = spawned.session.terminate() {
                        tracing::warn!(process_id = %cleanup_process_id, %error,
                            "termination of a cancelled process start could not be confirmed");
                    }
                });
                break 'publish Some(cleanup);
            }
            process_map.insert(
                process_id.clone(),
                ProcessEntry::Running(Box::new(RunningProcess {
                    start_generation: Arc::clone(&start),
                    session: Arc::new(spawned.session),
                    tty,
                    pipe_stdin,
                    accepted_stdin_write_ids: Arc::new(
                        Mutex::new(AcceptedStdinWriteIds::default()),
                    ),
                    output: VecDeque::new(),
                    retained_bytes: 0,
                    last_evicted_seq: 0,
                    capture_gaps: Vec::new(),
                    next_seq: 1,
                    exit_seq: None,
                    exit_code: None,
                    wake_tx: wake_tx.clone(),
                    events: events.clone(),
                    output_notify: Arc::clone(&output_notify),
                    open_streams: 2,
                    signals_in_flight: 0,
                    closed: false,
                    failure: None,
                    sandbox_denied: false,
                })),
            );
            reservation.active = false;
            None
        };
        if let Some(cleanup) = cleanup {
            if let Err(error) = cleanup.await {
                tracing::warn!(%process_id, %error, "cancelled process start cleanup worker failed");
            }
            return Err(invalid_request(format!(
                "process {process_id} start was cancelled"
            )));
        }
        tokio::spawn(stream_output(
            process_id.clone(),
            if tty {
                ExecOutputStream::Pty
            } else {
                ExecOutputStream::Stdout
            },
            spawned.stdout_rx,
            Arc::clone(&self.inner),
            Arc::clone(&output_notify),
        ));
        tokio::spawn(stream_output(
            process_id.clone(),
            if tty {
                ExecOutputStream::Pty
            } else {
                ExecOutputStream::Stderr
            },
            spawned.stderr_rx,
            Arc::clone(&self.inner),
            Arc::clone(&output_notify),
        ));
        tokio::spawn(watch_exit(
            process_id.clone(),
            spawned.exit_rx,
            Arc::clone(&self.inner),
            output_notify,
        ));

        Ok((process_id, wake_tx, events))
    }

    async fn exec_read_bound(
        &self,
        process_id: &ProcessId,
        identity: &ProcessStartIdentity,
        after_seq: Option<u64>,
        max_bytes: Option<usize>,
        wait_ms: Option<u64>,
    ) -> Result<ReadResponse, ExecServerError> {
        let after_seq = after_seq.unwrap_or(0);
        let unbounded = max_bytes.is_none();
        let max_bytes = max_bytes.unwrap_or(usize::MAX);
        let wait = Duration::from_millis(wait_ms.unwrap_or(0));
        let deadline = tokio::time::Instant::now() + wait;

        loop {
            let (mut response, output_notify, chunks) = {
                let process_map = self.inner.processes.lock().await;
                let process = process_map.get(process_id).ok_or_else(|| {
                    invalid_request(format!("unknown process id {process_id}"))
                })?;
                if !identity.matches(process) {
                    return Err(invalid_request(
                        "process handle has expired or was replaced".into(),
                    ));
                }
                let ProcessEntry::Running(process) = process else {
                    return Err(invalid_request(format!("process id {process_id} is starting")));
                };
                if after_seq >= process.next_seq {
                    return Err(invalid_params(format!(
                        "afterSeq {after_seq} exceeds the last available sequence {} for process {}",
                        process.next_seq - 1,
                        process_id
                    )));
                }

                let mut chunks = Vec::new();
                let mut total_bytes = 0;
                let mut next_seq = process.next_seq;
                let start = process
                    .output
                    .partition_point(|chunk| chunk.seq <= after_seq);
                for retained in process.output.range(start..) {
                    let chunk_len = retained.bytes().len();
                    if !chunks.is_empty() && total_bytes + chunk_len > max_bytes {
                        break;
                    }
                    total_bytes += chunk_len;
                    chunks.push(retained.clone());
                    next_seq = retained.seq + 1;
                    if total_bytes >= max_bytes {
                        break;
                    }
                }
                if unbounded {
                    next_seq = process.next_seq;
                }
                let capture_incomplete = process
                    .capture_gaps
                    .iter()
                    .copied()
                    .filter(|gap| gap.seq > after_seq && gap.seq < next_seq)
                    .collect::<Vec<_>>();
                let through_seq = capture_incomplete
                    .last()
                    .map_or(process.last_evicted_seq, |gap| gap.seq.max(process.last_evicted_seq));
                (
                    ReadResponse {
                        chunks: Vec::new(),
                        next_seq,
                        exited: process.exit_code.is_some(),
                        exit_code: process.exit_code,
                        closed: process.closed,
                        failure: process.failure.clone(),
                        output_gap: (after_seq < through_seq).then_some(ProcessOutputGap {
                            through_seq,
                            exit_seq: process.exit_seq,
                            evicted_through_seq: (!capture_incomplete.is_empty())
                                .then_some(process.last_evicted_seq),
                            capture_incomplete,
                        }),
                        sandbox_denied: process.sandbox_denied,
                    },
                    // Register before releasing the state lock: notify_waiters does
                    // not retain a permit for a future created after the update.
                    Arc::clone(&process.output_notify).notified_owned(),
                    chunks,
                )
            };
            // Retain an immutable sequence-consistent snapshot under the map
            // lock; copy payload bytes only after unrelated process controls can run.
            response.chunks = chunks.into_iter().map(|retained| {
                let ExecProcessEvent::Output(output) = Arc::unwrap_or_clone(retained.event) else {
                    unreachable!("retained output contains only output events");
                };
                output
            }).collect();


            let has_new_terminal_event =
                response.exited && after_seq < response.next_seq.saturating_sub(1);
            if !response.chunks.is_empty()
                || response.output_gap.is_some()
                || response.closed
                || response.failure.is_some()
                || has_new_terminal_event
                || tokio::time::Instant::now() >= deadline
            {
                return Ok(response);
            }

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(response);
            }
            let _ = tokio::time::timeout(remaining, output_notify).await;
        }
    }



    async fn exec_write_bound(
        &self,
        process_id: &ProcessId,
        identity: &ProcessStartIdentity,
        chunk: Vec<u8>,
        write_id: u64,
    ) -> Result<WriteResponse, ExecServerError> {
        if chunk.len() > MAX_STDIN_CHUNK_BYTES {
            return Err(invalid_params(
                "stdin chunk exceeds the 1 MiB limit; input was not accepted".to_string(),
            ));
        }

        let (writer_tx, accepted_stdin_write_ids) = {
            let process_map = self.inner.processes.lock().await;
            let Some(process) = process_map.get(process_id) else {
                return Ok(WriteResponse {
                    status: WriteStatus::UnknownProcess,
                });
            };
            if !identity.matches(process) {
                return Err(invalid_request(
                    "process handle has expired or was replaced".into(),
                ));
            }
            let ProcessEntry::Running(process) = process else {
                return Ok(WriteResponse {
                    status: WriteStatus::Starting,
                });
            };
            if !process.tty && !process.pipe_stdin {
                return Ok(WriteResponse {
                    status: WriteStatus::StdinClosed,
                });
            }
            (
                process.session.writer_sender(),
                Arc::clone(&process.accepted_stdin_write_ids),
            )
        };

        {
            let accepted = accepted_stdin_write_ids.lock().await;
            if accepted.already_accepted(write_id)? {
                return Ok(WriteResponse { status: WriteStatus::Accepted });
            }
            if accepted.closed {
                return Ok(WriteResponse { status: WriteStatus::StdinClosed });
            }
        }

        let permit = writer_tx
            .reserve(chunk)
            .await
            .map_err(|_| invalid_request("stdin is closed; input was not accepted".to_string()))?;
        let mut accepted_stdin_write_ids = accepted_stdin_write_ids.lock().await;
        if accepted_stdin_write_ids.already_accepted(write_id)? {
            return Ok(WriteResponse {
                status: WriteStatus::Accepted,
            });
        }
        if accepted_stdin_write_ids.closed {
            return Ok(WriteResponse { status: WriteStatus::StdinClosed });
        }

        // After this synchronous send, record the write id before any further await.
        // Otherwise a cancelled RPC handler could retry and write the same bytes again.
        // The shared stdin owner trims spare capacity and retains byte custody.
        permit.send();
        accepted_stdin_write_ids.remember(write_id);

        Ok(WriteResponse {
            status: WriteStatus::Accepted,
        })
    }

    async fn close_stdin_bound(
        &self,
        process_id: &ProcessId,
        identity: &ProcessStartIdentity,
    ) -> Result<WriteResponse, ExecServerError> {
        let (session, accepted) = {
            let processes = self.inner.processes.lock().await;
            let Some(process) = processes.get(process_id) else {
                return Ok(WriteResponse { status: WriteStatus::UnknownProcess });
            };
            if !identity.matches(process) {
                return Err(invalid_request("process handle has expired or was replaced".into()));
            }
            let ProcessEntry::Running(process) = process else {
                return Ok(WriteResponse { status: WriteStatus::Starting });
            };
            if process.tty {
                return Err(invalid_request("cannot close terminal input; explicit stdin EOF requires a pipe, not Ctrl-D".into()));
            }
            (Arc::clone(&process.session), Arc::clone(&process.accepted_stdin_write_ids))
        };
        // Serialize close admission with the synchronous write-id/send commit.
        // Never hold the process store or write gate while draining native I/O.
        {
            let mut accepted = accepted.lock().await;
            accepted.closed = true;
            session.close_stdin();
        }
        session.close_stdin_ordered().await
            .map_err(|error| invalid_request(format!("stdin close failed: {error}")))?;
        Ok(WriteResponse { status: WriteStatus::Accepted })
    }

    async fn signal_process_bound(
        &self,
        process_id: &ProcessId,
        identity: &ProcessStartIdentity,
        signal: ProcessSignal,
    ) -> Result<(), ExecServerError> {
        let session = {
            let mut process_map = self.inner.processes.lock().await;
            if !process_map
                .get(process_id)
                .is_some_and(|entry| identity.matches(entry))
            {
                return Err(invalid_request(
                    "process handle has expired or was replaced".into(),
                ));
            }
            match process_map.get_mut(process_id) {
                Some(ProcessEntry::Running(process)) if process.exit_code.is_none() => {
                    process.signals_in_flight += 1;
                    Arc::clone(&process.session)
                }
                _ => return Ok(()),
            }
        };
        // Keep admission through native completion, including when the
        // awaiting caller drops the future. Native control can wait on termination off-map.
        let inner = Arc::clone(&self.inner);
        let process_id = process_id.clone();
        let signal = pty_process_signal(signal);
        tokio::spawn(async move {
            let worker_session = Arc::clone(&session);
            let result = tokio::task::spawn_blocking(move || worker_session.signal(signal)).await;
            maybe_emit_closed(process_id, inner, Some(&session)).await;
            result
                .map_err(|error| internal_error(format!("process signal worker failed: {error}")))?
                .map_err(|err| internal_error(format!("failed to signal process: {err}")))?;
            Ok(())
        })
        .await
        .map_err(|error| internal_error(format!("process signal task failed: {error}")))?
    }


    async fn terminate_admitted(
        &self,
        process_id: &ProcessId,
        identity: &ProcessStartIdentity,
    ) -> Result<bool, ExecServerError> {
        let session = {
            let mut process_map = self.inner.processes.lock().await;
            if !process_map.get(process_id).is_some_and(|entry| identity.matches(entry)) {
                return Ok(false);
            }
            match process_map.get_mut(process_id) {
                Some(ProcessEntry::Running(process)) => {
                    Arc::clone(&process.session)
                }
                Some(ProcessEntry::Starting(start)) => {
                    start.preparation_cancelled.cancel();
                    process_map.remove(process_id);
                    return Ok(true);
                }
                None => return Ok(false),
            }
        };
        self.terminate_session(process_id.clone(), session).await
    }

    async fn terminate_session(
        &self,
        process_id: ProcessId,
        session: Arc<ExecCommandSession>,
    ) -> Result<bool, ExecServerError> {
        // Once native termination starts, the process owner must also recheck
        // closure after confirmation, even if the RPC or local caller goes away.
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            let worker_session = Arc::clone(&session);
            let termination = tokio::task::spawn_blocking(move || worker_session.request_terminate())
                .await
                .map_err(|error| internal_error(format!("shutdown uncertain: termination worker failed: {error}")))?;
            let running = !session.has_exited();
            maybe_emit_closed(process_id.clone(), Arc::clone(&inner), None).await;
            let closed = {
                let processes = inner.processes.lock().await;
                matches!(processes.get(&process_id), Some(ProcessEntry::Running(process))
                    if process.closed && Arc::ptr_eq(&process.session, &session))
            };
            termination.map_err(|error| {
                internal_error(format!("shutdown uncertain: failed to confirm process tree cleanup: {error}"))
            })?;
            if !session.termination_is_confirmed() {
                return Err(internal_error(
                    "shutdown uncertain: native cancellation did not confirm tree shutdown".to_string(),
                ));
            }
            if closed {
                session.finish();
            }
            Ok(running)
        })
        .await
        .map_err(|error| internal_error(format!("shutdown uncertain: termination task failed: {error}")))?
    }
}

fn child_env(params: &ExecParams) -> HashMap<String, String> {
    let mut env = HashMap::new();
    // Preserve Windows name folding for the caller's complete local environment.
    shell_environment::apply_env_overlay(&mut env, params.env.clone());
    env
}

impl LocalProcess {
    async fn start(
        &self,
        params: ExecParams,
        deadline: Option<Instant>,
    ) -> Result<StartedExecProcess, ExecServerError> {
        let reservation = self
            .reserve_start(&params.process_id)
            .await?;
        let identity = reservation.identity();
        let (process_id, wake_tx, events) = self
            .start_process_reserved(params, reservation, deadline)
            .await
            .map_err(|error| {
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    ExecServerError::ProcessStartTimedOut
                } else {
                    error
                }
            })?;
        Ok(StartedExecProcess {
            process: Arc::new(LocalExecProcess {
                identity,
                process_id,
                backend: self.clone(),
                wake_tx,
                events,
            }),
        })
    }
}

impl ExecBackend for LocalProcess {
    fn start(&self, params: ExecParams) -> ExecBackendFuture<'_> {
        Box::pin(LocalProcess::start(self, params, /*deadline*/ None))
    }

    fn start_before(&self, params: ExecParams, deadline: Instant) -> ExecBackendFuture<'_> {
        Box::pin(async move {
            if Instant::now() >= deadline {
                return Err(ExecServerError::ProcessStartTimedOut);
            }
            // Prefer expiry over a ready start result. Dropping the inline
            // future cancels the reservation and the checked native spawn.
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => Err(ExecServerError::ProcessStartTimedOut),
                result = LocalProcess::start(self, params, Some(deadline)) => result,
            }
        })
    }
}

impl LocalExecProcess {
    async fn close_stdin(&self) -> Result<WriteResponse, ExecServerError> {
        self.backend.close_stdin_bound(&self.process_id, &self.identity).await
    }

    async fn read(
        &self,
        after_seq: Option<u64>,
        max_bytes: Option<usize>,
        wait_ms: Option<u64>,
    ) -> Result<ReadResponse, ExecServerError> {
        self.backend
            .exec_read_bound(&self.process_id, &self.identity, after_seq, max_bytes, wait_ms)
            .await
    }

    async fn write(&self, chunk: Vec<u8>) -> Result<WriteResponse, ExecServerError> {
        let _staging = if chunk.len() <= MAX_STDIN_CHUNK_BYTES {
            Some(reserve_pending_stdin(chunk.capacity())?)
        } else {
            // Keep the handler's existing invalid-parameter result.
            None
        };
        self.backend
            .exec_write_bound(
                &self.process_id,
                &self.identity,
                chunk,
                NEXT_LOCAL_STDIN_WRITE_ID.fetch_add(1, Ordering::Relaxed),
            )
            .await
    }

    async fn signal(&self, signal: ProcessSignal) -> Result<(), ExecServerError> {
        self.backend.signal_process_bound(&self.process_id, &self.identity, signal).await
    }

    async fn terminate(&self) -> Result<(), ExecServerError> {
        tokio::time::timeout(PROCESS_TERMINATION_TIMEOUT, async {
            let mut wake = self.wake_tx.subscribe();
            loop {
                let running = self.backend
                    .terminate_admitted(&self.process_id, &self.identity)
                    .await?;
                if !running {
                    return Ok(());
                }
                let _ = wake.changed().await;
            }
        })
        .await
        .map_err(|_| {
            ExecServerError::Protocol("timed out confirming local process termination".into())
        })?
    }
}

impl ExecProcess for LocalExecProcess {
    fn process_id(&self) -> &ProcessId {
        &self.process_id
    }

    fn subscribe_wake(&self) -> watch::Receiver<u64> {
        self.wake_tx.subscribe()
    }

    fn subscribe_events(&self) -> ExecProcessEventReceiver {
        self.events.subscribe()
    }

    fn read(
        &self,
        after_seq: Option<u64>,
        max_bytes: Option<usize>,
        wait_ms: Option<u64>,
    ) -> ExecProcessFuture<'_, ReadResponse> {
        Box::pin(LocalExecProcess::read(self, after_seq, max_bytes, wait_ms))
    }

    fn write(&self, chunk: Vec<u8>) -> ExecProcessFuture<'_, WriteResponse> {
        Box::pin(LocalExecProcess::write(self, chunk))
    }

    fn close_stdin(&self) -> ExecProcessFuture<'_, WriteResponse> {
        Box::pin(LocalExecProcess::close_stdin(self))
    }

    // `exec_write` finishes every await before its synchronous send, so a
    // dropped write never reaches the stdin queue.
    fn cancelled_write_is_unsent(&self) -> bool {
        true
    }

    fn signal(&self, signal: ProcessSignal) -> ExecProcessFuture<'_, ()> {
        Box::pin(LocalExecProcess::signal(self, signal))
    }

    fn terminate(&self) -> ExecProcessFuture<'_, ()> {
        Box::pin(LocalExecProcess::terminate(self))
    }
}


fn pty_process_signal(signal: ProcessSignal) -> PtyProcessSignal {
    match signal {
        ProcessSignal::Interrupt => PtyProcessSignal::Interrupt,
    }
}

async fn stream_output(
    process_id: ProcessId,
    stream: ExecOutputStream,
    mut receiver: tokio::sync::mpsc::Receiver<Vec<u8>>,
    inner: Arc<Inner>,
    output_notify: Arc<Notify>,
) {
    while let Some(chunk) = receiver.recv().await {
        let chunk_bytes = chunk.len();
        {
            let mut processes = inner.processes.lock().await;
            let Some(entry) = processes.get_mut(&process_id) else {
                break;
            };
            let ProcessEntry::Running(process) = entry else {
                break;
            };
            let seq = process.next_seq;
            process.next_seq += 1;
            let event = Arc::new(ExecProcessEvent::Output(ProcessOutputChunk {
                seq, stream, chunk: chunk.into(),
            }));
            process.retained_bytes += chunk_bytes;
            process.output.push_back(RetainedOutputChunk {
                seq,
                event: Arc::clone(&event),
            });
            while process.retained_bytes > RETAINED_OUTPUT_BYTES_PER_PROCESS
                || process.output.len() > RETAINED_OUTPUT_CHUNKS_PER_PROCESS
            {
                let Some(evicted) = process.output.pop_front() else {
                    break;
                };
                // A capture-loss marker may already declare a later hole; front
                // eviction must never move the declared gap backwards past it.
                process.last_evicted_seq = process.last_evicted_seq.max(evicted.seq);
                process.retained_bytes = process.retained_bytes.saturating_sub(evicted.bytes().len());
            }
            let _ = process.wake_tx.send(seq);
            process
                .events
                .publish_shared(event);
        }
        output_notify.notify_waiters();
    }

    finish_output_stream(process_id, stream, inner).await;
}

async fn watch_exit(
    process_id: ProcessId,
    exit_rx: tokio::sync::oneshot::Receiver<i32>,
    inner: Arc<Inner>,
    output_notify: Arc<Notify>,
) {
    let exit = exit_rx.await;
    let exit_code = match exit {
        Ok(exit_code) => exit_code,
        Err(_) => {
            let message = "process exit observation lost".to_string();
            let owner = {
                let mut processes = inner.processes.lock().await;
                if let Some(ProcessEntry::Running(process)) = processes.get_mut(&process_id) {
                    process.failure = Some(message.clone());
                    process
                        .events
                        .publish(ExecProcessEvent::Failed(message.clone()));
                    let _ = process.wake_tx.send(process.next_seq);
                    Some(Arc::clone(&process.session))
                } else {
                    None
                }
            };
            output_notify.notify_waiters();
            if let Some(owner) = owner {
                let worker_owner = Arc::clone(&owner);
                // Native control is joined separately from exit observation.
                // Never synthesize an exit or discard unconfirmed cleanup.
                let termination = tokio::task::spawn_blocking(move || worker_owner.request_terminate()).await;
                if !matches!(termination, Ok(Ok(()))) || !owner.termination_is_confirmed() {
                    tracing::error!(%process_id, ?termination, "native cleanup after lost exit observation is unconfirmed");
                    return;
                }
                owner.finish();
                tokio::time::sleep(EXITED_PROCESS_RETENTION).await;
                let retired = {
                    let mut processes = inner.processes.lock().await;
                    match processes.entry(process_id) {
                        Entry::Occupied(entry)
                            if matches!(entry.get(), ProcessEntry::Running(current)
                                if Arc::ptr_eq(&current.session, &owner)) => Some(entry.remove()),
                        _ => None,
                    }
                };
                drop(retired);
            }
            return;
        }
    };
    {
        let processes = inner.processes.lock().await;
        if let Some(ProcessEntry::Running(process)) = processes.get(&process_id)
            && process.tty
        {
            process.session.release_pty_after_exit();
        }
    }
    {
        let mut processes = inner.processes.lock().await;
        if let Some(ProcessEntry::Running(process)) = processes.get_mut(&process_id) {
            let seq = process.next_seq;
            process.next_seq += 1;
            process.exit_code = Some(exit_code);
            process.exit_seq = Some(seq);
            let _ = process.wake_tx.send(seq);
            process.events.publish(ExecProcessEvent::Exited {
                seq,
                exit_code,
                sandbox_denied: Some(false),
            });
        }
    }
    output_notify.notify_waiters();

    maybe_emit_closed(process_id, Arc::clone(&inner), None).await;
}

async fn finish_output_stream(process_id: ProcessId, stream: ExecOutputStream, inner: Arc<Inner>) {
    let gap = {
        let mut processes = inner.processes.lock().await;
        let Some(ProcessEntry::Running(process)) = processes.get_mut(&process_id) else {
            return;
        };
        let capture = process.session.output_capture();
        let complete = match stream {
            ExecOutputStream::Stdout => capture.stdout_complete(),
            ExecOutputStream::Stderr => capture.stderr_complete(),
            // Both terminal receivers report `Pty`, and one is a placeholder
            // that closes at spawn while the terminal is still producing output.
            // Judge the shared capture only once the last receiver has drained.
            ExecOutputStream::Pty => process.open_streams > 1 || capture.complete(),
        };
        let mut gap = None;
        if !complete {
            // Capture loss has an ordered position of its own, even if no
            // bytes were received. Reuse the existing live/read gap contract.
            let through_seq = process.next_seq;
            process.next_seq += 1;
            // At most one position per stream. Retain it independently so
            // reconnect/lag recovery neither discards earlier retained bytes
            // nor mistakes missing producer EOF for an evicted prefix.
            process.capture_gaps.push(ProcessCaptureGap { seq: through_seq, stream });
            process.events.publish(ExecProcessEvent::OutputGap {
                through_seq,
                capture_incomplete: Some(stream),
            });
            let _ = process.wake_tx.send(through_seq);
            gap = Some(Arc::clone(&process.output_notify));
        }
        if process.open_streams > 0 {
            process.open_streams -= 1;
        }
        gap
    };
    if let Some(output_notify) = gap {
        // Remote sessions publish strictly in sequence order. Without this
        // notification every later event, including close, waits forever
        // behind a sequence that was never sent.
        output_notify.notify_waiters();
    }

    maybe_emit_closed(process_id, inner, None).await;
}

async fn maybe_emit_closed(
    process_id: ProcessId,
    inner: Arc<Inner>,
    completed_signal: Option<&Arc<ExecCommandSession>>,
) {
    let (output_notify, start_generation) = {
        let mut processes = inner.processes.lock().await;
        let Some(ProcessEntry::Running(process)) = processes.get_mut(&process_id) else {
            return;
        };
        if let Some(session) = completed_signal {
            if !Arc::ptr_eq(session, &process.session) {
                return;
            }
            process.signals_in_flight -= 1;
        }
        if process.closed || process.open_streams != 0 || process.signals_in_flight != 0 {
            return;
        }
        // Closed describes root/output settlement, not shutdown proof. The
        // replay handoff below still refuses active/failed native control.
        if process.exit_code.is_none() {
            return;
        }
        // There is no longer an out-of-lock sandbox assessment. Commit the
        // close under the same lock that checked termination and stream state.
        // KD4 launches local processes without a sandbox; keep the wire field.
        let sandbox_denied = false;
        // Release empty jobs promptly; retained records must still be able to
        // cancel descendants after a natural root exit, without cancelling them
        // merely because output finished or the replay record later expires.
        // An admitted control operation rechecks closure after it releases the
        // native gate. Do not commit Closed or arm expiry before handoff.
        if !process.session.try_finish_for_replay() {
            return;
        }
        process.sandbox_denied = sandbox_denied;
        process.closed = true;
        let seq = process.next_seq;
        process.next_seq += 1;
        let _ = process.wake_tx.send(seq);
        process.events.publish(ExecProcessEvent::Closed {
            seq,
            sandbox_denied: Some(sandbox_denied),
        });
        (
            Arc::clone(&process.output_notify),
            Arc::clone(&process.start_generation),
        )
    };

    output_notify.notify_waiters();
    tokio::spawn(async move {
        tokio::time::sleep(EXITED_PROCESS_RETENTION).await;
        let retired = {
            let mut processes = inner.processes.lock().await;
            match processes.entry(process_id) {
                Entry::Occupied(entry)
                    if matches!(entry.get(), ProcessEntry::Running(process)
                        if process.closed && Arc::ptr_eq(&process.start_generation, &start_generation)) =>
                {
                    Some(entry.remove())
                }
                _ => None,
            }
        };
        // An explicit termination can race replay expiry. Dropping native
        // custody may wait for tree cleanup; never do that under the map lock.
        drop(retired);
    });

}
