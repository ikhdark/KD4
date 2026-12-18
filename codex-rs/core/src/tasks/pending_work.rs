//! Recover taskless reservations and wake idle turns for queued work.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use crate::session::session::Session;
use crate::state::ActiveTurn;
use crate::state::TurnState;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::SessionSource;

use codex_protocol::error::CodexErr;
use super::regular::RegularTask;

pub(crate) struct TasklessTurnStartupGuard {
    session: Arc<Session>,
    turn_state: Arc<tokio::sync::Mutex<TurnState>>,
    armed: bool,
}

impl TasklessTurnStartupGuard {
    pub(crate) fn new(
        session: &Arc<Session>,
        turn_state: Arc<tokio::sync::Mutex<TurnState>>,
    ) -> Self {
        Self {
            session: Arc::clone(session),
            turn_state,
            armed: true,
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TasklessTurnStartupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let session = Arc::clone(&self.session);
        let turn_state = Arc::clone(&self.turn_state);
        self.session.terminal_tasks.spawn(async move {
            session
                .recover_cancelled_taskless_placeholder(&turn_state)
                .await;
        });
    }
}

impl Session {
    pub(crate) async fn clear_taskless_placeholder(
        self: &Arc<Self>,
        expected_turn_state: &Arc<tokio::sync::Mutex<TurnState>>,
    ) {
        self.recover_cancelled_taskless_placeholder(expected_turn_state)
            .await;
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "taskless placeholder identity and pending input extraction must remain atomic"
    )]
    pub(super) async fn recover_cancelled_taskless_placeholder(
        self: &Arc<Self>,
        expected_turn_state: &Arc<tokio::sync::Mutex<TurnState>>,
    ) {
        let recovered = {
            let mut active_turn = self.active_turn.lock().await;
            if active_turn.as_ref().is_some_and(|active_turn| {
                active_turn.task.is_none()
                    && active_turn.terminal.is_none()
                    && Arc::ptr_eq(&active_turn.turn_state, expected_turn_state)
            }) {
                let recovered_work = self
                    .input_queue
                    .recover_pending_input_for_turn_state(
                        expected_turn_state.as_ref(),
                        /*suppress_mail_start*/ false,
                    )
                    .await;
                *active_turn = None;
                Some((recovered_work, true))
            } else if active_turn.as_ref().is_some_and(|active_turn| {
                Arc::ptr_eq(&active_turn.turn_state, expected_turn_state)
            }) {
                None
            } else {
                Some((
                    self.input_queue
                        .recover_pending_input_for_turn_state(
                            expected_turn_state.as_ref(),
                            /*suppress_mail_start*/ false,
                        )
                        .await,
                    false,
                ))
            }
        };
        let Some((recovered_work, cleared_placeholder)) = recovered else {
            return;
        };
        if cleared_placeholder && !recovered_work {
            self.notify_taskless_turn_cleared();
        }
    }

    pub(super) fn notify_taskless_turn_cleared(self: &Arc<Self>) {
        // Startup callers may hold admission and extension transaction permits.
        // Notify asynchronously so idle contributors can reacquire them.
        let session = Arc::clone(self);
        self.terminal_tasks.spawn(async move {
            session.emit_thread_idle_lifecycle_if_idle().await;
        });
    }

    /// Starts a regular turn when the session is idle and pending work is waiting.
    ///
    /// Pending work currently includes mailbox mail marked with `trigger_turn`.
    ///
    /// This helper generates a fresh sub-id for the synthetic turn before delegating to the
    /// explicit-sub-id variant.
    pub(crate) async fn maybe_start_turn_for_pending_work(self: &Arc<Self>) {
        self.maybe_start_turn_for_pending_work_with_sub_id(uuid::Uuid::new_v4().to_string())
            .await;
    }

    /// Starts a regular turn with the provided sub-id when pending work should wake an idle
    /// session.
    ///
    /// The turn is created only when there is mailbox mail marked with `trigger_turn`, and only
    /// if the session is currently idle.
    pub(crate) async fn maybe_start_turn_for_pending_work_with_sub_id(
        self: &Arc<Self>,
        mut sub_id: String,
    ) {
        while self.try_start_pending_work(sub_id).await {
            // Do not assign another legitimate wake the revoked reservation's
            // identity. Its mailbox FIFO and provenance are selected afresh.
            sub_id = uuid::Uuid::new_v4().to_string();
        }
    }

