use super::*;
use tokio::sync::mpsc;

mod worker;

const SEQUENCE_OVERFLOWED: &str = "tool-history persistence sequence overflowed";
const WORKER_CLOSED: &str = "tool-history persistence worker is closed";

const TOOL_HISTORY_PENDING_COMMANDS: usize = 128;
const TOOL_HISTORY_PENDING_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct ToolHistoryByteCounter(usize);

impl std::io::Write for ToolHistoryByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

pub(in crate::session) enum ToolHistoryPersistenceCommand {
    Mutation(Box<crate::tool_history::ToolHistoryMutation>),
    Checkpoint,
    ReplaceSnapshot {
        snapshot: Box<crate::tool_history::ToolHistoryState>,
        rollout_barrier: LiveThread,
    },
}

impl ToolHistoryPersistenceCommand {
    pub(in crate::session) fn charge_mutation(mutation: crate::tool_history::ToolHistoryMutation) -> (Self, usize) {
        let command = Self::Mutation(Box::new(mutation));
        let bytes = command.retained_bytes();
        (command, bytes)
    }

    pub(in crate::session) fn as_mutation(&self) -> &crate::tool_history::ToolHistoryMutation {
        match self {
            Self::Mutation(mutation) => mutation,
            _ => unreachable!("expected a prepared tool-history mutation"),
        }
    }

    pub(in crate::session) fn retained_bytes(&self) -> usize {
        let mut counter = ToolHistoryByteCounter::default();
        let result = match self {
            Self::Mutation(mutation) => serde_json::to_writer(&mut counter, mutation),
            Self::ReplaceSnapshot { snapshot, .. } => serde_json::to_writer(&mut counter, snapshot),
            Self::Checkpoint => return std::mem::size_of::<Self>(),
        };
        if result.is_err() { return usize::MAX; }
        counter.0.saturating_add(std::mem::size_of::<Self>())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::session) enum ToolHistoryPersistenceEnqueueError {
    ReadOnly,
    SequenceOverflow,
    WorkerClosed,
}

impl std::fmt::Display for ToolHistoryPersistenceEnqueueError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReadOnly => {
                formatter.write_str("completed-tool history is read-only for this session")
            }
            Self::SequenceOverflow => {
                formatter.write_str(SEQUENCE_OVERFLOWED)
            }
            Self::WorkerClosed => formatter.write_str(WORKER_CLOSED),
        }
    }
}

impl std::error::Error for ToolHistoryPersistenceEnqueueError {}

struct PendingToolHistoryPersistence {
    sequence: u64,
    command: ToolHistoryPersistenceCommand,
    description: &'static str,
    retained_bytes: usize,
}

#[derive(Default)]
struct ToolHistoryPersistenceState {
    next_sequence: u64,
    pending: Vec<PendingToolHistoryPersistence>,
    // Includes the worker's active batch, not just the pending Vec.
    resident_commands: usize,
    resident_bytes: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::session) enum ToolHistoryPersistenceError {
    SequenceOverflow,
    WorkerClosed,
    Persistence(String),
}

