mod handle;
mod output;

use std::collections::HashMap;
use std::collections::VecDeque;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::time::Duration;

use codex_protocol::shell_environment;
use codex_utils_pty::ExecCommandSession;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::ExecBackend;
use crate::ExecBackendFuture;
use crate::ExecProcessEvent;
use crate::ExecServerError;
use crate::ProcessId;
use crate::StartedExecProcess;
use crate::process::ExecProcessEventLog;
use crate::process_sandbox::prepare_exec_request_cancellable;
use crate::protocol::ExecOutputStream;
use crate::protocol::ExecParams;
use crate::protocol::ProcessCaptureGap;
use crate::error::internal_error;
use crate::error::invalid_request;

use self::handle::AcceptedStdinWriteIds;
use self::output::RetainedOutputChunk;
use self::output::stream_output;

const RETAINED_OUTPUT_BYTES_PER_PROCESS: usize = 1024 * 1024;
const PROCESS_EVENT_CHANNEL_CAPACITY: usize = 256;
// Accepted but unwritten stdin is bounded by the writer's byte custody in
// `codex_utils_pty` (8 MiB per process, 32 MiB across processes), not by the
// writer queue length.
/// Maximum bytes admitted by one executor process write.
pub const MAX_STDIN_CHUNK_BYTES: usize = 1024 * 1024;
const EXITED_PROCESS_RETENTION: Duration = Duration::from_secs(30);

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
