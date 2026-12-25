//! Owns which turn and slot receives an item event.

use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::TurnStatus;
use codex_protocol::items::TurnItem as CoreItem;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ItemStartedEvent;
use tracing::warn;

use super::ItemLocation;
use super::PendingTurn;
use super::ThreadHistoryBuilder;
use super::items::replace_turn_item;

fn has_visible_agent_message(item: &codex_protocol::items::AgentMessageItem) -> bool {
    item.interruption.is_some() || item.content.iter().any(|content| match content {
        codex_protocol::items::AgentMessageContent::Text { text } => !text.is_empty(),
    })
}

impl ThreadHistoryBuilder {
    fn finished_item_index(&self, turn_index: usize, item_id: &str) -> Option<usize> {
        if let Some(indexes) = self.finished_item_indexes.get(turn_index) {
            indexes.get(item_id).copied()
        } else {
            // Live history lends just one turn for the duration of this event.
            self.turns[turn_index].items.iter().position(|item| item.id() == item_id)
        }
    }

    pub(super) fn handle_item_started(&mut self, payload: &ItemStartedEvent) {
        // User and streamed text/reasoning are materialized on completion. The
        // live stream owns their partial contents until then.
        if matches!(
            &payload.item,
            CoreItem::UserMessage(_) | CoreItem::AgentMessage(_) | CoreItem::Reasoning(_)
        ) {
            return;
        }
        self.handle_materialized_item_lifecycle(payload.thread_id, &payload.turn_id, &payload.item);
    }

    pub(super) fn handle_item_completed(&mut self, payload: &ItemCompletedEvent) {
        // Legacy history may have a canonical user input without a start.
        // A raw message by itself is never proof of a visible submission.
        if let CoreItem::UserMessage(user) = &payload.item
            && user.id.starts_with("msg_user_")
            && !payload.turn_id.is_empty()
            && self.current_turn.as_ref().is_none_or(|turn| turn.closed_by_abort || !turn.opened_explicitly)
        {
            let new_owner = !self.contains_turn(&payload.turn_id);
            if new_owner && !self.implicit_raw_boundaries.removed_owners.contains(&payload.turn_id)
                && !self.implicit_raw_boundaries.removed_inputs.contains(&user.id)
            {
                self.implicit_raw_boundaries.opening_inputs.insert(payload.turn_id.clone(), user.id.clone());
                self.finish_current_turn();
                self.current_turn = Some(self.new_turn(
                    payload.turn_id.clone(), TurnStatus::InProgress, None, false,
                ));
                self.record_changed_turn(self.turns.len());
            }
            if self.contains_turn(&payload.turn_id) {
                self.implicit_raw_boundaries.complete(&user.id, new_owner);
            }
        }
        if let CoreItem::AgentMessage(agent) = &payload.item
            && !has_visible_agent_message(agent)
        {
            return;
        }
        self.handle_materialized_item_lifecycle(payload.thread_id, &payload.turn_id, &payload.item);
    }

    fn handle_materialized_item_lifecycle(
        &mut self,
        thread_id: codex_protocol::ThreadId,
        turn_id: &str,
        item: &CoreItem,
    ) {
        if matches!(item, CoreItem::UserMessage(_)) && self.contains_turn(turn_id) {
            self.rollback_eligible_turn_ids.insert(turn_id.to_string());
        }
        // Review finalization can run before the worker publishes TurnStarted.
        // The canonical exit carries its admitted owner even on that path.
        if matches!(item, CoreItem::ExitedReviewMode(_))
            && !turn_id.is_empty()
            && !self.contains_turn(turn_id)
            && !self.implicit_raw_boundaries.removed_owners.contains(turn_id)
            && self.current_turn.is_none()
        {
            self.current_turn = Some(self.new_turn(
                turn_id.to_string(),
                TurnStatus::InProgress,
                /*started_at*/ None,
                /*opened_explicitly*/ false,
            ));
            self.record_changed_turn(self.turns.len());
        }
        let source = item;
        let mut item = self.materialize_item(source);
        if (!self.omit_tool_payloads || self.capture_summary_sources)
            && let ThreadItem::UserMessage { is_turn_start, .. } = &mut item
        {
            *is_turn_start = crate::event_mapping::turn_start_marker(thread_id, source);
        }
        self.upsert_item_in_turn_id(turn_id, item);
    }

    fn upsert_item_in_turn_id(&mut self, turn_id: &str, item: ThreadItem) {
        if let Some(turn) = self.current_turn.as_mut().filter(|pending| pending.turn.id == turn_id) {
            let index = turn.upsert_item(item);
            self.record_changed_item(self.turns.len(), index);
        } else if let Some(turn_index) = self.finished_turn_index(turn_id) {
            let index = self.finished_item_index(turn_index, item.id())
                .unwrap_or(self.turns[turn_index].items.len());
            self.store_item_at(ItemLocation { turn: turn_index, item: index }, item);
        } else {
            warn!(
                target: super::LOG_TARGET, item_id = item.id(),
                "dropping turn-scoped item for unknown turn id `{turn_id}`"
            );
        }
    }

    pub(super) fn item_at(&self, location: ItemLocation) -> &ThreadItem {
        &self.turn_at(location.turn).items[location.item]
    }

    fn store_item_at(&mut self, location: ItemLocation, item: ThreadItem) {
        let ItemLocation { turn, item: index } = location;
        let items = &mut self.turns[turn].items;
        if let Some(previous) = items.get_mut(index) {
            replace_turn_item(previous, item);
        } else {
            if let Some(indexes) = self.finished_item_indexes.get_mut(turn) {
                indexes.insert(item.id().to_string(), index);
            }
            items.push(item);
        }
        self.record_changed_item(turn, index);
    }
}

impl PendingTurn {
    fn upsert_item(&mut self, item: ThreadItem) -> usize {
        if let Some(&index) = self.item_indexes.get(item.id()) {
            replace_turn_item(&mut self.turn.items[index], item);
            index
        } else {
            let index = self.turn.items.len();
            self.item_indexes.insert(item.id().to_string(), index);
            self.turn.items.push(item);
            index
        }
    }
}
