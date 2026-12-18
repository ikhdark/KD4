//! Admit and install a turn worker into its active reservation.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use tokio::sync::Notify;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::field;
use tracing::info_span;
use tracing::trace_span;

use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::state::ActiveTurn;
use crate::state::RunningTask;
use crate::state::TurnState;
use crate::state::TurnTerminalCoordinator;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnAbortReason;

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;

use super::SessionTask;
use super::TasklessTurnStartupGuard;
use super::WorkerDoneNotifier;

impl Session {
    pub async fn spawn_task<T: SessionTask>(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        input: Vec<TurnInput>,
        task: T,
    ) {
        let turn_id = turn_context.sub_id.clone();
        if let Err(error) = self
            .spawn_replacing_task(turn_context, input, task, /*manual_compact*/ None)
            .await
        {
            // The execution guard reports its own protocol error. Record
            // rejection here without double-publishing that event.
            tracing::warn!(target: "codex_core::tasks", %error, %turn_id, "session task was not admitted");
        }
    }


    pub(crate) async fn spawn_replacing_task<T: SessionTask>(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        input: Vec<TurnInput>,
        task: T,
        manual_compact: Option<&crate::session::ManualCompactAdmission>,
    ) -> CodexResult<()> {
        let Ok(task_start_permit) = self.task_start_gate.acquire().await else {
            unreachable!("session-owned task-start semaphore is never closed");
        };
        // Claim the compaction before the first irreversible replacement effect.
        // Stop either revokes a queued compaction or joins this dispatch under
        // the task-start gate and targets exactly the installed turn.
        if manual_compact.is_some_and(|admission| !admission.install()) {
            return Err(CodexErr::TurnAborted);
        }
        self.abort_all_tasks(TurnAbortReason::Replaced).await;
        self.start_task_locked(
            &task_start_permit,
            /*reservation*/ None,
            turn_context,
            input,
            task,
            /*pending_work_start*/ false,
        )
        .await
    }

    pub(crate) async fn start_task_with_admission<T: SessionTask>(
        self: &Arc<Self>,
        task_start_permit: &tokio::sync::SemaphorePermit<'_>,
        turn_context: Arc<TurnContext>,
        input: Vec<TurnInput>,
        task: T,
    ) -> CodexResult<()> {
        self.start_task_locked(
            task_start_permit,
            /*reservation*/ None,
            turn_context,
            input,
            task,
            /*pending_work_start*/ false,
        )
        .await
    }

