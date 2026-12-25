//! Owns answering a repeated turn/start with the turn it repeats.

use codex_app_server_protocol_projection::turn_completion_outcome;
use codex_app_server_protocol_projection::turn_error_from_event;
use codex_app_server_protocol_projection::turn_start_acknowledgment;
use codex_protocol::ThreadId;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;

use crate::request_processors::CodexErr;
use crate::request_processors::CodexThread;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::Turn;
use crate::request_processors::TurnError;
use crate::request_processors::TurnItemsView;
use crate::request_processors::TurnStartResponse;
use crate::request_processors::TurnStatus;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use super::super::TurnRequestProcessor;
use super::uncertain_submission;

// Bound a re-sent start's wait for the start it repeats to reach core.
const TURN_START_RESEND_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

impl TurnRequestProcessor {
    pub(in crate::request_processors) async fn replay_turn_start(
        &self,
        request_id: &ConnectionRequestId,
        thread_id: ThreadId,
        thread: &CodexThread,
        turn_id: String,
    ) -> Result<TurnStartResponse, JSONRPCErrorError> {
        self.replay_turn_start_with_alias(request_id, thread_id, thread, turn_id, None)
            .await
    }

    pub(super) async fn replay_turn_start_with_alias(
        &self,
        request_id: &ConnectionRequestId,
        thread_id: ThreadId,
        thread: &CodexThread,
        turn_id: String,
        client_submission: Option<(&str, &str)>,
    ) -> Result<TurnStartResponse, JSONRPCErrorError> {
        self.thread_state_manager
            .wait_turn_start_answered(thread_id, &turn_id, TURN_START_RESEND_WAIT_TIMEOUT)
            .await;
        let turn = self.reconcile_turn_start(thread_id, thread, &turn_id).await
            .map_err(|error| uncertain_submission(error, Some(&turn_id)))?;
        if let Some((client_id, fingerprint)) = client_submission {
            thread.bind_start_input_replay_alias(client_id, fingerprint, &turn_id).await
                .map_err(|error| match error {
                    CodexErr::InvalidRequest(message) => invalid_request(message),
                    error => internal_error(format!("failed to bind turn/start replay alias: {error}")),
                })
                .map_err(|error| uncertain_submission(error, Some(&turn_id)))?;
        }
        self.outgoing.record_turn_start_scope(request_id, thread_id, &turn_id).await;
        Ok(TurnStartResponse { turn })
    }

    async fn reconcile_turn_start(
        &self,
        thread_id: ThreadId,
        thread: &CodexThread,
        turn_id: &str,
    ) -> Result<Turn, JSONRPCErrorError> {
        let terminal = thread.turn_terminal_event(turn_id).await
            .map_err(|error| internal_error(format!("failed to reconcile original turn: {error}")))?;
        let active = {
            let state = self.thread_state_manager.thread_state(thread_id).await;
            state.lock().await.indexed_turn_snapshot(turn_id)
        };
        let mut turn = turn_start_acknowledgment(turn_id.to_owned());
        if terminal.is_none() && let Some(snapshot) = active.as_ref()
            && snapshot.status != TurnStatus::InProgress
        {
            return Ok(snapshot.clone());
        }
        match terminal {
            Some(codex_protocol::protocol::EventMsg::TurnComplete(event)) => {
                let earlier_error = match (&event.error, active.as_ref()) {
                    (Some(_), _) => None,
                    (None, Some(snapshot)) if snapshot.status == TurnStatus::Completed => None,
                    // A loaded turn seeded from saved history may carry the error of another
                    // submission. The record itself says whose error it is.
                    (None, snapshot) => match recorded_turn_error(thread, turn_id).await {
                        Some(recorded) => recorded,
                        None => snapshot.and_then(|snapshot| snapshot.error.clone()),
                    },
                };
                (turn.status, turn.error) =
                    turn_completion_outcome(event.error.map(turn_error_from_event), earlier_error);
                turn.completed_at = event.completed_at;
                turn.duration_ms = event.duration_ms;
                turn.timing = event.timing.map(|timing| *timing);
                turn.surfaced_result = event.surfaced_result;
            }
            Some(codex_protocol::protocol::EventMsg::TurnAborted(event)) => {
                turn.status = codex_app_server_protocol_projection::turn_abort_status(&event.reason);
                if turn.status == TurnStatus::Failed {
                    turn.error = active.as_ref().and_then(|snapshot| snapshot.error.clone());
                    if turn.error.is_none() {
                        turn.error = recorded_turn_error(thread, turn_id).await.flatten();
                    }
                }
                turn.completed_at = event.completed_at;
                turn.duration_ms = event.duration_ms;
                turn.timing = event.timing.map(|timing| *timing);
            }
            _ if active.is_some() || thread.active_turn_id().await.as_deref() == Some(turn_id) => {}
            _ => return Err(invalid_request("the original submission outcome is uncertain; it was not executed again")),
        }
        Ok(turn)
    }
}

/// The error that saved history holds for a turn whose terminal event carries none. A cold
/// retry may not have a listener projection. `None` when history could not be read.
async fn recorded_turn_error(thread: &CodexThread, turn_id: &str) -> Option<Option<TurnError>> {
    thread.rollout_path()?;
    let history = match thread.load_history(/*include_archived*/ false).await {
        Ok(history) => history,
        Err(error) => {
            tracing::debug!(target: "codex_app_server_handlers::request_processors::turn_processor", %error, %turn_id, "could not recover the earlier error of a turn");
            return None;
        }
    };
    // Replay assigns an error to the turn that is open at its position, but another submission
    // can be refused meanwhile. Records of older builds do not name an owner.
    let items = history.items.iter().enumerate().filter(|(index, item)| {
        !matches!(item, RolloutItem::EventMsg(EventMsg::Error(_)))
            || history
                .diagnostic_origins
                .get(index)
                .and_then(|origin| origin.turn_id.as_deref().or(origin.event_id.as_deref()))
                .is_none_or(|owner| owner == turn_id)
    });
    let turns = codex_app_server_protocol_projection::build_turns_from_rollout_items_with_items_view(
        items.map(|(_, item)| item),
        TurnItemsView::NotLoaded,
    );
    Some(turns.into_iter().find(|turn| turn.id == turn_id).and_then(|turn| turn.error))
}
