//! Owns telling a worker, once, what an amendment added to its contract.

use codex_agent_task_store::AgentTaskAuthorization;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::ContractAdditions;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;

use crate::context::ContextualUserFragment;
use crate::context::TaskCapsuleFragment;

const CORRECTION_NOTE: &str = concat!(
    "This is the correction attempt of your assignment. Your original contract still applies, with these additions. ",
    "Its receipt reports one result for every original and additional requirement.",
);

#[derive(serde::Serialize)]
struct AmendedContract<'a> {
    attempt_id: AttemptId,
    note: &'static str,
    #[serde(flatten)]
    additions: ContractAdditions<'a>,
}

/// Nothing for an original attempt, or when `history` still holds the additions of this one.
pub(super) fn unseen(
    task: &AgentTaskAuthorization,
    history: &[ResponseItem],
) -> serde_json::Result<Option<ResponseItem>> {
    let attempt_id = task.current_attempt.attempt_id;
    let Some(amendment) = &task.current_attempt.amendment else { return Ok(None) };
    let id = attempt_id.to_string();
    let seen = history.iter().any(|item| {
        matches!(item, ResponseItem::Message { role, content, .. } if role == "user"
            && content.iter().any(|part| matches!(part, ContentItem::InputText { text }
                if TaskCapsuleFragment::matches_text(text) && text.contains(&id))))
    });
    if seen {
        return Ok(None);
    }
    let payload = serde_json::to_string(&AmendedContract {
        attempt_id,
        note: CORRECTION_NOTE,
        additions: amendment.additions(&task.assignment),
    })?;
    Ok(Some(ContextualUserFragment::into(TaskCapsuleFragment::new(payload))))
}