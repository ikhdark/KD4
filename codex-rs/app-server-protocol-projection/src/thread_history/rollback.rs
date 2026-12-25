//! Owns which turns a thread rollback removes, including instructions that have no visible turn.

use std::collections::BTreeMap;
use std::collections::HashMap;

use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::Turn;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ThreadRolledBackEvent;

use super::ThreadHistoryBuilder;

#[derive(Clone)]
pub(super) enum ImplicitInput {
    Raw(usize),
    Completed,
}

#[derive(Clone)]
struct RawBoundary {
    visible: usize,
    owner: Option<String>,
    input_id: Option<String>,
}

/// Keep rollback provenance, not raw content, across listener resets. The
/// completed item and the raw input can straddle a prepared index install.
#[derive(Clone, Default)]
pub struct ImplicitRollbackBoundaries {
    raw: BTreeMap<usize, RawBoundary>,
    pub(super) inputs: HashMap<String, ImplicitInput>,
    // Only implicit turns depend on the completion that opened them. Keep
    // that identity even after the raw partner consumed the pending pair.
    pub(super) opening_inputs: HashMap<String, String>,
    pub(super) removed_owners: std::collections::HashSet<String>,
    pub(super) removed_inputs: std::collections::HashSet<String>,
}

impl ImplicitRollbackBoundaries {
    pub fn record_raw(&mut self, visible: usize, owner: &str, item: &ResponseItem) {
        if !ThreadHistoryBuilder::is_raw_instruction(item) || self.removed_owners.contains(owner) {
            return;
        }
        let input_id = item.id().map(|id| id.to_string());
        if let Some(id) = &input_id {
            if self.removed_inputs.contains(id) {
                return;
            }
            match self.inputs.get(id) {
                Some(ImplicitInput::Completed) => {
                    self.inputs.remove(id);
                    return;
                }
                Some(ImplicitInput::Raw(_)) => return,
                None => {}
            }
        }
        let index = self.raw.last_key_value().map_or(0, |(index, _)| index + 1);
        if let Some(id) = &input_id {
            self.inputs.insert(id.clone(), ImplicitInput::Raw(index));
        }
        self.raw.insert(index, RawBoundary {
            visible,
            owner: (!owner.is_empty()).then(|| owner.to_owned()),
            input_id,
        });
    }

    pub(super) fn complete(&mut self, id: &str, new_owner: bool) {
        if let Some(ImplicitInput::Raw(index)) = self.inputs.remove(id) {
            self.raw.remove(&index);
            // Mail recorded after the raw prompt still follows it.
            if new_owner {
                for (_, boundary) in self.raw.range_mut(index..) {
                    boundary.visible += 1;
                }
            }
        } else {
            self.inputs.insert(id.to_owned(), ImplicitInput::Completed);
        }
    }

    fn retire_input(&mut self, id: String) {
        self.inputs.remove(&id);
        self.removed_inputs.insert(id);
    }

    pub fn remove_owner(&mut self, id: &str) {
        self.removed_owners.insert(id.to_owned());
        if let Some(input) = self.opening_inputs.remove(id) {
            self.retire_input(input);
        }
    }

    pub fn rejects_overlay(&self, id: &str, live: &Self) -> bool {
        self.removed_owner(id)
            || live.opening_inputs.get(id).is_some_and(|input| self.removed_inputs.contains(input))
    }

    pub fn removed_owner(&self, id: &str) -> bool {
        self.removed_owners.contains(id)
    }

