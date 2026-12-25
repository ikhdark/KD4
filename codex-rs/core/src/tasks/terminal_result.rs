//! Owns the final message, surfaced result or error reported for a turn.

use codex_protocol::models::ResponseItem;

/// The last assistant message, commentary included, that this turn recorded,
/// followed by a note naming the error that ended the turn.
pub(super) fn last_message_before_turn_error(
    history: &[ResponseItem],
    turn_id: &str,
    error: &str,
) -> Option<String> {
    let message = history
        .iter()
        .rev()
        .filter(|item| item.turn_id() == Some(turn_id))
        .find_map(|item| {
            crate::output_item_completion::last_assistant_message_from_item(item)
        })?;
    let error = error.trim().trim_end_matches('.');
    Some(format!(
        "{message}\n\n(This turn ended on an error before its final answer: {error}. Send a message to resume.)"
    ))
}