    /// Installs a task only into the taskless reservation its caller published.
    /// Interrupt or shutdown can clear that placeholder while the caller awaits
    /// turn-context construction; startup must then fail instead of creating a
    /// new reservation for work the interrupt already returned to the queue.
    pub(crate) async fn start_reserved_task_with_admission<T: SessionTask>(
        self: &Arc<Self>,
        task_start_permit: &tokio::sync::SemaphorePermit<'_>,
        reservation: &Arc<tokio::sync::Mutex<TurnState>>,
        turn_context: Arc<TurnContext>,
        input: Vec<TurnInput>,
        task: T,
    ) -> CodexResult<()> {
        self.start_task_locked(
            task_start_permit,
            Some(reservation),
            turn_context,
            input,
            task,
            /*pending_work_start*/ false,
        )
        .await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Reservation validation, initial-input ownership and validation publication stay atomic with task installation"
    )]
    pub(super) async fn start_task_locked<T: SessionTask>(
        self: &Arc<Self>,
        _task_start_permit: &tokio::sync::SemaphorePermit<'_>,
        reservation: Option<&Arc<tokio::sync::Mutex<TurnState>>>,
        mut turn_context: Arc<TurnContext>,
        input: Vec<TurnInput>,
        task: T,
        pending_work_start: bool,
    ) -> CodexResult<()> {
        let explicit_input = !input.is_empty();
        let start_fence = input
            .iter()
            .find_map(TurnInput::start_fence)
            .map(|fence| fence.cancellation.clone());
        let turn_state = {
            let mut active_turn = self.active_turn.lock().await;
            match active_turn.as_ref() {
                Some(active_turn)
                    if active_turn.task.is_some() || active_turn.terminal.is_some() =>
                {
                    return Err(CodexErr::InvalidRequest(
                        "a turn is already active".to_string(),
                    ));
                }
                Some(active_turn)
                    if reservation.is_none_or(|reservation| {
                        Arc::ptr_eq(&active_turn.turn_state, reservation)
                    }) =>
                {
                    Arc::clone(&active_turn.turn_state)
                }
                None if reservation.is_none() => {
                    Arc::clone(&active_turn.insert(ActiveTurn::default()).turn_state)
                }
                // The caller's reservation was cleared or replaced before startup
                // reached installation. Never recreate it here.
                _ => {
                    drop(active_turn);
                    if let Some(reservation) = reservation {
                        self.recover_cancelled_taskless_placeholder(reservation)
                            .await;
                    }
                    return Err(CodexErr::Fatal(
                        "turn start reservation was lost before task installation".to_string(),
                    ));
                }
            }
        };
        let mut startup_guard = TasklessTurnStartupGuard::new(self, Arc::clone(&turn_state));
        if self.terminal_interaction_pending.load(Ordering::Acquire)
            || self
                .shutting_down
                .load(std::sync::atomic::Ordering::Acquire)
        {
            self.recover_cancelled_taskless_placeholder(&turn_state)
                .await;
            startup_guard.disarm();
            return Err(CodexErr::InvalidRequest(
                "the thread is shutting down".to_string(),
            ));
        }
        let agent_execution_guard = match self.services.agent_control.execution_guard_for_task(
            self.thread_id,
            &turn_context.sub_id,
            &turn_context.session_source,
        ) {
            Ok(guard) => guard,
            Err(err) => {
                self.recover_cancelled_taskless_placeholder(&turn_state)
                    .await;
                startup_guard.disarm();
                self.send_event(
                    turn_context.as_ref(),
                    EventMsg::Error(err.to_error_event(None)),
                )
                .await;
                return Err(err);
            }
        };
        let task: Arc<dyn SessionTask> = Arc::new(task);
        let task_kind = task.kind();
        let span_name = task.span_name();
        let turn_started_at_unix_ms = turn_context.turn_timing_state.mark_turn_started();
        turn_context.turn_timing_state.bind_runtime_observations(
            &self.thread_id.to_string(), &turn_context.sub_id);
        turn_context
            .turn_metadata_state
            .set_turn_started_at_unix_ms(turn_started_at_unix_ms);
        let token_usage_at_turn_start = self.total_token_usage().await.unwrap_or_default();

        let cancellation_token = CancellationToken::new();
        let auxiliary_cancellation_token = cancellation_token.child_token();
        let done = Arc::new(Notify::new());
        let worker_done = Arc::new(AtomicBool::new(false));
        let terminal = TurnTerminalCoordinator::new_with_tool_call_acceptance(
            turn_context.sub_id.clone(),
            Arc::clone(&turn_context.tool_call_acceptance),
        );

        let regular = task.consumes_initial_turn_input();
        let child = turn_context.session_source.is_non_root_agent();
        let Some(selected) = self.input_queue
            .transfer_pending_input_to_turn_state(
                &self.active_turn,
                &turn_state,
                pending_work_start,
                /*select_validation_origin*/ pending_work_start && regular && child,
            )
            .await
        else {
            self.recover_cancelled_taskless_placeholder(&turn_state)
                .await;
            startup_guard.disarm();
            return Err(CodexErr::Fatal(
                "turn start reservation was lost before task installation".to_string(),
            ));
        };
        // The queue snapshot may have lost its sole wake after reservation.
        // Roll back the taskless owner, keeping every admitted input available.
        if pending_work_start && !selected.has_start_work {
            self.recover_cancelled_taskless_placeholder(&turn_state).await;
            startup_guard.disarm();
            return Err(CodexErr::TurnAborted);
        }
        // Root lookup must not hold the child's active-turn or queue locks.
        // If cancellation removes the reservation during lookup, the final
        // identity check below drops this provisional context without a write.
        let rebind = self
            .rebind_selected_start_validation(&mut turn_context, selected.validation_origin.as_ref())
            .await?;
        // The selected envelope owns both wake and validation provenance. A
        // replacement attempt may use neither. Keep the exact binding through
        // installation; turn preparation rechecks it before polling the model.
        let typed_followup = if let Some(mail) = selected.tool_followup_mail.as_ref() {
            let checked = match mail.typed_followup {
                Some(attempt) => self.services.agent_control.task_coordinator()
                    .lock_active_typed_followup(attempt, &mail.recipient, self.thread_id)
                    .await.map_err(std::io::Error::other),
                None => Ok(None),
            };
            match checked {
                Ok(Some(active)) => Some(active),
                checked => {
                    let result = match checked {
                        Ok(None) => self.discard_stale_followup(mail).await,
                        Err(error) => Err(error),
                        Ok(Some(_)) => unreachable!(),
                    };
                    self.recover_cancelled_taskless_placeholder(&turn_state).await;
                    startup_guard.disarm();
                    result?;
                    // Let pending-work scheduling select the next valid wake.
                    return Err(CodexErr::TurnAborted);
                }
            }
        } else {
            None
        };
        let publish_validation = rebind
            || (regular && !child && explicit_input
                && turn_context.validation_root_turn
                    == (self.thread_id.to_string(), turn_context.sub_id.clone()));
        let start_tx = {
            let mut active = self.active_turn.lock().await;
            let reservation_is_current = active.as_ref().is_some_and(|turn| {
                turn.task.is_none()
                    && turn.terminal.is_none()
                    && Arc::ptr_eq(&turn.turn_state, &turn_state)
                    && !self.terminal_interaction_pending.load(Ordering::Acquire)
                    && !self
                        .shutting_down
                        .load(std::sync::atomic::Ordering::Acquire)
            });
            'install: {
                if !reservation_is_current {
                    break 'install Err(CodexErr::Fatal(
                        "turn start reservation was lost before task installation".into(),
                    ));
                }
                let Some(turn) = active.as_mut() else {
                    unreachable!("validated taskless turn reservation must remain present");
                };
                let done_clone = Arc::clone(&done);
                let worker_done_clone = Arc::clone(&worker_done);
                let session = Arc::clone(self);
                let ctx = Arc::clone(&turn_context);
                let task_for_run = Arc::clone(&task);
                let task_input = if regular {
                    self.input_queue
                        .prepare_initial_input(&turn.turn_state, input)
                        .await
                } else {
                    input
                };
                // Take session state last; no queue locks or cross-session
                // lookup occur while it is held. Publish after both task slots
                // are installed and before the worker can observe the context.
                let commit_validation = if publish_validation {
                    Some(self.lock_turn_start_validation().await)
                } else {
                    None
                };
                if start_fence.as_ref().is_some_and(CancellationToken::is_cancelled) {
                    break 'install Err(CodexErr::TurnAborted);
                }
                if self.shutting_down.load(Ordering::Acquire) {
                    break 'install Err(CodexErr::InvalidRequest("the thread is shutting down".into()));
                }
                // Last check after every await: a revoked wake cannot install
                // a worker or publish speculative validation. A winning
                // installation publishes its exact association before unlock.
                let _wake_install = if let Some(wake) = selected.followup_wake.as_ref() {
                    let Some(guard) = wake.install(&turn_context.sub_id) else {
                        break 'install Err(CodexErr::TurnAborted);
                    };
                    turn_context.bind_incoming_followup(Arc::clone(wake));
                    Some(guard)
                } else {
                    None
                };
                if let Some(active) = typed_followup.as_ref() {
                    turn_context.agent_task_binding.get_or_init(|| Some(active.binding.clone()));
                }
                let task_cancellation_token = cancellation_token.child_token();
                let lifecycle_token_usage = token_usage_at_turn_start.clone();
                let (start_tx, start_rx) = oneshot::channel::<()>();
                // Task-owned turn spans keep a core-owned span open for the
                // full task lifecycle after the submission dispatch span ends.
                let reasoning_effort = turn_context.effective_reasoning_effort_for_tracing();
                let task_span = info_span!(target: "codex_core::tasks",
                    "turn",
                    otel.name = span_name,
                    thread.id = %self.thread_id,
                    turn.id = %turn_context.sub_id,
                    model = %turn_context.model_info.slug,
                    codex.turn.reasoning_effort = %reasoning_effort,
                    codex.turn.token_usage.input_tokens = field::Empty,
                    codex.turn.token_usage.cached_input_tokens = field::Empty,
                    codex.turn.token_usage.non_cached_input_tokens = field::Empty,
                    codex.turn.token_usage.output_tokens = field::Empty,
                    codex.turn.token_usage.reasoning_output_tokens = field::Empty,
                    codex.turn.token_usage.total_tokens = field::Empty,
                );
                // Capture the notifier before spawn: abort can drop the future
                // before it has ever been polled.
                let done_notifier = WorkerDoneNotifier {
                    notify: done_clone,
                    worker_done: worker_done_clone,
                };
                let worker_handle = tokio::spawn(
                    async move {
                        let _done_notifier = done_notifier;
                        // Do not let a fast worker finish before its RunningTask and terminal
                        // coordinator are visible under the active-turn lock.
                        let _ = start_rx.await;
                        ctx.turn_timing_state.mark_turn_worker_started();
                        session
                            .emit_turn_start_lifecycle(ctx.as_ref(), &lifecycle_token_usage)
                            .await;
                        task_for_run
                            .run(
                                session,
                                ctx,
                                task_input,
                                task_cancellation_token.child_token(),
                            )
                            .instrument(trace_span!(target: "codex_core::tasks", "session_task.run"))
                            .await
                    }
                    .instrument(task_span.clone()),
                );
                let worker_abort_handle = worker_handle.abort_handle();
                let supervisor_session = Arc::clone(self);
                let supervisor_turn_id = turn_context.sub_id.clone();
                let usage_telemetry = turn_context.session_telemetry.clone();
                if !regular {
                    self.services.agent_control.task_coordinator()
                        .begin_task_usage(self.thread_id, &turn_context);
                }
                let supervisor_handle = tokio::spawn(
                    async move {
                        supervisor_session
                            .on_task_finished(&supervisor_turn_id, worker_handle.await)
                            .await;
                        supervisor_session.services.agent_control.task_coordinator()
                            .finish_task_usage(
                                supervisor_session.thread_id, &supervisor_turn_id,
                                /*worker_stopped*/ true, &usage_telemetry,
                            ).await;
                    }
                    .instrument(task_span.clone()),
                );
                // The supervisor owns terminal publication; dropping its handle
                // detaches it while worker cancellation remains explicit below.
                drop(supervisor_handle);
                let running_task = RunningTask {
                    done,
                    worker_done,
                    kind: task_kind,
                    task,
                    cancellation_token,
                    auxiliary_cancellation_token,
                    auxiliary_tasks: tokio::task::JoinSet::new(),
                    worker_abort_handle,
                    task_span,
                    turn_context: Arc::clone(&turn_context),
                    _agent_execution_guard: agent_execution_guard,
                };
                turn.task = Some(running_task);
                turn.terminal = Some(terminal);
                if let Some(commit_validation) = commit_validation {
                    commit_validation(&turn_context);
                }
                Ok(start_tx)
            }
        };
        drop(typed_followup);
        let start_tx = match start_tx {
            Ok(start_tx) => start_tx,
            Err(error) => {
                self.recover_cancelled_taskless_placeholder(&turn_state).await;
                startup_guard.disarm();
                return Err(error);
            }
        };
        startup_guard.disarm();
        if explicit_input {
            self.session_start_suspended.store(false, Ordering::Release);
        }
        let _ = start_tx.send(());
        Ok(())
    }

    pub(crate) async fn spawn_active_turn_auxiliary<F, Fut>(&self, start: F) -> bool
    where
        F: FnOnce(Arc<TurnContext>, CancellationToken) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut active_turn = self.active_turn.lock().await;
        let Some(task) = active_turn
            .as_mut()
            .and_then(|active_turn| active_turn.task.as_mut())
        else {
            return false;
        };
        let turn_context = Arc::clone(&task.turn_context);
        let cancellation_token = task.auxiliary_cancellation_token.child_token();
        task.auxiliary_tasks
            .spawn(start(turn_context, cancellation_token));
        true
    }
}
