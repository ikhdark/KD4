//! Owns whether a new turn may claim its thread.

use codex_protocol::ThreadId;

use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::TaskTracker;
use crate::request_processors::ThreadStateManager;
use crate::request_processors::invalid_request;
use crate::thread_state::PendingDirectTurnStart;
use super::TurnStartReason;
use super::closing_turn::CloseWait;
use crate::request_processors::Arc;
use crate::request_processors::CancellationToken;
use crate::request_processors::internal_error;
use super::TURN_START_CANCELLED;
use super::super::TurnRequestProcessor;
use codex_core::TURN_START_ID_REUSED;

pub(super) fn active_turn_in_progress_error(turn_id: &str) -> JSONRPCErrorError {
    let mut error = invalid_request(
        "thread already has an active turn; use turn/steer to add input to that turn",
    );
    error.data = Some(serde_json::json!({
        "reason": TurnStartReason::ActiveTurnInProgress,
        "turnId": turn_id,
    }));
    error
}

/// What a new start finds on its thread.
pub(super) enum PreviousTurn {
    Closed,
    /// This turn runs and takes input.
    Running(String),
}

pub(super) struct TurnStartPreparationGuard {
    manager: ThreadStateManager,
    background_tasks: TaskTracker,
    thread_id: ThreadId,
    turn_id: String,
    armed: bool,
}

impl TurnStartPreparationGuard {
    pub(super) fn disarm(&mut self) { self.armed = false; }
}

impl Drop for TurnStartPreparationGuard {
    fn drop(&mut self) {
        if self.armed {
            let manager = self.manager.clone();
            let thread_id = self.thread_id;
            let turn_id = self.turn_id.clone();
            self.background_tasks.spawn(async move {
                manager.release_turn_start(thread_id, &turn_id).await;
            });
        }
    }
}

pub(super) enum TurnStartAdmission {
    Claimed(TurnStartPreparationGuard),
    Replay(String),
    /// The start that owns this turn claimed the thread first.
    Occupied(String),
}

pub(super) async fn claim_turn_start_before_connection_updates<F, Fut>(
    (thread_state_manager, background_tasks): (&ThreadStateManager, &TaskTracker),
    (thread_id, turn_id): (ThreadId, &str),
    client_submission: Option<(&str, &str)>,
    request_identity: Option<&str>,
    pending_direct: Option<&PendingDirectTurnStart>,
    apply_connection_updates: F,
) -> Result<TurnStartAdmission, JSONRPCErrorError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), JSONRPCErrorError>>,
{
    match thread_state_manager
        .claim_turn_start(thread_id, turn_id, client_submission, request_identity, pending_direct)
        .await
    {
        crate::thread_state::TurnStartClaim::Claimed => {}
        crate::thread_state::TurnStartClaim::Cancelled => return Err(direct_turn_start_cancelled_error()),
        crate::thread_state::TurnStartClaim::Replay(original) => return Ok(TurnStartAdmission::Replay(original)),
        crate::thread_state::TurnStartClaim::SubmissionConflict => {
            return Err(invalid_request(TURN_START_ID_REUSED));
        }
        crate::thread_state::TurnStartClaim::ActiveTurn(existing) => {
            return Ok(TurnStartAdmission::Occupied(existing));
        }
    }

    // Until submission begins, a panic or dropped future owns no core turn.
    // Release only that preparation claim, on the existing shutdown tracker.
    let mut preparation = TurnStartPreparationGuard {
        manager: thread_state_manager.clone(), background_tasks: background_tasks.clone(),
        thread_id, turn_id: turn_id.to_owned(), armed: true,
    };
    if let Err(error) = apply_connection_updates().await {
        preparation.disarm();
        thread_state_manager
            .release_turn_start(thread_id, turn_id)
            .await;
        return Err(error);
    }

    Ok(TurnStartAdmission::Claimed(preparation))
}

pub(super) fn direct_turn_start_cancelled_error() -> JSONRPCErrorError {
    let mut error = invalid_request("turn start was cancelled before dispatch");
    error.data = Some(serde_json::json!({"reason": TurnStartReason::TurnStartCancelled}));
    error
}

impl TurnRequestProcessor {
    /// Waits for the turn before this start, unless that turn can take the
    /// start's message. A queued start reports any running turn.
    pub(super) async fn settle_previous_turn(
        &self,
        cancellation: &CancellationToken,
        thread_id: ThreadId,
        thread: &Arc<codex_core::CodexThread>,
        queued: bool,
        close_wait: &CloseWait,
    ) -> Result<PreviousTurn, JSONRPCErrorError> {
        loop {
            let finalized_turn_id = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err(invalid_request(TURN_START_CANCELLED)),
                error = close_wait.refused() => return Err(error),
                result = close_wait.finalized(thread) => result?,
            };
            let blocked_by = if let Some(active_turn_id) = thread.active_turn_id().await {
                if queued || !thread.running_turn_refuses_input().await {
                    return Ok(PreviousTurn::Running(active_turn_id));
                }
                active_turn_id
            } else {
                // Core can release interaction before the listener consumes its terminal
                // event. Retire only a claim proven terminal, never a pending preparation.
                let Some(previous) = self.thread_state_manager.pending_turn_start_id(thread_id).await else {
                    return Ok(PreviousTurn::Closed);
                };
                if finalized_turn_id.as_deref() == Some(previous.as_str())
                    || thread
                        .turn_terminal_event(&previous)
                        .await
                        .map_err(|error| {
                            internal_error(format!("failed to reconcile previous turn: {error}"))
                        })?
                        .is_some()
                {
                    self.thread_state_manager.release_turn_start(thread_id, &previous).await;
                    return Ok(PreviousTurn::Closed);
                }
                if queued {
                    return Ok(PreviousTurn::Closed);
                }
                previous
            };
            self.wait_for_predecessor(cancellation, close_wait, &blocked_by).await?;
        }
    }

    pub(super) async fn wait_for_predecessor(
        &self,
        cancellation: &CancellationToken,
        close_wait: &CloseWait,
        turn_id: &str,
    ) -> Result<(), JSONRPCErrorError> {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(invalid_request(TURN_START_CANCELLED)),
            error = close_wait.refused() => Err(error),
            waited = close_wait.pause(turn_id) => waited,
        }
    }
}
