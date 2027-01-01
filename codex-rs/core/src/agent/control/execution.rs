use super::AgentControl;
use crate::session::session::Session;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;

type ExecutionPermitKey = (ThreadId, String);

pub(super) struct AgentExecutionLimiter {
    permits: OnceLock<Arc<Semaphore>>,
    max_threads: usize,
    pending: Mutex<HashMap<ExecutionPermitKey, AgentExecutionGuard>>,
}

/// The semaphore owns both admission and the FIFO wakeup on release.
pub(crate) struct AgentExecutionGuard {
    _permit: OwnedSemaphorePermit,
}

/// Only the sender may disarm cleanup after queue ownership transfers.
pub(crate) struct AgentExecutionPermitRegistration(AgentExecutionPermitCleanup);

pub(crate) struct AgentExecutionPermitCleanup {
    limiter: Arc<AgentExecutionLimiter>,
    key: Option<ExecutionPermitKey>,
}

pub(crate) struct AgentExecutionPermitThreadCleanup {
    limiter: Arc<AgentExecutionLimiter>,
    thread_id: ThreadId,
}

impl AgentExecutionPermitRegistration {
    pub(crate) fn commit(mut self) {
        self.0.key = None;
    }
}

impl Drop for AgentExecutionPermitCleanup {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.limiter.remove_pending(&key);
        }
    }
}

impl Drop for AgentExecutionPermitThreadCleanup {
    fn drop(&mut self) {
        self.limiter.remove_pending_for_thread(self.thread_id);
    }
}

impl AgentControl {
    pub(crate) async fn reserve_execution_capacity_for_op(
        &self,
        thread_id: ThreadId,
        op: &Op,
    ) -> CodexResult<Option<AgentExecutionGuard>> {
        self.reserve_execution_capacity_for_turn_start(thread_id, op_starts_turn(op))
            .await
    }

    pub(super) async fn reserve_execution_capacity_for_turn_start(
        &self,
        thread_id: ThreadId,
        starts_turn: bool,
    ) -> CodexResult<Option<AgentExecutionGuard>> {
        if !starts_turn {
            return Ok(None);
        }
        let state = self.upgrade()?;
        let thread = state.get_thread(thread_id).await?;
        if thread.codex.session.active_turn.lock().await.is_some() {
            return Ok(None);
        }
        self.reserve_execution_capacity(&thread.session_source)
    }

    /// The slot a new worker will run in. It is held from before admission, so that a worker
    /// that was admitted can always start.
    pub(crate) fn try_reserve_worker_slot(&self) -> Option<AgentExecutionGuard> {
        self.agent_execution_limiter.try_guard().ok()
    }

    /// Waits in the same FIFO queue as agents that hold accepted work.
    pub(crate) async fn wait_for_worker_slot(&self) -> AgentExecutionGuard {
        self.agent_execution_limiter.guard().await
    }

    pub(crate) fn reserve_execution_capacity(
        &self,
        session_source: &SessionSource,
    ) -> CodexResult<Option<AgentExecutionGuard>> {
        if !super::is_thread_spawn(session_source) {
            return Ok(None);
        }
        self.agent_execution_limiter.try_guard().map(Some)
    }

    pub(crate) fn register_execution_permit(
        &self,
        thread_id: ThreadId,
        submission_id: &str,
        guard: Option<AgentExecutionGuard>,
    ) -> CodexResult<AgentExecutionPermitRegistration> {
        let limiter = Arc::clone(&self.agent_execution_limiter);
        let key = if let Some(guard) = guard {
            let key = (thread_id, submission_id.to_string());
            limiter.insert_pending(key.clone(), guard)?;
            Some(key)
        } else {
            None
        };
        Ok(AgentExecutionPermitRegistration(AgentExecutionPermitCleanup {
            limiter,
            key,
        }))
    }

    /// Accepted work queues on the same FIFO admission owner as new arrivals.
    /// Cancelling this future removes its waiter without consuming capacity.
    pub(crate) async fn wait_for_execution_capacity(
        &self,
        session_source: &SessionSource,
    ) -> Option<AgentExecutionGuard> {
        if !super::is_thread_spawn(session_source) {
            return None;
        }
        Some(self.agent_execution_limiter.guard().await)
    }

