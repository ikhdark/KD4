//! Owns holding an observer until the cell needs a decision.

use std::sync::Arc;
use std::time::Duration;

use codex_code_mode::WaitOutcome;
use futures::FutureExt;

use crate::session::InputQueueActivity;
use crate::tools::code_mode::ExecContext;
use crate::tools::code_mode::cell_termination::terminate_interrupted_cell;

const WAIT_ENDED_BY_MAILBOX: &str = "Wait interrupted by mailbox activity.";
const WAIT_ENDED_BY_STEERING: &str = "Wait interrupted by new user input.";
const DEFERRED_MCP_RESULT_WAITING: &str =
    "A deferred MCP result is waiting in your next response. Read it instead of polling.";

// Most cells preempted by already-queued mail finish well inside a second,
// which is far less than the model request needed to wait for them again.
const MAILBOX_PREEMPTION_GRACE: Duration = Duration::from_secs(1);

impl ExecContext {
    pub(in crate::tools::code_mode) async fn subscribe_cell_activity(&self) -> (
        Option<Arc<tokio::sync::Mutex<crate::state::TurnState>>>,
        tokio::sync::watch::Receiver<InputQueueActivity>,
        Option<InputQueueActivity>,
    ) {
        let queue = &self.session.input_queue;
        let turn_state = queue.turn_state_for_sub_id(&self.session.active_turn, &self.turn.sub_id).await;
        let (receiver, pending) = queue.subscribe_code_mode_activity(turn_state.as_deref(), false).await;
        (turn_state, receiver, pending)
    }
}

/// One decision wait for either entry point. The session, not this observer,
/// retains a submitted receive if steering drops the wait.
pub(in crate::tools::code_mode) async fn hold_until_state_change(
    exec: &ExecContext,
    cell_id: &codex_code_mode::CellId,
    turn_state: Option<&tokio::sync::Mutex<crate::state::TurnState>>,
    activity_rx: tokio::sync::watch::Receiver<InputQueueActivity>,
    cancellation_token: &tokio_util::sync::CancellationToken,
    cancellation_message: &'static str,
) -> Result<WaitOutcome, String> {
    let result = async {
        let cancelled = || Err(cancellation_message.to_string());
        if cancellation_token.is_cancelled() {
            return cancelled();
        }
        let input = queued_activity(exec, turn_state, activity_rx.clone(), false);
        let observation = exec.session.services.code_mode_service.wait_for_decision(cell_id.clone());
        tokio::pin!(input, observation);

        // Retained input wins before the first observation poll. Afterwards
        // a simultaneous decision wins; input stays queued for the next turn.
        let activity = match input.as_mut().now_or_never() {
            Some(activity) => activity,
            None => tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => return cancelled(),
                result = &mut observation => return result,
                activity = &mut input => activity,
            },
        };
        // Whether mail was already queued or just arrived, give an imminent
        // decision the same grace without restarting the observation.
        let activity = if activity == InputQueueActivity::Mailbox {
            tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => return cancelled(),
                result = &mut observation => return result,
                activity = queued_activity(exec, turn_state, activity_rx, true) => activity,
                _ = tokio::time::sleep(MAILBOX_PREEMPTION_GRACE) => activity,
            }
        } else {
            activity
        };
        Ok(WaitOutcome::LiveCell(input_activity_response(cell_id, activity)))
    }
    .await;
    // Release the observer before starting termination. A successful decision
    // still wins if the caller was cancelled as the host answered.
    match result {
        Err(_) if cancellation_token.is_cancelled() => terminate_interrupted_cell(exec, cell_id).await,
        result => result,
    }
}

async fn queued_activity(
    exec: &ExecContext,
    turn_state: Option<&tokio::sync::Mutex<crate::state::TurnState>>,
    mut activity_rx: tokio::sync::watch::Receiver<InputQueueActivity>,
    steering_only: bool,
) -> InputQueueActivity {
    loop {
        // Mark the wake seen before reading retained state: anything arriving
        // during the read is either in that state or leaves another wake.
        let internal_completion =
            *activity_rx.borrow_and_update() == InputQueueActivity::InternalCompletion;
        if let Some(activity) = exec
            .session
            .input_queue
            .pending_activity(turn_state, internal_completion)
            .await
            && (!steering_only || activity == InputQueueActivity::Steer)
        {
            return activity;
        }
        if activity_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn input_activity_response(
    cell_id: &codex_code_mode::CellId,
    activity: InputQueueActivity,
) -> codex_code_mode::RuntimeResponse {
    let text = match activity {
        InputQueueActivity::Mailbox => WAIT_ENDED_BY_MAILBOX,
        InputQueueActivity::Steer => WAIT_ENDED_BY_STEERING,
        InputQueueActivity::InternalCompletion => {
            DEFERRED_MCP_RESULT_WAITING
        }
    };
    codex_code_mode::RuntimeResponse::Yielded {
        cell_id: cell_id.clone(),
        content_items: vec![codex_code_mode::FunctionCallOutputContentItem::InputText {
            text: text.to_string(),
        }],
    }
}
