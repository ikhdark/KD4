//! Claim the active turn once and schedule its cancellation-safe finalizer.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::FutureExt;
use futures::future::BoxFuture;
use tracing::Instrument;
use tracing::warn;

use crate::agent::AgentRegistry;
use crate::agent::control::FollowupWake;
use crate::state::TurnTerminalCoordinator;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::WarningEvent;

use codex_protocol::error::Result as CodexResult;

use super::Session;
use super::SessionTaskResult;
use super::TerminalFinalization;
use super::TurnTerminalOutcome;
use super::WorkerJoinFailure;
use super::failed_turn_agents::failed_turn_stops_agents;

enum TerminalSchedule {
    Started(Arc<TurnTerminalCoordinator>),
    AlreadyRunning(Arc<TurnTerminalCoordinator>),
    StartupInterrupted,
    NotFound,
}

#[derive(Clone, Copy)]
enum OwnedInterrupt<'a> {
    Followup(&'a Arc<FollowupWake>),
    SpawnBranch { registry: &'a AgentRegistry, root: codex_protocol::ThreadId },
}

impl TerminalSchedule {
    fn coordinator(&self) -> Option<&Arc<TurnTerminalCoordinator>> {
        match self {
            Self::Started(coordinator) | Self::AlreadyRunning(coordinator) => Some(coordinator),
            Self::StartupInterrupted | Self::NotFound => None,
        }
    }

    fn matched(&self) -> bool {
        !matches!(self, Self::NotFound)
    }
}

impl Session {
    pub(super) async fn on_task_finished(
        self: &Arc<Self>,
        turn_id: &str,
        result: std::result::Result<SessionTaskResult, tokio::task::JoinError>,
    ) {
        let outcome = match result {
            Ok(Ok(result)) => TurnTerminalOutcome::Completed {
                result: Box::new(result),
            },
            Ok(Err(err)) => TurnTerminalOutcome::ReturnedError(err),
            Err(err) if err.is_cancelled() => {
                TurnTerminalOutcome::WorkerJoinFailed(WorkerJoinFailure::Cancelled)
            }
            Err(_) => TurnTerminalOutcome::WorkerJoinFailed(WorkerJoinFailure::Panicked),
        };
        let _ = self.schedule_turn_terminal(Some(turn_id), outcome).await;
    }

    pub async fn abort_all_tasks(self: &Arc<Self>, reason: TurnAbortReason) {
        let schedule = self
            .schedule_turn_terminal(None, TurnTerminalOutcome::Aborted(reason))
            .await;
        if let Some(coordinator) = schedule.coordinator() {
            coordinator.wait_completed().await;
        }
    }

    pub(crate) async fn request_task_interrupt(self: &Arc<Self>) {
        let had_active_turn = self.active_turn.lock().await.is_some();
        self.schedule_turn_terminal(
            None,
            TurnTerminalOutcome::Aborted(TurnAbortReason::Interrupted),
        )
        .await;
        if !had_active_turn {
            self.cancel_mcp_startup().await;
        }
    }

    pub(crate) async fn abort_turn_if_active(
        self: &Arc<Self>,
        turn_id: &str,
        reason: TurnAbortReason,
    ) -> CodexResult<bool> {
        let observation = codex_protocol::timing::observations::Span::start_queued(
            "cancel_request", &self.thread_id.to_string(), turn_id, turn_id,
            serde_json::json!({"reason":reason}));
        let schedule = self
            .schedule_turn_terminal(Some(turn_id), TurnTerminalOutcome::Aborted(reason))
            .await;
        // Scheduling accepts cancellation; it does not declare the turn settled.
        // The app-server listener owns the response after terminal persistence
        // and queue pausing. Its wait must not become a spurious core error.
        let matched = schedule.matched();
        observation.finish("scheduled", serde_json::json!({"matched":matched,
            "settlement":"terminal_persistence_and_listener_ack_are_separate"}));
        Ok(matched)
    }

    pub(crate) async fn followup_wake_for_active_turn(
        &self,
        turn_id: &str,
        child: codex_protocol::ThreadId,
        registry: &Arc<AgentRegistry>,
    ) -> Arc<FollowupWake> {
        let active = self.active_turn.lock().await;
        let owner = active.as_ref().and_then(|turn| turn.task.as_ref())
            .filter(|task| task.turn_context.sub_id == turn_id)
            .map(|task| task.turn_context.followup_owner());
        if let Some(owner) = &owner {
            registry.remember_followup_turn(self.thread_id, turn_id, owner);
        }
        FollowupWake::new(owner, registry, self.thread_id, child)
    }

    /// A Stop can still address this turn while another outcome owns its
    /// terminal event. Revoke exact wakes immediately. An ordinary failure
    /// publishes its spawn target later, before releasing the interaction.
    fn stop_agents_of_terminalizing_turn(self: &Arc<Self>, coordinator: &Arc<TurnTerminalCoordinator>) {
        let session = Arc::clone(self);
        let terminal = Arc::clone(coordinator);
        self.terminal_tasks.spawn(async move {
            terminal.wait_completed().await;
            session.interrupt_agents_left_running_by_failed_turn(Some(terminal.turn_id())).await;
        });

        let turn_id = coordinator.turn_id();
        let Some(owner) = self.services.agent_control.registry()
            .followup_turn(self.thread_id, turn_id)
        else {
            return;
        };
        if !owner.seal() {
            return;
        }
        let turn_id = turn_id.to_owned();
        let session = Arc::clone(self);
        self.terminal_tasks.spawn(async move {
            let (_, warning, needs_retry) = session.interrupt_agents_owned_by_turn(
                &turn_id,
                &owner,
                /*include_spawn_branch*/ false,
                "Cancellation was requested for the follow-ups of this terminalizing turn.",
            ).await;
            if needs_retry {
                session.remember_owned_stop_target(&turn_id, &owner, /*include_spawn_branch*/ false);
            }
            if let Some(message) = warning {
                session.send_event_raw(codex_protocol::protocol::Event {
                    id: turn_id,
                    msg: EventMsg::Warning(WarningEvent { message }),
                }).await;
            }
        });
    }

    pub(crate) async fn interrupt_followup_turn(
        self: &Arc<Self>,
        turn_id: &str,
        wake: &Arc<FollowupWake>,
    ) -> bool {
        self.schedule_turn_terminal_with_owner(
            Some(turn_id),
            TurnTerminalOutcome::Aborted(TurnAbortReason::Interrupted),
            Some(OwnedInterrupt::Followup(wake)),
        ).await.matched()
    }

    pub(crate) async fn interrupt_spawn_owned_agent(
        self: &Arc<Self>,
        registry: &AgentRegistry,
        root: codex_protocol::ThreadId,
    ) -> codex_protocol::error::Result<bool> {
        match self.schedule_turn_terminal_with_owner(
            None,
            TurnTerminalOutcome::Aborted(TurnAbortReason::Interrupted),
            Some(OwnedInterrupt::SpawnBranch { registry, root }),
        ).await {
            TerminalSchedule::Started(_) | TerminalSchedule::AlreadyRunning(_) => Ok(true),
            // The caller saw a running/initializing child. Cancelling MCP
            // startup alone cannot fence a queued submission or a taskless
            // reservation. Keep the exact failed-turn target available.
            TerminalSchedule::StartupInterrupted | TerminalSchedule::NotFound => {
                Err(codex_protocol::error::CodexErr::AgentDeliveryIncomplete {
                    reason: "spawned child interrupt was not confirmed",
                })
            }
        }
    }

    fn schedule_turn_terminal<'a>(
        self: &'a Arc<Self>,
        expected_turn_id: Option<&'a str>,
        outcome: TurnTerminalOutcome,
    ) -> BoxFuture<'a, TerminalSchedule> {
        self.schedule_turn_terminal_with_owner(expected_turn_id, outcome, None)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "A taskless cancellation must recover input before releasing the reservation"
    )]
    fn schedule_turn_terminal_with_owner<'a>(
        self: &'a Arc<Self>,
        expected_turn_id: Option<&'a str>,
        outcome: TurnTerminalOutcome,
        owner: Option<OwnedInterrupt<'a>>,
    ) -> BoxFuture<'a, TerminalSchedule> {
        Box::pin(async move {
            let (task, turn_state, permit, coordinator) = {
                let mut active = self.active_turn.lock().await;
                let spawn_owned = match owner {
                    Some(OwnedInterrupt::SpawnBranch { registry, root }) => {
                        // Discovery may predate a real follow-up start. Do not
                        // deliver the legacy branch interrupt to its successor.
                        if registry.has_followup_started(root) {
                            return TerminalSchedule::NotFound;
                        }
                        true
                    }
                    _ => false,
                };
                let Some(active_turn) = active.as_mut() else {
                    if spawn_owned {
                        self.cancel_mcp_startup().await;
                        return TerminalSchedule::StartupInterrupted;
                    }
                    return TerminalSchedule::NotFound;
                };
                if let Some(OwnedInterrupt::Followup(wake)) = owner
                    && (!wake.is_direct_child()
                        || !active_turn.task.as_ref().is_some_and(|task| {
                            task.turn_context.owns_incoming_followup(wake)
                        }))
                {
                    return TerminalSchedule::NotFound;
                }
                match active_turn.terminal.as_ref().cloned() {
                    Some(coordinator) => {
                        if expected_turn_id.is_some_and(|turn_id| coordinator.turn_id() != turn_id)
                        {
                            return TerminalSchedule::NotFound;
                        }
                        let worker_finished = active_turn
                            .task
                            .as_ref()
                            .is_some_and(|task| task.worker_done.load(Ordering::Acquire));
                        let permit = if worker_finished {
                            coordinator.try_claim_after_worker_finished()
                        } else {
                            coordinator.try_claim()
                        };
                        let user_interrupt = outcome.abort_reason() == Some(TurnAbortReason::Interrupted)
                            && !self.shutting_down.load(Ordering::Acquire);
                        let Some(permit) = permit else {
                            if user_interrupt {
                                self.stop_agents_of_terminalizing_turn(&coordinator);
                            }
                            return TerminalSchedule::AlreadyRunning(coordinator);
                        };
                        let Some(task) = active_turn.task.take() else {
                            if user_interrupt {
                                self.stop_agents_of_terminalizing_turn(&coordinator);
                            }
                            return TerminalSchedule::AlreadyRunning(coordinator);
                        };
                        coordinator.seal_tool_call_acceptance(&task.turn_context.turn_timing_state);
                        if user_interrupt || matches!(&outcome, TurnTerminalOutcome::WorkerJoinFailed(_))
                            || matches!(&outcome, TurnTerminalOutcome::ReturnedError(error)
                                if failed_turn_stops_agents(&error.to_error_event(None), &outcome))
                        {
                            task.turn_context.followup_owner().seal();
                        }
                        self.terminal_interaction_pending
                            .store(true, Ordering::Release);
                        (
                            task,
                            Arc::clone(&active_turn.turn_state),
                            permit,
                            coordinator,
                        )
                    }
                    None => {
                        // A legacy spawn-branch discovery does not identify a
                        // turn reservation. It may have been made by a valid
                        // successor wake after discovery; exact follow-up
                        // revocation already fences its own installation.
                        if !spawn_owned && expected_turn_id.is_none() && active_turn.task.is_none() {
                            // Claim a taskless interruption under the same lock
                            // used for installation, without leaving a gap in
                            // which this reservation could become a running task.
                            let recovered = self.input_queue
                                .recover_pending_input_for_turn_state(
                                    &active_turn.turn_state,
                                    /*suppress_mail_start*/ true,
                                )
                                .await;
                            *active = None;
                            if !recovered {
                                self.notify_taskless_turn_cleared();
                            }
                            return TerminalSchedule::StartupInterrupted;
                        }
                        return TerminalSchedule::NotFound;
                    }
                }
            };

            // Shutdown cancels running turns through the interrupt path, and a
            // worker can observe that cancellation before the shutdown abort
            // claims the terminal. Report either as the shutdown it was.
            let abort_reason = match outcome.abort_reason() {
                Some(TurnAbortReason::Interrupted)
                    if self.shutting_down.load(Ordering::Acquire) =>
                {
                    Some(TurnAbortReason::SessionShutdown)
                }
                reason => reason,
            };
            let finalizer_span = task.task_span.clone();
            let terminal_turn_id = coordinator.turn_id().to_string();
            let finalizer_coordinator = Arc::clone(&coordinator);
            let session = Arc::clone(self);
            let terminal_dispatch_owner = task.turn_context.agent_task_binding.get()
                .and_then(Option::as_ref).map(|binding| {
                    self.services.agent_control.task_coordinator()
                        .own_terminal_dispatch(binding.clone(), terminal_turn_id.clone())
                });
            self.terminal_tasks.spawn(
                async move {
                    let mut finalization = TerminalFinalization {
                        task,
                        turn_state,
                        coordinator: finalizer_coordinator,
                        outcome,
                        abort_reason,
                        permit: Some(permit),
                        worker_failure_reported: false,
                        worker_error_append_unconfirmed: false,
                        selected_terminal_event: None,
                        paired_lifecycle_gap: None,
                        published_terminal_event: None,
                        terminal_dispatch_source: None,
                        terminal_dispatch_owner,
                        terminal_post_dispatch_completed: false,
                        terminal_lifecycle_dispatched: false,
                        restart_for_pending_input: false,
                    };
                    if AssertUnwindSafe(session.finalize_turn_terminal(&mut finalization))
                        .catch_unwind()
                        .await
                        .is_err()
                    {
                        warn!(target: "codex_core::tasks",
                            turn_id = %terminal_turn_id,
                            "turn terminal finalizer panicked; running ordinary fail-safe cleanup"
                        );
                        let _ = AssertUnwindSafe(
                            session.finalize_turn_terminal_fail_safe(&mut finalization),
                        )
                        .catch_unwind()
                        .await;
                    }
                    if !finalization.coordinator.interaction_released() {
                        let _ = session.detach_terminal_turn(&mut finalization).await;
                    }
                    if let Some(permit) = finalization.permit.take() {
                        permit.complete_cleanup();
                    }
                    // Returned store failures, unlike panics, also retain the exact
                    // published event. Retry after releasing interaction/capacity;
                    // never sample a successor turn or publish another terminal event.
                    let turn_context = finalization.task.turn_context.as_ref();
                    if !finalization.terminal_post_dispatch_completed
                        && let Some(event) = finalization.terminal_dispatch_source.as_ref()
                    {
                        for delay_ms in [100_u64, 500, 2_000] {
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                            let dispatched = tokio::time::timeout(
                                Duration::from_secs(5),
                                AssertUnwindSafe(session.finish_terminal_event_dispatch(turn_context, event))
                                    .catch_unwind(),
                            ).await.is_ok_and(|result| result.unwrap_or(false));
                            if dispatched {
                                finalization.terminal_post_dispatch_completed = true;
                                break;
                            }
                        }
                        if !finalization.terminal_post_dispatch_completed {
                            session.park_terminal_event_dispatch(turn_context, event).await;
                            warn!(target: "codex_core::tasks", turn_id = %terminal_turn_id,
                                "terminal dispatch retries exhausted; retained obligations remain recoverable");
                        }
                    }
                    if finalization.terminal_dispatch_owner.is_none()
                        && let Some(binding) = turn_context.agent_task_binding.get().and_then(Option::as_ref)
                    {
                        // Binding can be initialized after the claim, then an
                        // early error can fence status before either finalizer
                        // reaches terminal publication.
                        session.services.agent_control.task_coordinator()
                            .finish_terminal_dispatch(binding.attempt_id, &terminal_turn_id);
                    }
                    drop(finalization.terminal_dispatch_owner.take());
                    session.services.agent_control.task_coordinator()
                        .finish_task_usage(
                            session.thread_id, &terminal_turn_id,
                            /*worker_stopped*/ false, &turn_context.session_telemetry,
                        ).await;
                }
                .instrument(finalizer_span),
            );

            TerminalSchedule::Started(coordinator)
        })
    }
}