impl std::fmt::Display for ToolHistoryPersistenceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SequenceOverflow => {
                formatter.write_str(SEQUENCE_OVERFLOWED)
            }
            Self::WorkerClosed => formatter.write_str(WORKER_CLOSED),
            Self::Persistence(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ToolHistoryPersistenceError {}

impl From<ToolHistoryPersistenceEnqueueError> for ToolHistoryPersistenceError {
    fn from(error: ToolHistoryPersistenceEnqueueError) -> Self {
        match error {
            ToolHistoryPersistenceEnqueueError::ReadOnly => Self::Persistence(error.to_string()),
            ToolHistoryPersistenceEnqueueError::SequenceOverflow => Self::SequenceOverflow,
            ToolHistoryPersistenceEnqueueError::WorkerClosed => Self::WorkerClosed,
        }
    }
}

#[derive(Clone, Default)]
struct ToolHistoryPersistenceProgress {
    completed_sequence: u64,
    failure: Option<(u64, ToolHistoryPersistenceError)>,
}

struct ToolHistoryPersistenceWorker {
    shutdown: tokio_util::sync::CancellationToken,
    stopped: tokio_util::sync::CancellationToken,
    // Retain the worker with the queue. Shutdown interrupts idle/gate waits, but
    // an active file write keeps its permit until the actual operation completes.
    _task: tokio::task::JoinHandle<()>,
}

impl Drop for ToolHistoryPersistenceWorker {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

#[derive(Clone)]
pub(in crate::session) struct ToolHistoryPersistenceQueue {
    read_only: bool,
    state: Arc<tokio::sync::Mutex<ToolHistoryPersistenceState>>,
    wake_tx: mpsc::Sender<()>,
    progress: watch::Receiver<ToolHistoryPersistenceProgress>,
    progress_tx: watch::Sender<ToolHistoryPersistenceProgress>,
    mirror: Arc<tokio::sync::Mutex<crate::tool_history::ToolHistoryState>>,
    _worker: Arc<ToolHistoryPersistenceWorker>,
}

impl ToolHistoryPersistenceQueue {
    pub(in crate::session) async fn writer(&self) -> ToolHistoryPersistenceWriter<'_> {
        let mut progress = self.progress.clone();
        loop {
            {
                let state = self.state.lock().await;
                if (state.resident_commands < TOOL_HISTORY_PENDING_COMMANDS
                    && state.resident_bytes < TOOL_HISTORY_PENDING_BYTES)
                    || self.wake_tx.is_closed()
                {
                    return ToolHistoryPersistenceWriter {
                        read_only: self.read_only,
                        state,
                        wake_tx: &self.wake_tx,
                        progress_tx: &self.progress_tx,
                    };
                }
            }
            // Never hold queue/session state or I/O admission while waiting.
            // A single oversized command is accepted intact; it stops further
            // admission until its batch settles instead of dropping evidence.
            let stopped = tokio::select! {
                result = progress.changed() => result.is_err(),
                _ = self._worker.stopped.cancelled() => true,
            };
            if stopped {
                return ToolHistoryPersistenceWriter {
                    read_only: self.read_only,
                    state: self.state.lock().await,
                    wake_tx: &self.wake_tx,
                    progress_tx: &self.progress_tx,
                };
            }
        }
    }


    pub(in crate::session) fn check_failure(&self) -> Result<(), ToolHistoryPersistenceError> {
        match &self.progress.borrow().failure {
            Some((_, error)) => Err(error.clone()),
            None if self.wake_tx.is_closed() => Err(ToolHistoryPersistenceError::WorkerClosed),
            None => Ok(()),
        }
    }

    pub(in crate::session) async fn drain(&self) -> Result<(), ToolHistoryPersistenceError> {
        if self.wake_tx.is_closed() {
            return Err(ToolHistoryPersistenceError::WorkerClosed);
        }
        let target_sequence = self.state.lock().await.next_sequence;
        self.wait_for_sequence(target_sequence).await
    }

    pub(in crate::session) async fn checkpoint(&self) -> Result<(), ToolHistoryPersistenceError> {
        // A read-only queue cannot have accepted mutations to flush.
        if self.read_only {
            return Ok(());
        }
        let target_sequence = self.writer().await.enqueue_command(
            ToolHistoryPersistenceCommand::Checkpoint,
            "completed-tool history checkpoint",
        )?;
        self.wait_for_sequence(target_sequence).await
    }

    /// Called after turn/ordered-commit admission has drained. A cancelled
    /// shutdown observer must not cancel an in-flight blocking ledger write.
    pub(in crate::session) async fn shutdown(&self) -> Result<(), ToolHistoryPersistenceError> {
        if !self._worker.shutdown.is_cancelled() {
            self.checkpoint().await?;
            self._worker.shutdown.cancel();
        }
        self._worker.stopped.cancelled().await;
        Ok(())
    }

    async fn wait_for_sequence(
        &self,
        target_sequence: u64,
    ) -> Result<(), ToolHistoryPersistenceError> {
        let mut progress = self.progress.clone();
        loop {
            {
                let current = progress.borrow_and_update();
                if current.completed_sequence >= target_sequence {
                    return Ok(());
                }
                if let Some((failed_sequence, error)) = &current.failure
                    && *failed_sequence >= target_sequence
                {
                    return Err(error.clone());
                }
            }
            tokio::select! {
                result = progress.changed() => {
                    result.map_err(|_| ToolHistoryPersistenceError::WorkerClosed)?;
                }
                _ = self._worker.stopped.cancelled() => {
                    return if progress.borrow().completed_sequence >= target_sequence {
                        Ok(())
                    } else {
                        Err(ToolHistoryPersistenceError::WorkerClosed)
                    };
                }
            }
        }
    }

    pub(in crate::session) async fn replace_mirror(&self, state: crate::tool_history::ToolHistoryState) {
        *self.mirror.lock().await = state;
    }



}

/// Acquired before changing session history so publishing its matching queue
/// entry needs no await and cannot be separated from that change by cancellation.
pub(in crate::session) struct ToolHistoryPersistenceWriter<'a> {
    read_only: bool,
    state: tokio::sync::MutexGuard<'a, ToolHistoryPersistenceState>,
    wake_tx: &'a mpsc::Sender<()>,
    progress_tx: &'a watch::Sender<ToolHistoryPersistenceProgress>,
}