    pub(crate) fn execution_permit_cleanup(
        &self,
        thread_id: ThreadId,
        submission_id: &str,
    ) -> AgentExecutionPermitCleanup {
        AgentExecutionPermitCleanup {
            limiter: Arc::clone(&self.agent_execution_limiter),
            key: Some((thread_id, submission_id.to_string())),
        }
    }

    pub(crate) fn execution_permit_thread_cleanup(
        &self,
        thread_id: ThreadId,
    ) -> AgentExecutionPermitThreadCleanup {
        AgentExecutionPermitThreadCleanup {
            limiter: Arc::clone(&self.agent_execution_limiter),
            thread_id,
        }
    }

    pub(crate) fn execution_guard_for_task(
        &self,
        thread_id: ThreadId,
        submission_id: &str,
        session_source: &SessionSource,
    ) -> CodexResult<Option<AgentExecutionGuard>> {
        if let Some(guard) = self
            .agent_execution_limiter
            .take_pending(thread_id, submission_id)
        {
            return Ok(Some(guard));
        }
        self.reserve_execution_capacity(session_source)
    }
}

impl Session {
    /// A worker that only waits needs no slot. True when this turn held one and gave it back.
    pub(crate) async fn release_execution_slot(&self, turn_id: &str) -> bool {
        let mut active = self.active_turn.lock().await;
        active.as_mut()
            .and_then(|turn| turn.task.as_mut())
            .filter(|task| task.turn_context.sub_id == turn_id)
            .and_then(|task| task.agent_execution_guard.take())
            .is_some()
    }

    /// Takes a slot again for the same turn, in the queue that new workers use.
    pub(crate) async fn reclaim_execution_slot(&self, turn_id: &str) {
        let guard = self.services.agent_control.agent_execution_limiter.guard().await;
        let mut active = self.active_turn.lock().await;
        if let Some(task) = active.as_mut()
            .and_then(|turn| turn.task.as_mut())
            .filter(|task| task.turn_context.sub_id == turn_id && task.agent_execution_guard.is_none())
        {
            task.agent_execution_guard = Some(guard);
        }
    }
}

impl AgentExecutionLimiter {
    pub(super) fn new(max_threads: usize) -> Self {
        Self {
            permits: OnceLock::new(),
            max_threads,
            pending: Mutex::default(),
        }
    }

    pub(super) fn max_threads(&self) -> usize {
        self.max_threads
    }

    fn permits(&self) -> Arc<Semaphore> {
        Arc::clone(self.permits.get_or_init(|| {
            Arc::new(Semaphore::new(
                self.max_threads().min(Semaphore::MAX_PERMITS),
            ))
        }))
    }

    async fn guard(&self) -> AgentExecutionGuard {
        #[expect(
            clippy::expect_used,
            reason = "the limiter owns its semaphore privately and never closes it"
        )]
        let permit = self.permits().acquire_owned().await.expect("execution semaphore is never closed");
        AgentExecutionGuard { _permit: permit }
    }

    fn try_guard(&self) -> CodexResult<AgentExecutionGuard> {
        let max_threads = self.max_threads();
        let permit = self
            .permits()
            .try_acquire_owned()
            .map_err(|_| CodexErr::AgentLimitReached { max_threads })?;
        Ok(AgentExecutionGuard { _permit: permit })
    }

    fn insert_pending(
        &self,
        key: ExecutionPermitKey,
        guard: AgentExecutionGuard,
    ) -> CodexResult<()> {
        match self.pending().entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(guard);
                Ok(())
            }
            Entry::Occupied(entry) => Err(CodexErr::Fatal(format!(
                "execution permit already registered for submission {} on thread {}",
                entry.key().1,
                entry.key().0
            ))),
        }
    }

    fn take_pending(
        &self,
        thread_id: ThreadId,
        submission_id: &str,
    ) -> Option<AgentExecutionGuard> {
        self.pending()
            .remove(&(thread_id, submission_id.to_string()))
    }

    fn remove_pending(&self, key: &ExecutionPermitKey) {
        self.pending().remove(key);
    }

    fn remove_pending_for_thread(&self, thread_id: ThreadId) {
        self.pending()
            .retain(|(pending_thread_id, _), _| *pending_thread_id != thread_id);
    }

    fn pending(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<ExecutionPermitKey, AgentExecutionGuard>> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn op_starts_turn(op: &Op) -> bool {
    matches!(op, Op::UserInput { .. })
        || matches!(op, Op::InterAgentCommunication { communication } if communication.trigger_turn)
}

