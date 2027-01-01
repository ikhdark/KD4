//! Owns the ordered index of a thread's turns and items.

mod pages;

use std::collections::HashMap;
use std::sync::Arc;

use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnItemsView;
use codex_app_server_protocol_types::TurnStatus;

use crate::PackedTiming;
use crate::ThreadHistoryChangeSet;
use crate::ThreadHistoryItemChange;
use crate::ThreadHistoryTurnChange;
pub use pages::HistoryPageError;
pub use pages::IndexedItemPage;
pub use pages::IndexedThreadItem;
pub use pages::IndexedTurnPage;
pub use pages::UnknownTurn;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ItemKey {
    turn_id: String,
    item_id: String,
}

#[derive(Clone, Copy)]
struct ItemLocation {
    /// Place among all items of the thread.
    position: usize,
    /// Place among the items of its turn.
    offset: usize,
}

/// Turns in the order the reducer created them, and items in the order of their
/// turns. A late item of an earlier turn is placed after that turn's other items.
#[derive(Default)]
pub struct TurnItemIndex {
    order: Vec<String>,
    turn_positions: HashMap<String, usize>,
    /// Without their timing, which `timings` keeps and a full turn view restores.
    turns: HashMap<String, Turn>,
    timings: HashMap<String, PackedTiming>,
    item_order: Vec<ItemKey>,
    item_locations: HashMap<ItemKey, ItemLocation>,
}

impl TurnItemIndex {
    pub fn turn_order(&self) -> &[String] {
        &self.order
    }

    pub fn turn_position(&self, turn_id: &str) -> Option<usize> {
        self.turn_positions.get(turn_id).copied()
    }

    pub fn contains_turn(&self, turn_id: &str) -> bool {
        self.turns.contains_key(turn_id)
    }

    pub fn turn(&self, turn_id: &str) -> Option<&Turn> {
        self.turns.get(turn_id)
    }

    pub fn item(&self, turn_id: &str, item_id: &str) -> Option<&ThreadItem> {
        let location = self.item_locations.get(&ItemKey {
            turn_id: turn_id.to_owned(),
            item_id: item_id.to_owned(),
        })?;
        self.turns.get(turn_id)?.items.get(location.offset)
    }

    /// Lends a turn to a reducer, which may update items in place, append new ones or
    /// close the turn. Report the result with [`Self::index_appended_items`].
    pub fn turn_mut(&mut self, turn_id: &str) -> Option<&mut Turn> {
        self.turns.get_mut(turn_id)
    }

    pub fn index_appended_items(&mut self, turn_id: &str, changes: &[ThreadHistoryItemChange]) {
        // The lent turn had no timing, so an absent one says nothing about the stored one.
        if let Some(timing) = self.turns.get_mut(turn_id).and_then(|turn| turn.timing.take()) {
            self.timings.insert(turn_id.to_owned(), PackedTiming::new(&timing));
        }
        let mut first_late_turn = None;
        for change in changes {
            let key = ItemKey {
                turn_id: turn_id.to_string(),
                item_id: change.item.id().to_string(),
            };
            if !self.item_locations.contains_key(&key)
                && let Some(offset) = self.turns[turn_id]
                    .items
                    .iter()
                    .position(|item| item.id() == change.item.id())
            {
                self.index_item(key, offset, &mut first_late_turn);
            }
        }
        self.index_late_items(first_late_turn);
    }

    pub fn apply_changes(&mut self, changes: ThreadHistoryChangeSet) {
        self.remove_turns(changes.removed_turn_ids);

        // New turn positions follow the reducer's turn creation order, even
        // when a turn has no items.
        for change in changes.changed_turns {
            self.apply_turn_change(change);
        }
        let mut first_late_turn = None;
        for change in changes.changed_items {
            let key = ItemKey {
                turn_id: change.turn_id.clone(),
                item_id: change.item.id().to_string(),
            };
            let existing_offset = self
                .item_locations
                .get(&key)
                .map(|location| location.offset);
            let turn = self.ensure_turn(&change.turn_id);
            if let Some(offset) = existing_offset {
                turn.items[offset] = change.item;
            } else {
                let offset = turn.items.len();
                turn.items.push(change.item);
                self.index_item(key, offset, &mut first_late_turn);
            }
        }
        self.index_late_items(first_late_turn);
    }

    /// Lays turns of a more recent view over the indexed ones. Their items replace
    /// indexed items with the same ID; further items and turns follow at the end.
    pub fn overlay_turns(&mut self, turns: Vec<Turn>) {
        if turns.is_empty() {
            return;
        }
        for turn in turns {
            self.overlay_turn(turn);
        }
        self.rebuild();
    }

    /// Dissolves the index into its turn order and its turns.
    pub fn into_turns(mut self) -> (Vec<String>, HashMap<String, Turn>) {
        for (turn_id, timing) in self.timings {
            if let Some(turn) = self.turns.get_mut(&turn_id) {
                turn.timing = timing.timing();
            }
        }
        (self.order, self.turns)
    }

