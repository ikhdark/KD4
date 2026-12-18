use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_utils_pty::ExecCommandSession;
use codex_utils_pty::ProcessSignal as PtyProcessSignal;
use tokio::sync::watch;

use super::LocalExecProcess;
use super::LocalProcess;
use super::MAX_STDIN_CHUNK_BYTES;
use super::ProcessEntry;
use super::ProcessStartIdentity;
use super::maybe_emit_closed;
use crate::ExecProcess;
use crate::ExecProcessEventReceiver;
use crate::ExecProcessFuture;
use crate::ExecServerError;
use crate::ProcessId;
use crate::error::internal_error;
use crate::error::invalid_params;
use crate::error::invalid_request;
use crate::protocol::ProcessSignal;
use crate::protocol::ReadResponse;
use crate::protocol::WriteResponse;
use crate::protocol::WriteStatus;

const RETAINED_STDIN_WRITE_IDS_PER_PROCESS: usize = 4096;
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

/// Bounded cache and retirement floor for local stdin write IDs.
#[derive(Default)]
pub(super) struct AcceptedStdinWriteIds {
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

impl LocalProcess {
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
