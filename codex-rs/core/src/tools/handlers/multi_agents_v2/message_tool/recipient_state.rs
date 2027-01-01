//! Owns telling a sender that the recipient of its queued message has already finished its attempt.

use std::time::Duration;

use codex_protocol::ThreadId;

use crate::agent::AgentControl;
use super::super::*;

/// The message is queued by then, and its receipt must not wait for a slow store.
const LOOKUP_BUDGET: Duration = Duration::from_millis(250);

pub(super) const ATTEMPT_ENDED_NOTE: &str = concat!(
    "This recipient's attempt has ended, so expect no reply. ",
    "If it has not read the message, the message stays queued for a later attempt, which only root can start. ",
    "recipient_result reads what it returned.",
);

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum RecipientState {
    AttemptEnded,
}

#[derive(Serialize)]
pub(super) struct EndedRecipient {
    recipient_state: RecipientState,
    recipient_result: JsonValue,
}

/// Call this after the message is queued: a recipient that ends later reports its unread mail
/// itself. Nothing is known about a recipient without a task, or when the store does not answer
/// in time. An attempt that is still active says nothing about whether the message was read.
pub(super) async fn ended_recipient(
    control: &AgentControl,
    path: &AgentPath,
    thread_id: ThreadId,
) -> Option<EndedRecipient> {
    let coordinator = control.task_coordinator();
    let thread_id = thread_id.to_string();
    let binding = coordinator
        .binding_for_agent_path(path)
        .filter(|binding| binding.thread_id.as_deref() == Some(thread_id.as_str()))?;
    let lookup = coordinator.get_agent_task_authorization(binding.assignment_id);
    let attempt = match tokio::time::timeout(LOOKUP_BUDGET, lookup).await {
        Ok(Ok(authorization)) => authorization.current_attempt,
        Ok(Err(error)) => {
            tracing::debug!(%error, recipient = %path, "recipient state is unknown after queueing a message");
            return None;
        }
        Err(_) => return None,
    };
    attempt.state.is_terminal().then(|| EndedRecipient {
        recipient_state: RecipientState::AttemptEnded,
        recipient_result: task::task_recovery(attempt.assignment_id, Some(attempt.attempt_id)),
    })
}