    async fn try_start_pending_work(self: &Arc<Self>, sub_id: String) -> bool {
        if self
            .shutting_down
            .load(std::sync::atomic::Ordering::Acquire)
            || self.terminal_interaction_pending.load(Ordering::Acquire)
            || self.session_start_suspended.load(Ordering::Acquire)
        {
            tracing::debug!(target: "codex_input_custody", phase = "pending_wake_blocked", thread_id = %self.thread_id, hook_suspended = self.session_start_suspended.load(Ordering::Acquire), "input custody boundary");
            return false;
        }
        if !self.input_queue.has_pending_turn_start_work().await {
            return false;
        }

        // All turn-start paths reserve the active slot while holding the same
        // admission guard. This keeps the pending-work path from publishing a
        // taskless placeholder ahead of an already admitted client start.
        let Ok(task_start_permit) = self.task_start_gate.acquire().await else {
            unreachable!("session-owned task-start semaphore is never closed");
        };
        if self
            .shutting_down
            .load(std::sync::atomic::Ordering::Acquire)
            || self.terminal_interaction_pending.load(Ordering::Acquire)
            || self.session_start_suspended.load(Ordering::Acquire)
            || !self.input_queue.has_pending_turn_start_work().await
        {
            return false;
        }

        let turn_state = {
            let mut active_turn = self.active_turn.lock().await;
            if active_turn.is_some()
                || self.terminal_interaction_pending.load(Ordering::Acquire)
                || self
                    .shutting_down
                    .load(std::sync::atomic::Ordering::Acquire)
            {
                return false;
            }
            let active_turn = active_turn.insert(ActiveTurn::default());
            Arc::clone(&active_turn.turn_state)
        };
        let mut startup_guard = TasklessTurnStartupGuard::new(self, Arc::clone(&turn_state));

        let turn_context = match self.new_default_admitted_turn_with_sub_id(sub_id.clone()).await {
            Ok(turn_context) => turn_context,
            Err(error) => {
                // Release only this reservation and retain queued input. A later
                // wake may succeed; do not retry an unavailable catalog in a loop.
                self.clear_taskless_placeholder(&turn_state).await;
                startup_guard.disarm();
                drop(task_start_permit);
                self.send_event_raw_without_materializing_rollout(codex_protocol::protocol::Event {
                    id: sub_id,
                    msg: EventMsg::Error(error.to_error_event(None)),
                })
                .await;
                return false;
            }
        };
        self.maybe_emit_model_warnings_for_turn(turn_context.as_ref())
            .await;
        let retry_turn_id = turn_context.sub_id.clone();
        let retry_source = turn_context.session_source.clone();
        // Context construction can outlive an interrupt that clears this wakeup's
        // placeholder; installation stays bound to the original reservation.
        let result = self
            .start_task_locked(
                &task_start_permit,
                Some(&turn_state),
                turn_context,
                Vec::new(),
                RegularTask::new(),
                /*pending_work_start*/ true,
                )
            .await;
        startup_guard.disarm();
        if matches!(result, Err(CodexErr::AgentLimitReached { .. })) {
            self.schedule_pending_work_capacity_retry(retry_turn_id, retry_source);
        }
        matches!(result, Err(CodexErr::TurnAborted))
    }

    fn schedule_pending_work_capacity_retry(
        self: &Arc<Self>,
        turn_id: String,
        session_source: SessionSource,
    ) {
        if self.pending_work_retry.swap(true, Ordering::AcqRel) {
            return;
        }
        tracing::debug!(target: "codex_input_custody", phase = "capacity_wait", thread_id = %self.thread_id, turn_id = %turn_id, "input custody boundary");
        let pending = Arc::clone(&self.pending_work_retry);
        let session = Arc::downgrade(self);
        let control = self.services.agent_control.clone();
        let cancelled = self.startup_cancellation.clone();
        self.terminal_tasks.spawn(async move {
            struct Reset(Arc<AtomicBool>);
            impl Drop for Reset {
                fn drop(&mut self) { self.0.store(false, Ordering::Release); }
            }
            let reset = Reset(pending);
            let guard = tokio::select! {
                biased;
                _ = cancelled.cancelled() => return,
                guard = control.wait_for_execution_capacity(&session_source) => guard,
            };
            let Some(session) = session.upgrade() else { return; };
            tracing::debug!(target: "codex_input_custody", phase = "capacity_wake", thread_id = %session.thread_id, turn_id = %turn_id, "input custody boundary");
            // Registration holds the acquired permit until exactly this retry
            // consumes it, or drops it if the input/turn/shutdown state changed.
            let Ok(_registration) = control.register_execution_permit(
                session.thread_id, &turn_id, guard,
            ) else { return; };
            drop(reset);
            Box::pin(session.maybe_start_turn_for_pending_work_with_sub_id(turn_id)).await;
        });
    }
}