    /// The live index can be a suffix of the persisted prefix, extend it, or
    /// both. Anchor hidden records to the next visible live turn, never to a
    /// position in the listener's shorter local history.
    pub fn overlay(
        &mut self,
        live: Self,
        live_order: &[String],
        positions: &HashMap<String, usize>,
        persisted_len: usize,
        turns: &HashMap<String, Turn>,
        eligible: &mut std::collections::HashSet<String>,
    ) {
        self.removed_owners.extend(live.removed_owners);
        self.removed_inputs.extend(live.removed_inputs);
        for (owner, input) in live.opening_inputs {
            if positions.get(&owner).is_some_and(|&position| position >= persisted_len) {
                self.opening_inputs.insert(owner, input);
            }
        }
        // A completion can promote a prepared raw prompt to a new visible
        // turn. Unlike complete() below, the listener could not advance
        // intervening mail if it started after the prompt.
        let mut promoted = Vec::new();
        let mut unpaired = Vec::new();
        for id in live_order {
            if !self.raw.is_empty() && let Some(turn) = turns.get(id) {
                for item in &turn.items {
                    if matches!(item, ThreadItem::UserMessage { .. })
                        && matches!(self.inputs.get(item.id()), Some(ImplicitInput::Raw(_)))
                    {
                        let position = positions[id];
                        let new_owner = position >= persisted_len && promoted.last() != Some(&position);
                        if new_owner {
                            promoted.push(position);
                            if matches!(live.inputs.get(item.id()), Some(ImplicitInput::Completed)) {
                                unpaired.push(position);
                            }
                        }
                        self.complete(item.id(), new_owner);
                    }
                }
            }
        }
        for (id, input) in &live.inputs {
            if matches!(input, ImplicitInput::Completed) && !self.removed_inputs.contains(id) {
                self.inputs.entry(id.clone()).or_insert(ImplicitInput::Completed);
            }
        }
        if live.raw.is_empty() {
            return;
        }
        // A stable input ID identifies the same record even when the live
        // suffix lacks turns following it. Anonymous mail has only its slot.
        let identity = |raw: &RawBoundary| (raw.input_id.is_none().then_some(raw.visible), raw.input_id.clone());
        let mut overlap = HashMap::new();
        for raw in self.raw.values() {
            *overlap.entry(identity(raw)).or_insert(0usize) += 1;
        }
        let mut combined: Vec<_> = std::mem::take(&mut self.raw).into_values().collect();
        for mut raw in live.raw.into_values() {
            raw.visible = live_order.get(raw.visible..).unwrap_or_default().iter()
                .find_map(|id| positions.get(id)).copied().unwrap_or(positions.len());
            if raw.owner.as_ref().is_some_and(|id| self.removed_owners.contains(id))
                || raw.input_id.as_ref().is_some_and(|id| self.removed_inputs.contains(id)
                    || matches!(self.inputs.get(id), Some(ImplicitInput::Completed)))
            {
                continue;
            }
            // New owners append in live order. Promotions before this slot
            // are already counted. A live pairing can leave anonymous mail
            // before its prompt on both sides; check that overlap after only
            // the known split pairs, before advancing live-only mail.
            if !promoted.is_empty() {
                let slot = raw.visible;
                let advance = |positions: &[usize]| {
                    slot + (positions.len() - positions.partition_point(|p| *p < slot))
                };
                raw.visible = advance(&unpaired);
                if raw.input_id.is_some() || overlap.get(&identity(&raw)).is_none_or(|n| *n == 0) {
                    raw.visible = advance(&promoted);
                }
            }
            if let Some(count) = overlap.get_mut(&identity(&raw))
                && *count > 0
            {
                *count -= 1;
                continue;
            }
            if let Some(owner) = raw.owner.as_ref()
                && positions.get(owner).is_some_and(|position| *position < persisted_len)
            {
                // The raw event arrived before the listener had a visible
                // owner. The installed index now supplies that owner.
                eligible.insert(owner.clone());
                continue;
            }
            combined.push(raw);
        }
        combined.sort_by_key(|raw| raw.visible);
        for (index, raw) in combined.into_iter().enumerate() {
            if let Some(id) = &raw.input_id
                && (matches!(self.inputs.get(id), Some(ImplicitInput::Raw(_)))
                    || matches!(live.inputs.get(id), Some(ImplicitInput::Raw(_))))
            {
                self.inputs.insert(id.clone(), ImplicitInput::Raw(index));
            }
            self.raw.insert(index, raw);
        }
    }

