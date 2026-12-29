//! Owns stopping a turn's worker within the interruption deadlines.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::sync::Notify;
use tracing::warn;

use crate::state::RunningTask;
use codex_code_mode::CancellationCause;
use codex_protocol::protocol::TurnAbortReason;
use crate::session::turn_context::TurnContext;
use crate::tasks::Session;
use crate::tasks::TerminalFinalization;
use crate::tasks::TurnTerminalOutcome;
use crate::tasks::failed_turn_agents::failed_turn_stops_agents;
use tracing::trace;

const WORKER_STILL_RUNNING: &str = "turn worker has not stopped after forced cancellation";

const GRACEFUL_INTERRUPTION_MARGIN: Duration = Duration::from_millis(250);

const GRACEFUL_INTERRUPTION_TIMEOUT: Duration =
    crate::tools::parallel::TOOL_RUNTIME_CLEANUP_DEADLINE
        .saturating_add(GRACEFUL_INTERRUPTION_MARGIN);

pub(super) const FORCED_INTERRUPTION_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) struct WorkerDoneNotifier {
    pub(super) notify: Arc<Notify>,
    pub(super) worker_done: Arc<AtomicBool>,
}

impl Drop for WorkerDoneNotifier {
    fn drop(&mut self) {
        self.worker_done.store(true, Ordering::Release);
        self.notify.notify_waiters();
        self.notify.notify_one();
    }
}

async fn wait_for_worker_done(done: &Notify, worker_done: &AtomicBool) {
    loop {
        let notified = done.notified();
        if worker_done.load(Ordering::Acquire) {
            return;
        }
        notified.await;
    }
}

pub(super) async fn abort_worker_and_wait(task: &RunningTask) {
    task.worker_abort_handle.abort();
    if tokio::time::timeout(
        FORCED_INTERRUPTION_TIMEOUT,
        wait_for_worker_done(&task.done, &task.worker_done),
    )
    .await
    .is_err()
    {
        // Tokio cannot interrupt synchronous code. Tool admission is already
        // sealed, so this worker must not hold terminal publication hostage.
        warn!(target: super::LOG_TARGET, turn_id = %task.turn_context.sub_id, "{WORKER_STILL_RUNNING}");
    }
}

async fn drain_auxiliary_tasks(tasks: &mut tokio::task::JoinSet<()>) {
    while let Some(result) = tasks.join_next().await {
        if let Err(err) = result
            && !err.is_cancelled()
        {
            warn!(target: super::LOG_TARGET, %err, "turn auxiliary task failed while terminalizing");
        }
    }
}

async fn wait_for_turn_tasks(task: &mut RunningTask, wait_for_worker: bool) {
    let done = &task.done;
    let worker_done = &task.worker_done;
    tokio::join!(
        async {
            if wait_for_worker {
                wait_for_worker_done(done, worker_done).await;
            }
        },
        drain_auxiliary_tasks(&mut task.auxiliary_tasks),
    );
}

pub(super) async fn quiesce_turn_tasks(task: &mut RunningTask, wait_for_worker: bool) {
    task.auxiliary_cancellation_token.cancel();
    if tokio::time::timeout(
        GRACEFUL_INTERRUPTION_TIMEOUT,
        wait_for_turn_tasks(task, wait_for_worker),
    )
    .await
    .is_ok()
    {
        return;
    }

    // Both owners cross the same deadline. Send every needed abort before
    // waiting for any forced confirmation; accounting and persistence follow.
    let force_worker = wait_for_worker && !task.worker_done.load(Ordering::Acquire);
    if force_worker {
        task.turn_context.paired_lifecycle().seal();
        task.worker_abort_handle.abort();
    }
    if !task.auxiliary_tasks.is_empty() {
        task.auxiliary_tasks.abort_all();
    }
    let forced_deadline = tokio::time::Instant::now() + FORCED_INTERRUPTION_TIMEOUT;

    if force_worker {
        warn!(
            target: super::LOG_TARGET, "task {} didn't complete gracefully after {}ms",
            task.turn_context.sub_id,
            GRACEFUL_INTERRUPTION_TIMEOUT.as_millis()
        );
    }
    if tokio::time::timeout_at(forced_deadline, wait_for_turn_tasks(task, wait_for_worker))
        .await
        .is_err()
    {
        // Tokio cannot interrupt synchronous code. Tool admission is already
        // sealed, so unconfirmed shutdown must not hold terminalization hostage.
        if wait_for_worker && !task.worker_done.load(Ordering::Acquire) {
            warn!(target: super::LOG_TARGET, turn_id = %task.turn_context.sub_id, "{WORKER_STILL_RUNNING}");
        }
        if !task.auxiliary_tasks.is_empty() {
            warn!(target: super::LOG_TARGET, turn_id = %task.turn_context.sub_id, "turn auxiliary tasks have not stopped after forced cancellation");
        }
    }
}

impl Session {
    pub(super) async fn stop_worker_with_owned_agents(
        self: &Arc<Self>,
        finalization: &mut TerminalFinalization,
        turn_context: &Arc<TurnContext>,
    ) -> (bool, bool, Vec<String>) {
        let requires_abort_cleanup = matches!(
            finalization.outcome,
            TurnTerminalOutcome::Aborted(_) | TurnTerminalOutcome::WorkerJoinFailed(_)
        );
        if requires_abort_cleanup {
            trace!(target: "codex_core::tasks",
                task_kind = ?finalization.task.kind,
                sub_id = %turn_context.sub_id,
                "quiescing task before terminal finalization"
            );
            // Record the reason before signalling, so a tool woken by this
            // cancellation reports the turn's own abort rather than defaulting
            // to a user interrupt.
            if let Some(reason) = finalization.abort_reason.clone() {
                let _ = turn_context
                    .cancellation_cause
                    .set(CancellationCause::TurnAborted { reason });
            }
            finalization.task.cancellation_token.cancel();
        }

        let interrupted = finalization.abort_reason == Some(TurnAbortReason::Interrupted);
        let known_fatal_error = match &finalization.outcome {
            TurnTerminalOutcome::WorkerJoinFailed(_) => true,
            TurnTerminalOutcome::ReturnedError(error) if finalization.abort_reason.is_none() => {
                failed_turn_stops_agents(&error.to_error_event(None), &finalization.outcome)
            }
            TurnTerminalOutcome::Completed { .. } if finalization.abort_reason.is_none() => {
                turn_context.terminal_error.lock().await.as_ref().is_some_and(|error| {
                    failed_turn_stops_agents(error, &finalization.outcome)
                })
            }
            _ => false,
        };
        // Enqueue owned descendant stops alongside worker quiescence, before
        // history, command cleanup, and extension callbacks can stall it.
        let ((), stopped_agents) = tokio::join!(
            quiesce_turn_tasks(&mut finalization.task, requires_abort_cleanup),
            async {
                if interrupted {
                    // Reparented/detached and earlier-turn children are
                    // outside this turn's ownership fence.
                    self.interrupt_turn_owned_agents(turn_context, false).await
                } else if known_fatal_error {
                    self.interrupt_spawned_agents_after_failed_turn(turn_context).await
                } else {
                    Vec::new()
                }
            },
        );
        (requires_abort_cleanup, known_fatal_error, stopped_agents)
    }
}