    fn overlay_turn(&mut self, mut turn: Turn) {
        if let Some(indexed) = self.turns.get_mut(&turn.id) {
            let mut items = std::mem::take(&mut indexed.items);
            let mut offsets = items
                .iter()
                .enumerate()
                .map(|(offset, item)| (item.id().to_string(), offset))
                .collect::<HashMap<_, _>>();
            for item in turn.items {
                if let Some(&offset) = offsets.get(item.id()) {
                    items[offset] = item;
                } else {
                    offsets.insert(item.id().to_string(), items.len());
                    items.push(item);
                }
            }
            turn.items = items;
            turn.started_at = turn.started_at.or(indexed.started_at);
        } else {
            self.order.push(turn.id.clone());
        }
        self.store_timing(&turn.id, turn.timing.take());
        self.turns.insert(turn.id.clone(), turn);
    }

    fn store_timing(&mut self, turn_id: &str, timing: Option<Arc<codex_app_server_protocol_types::TurnTiming>>) {
        match timing {
            Some(timing) => {
                self.timings.insert(turn_id.to_owned(), PackedTiming::new(&timing));
            }
            None => {
                self.timings.remove(turn_id);
            }
        }
    }

    fn apply_turn_change(&mut self, change: ThreadHistoryTurnChange) {
        self.store_timing(&change.turn_id, change.timing);
        let turn = self.ensure_turn(&change.turn_id);
        turn.status = change.status;
        turn.error = change.error;
        turn.started_at = change.started_at;
        turn.completed_at = change.completed_at;
        turn.duration_ms = change.duration_ms;
        turn.surfaced_result = change.surfaced_result;
    }

    fn ensure_turn(&mut self, turn_id: &str) -> &mut Turn {
        if !self.turns.contains_key(turn_id) {
            self.turn_positions
                .insert(turn_id.to_string(), self.order.len());
            self.order.push(turn_id.to_string());
        }
        self.turns
            .entry(turn_id.to_string())
            .or_insert_with(|| Turn {
                id: turn_id.to_string(),
                items: Vec::new(),
                items_view: TurnItemsView::Full,
                status: TurnStatus::InProgress,
                error: None,
                started_at: None,
                completed_at: None,
                duration_ms: None,
                timing: None,
                surfaced_result: None,
            })
    }

    fn remove_turns(&mut self, removed: Vec<String>) {
        if removed.is_empty() {
            return;
        }
        for turn_id in &removed {
            self.timings.remove(turn_id);
        }
        if !self.order.ends_with(&removed) {
            for turn_id in removed {
                self.turns.remove(&turn_id);
            }
            self.order.retain(|turn_id| self.turns.contains_key(turn_id));
            self.rebuild();
            return;
        }

        // A rollback removes an ordered suffix. Retained turn and item
        // positions do not change, even if the suffix has itemless turns.
        let retained = self.order.len() - removed.len();
        while let Some(key) = self
            .item_order
            .pop_if(|key| self.turn_positions[&key.turn_id] >= retained)
        {
            self.item_locations.remove(&key);
        }
        self.order.truncate(retained);
        for turn_id in removed {
            self.turns.remove(&turn_id);
            self.turn_positions.remove(&turn_id);
        }
    }

    /// Gives an item its offset at once. It gets its position by appending, or,
    /// from the first late item of a batch on, from [`Self::index_late_items`].
    fn index_item(&mut self, key: ItemKey, offset: usize, first_late_turn: &mut Option<usize>) {
        let turn_position = self.turn_positions[&key.turn_id];
        self.item_locations.insert(
            key.clone(),
            ItemLocation {
                position: self.item_order.len(),
                offset,
            },
        );
        if let Some(first) = first_late_turn {
            *first = (*first).min(turn_position);
        } else if self
            .item_order
            .last()
            .is_some_and(|last| self.turn_positions[&last.turn_id] > turn_position)
        {
            *first_late_turn = Some(turn_position);
        } else {
            self.item_order.push(key);
        }
    }

    /// Rebuilds the item order from the first turn that got a late item, once for
    /// a whole batch.
    fn index_late_items(&mut self, first_late_turn: Option<usize>) {
        let Some(first_turn) = first_late_turn else {
            return;
        };
        // Preserve already indexed items of the first affected turn; its new
        // items follow them. All later positions are refreshed from turn order.
        let first_item = self
            .item_order
            .partition_point(|key| self.turn_positions[&key.turn_id] < first_turn);
        let prefix_len = self
            .item_order
            .partition_point(|key| self.turn_positions[&key.turn_id] <= first_turn);
        self.item_order.truncate(prefix_len);
        for (place, turn_id) in self.order[first_turn..].iter().enumerate() {
            let Some(turn) = self.turns.get(turn_id) else {
                continue;
            };
            let already_indexed = if place == 0 { prefix_len - first_item } else { 0 };
            for (offset, item) in turn.items.iter().enumerate().skip(already_indexed) {
                let key = ItemKey {
                    turn_id: turn_id.clone(),
                    item_id: item.id().to_string(),
                };
                self.item_locations.insert(
                    key.clone(),
                    ItemLocation {
                        position: self.item_order.len(),
                        offset,
                    },
                );
                self.item_order.push(key);
            }
        }
    }

    fn rebuild(&mut self) {
        self.turn_positions = self
            .order
            .iter()
            .cloned()
            .enumerate()
            .map(|(position, turn_id)| (turn_id, position))
            .collect();
        self.item_order.clear();
        self.item_locations.clear();
        self.index_late_items(Some(0));
    }
}
