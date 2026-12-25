//! Helpers for truncating rollouts by persisted turns or user-message boundaries.
//! Canonical turns own all their inputs, including steering.

use codex_app_server_protocol_types::TurnStatus;
use codex_app_server_protocol_projection::build_turns_from_rollout_items;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
pub(crate) use crate::rollout::instruction_turns::user_message_positions_in_rollout;

pub(super) fn notices(item: &RolloutItem) -> impl Iterator<Item = &ResponseItem> {
    let messages = match item {
        RolloutItem::ResponseItem(item) => std::slice::from_ref(item),
        RolloutItem::Compacted(item) => item.replacement_history.as_slice(),
        _ => &[],
    };
    messages.iter().filter(|item| codex_rollout::is_rollout_reconstruction_notice(item))
}

/// A crop cannot prove the source complete: the loader may have skipped records
/// anywhere in it. Carry only its authenticated diagnostic, never excluded turns.
pub(crate) fn carry_source_integrity_notice(
    source: &[RolloutItem],
    mut retained: Vec<RolloutItem>,
) -> Vec<RolloutItem> {
    if retained.is_empty() {
        return retained;
    }
    let mut seen = std::collections::HashSet::new();
    for notice in retained.iter().flat_map(notices) {
        if let Ok(key) = serde_json::to_vec(notice) {
            seen.insert(key);
        }
    }
    for notice in source.iter().flat_map(notices) {
        // Reconstruction notices are native text messages, not tool payloads.
        if serde_json::to_vec(notice).map_or(true, |key| seen.insert(key)) {
            retained.push(RolloutItem::ResponseItem(notice.clone()));
        }
    }
    retained
}

/// Return a rollout prefix ending after the requested persisted terminal turn.
///
/// The turn must still be present in the effective post-rollback history and
/// must have an explicit persisted TurnStarted boundary to identify a stable fork prefix.
pub fn truncate_rollout_after_turn_id(
    items: &[RolloutItem],
    last_turn_id: &str,
) -> CodexResult<Vec<RolloutItem>> {
    let turns = build_turns_from_rollout_items(items);
    let turn = turns
        .iter()
        .find(|turn| turn.id == last_turn_id)
        .ok_or_else(|| {
            CodexErr::InvalidRequest(format!(
                "lastTurnId '{last_turn_id}' was not found in the source thread"
            ))
        })?;

    let target_start_index = items
        .iter()
        .position(|item| {
            matches!(
                item,
                RolloutItem::EventMsg(EventMsg::TurnStarted(event))
                    if event.turn_id == last_turn_id
            )
        })
        .ok_or_else(|| {
            CodexErr::InvalidRequest(format!(
                "lastTurnId '{last_turn_id}' is not a persisted canonical turn in the source thread"
            ))
        })?;

    if matches!(turn.status, TurnStatus::InProgress) {
        return Err(CodexErr::InvalidRequest(format!(
            "lastTurnId '{last_turn_id}' identifies an in-progress turn"
        )));
    }

    let mut active_turn_id = last_turn_id;
    let terminal_index = items
        .iter()
        .enumerate()
        .skip(target_start_index.saturating_add(1))
        .find_map(|(index, item)| match item {
            RolloutItem::EventMsg(EventMsg::TurnStarted(event)) => {
                active_turn_id = &event.turn_id;
                None
            }
            RolloutItem::EventMsg(
                EventMsg::TurnComplete(event) | EventMsg::ImportedTurnClosed(event),
            ) if event.turn_id == last_turn_id => Some(index),
            RolloutItem::EventMsg(EventMsg::TurnAborted(event))
                if event.turn_id.as_deref().unwrap_or(active_turn_id) == last_turn_id =>
            {
                Some(index)
            }
            _ => None,
        })
        .ok_or_else(|| {
            CodexErr::InvalidRequest(format!(
                "lastTurnId '{last_turn_id}' has no persisted terminal boundary"
            ))
        })?;
    // A terminal may be appended after a successor started. A raw prefix then
    // contains that successor's input and checkpoints: refuse it rather than
    // silently fork a different logical history.
    if items[target_start_index + 1..terminal_index]
        .iter()
        .any(|item| matches!(item, RolloutItem::EventMsg(EventMsg::TurnStarted(_))))
    {
        return Err(CodexErr::InvalidRequest(format!(
            "lastTurnId '{last_turn_id}' has an interleaved successor before its terminal boundary; cannot safely fork this prefix"
        )));
    }
    Ok(carry_source_integrity_notice(
        items,
        items[..=terminal_index].to_vec(),
    ))
}
