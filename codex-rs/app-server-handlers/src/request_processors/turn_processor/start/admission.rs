//! Owns whether a new turn may claim its thread.

use codex_protocol::ThreadId;
use serde_json::Value;

use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::TaskTracker;
use crate::request_processors::ThreadStateManager;
use crate::request_processors::invalid_request;
use crate::thread_state::PendingDirectTurnStart;
use super::TurnStartReason;
use super::closing_turn::CloseWait;
use super::closing_turn::turn_still_closing;
use crate::request_processors::Arc;
use crate::request_processors::CancellationToken;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::TurnStartParams;
use crate::request_processors::internal_error;
use super::QueuedTurnStartError;
use super::TURN_START_CANCELLED;
use super::super::TurnRequestProcessor;
use codex_core::TURN_START_ID_REUSED;

fn active_turn_in_progress_error(turn_id: Option<&str>) -> JSONRPCErrorError {
    let mut error = invalid_request(
        "thread already has an active turn; use turn/steer to add input to that turn",
    );
    let mut data = serde_json::json!({ "reason": TurnStartReason::ActiveTurnInProgress });
    if let (Some(turn_id), Value::Object(data)) = (turn_id, &mut data) {
        data.insert("turnId".to_string(), Value::String(turn_id.to_string()));
    }
    error.data = Some(data);
    error
}

pub(super) fn validate_turn_start_target(active_turn_id: Option<&str>) -> Result<(), JSONRPCErrorError> {
    if active_turn_id.is_some() {
        return Err(active_turn_in_progress_error(active_turn_id));
    }
    Ok(())
}

fn identical_task_in_flight_error(
    existing: &crate::thread_state::InFlightTaskReference,
) -> JSONRPCErrorError {
    let mut error = invalid_request(
        "an identical task is already running; attach to the existing task or wait for it to finish",
    );
    error.data = Some(serde_json::json!({
        "reason": TurnStartReason::IdenticalTaskInFlight,
        "threadId": existing.thread_id.to_string(),
        "turnId": existing.turn_id,
    }));
    error
}

fn in_flight_task_capacity_error() -> JSONRPCErrorError {
    codex_app_server_protocol_types::overloaded_error(
        codex_app_server_protocol_types::OverloadReason::InFlightTaskCapacity,
        "too many distinct tasks are already running; retry after an active task completes",
    )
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
}

pub(super) async fn claim_turn_start_before_connection_updates<F, Fut>(
    (thread_state_manager, background_tasks): (&ThreadStateManager, &TaskTracker),
    task_fingerprint: Option<&str>,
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
        .claim_turn_start(task_fingerprint, thread_id, turn_id, client_submission, request_identity, pending_direct)
        .await
    {
        crate::thread_state::TurnStartClaim::Claimed => {}
        crate::thread_state::TurnStartClaim::Cancelled => return Err(direct_turn_start_cancelled_error()),
        crate::thread_state::TurnStartClaim::Replay(original) => return Ok(TurnStartAdmission::Replay(original)),
        crate::thread_state::TurnStartClaim::SubmissionConflict => {
            return Err(invalid_request(TURN_START_ID_REUSED));
        }
        crate::thread_state::TurnStartClaim::IdenticalTask(existing) => {
            tracing::info!(target: "codex_task_observation", %thread_id, existing_thread_id = %existing.thread_id,
                existing_turn_id = %existing.turn_id, "turn/start rejected: identical task in flight");
            return Err(identical_task_in_flight_error(&existing));
        }
        crate::thread_state::TurnStartClaim::ActiveTurn(existing) => {
            tracing::info!(target: "codex_task_observation", %thread_id, active_turn_id = %existing.turn_id,
                "turn/start rejected: thread has a turn start in flight");
            return Err(active_turn_in_progress_error(Some(&existing.turn_id)));
        }
        crate::thread_state::TurnStartClaim::CapacityExceeded => {
            return Err(in_flight_task_capacity_error());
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
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn settle_previous_turn(
        &self,
        request_id: &ConnectionRequestId,
        params: &TurnStartParams,
        cancellation: &CancellationToken,
        thread_id: ThreadId,
        thread: &Arc<codex_core::CodexThread>,
        queued: bool,
        close_wait: &CloseWait,
    ) -> Result<(), QueuedTurnStartError> {
        let finalized_turn_id = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return Err(invalid_request(TURN_START_CANCELLED).into());
            }
            error = close_wait.refused() => return Err(error.into()),
            result = thread.wait_for_turn_finalization(close_wait.limit) => result,
        }
        .map_err(|pending| {
            self.track_error_response(request_id, /*error_type*/ None);
            tracing::warn!(target: "codex_task_observation", %thread_id, turn_id = %pending.turn_id, queued,
                waited_ms = close_wait.limit.as_millis() as u64,
                "turn/start refused: the previous turn's terminal persistence is not confirmed");
            turn_still_closing(&pending.turn_id)
        })?;
        let active_turn_id = thread.active_turn_id().await;
        validate_turn_start_target(active_turn_id.as_deref()).inspect_err(|_| {
            tracing::info!(target: "codex_task_observation", %thread_id, ?active_turn_id, queued,
                has_client_user_message_id = params.client_user_message_id.is_some(),
                "turn/start rejected: thread has an active turn");
            self.track_error_response(request_id, /*error_type*/ None);
        })?;
        // Core can release interaction before the listener consumes its terminal
        // event. Retire only a claim proven terminal, never a pending preparation.
        if let Some(previous) = self
            .thread_state_manager
            .pending_turn_start_id(thread_id)
            .await
            && (finalized_turn_id.as_deref() == Some(previous.as_str())
                || thread
                    .turn_terminal_event(&previous)
                    .await
                    .map_err(|error| {
                        internal_error(format!("failed to reconcile previous turn: {error}"))
                    })?
                    .is_some())
        {
            self.thread_state_manager
                .release_turn_start(thread_id, &previous)
                .await;
        }
        Ok(())
    }
}
