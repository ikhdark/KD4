//! Owns refusing messages a worker addresses to its ancestors.

use codex_protocol::tool_failure::ToolFailureCode;

use super::message_refusal;
use super::super::*;

/// Recipient-like keys of misaddressed sub-agent progress reports.
const RECIPIENT_KEYS: [&str; 8] = [
    "recipient", "to", "target", "targets", "task_name", "agent", "agent_path", "parent",
];

/// The ancestor policy, in place of the schema or lookup error, for a
/// sub-agent message whose every named recipient is an ancestor. Recorded
/// children retried `recipient`, then `target: "parent"`, before reaching the
/// policy at `/root` (audit 2026-10-28 #5).
pub(crate) fn ancestor_refusal(
    turn: &crate::session::turn_context::TurnContext,
    arguments: &serde_json::Value,
) -> Option<String> {
    let author = turn.session_source.get_agent_path().filter(|path| !path.is_root())?;
    let references = RECIPIENT_KEYS
        .iter()
        .filter_map(|key| arguments.get(key))
        .flat_map(|value| match value {
            serde_json::Value::Array(items) => items.iter().collect::<Vec<_>>(),
            value => vec![value],
        })
        .collect::<Vec<_>>();
    (!references.is_empty()
        && references.iter().all(|reference| {
            reference
                .as_str()
                .is_some_and(|reference| crate::agent::control::is_ancestor_reference(&author, reference))
        }))
    .then(|| crate::agent::control::ANCESTOR_PROGRESS_REFUSAL.to_string())
}

pub(super) fn ancestor_message_refusal(message: String) -> FunctionCallError {
    message_refusal(ToolFailureCode::PermissionDenied, message)
}
