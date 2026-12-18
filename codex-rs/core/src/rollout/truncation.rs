//! Helpers for truncating rollouts by persisted turns or user-message boundaries.
//! Canonical turns own all their inputs, including steering.

use crate::event_mapping;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::build_turns_from_rollout_items;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct PriorUserTurnTracker {
    explicit_turn: ExplicitTurn,
    rollback_turn_positions: Vec<usize>,
    user_turn_positions: Vec<usize>,
}

impl PriorUserTurnTracker {
    pub(crate) fn observe(&mut self, items: &[RolloutItem], idx: usize, item: &RolloutItem) {
        self.explicit_turn.observe(items, idx, item);
        if let Some(start) = self.explicit_turn.instruction_start(items, idx, item) {
            push_instruction_start(&mut self.rollback_turn_positions, start);
        }
        if self.explicit_turn.user_projection_anchor.map_or_else(
            || is_mail_instruction(item),
            |anchor| anchor == idx,
        ) {
            self.user_turn_positions.push(idx);
        }
        if let RolloutItem::EventMsg(EventMsg::ThreadRolledBack(rollback)) = item {
            let num_turns = usize::try_from(rollback.num_turns).unwrap_or(usize::MAX);
            if let Some(rollback_start_idx) = apply_rollback_to_instruction_turn_positions(
                &mut self.rollback_turn_positions,
                num_turns,
            ) {
                self.user_turn_positions
                    .retain(|position| *position < rollback_start_idx);
            }
        }
    }

    pub(crate) fn has_prior_user_turns(&self) -> bool {
        !self.user_turn_positions.is_empty()
    }
}

/// A committed model-visible input can survive interruption before its item completion.
pub(crate) fn is_recorded_user_message(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { id: Some(id), role, .. }
        if role == "user" && event_mapping::is_user_input_item_id(id))
}

fn is_mail_instruction(item: &RolloutItem) -> bool {
    matches!(
        item,
        RolloutItem::ResponseItem(ResponseItem::AgentMessage { .. })
    )
}

/// Return the indices of user message boundaries in a rollout.
///
/// An accepted input can have a model record and a completed user item. The
/// first record with that durable input ID is the boundary; counting both would
/// turn one prompt into two.
///
/// Rollouts can contain `ThreadRolledBack` markers. Those markers remove instruction turns,
/// including inter-agent instructions, so we track those boundaries separately from the real
/// user-message positions returned by this function.
pub(crate) fn user_message_positions_in_rollout(items: &[RolloutItem]) -> Vec<usize> {
    let mut explicit_turn = ExplicitTurn::default();
    let mut rollback_turn_positions = Vec::new();
    let mut user_positions = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        explicit_turn.observe(items, idx, item);
        if let Some(start) = explicit_turn.instruction_start(items, idx, item) {
            push_instruction_start(&mut rollback_turn_positions, start);
        }
        match item {
            _ if explicit_turn.user_projection_anchor == Some(idx) => user_positions.push(idx),
            RolloutItem::EventMsg(EventMsg::ThreadRolledBack(rollback)) => {
                let num_turns = usize::try_from(rollback.num_turns).unwrap_or(usize::MAX);
                if let Some(rollback_start_idx) = apply_rollback_to_instruction_turn_positions(
                    &mut rollback_turn_positions,
                    num_turns,
                ) {
                    user_positions.retain(|position| *position < rollback_start_idx);
                }
            }
            _ => {}
        }
    }
    user_positions
}

#[derive(Default)]
struct ExplicitTurn {
    start: Option<usize>,
    pending_user_projections: HashMap<String, usize>,
    user_projection_anchor: Option<usize>,
}

/// The two records share an ID only for actual accepted input. Context and hook
/// messages can also have a user role but do not own an accepted input ID.
fn accepted_user_projection(item: &RolloutItem) -> Option<(&str, bool)> {
    match item {
        RolloutItem::ResponseItem(ResponseItem::Message { id: Some(id), role, .. })
            if role == "user" && event_mapping::is_user_input_item_id(id.as_str()) =>
        {
            Some((id.as_str(), true))
        }
        RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) => match &event.item {
            TurnItem::UserMessage(user) if event_mapping::is_user_input_item_id(&user.id) => {
                Some((&user.id, false))
            }
            _ => None,
        },
        _ => None,
    }
}

