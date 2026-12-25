//! Owns waiting for new input alone.

use codex_agent_task_store::WakeEventId;

use crate::FunctionCallError;

use super::activity::wait_for_activity;
use super::open_wait::EndedWait;
use super::open_wait::OpenWait;
use super::result::WaitAgentResult;
use super::result::wait_cancelled;

/// Quiet/slot waits depend on new input, not descendant task
/// settlement. Reuse the input owner without scanning or advancing
/// durable task state; cancellation and caller deadlines still apply.
pub(super) async fn wait_for_mailbox(
    open: &mut OpenWait<'_>,
    parsed_cursor: Option<WakeEventId>,
) -> Result<WaitAgentResult, EndedWait> {
    let (outcome, _) = tokio::select! {
        biased;
        _ = open.cancellation_token.cancelled() => return Err(wait_cancelled().into()),
        result = wait_for_activity(&mut open.input, open.deadline, None, None, None, parsed_cursor) => {
            result.map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?
        }
    };
    open.checkpoint(parsed_cursor)?;
    Err(open.input_only(outcome, parsed_cursor))
}