impl<'queue> ToolHistoryPersistenceWriter<'queue> {
    pub(in crate::session) fn enqueue_prepared_mutation(
        &mut self,
        command: ToolHistoryPersistenceCommand,
        retained_bytes: usize,
        description: &'static str,
    ) -> Result<(), ToolHistoryPersistenceEnqueueError> {
        self.enqueue_command_with_charge(command, retained_bytes, description).map(|_| ())
    }

    pub(in crate::session) fn reserve_snapshot<'writer>(
        &'writer mut self,
        command: ToolHistoryPersistenceCommand,
        retained_bytes: usize,
    ) -> Result<ToolHistorySnapshotReservation<'writer, 'queue>, ToolHistoryPersistenceEnqueueError>
    {
        let prior_sequence = self.state.next_sequence;
        let prior_pending_len = self.state.pending.len();
        let sequence = match self.enqueue_command_with_charge(
            command, retained_bytes, "compacted completed-tool history checkpoint",
        ) {
            Ok(sequence) => sequence,
            Err(error) => {
                self.state.pending.truncate(prior_pending_len);
                self.state.next_sequence = prior_sequence;
                return Err(error);
            }
        };
        Ok(ToolHistorySnapshotReservation {
            writer: self,
            prior_sequence,
            sequence,
            committed: false,
        })
    }

    fn enqueue_command(
        &mut self,
        command: ToolHistoryPersistenceCommand,
        description: &'static str,
    ) -> Result<u64, ToolHistoryPersistenceEnqueueError> {
        let retained_bytes = command.retained_bytes();
        self.enqueue_command_with_charge(command, retained_bytes, description)
    }

    fn enqueue_command_with_charge(
        &mut self,
        command: ToolHistoryPersistenceCommand,
        retained_bytes: usize,
        description: &'static str,
    ) -> Result<u64, ToolHistoryPersistenceEnqueueError> {
        if self.read_only {
            return Err(ToolHistoryPersistenceEnqueueError::ReadOnly);
        }
        if self.wake_tx.is_closed() {
            return Err(ToolHistoryPersistenceEnqueueError::WorkerClosed);
        }
        let sequence = next_tool_history_persistence_sequence(self.state.next_sequence)
            .ok_or(ToolHistoryPersistenceEnqueueError::SequenceOverflow)?;
        self.state.next_sequence = sequence;
        self.state.resident_commands = self.state.resident_commands.saturating_add(1);
        self.state.resident_bytes = self.state.resident_bytes.saturating_add(retained_bytes);
        self.state.pending.push(PendingToolHistoryPersistence {
            sequence,
            command,
            description,
            retained_bytes,
        });
        match self.wake_tx.try_send(()) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(())) => {}
            Err(mpsc::error::TrySendError::Closed(())) => {
                let _ = self.state.pending.pop();
                self.state.next_sequence = sequence - 1;
                self.state.resident_commands = self.state.resident_commands.saturating_sub(1);
                self.state.resident_bytes = self.state.resident_bytes.saturating_sub(retained_bytes);
                self.progress_tx.send_modify(|_| {});
                return Err(ToolHistoryPersistenceEnqueueError::WorkerClosed);
            }
        }
        Ok(sequence)
    }
}

/// A queued snapshot stays behind the exclusively held writer until its
/// matching rollout/live-history commit succeeds. Failed or canceled preparation
/// rolls it back before the worker can observe it.
pub(in crate::session) struct ToolHistorySnapshotReservation<'writer, 'queue> {
    writer: &'writer mut ToolHistoryPersistenceWriter<'queue>,
    prior_sequence: u64,
    sequence: u64,
    committed: bool,
}

impl ToolHistorySnapshotReservation<'_, '_> {
    pub(in crate::session) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for ToolHistorySnapshotReservation<'_, '_> {
    fn drop(&mut self) {
        if !self.committed {
            if let Some(index) = self.writer.state.pending.iter()
                .position(|request| request.sequence == self.sequence)
            {
                let request = self.writer.state.pending.remove(index);
                self.writer.state.resident_commands = self.writer.state.resident_commands.saturating_sub(1);
                self.writer.state.resident_bytes = self.writer.state.resident_bytes.saturating_sub(request.retained_bytes);
                self.writer.progress_tx.send_modify(|_| {});
            }
            self.writer.state.next_sequence = self.prior_sequence;
        }
    }
}

pub(in crate::session) fn next_tool_history_persistence_sequence(current: u64) -> Option<u64> {
    current.checked_add(1)
}