impl ExplicitTurn {
    fn observe(&mut self, items: &[RolloutItem], idx: usize, item: &RolloutItem) {
        self.user_projection_anchor = None;
        let active_id = self.start.and_then(|start| match &items[start] {
            RolloutItem::EventMsg(EventMsg::TurnStarted(event)) => Some(event.turn_id.as_str()),
            _ => None,
        });
        match item {
            RolloutItem::EventMsg(EventMsg::TurnStarted(_)) => {
                self.start = Some(idx);
                self.pending_user_projections.clear();
            }
            RolloutItem::EventMsg(
                EventMsg::TurnComplete(event) | EventMsg::ImportedTurnClosed(event),
            ) if active_id == Some(event.turn_id.as_str()) => {
                self.start = None;
                self.pending_user_projections.clear();
            }
            RolloutItem::EventMsg(EventMsg::TurnAborted(event))
                if event.turn_id.as_deref().is_none_or(|id| active_id == Some(id)) =>
            {
                self.start = None;
                self.pending_user_projections.clear();
            }
            RolloutItem::EventMsg(EventMsg::ThreadRolledBack(event)) if event.num_turns > 0 => {
                self.start = None;
                self.pending_user_projections.clear();
            }
            _ => {}
        }
        if let Some((id, is_model_record)) = accepted_user_projection(item) {
            // Ingestion normally writes the model record first. Recovery can
            // checkpoint the visible user item first, so pair in either order.
            let prior = self.pending_user_projections.get(id).copied();
            self.user_projection_anchor = Some(prior.unwrap_or(idx));
            match prior {
                Some(prior)
                    if accepted_user_projection(&items[prior])
                        .is_some_and(|(_, prior_is_model_record)| prior_is_model_record != is_model_record) =>
                {
                    self.pending_user_projections.remove(id);
                }
                Some(_) => {}
                None => {
                    self.pending_user_projections.insert(id.to_owned(), idx);
                }
            }
        }
    }

    fn instruction_start(&self, items: &[RolloutItem], idx: usize, item: &RolloutItem) -> Option<usize> {
        if let Some(anchor) = self.user_projection_anchor {
            return (anchor == idx).then_some(self.start.unwrap_or(anchor));
        }
        is_mail_instruction(item).then_some(self.start.unwrap_or_else(|| {
            idx.checked_sub(1)
                .filter(|previous| matches!(items[*previous], RolloutItem::InterAgentCommunicationMetadata { .. }))
                .unwrap_or(idx)
        }))
    }
}

fn push_instruction_start(positions: &mut Vec<usize>, start: usize) {
    if positions.last().copied() != Some(start) {
        positions.push(start);
    }
}

fn apply_rollback_to_instruction_turn_positions(
    rollback_turn_positions: &mut Vec<usize>,
    num_turns: usize,
) -> Option<usize> {
    if num_turns == 0 {
        return None;
    }
    let rollback_start_idx = rollback_turn_positions
        .len()
        .checked_sub(num_turns)
        .map(|rollback_start| rollback_turn_positions[rollback_start])
        .or_else(|| rollback_turn_positions.first().copied())?;
    let new_len = rollback_turn_positions.len().saturating_sub(num_turns);
    rollback_turn_positions.truncate(new_len);
    Some(rollback_start_idx)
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
    fn notices(item: &RolloutItem) -> impl Iterator<Item = &ResponseItem> {
        let messages = match item {
            RolloutItem::ResponseItem(item) => std::slice::from_ref(item),
            RolloutItem::Compacted(item) => item.replacement_history.as_slice(),
            _ => &[],
        };
        messages.iter().filter(|item| codex_rollout::is_rollout_reconstruction_notice(item))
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