    pub fn retained_len(
        &mut self,
        mut visible: usize,
        mut remaining: usize,
        eligible: impl Fn(usize) -> bool,
    ) -> usize {
        while remaining > 0 {
            if self.raw.last_key_value().is_some_and(|(_, raw)| raw.visible == visible) {
                if let Some((_, raw)) = self.raw.pop_last() {
                    self.removed_owners.extend(raw.owner);
                    if let Some(input) = raw.input_id {
                        self.retire_input(input);
                    }
                }
                remaining -= 1;
            } else if visible > 0 {
                visible -= 1;
                if eligible(visible) {
                    remaining -= 1;
                }
            } else {
                break;
            }
        }
        visible
    }
}

impl ThreadHistoryBuilder {
    pub fn take_implicit_rollback_boundaries(&mut self) -> ImplicitRollbackBoundaries {
        std::mem::take(&mut self.implicit_raw_boundaries)
    }

    pub fn is_rollback_eligible_turn(&self, turn_id: &str) -> bool {
        self.rollback_eligible_turn_ids.contains(turn_id)
    }

    /// Committed model input may have no completed user item, as with mailbox
    /// delivery. Live history supplies the owner from its event envelope.
    /// Eligibility never creates or reopens the owner in either history view.
    pub fn record_raw_user_turn_boundary(&mut self, turn_id: &str, item: &ResponseItem) -> bool {
        if !Self::is_raw_instruction(item) {
            return false;
        }
        if let Some(index) = self.turn_index(turn_id) {
            self.mark_raw_instruction(index);
        }
        true
    }

    fn mark_raw_instruction(&mut self, index: usize) {
        let id = &self.turn_at(index).id;
        if !self.is_rollback_eligible_turn(id) {
            self.rollback_eligible_turn_ids.insert(id.clone());
            // A rebuilt live index receives rollback eligibility through
            // the returned change set, including for mail-only turns.
            self.record_changed_turn(index);
        }
    }

    fn is_raw_instruction(item: &ResponseItem) -> bool {
        match item {
            ResponseItem::AgentMessage { .. } => true,
            ResponseItem::Message { id: Some(id), role, .. } => {
                role == "user" && id.starts_with("msg_user_")
            }
            _ => false,
        }
    }

    pub(super) fn record_rollout_instruction(&mut self, item: &ResponseItem) {
        if !Self::is_raw_instruction(item) {
            return;
        }
        if let Some(pending) = &self.current_turn
            && pending.opened_explicitly && !pending.closed_by_abort
        {
            self.mark_raw_instruction(self.turns.len());
            return;
        }
        let visible = self.turns.len() + usize::from(self.current_turn.is_some());
        self.implicit_raw_boundaries.record_raw(visible, item.turn_id().unwrap_or_default(), item);
    }

    pub(super) fn handle_thread_rollback(&mut self, payload: &ThreadRolledBackEvent) {
        let remaining = usize::try_from(payload.num_turns).unwrap_or(usize::MAX);
        if remaining == 0 {
            return;
        }
        self.finish_current_turn();
        let retained_len = self.implicit_raw_boundaries.retained_len(
            self.turns.len(), remaining,
            |i| self.rollback_eligible_turn_ids.contains(&self.turns[i].id),
        );
        if let Some(changes) = self.active_change_set.as_mut() {
            changes.removed_turn_ids.extend(
                self.turns[retained_len..]
                    .iter()
                    .map(|turn| turn.id.clone()),
            );
            changes
                .changed_items
                .retain(|(turn_index, _)| *turn_index < retained_len);
            changes
                .changed_turns
                .retain(|turn_index| *turn_index < retained_len);
        }

        for turn in &self.turns[retained_len..] {
            self.rollback_eligible_turn_ids.remove(&turn.id);
            self.implicit_raw_boundaries.remove_owner(&turn.id);
        }
        for position in (retained_len..self.turns.len()).rev() {
            let turn = &self.turns[position];
            if let Some(positions) = self.finished_turn_indexes.get_mut(&turn.id) {
                let removed = positions.pop();
                debug_assert_eq!(removed, Some(position));
                if positions.is_empty() {
                    self.finished_turn_indexes.remove(&turn.id);
                }
            }
        }
        self.finished_item_indexes.truncate(retained_len);
        self.shutdown.rollback(retained_len);
        self.turns.truncate(retained_len);
        if let Some(sources) = self.page_sources.as_mut() {
            sources.truncate(retained_len);
        }
    }
}
