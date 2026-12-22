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
use codex_protocol::protocol::TurnAbortReason;
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct PriorUserTurnTracker {
    turn: InstructionTurnTracker,
    // Preserve the cut at the first record even if only its partner has a turn ID.
    implicit_turn_owners: HashMap<usize, usize>,
}

impl PriorUserTurnTracker {
    fn from_rollout(items: &[RolloutItem]) -> Self {
        let mut tracker = Self::default();
        for (idx, item) in items.iter().enumerate() {
            tracker.observe(items, idx, item);
        }
        tracker
    }

    pub(crate) fn observe(&mut self, items: &[RolloutItem], idx: usize, item: &RolloutItem) {
        if let Some(start) = self.turn.observe(items, idx, item)
            && self.turn.start.is_none()
            && start != idx
        {
            // The mailbox metadata precedes the committed AgentMessage.
            self.implicit_turn_owners.insert(start, idx);
        }
        if let Some(anchor) = self.turn.user_projection_anchor
            && anchor != idx
            && self.turn.start.is_none()
            && matches!(&items[anchor], RolloutItem::ResponseItem(raw) if raw.turn_id().is_none())
            && matches!(item, RolloutItem::EventMsg(EventMsg::ItemCompleted(_)))
        {
            self.implicit_turn_owners.insert(anchor, idx);
        }
    }

    pub(crate) fn has_prior_user_turns(&self) -> bool {
        // Mail counts for first-turn behavior, but never as a user fork boundary.
        !self.turn.rollback_turn_positions.is_empty()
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
    PriorUserTurnTracker::from_rollout(items).turn.user_turn_positions
}

/// Use the surviving instruction ledger, not the visible user-message projection.
/// A gap can hide an intervening turn or rollback, so never attest a target across it.
pub(crate) fn rollback_target_turn_id(items: &[RolloutItem], num_turns: u32) -> Option<&str> {
    if items.iter().flat_map(notices).next().is_some() {
        return None;
    }
    let tracker = PriorUserTurnTracker::from_rollout(items);
    let positions = &tracker.turn.rollback_turn_positions;
    let index = positions.len().checked_sub(usize::try_from(num_turns).ok()?)?;
    let start = *positions.get(index)?;
    let owner = tracker.implicit_turn_owners.get(&start).copied().unwrap_or(start);
    match items.get(owner)? {
        RolloutItem::EventMsg(EventMsg::TurnStarted(event)) => Some(&event.turn_id),
        RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) => Some(&event.turn_id),
        RolloutItem::ResponseItem(item) => item.turn_id(),
        _ => None,
    }
}

#[derive(Default)]
pub(crate) struct InstructionTurnTracker {
    start: Option<usize>,
    pending_user_projections: HashMap<String, usize>,
    user_projection_anchor: Option<usize>,
    rollback_turn_positions: Vec<usize>,
    user_turn_positions: Vec<usize>,
    removed_input_at: HashMap<String, usize>,
}

/// The two records share an ID only for actual accepted input. Context and hook
/// messages can also have a user role but do not own an accepted input ID.
fn accepted_user_projection(item: &RolloutItem) -> Option<(&str, bool)> {
    match item {
        RolloutItem::ResponseItem(response @ ResponseItem::Message { id: Some(id), .. })
            if is_recorded_user_message(response) =>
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

impl InstructionTurnTracker {
    pub(crate) fn is_late_projection(&self, idx: usize, item: &RolloutItem) -> bool {
        !self.removed_input_at.is_empty()
            && accepted_user_projection(item)
                .and_then(|(id, _)| self.removed_input_at.get(id))
                .is_some_and(|&rollback| idx > rollback)
    }

    /// A recovered model record can follow another instruction's rollback.
    /// Its own accepted input, not the nearest reverse segment, owns it.
    pub(crate) fn is_retained_user_record(&self, item: &RolloutItem) -> bool {
        accepted_user_projection(item)
            .is_some_and(|(id, raw)| raw && !self.removed_input_at.contains_key(id))
    }

    /// Return the owning start for each instruction, even without a lifecycle
    /// or a completed item. Steering can report the same explicit start again.
    pub(crate) fn observe(
        &mut self,
        items: &[RolloutItem],
        idx: usize,
        item: &RolloutItem,
    ) -> Option<usize> {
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
                // Startup closes a lost turn before backfilling its recorded
                // inputs. Keep their IDs paired without reopening the turn.
                if event.reason != TurnAbortReason::ProcessLost {
                    self.pending_user_projections.clear();
                }
            }
            RolloutItem::EventMsg(EventMsg::ThreadRolledBack(event)) if event.num_turns > 0 => {
                self.start = None;
                let num_turns = usize::try_from(event.num_turns).unwrap_or(usize::MAX);
                if let Some(cut) = apply_rollback_to_instruction_turn_positions(
                    &mut self.rollback_turn_positions,
                    num_turns,
                ) {
                    // Only the removed suffix loses its pending pairs. A
                    // surviving input can still be completed after this cut.
                    let first = self.user_turn_positions.partition_point(|&idx| idx < cut);
                    for position in self.user_turn_positions.drain(first..) {
                        if let Some((id, _)) = accepted_user_projection(&items[position]) {
                            self.pending_user_projections.remove(id);
                            self.removed_input_at.entry(id.to_owned()).or_insert(idx);
                        }
                    }
                }
            }
            // A late completion cannot make a different active turn eligible.
            RolloutItem::EventMsg(EventMsg::ItemCompleted(event))
                if active_id.is_some_and(|id| id != event.turn_id.as_str()) =>
            {
                return None;
            }
            _ => {}
        }
        let start = if let Some((id, is_model_record)) = accepted_user_projection(item) {
            if self.removed_input_at.contains_key(id) {
                return None;
            }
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
            if prior.is_some() {
                return None;
            }
            self.user_turn_positions.push(idx);
            self.start.unwrap_or(idx)
        } else if is_mail_instruction(item) {
            self.start.unwrap_or_else(|| {
                idx.checked_sub(1)
                    .filter(|previous| matches!(items[*previous], RolloutItem::InterAgentCommunicationMetadata { .. }))
                    .unwrap_or(idx)
            })
        } else {
            return None;
        };
        push_instruction_start(&mut self.rollback_turn_positions, start);
        Some(start)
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
    let new_len = rollback_turn_positions.len().saturating_sub(num_turns);
    let rollback_start_idx = *rollback_turn_positions.get(new_len)?;
    rollback_turn_positions.truncate(new_len);
    Some(rollback_start_idx)
}

fn notices(item: &RolloutItem) -> impl Iterator<Item = &ResponseItem> {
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
