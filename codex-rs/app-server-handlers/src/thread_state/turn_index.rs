use super::IndexedItemPage;
use super::IndexedThreadItem;
use super::IndexedTurnPage;
use super::ThreadState;
use codex_app_server_protocol_projection::ThreadHistoryChangeSet;
use codex_app_server_protocol_projection::ThreadHistoryTurnChange;
use codex_app_server_protocol_types::SortDirection;
use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnItemsView;
use codex_app_server_protocol_types::TurnStatus;
use std::collections::HashMap;
use std::collections::HashSet;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct IndexedItemKey {
    turn_id: String,
    item_id: String,
}

#[derive(Clone, Copy)]
struct ItemLocation {
    position: usize,
    offset: usize,
}

#[derive(Default)]
pub(super) struct ThreadTurnIndex {
    pub(super) initialized: bool,
    pub(super) rollback_eligible_turn_ids: HashSet<String>,
    pub(super) order: Vec<String>,
    turn_positions: HashMap<String, usize>,
    pub(super) turns: HashMap<String, Turn>,
    item_order: Vec<IndexedItemKey>,
    item_locations: HashMap<IndexedItemKey, ItemLocation>,
}

impl ThreadTurnIndex {
    pub(super) fn index_retained_turn_changes(&mut self, turn_id: &str, changes: &ThreadHistoryChangeSet) {
        for change in &changes.changed_items {
            let key = IndexedItemKey {
                turn_id: turn_id.to_string(),
                item_id: change.item.id().to_string(),
            };
            if !self.item_locations.contains_key(&key)
                && let Some(offset) = self.turns[turn_id]
                    .items
                    .iter()
                    .position(|item| item.id() == change.item.id())
            {
                self.insert_item_key(key, offset);
            }
        }
    }

    pub(super) fn apply_changes(&mut self, changes: ThreadHistoryChangeSet) {
        self.remove_turns(changes.removed_turn_ids);

        for change in changes.changed_turns {
            self.apply_turn_change(change);
        }
        for change in changes.changed_items {
            let key = IndexedItemKey {
                turn_id: change.turn_id.clone(),
                item_id: change.item.id().to_string(),
            };
            let existing_offset = self
                .item_locations
                .get(&key)
                .map(|location| location.offset);
            if let Some(index) = existing_offset {
                self.turn_mut(&change.turn_id).items[index] = change.item;
            } else {
                let offset = {
                    let turn = self.turn_mut(&change.turn_id);
                    let offset = turn.items.len();
                    turn.items.push(change.item);
                    offset
                };
                self.insert_item_key(key, offset);
            }
        }
    }

    fn remove_turns(&mut self, removed: Vec<String>) {
        if removed.is_empty() {
            return;
        }
        if !self.order.ends_with(&removed) {
            for turn_id in removed {
                self.turns.remove(&turn_id);
                self.rollback_eligible_turn_ids.remove(&turn_id);
            }
            self.order.retain(|turn_id| self.turns.contains_key(turn_id));
            self.rebuild_positions();
            return;
        }

        // A rollback removes an ordered suffix. Retained turn and item
        // positions do not change, even if the suffix has itemless turns.
        let retained = self.order.len() - removed.len();
        while let Some(key) = self.item_order.last()
            && self.turn_positions[&key.turn_id] >= retained
        {
            let Some(key) = self.item_order.pop() else {
                unreachable!("last item was just checked");
            };
            self.item_locations.remove(&key);
        }
        self.order.truncate(retained);
        for turn_id in removed {
            self.turns.remove(&turn_id);
            self.turn_positions.remove(&turn_id);
            self.rollback_eligible_turn_ids.remove(&turn_id);
        }
    }

    fn insert_item_key(&mut self, key: IndexedItemKey, offset: usize) {
        let turn_position = self.turn_positions[&key.turn_id];
        let append = self
            .item_order
            .last()
            .is_none_or(|last| self.turn_positions[&last.turn_id] <= turn_position);
        if append {
            self.item_locations.insert(
                key.clone(),
                ItemLocation {
                    position: self.item_order.len(),
                    offset,
                },
            );
            self.item_order.push(key);
            return;
        }

        let insertion_index = self
            .item_order
            .iter()
            .position(|existing| self.turn_positions[&existing.turn_id] > turn_position)
            .unwrap_or(self.item_order.len());
        self.item_locations.insert(
            key.clone(),
            ItemLocation {
                position: insertion_index,
                offset,
            },
        );
        self.item_order.insert(insertion_index, key);
        for (position, key) in self.item_order.iter().enumerate().skip(insertion_index) {
            if let Some(location) = self.item_locations.get_mut(key) {
                location.position = position;
            }
        }
    }

    fn apply_turn_change(&mut self, change: ThreadHistoryTurnChange) {
        let turn = self.turn_mut(&change.turn_id);
        turn.status = change.status;
        turn.error = change.error;
        turn.started_at = change.started_at;
        turn.completed_at = change.completed_at;
        turn.duration_ms = change.duration_ms;
        turn.timing = change.timing;
        turn.surfaced_result = change.surfaced_result;
    }

    pub(super) fn overlay_turn(&mut self, mut turn: Turn) {
        if let Some(persisted) = self.turns.get_mut(&turn.id) {
            let mut items = std::mem::take(&mut persisted.items);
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
            turn.started_at = turn.started_at.or(persisted.started_at);
        } else {
            self.order.push(turn.id.clone());
        }
        self.turns.insert(turn.id.clone(), turn);
    }

    fn turn_mut(&mut self, turn_id: &str) -> &mut Turn {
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

    pub(super) fn page(
        &self,
        anchor: Option<(&str, bool)>,
        page_size: usize,
        sort_direction: SortDirection,
        items_view: TurnItemsView,
    ) -> Result<Option<IndexedTurnPage>, ()> {
        if !self.initialized {
            return Ok(None);
        }
        let anchor_index =
            anchor.and_then(|(turn_id, _)| self.turn_positions.get(turn_id).copied());
        if anchor.is_some() && anchor_index.is_none() {
            return Err(());
        }

        let (start, end) = page_bounds(
            self.order.len(),
            anchor_index,
            anchor.map(|(_, include)| include),
            sort_direction,
        );
        let indexes = ordered_indexes(start, end, sort_direction);
        let mut turns_iter = indexes.filter_map(|index| self.turns.get(&self.order[index]));
        let turns = turns_iter
            .by_ref()
            .take(page_size)
            .map(|turn| clone_turn_with_items_view(turn, items_view))
            .collect();
        let more_turns_available = turns_iter.next().is_some();
        Ok(Some(IndexedTurnPage {
            turns,
            more_turns_available,
        }))
    }

    fn items_page(
        &self,
        turn_id_filter: Option<&str>,
        anchor: Option<(&str, &str, bool)>,
        page_size: usize,
        sort_direction: SortDirection,
    ) -> Result<Option<IndexedItemPage>, ()> {
        if !self.initialized {
            return Ok(None);
        }
        if let Some(turn_id) = turn_id_filter {
            let turn = self.turns.get(turn_id);
            let anchor_index = anchor.and_then(|(anchor_turn_id, item_id, _)| {
                (anchor_turn_id == turn_id)
                    .then(|| {
                        self.item_locations
                            .get(&IndexedItemKey {
                                turn_id: turn_id.to_string(),
                                item_id: item_id.to_string(),
                            })
                            .map(|location| location.offset)
                    })
                    .flatten()
            });
            if anchor.is_some() && anchor_index.is_none() {
                return Err(());
            }

            let (start, end) = page_bounds(
                turn.map_or(0, |turn| turn.items.len()),
                anchor_index,
                anchor.map(|(_, _, include)| include),
                sort_direction,
            );
            let mut item_refs = turn.into_iter().flat_map(|turn| {
                ordered_indexes(start, end, sort_direction)
                    .filter_map(move |index| turn.items.get(index))
            });
            let items = item_refs
                .by_ref()
                .take(page_size)
                .map(|item| IndexedThreadItem {
                    turn_id: turn_id.to_string(),
                    item: item.clone(),
                })
                .collect();
            let more_items_available = item_refs.next().is_some();
            return Ok(Some(IndexedItemPage {
                items,
                more_items_available,
            }));
        }

        let anchor_index = anchor.and_then(|(turn_id, item_id, _)| {
            let key = IndexedItemKey {
                turn_id: turn_id.to_string(),
                item_id: item_id.to_string(),
            };
            self.item_locations
                .get(&key)
                .map(|location| location.position)
        });
        if anchor.is_some() && anchor_index.is_none() {
            return Err(());
        }

        let (start, end) = page_bounds(
            self.item_order.len(),
            anchor_index,
            anchor.map(|(_, _, include)| include),
            sort_direction,
        );
        let mut items = Vec::new();
        let mut more_items_available = false;
        for index in ordered_indexes(start, end, sort_direction) {
            let key = &self.item_order[index];
            let Some(offset) = self.item_locations.get(key).map(|location| location.offset) else {
                continue;
            };
            let Some(item) = self
                .turns
                .get(&key.turn_id)
                .and_then(|turn| turn.items.get(offset))
            else {
                continue;
            };
            if items.len() == page_size {
                more_items_available = true;
                break;
            }
            items.push(IndexedThreadItem {
                turn_id: key.turn_id.clone(),
                item: item.clone(),
            });
        }

        Ok(Some(IndexedItemPage {
            items,
            more_items_available,
        }))
    }

    pub(super) fn rebuild_positions(&mut self) {
        self.turn_positions.clear();
        self.item_order.clear();
        self.item_locations.clear();
        for (turn_position, turn_id) in self.order.iter().enumerate() {
            self.turn_positions.insert(turn_id.clone(), turn_position);
            let Some(turn) = self.turns.get(turn_id) else {
                continue;
            };
            for (offset, item) in turn.items.iter().enumerate() {
                let key = IndexedItemKey {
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
}

pub(crate) fn turn_summary_item_indices(items: &[ThreadItem]) -> (Option<usize>, Option<usize>) {
    let user = items
        .iter()
        .position(|item| matches!(item, ThreadItem::UserMessage { .. }));
    let agent = items
        .iter()
        .rposition(|item| matches!(item, ThreadItem::AgentMessage { interruption: None, .. }))
        .filter(|&index| user.is_none_or(|user| items[user].id() != items[index].id()));
    (user, agent)
}

pub(crate) fn clone_turn_with_items_view(turn: &Turn, items_view: TurnItemsView) -> Turn {
    let items = match items_view {
        TurnItemsView::NotLoaded => Vec::new(),
        TurnItemsView::Summary => {
            let (user, agent) = turn_summary_item_indices(&turn.items);
            user.into_iter()
                .chain(agent)
                .map(|index| turn.items[index].clone())
                .collect()
        }
        TurnItemsView::Full => turn.items.clone(),
    };
    Turn {
        id: turn.id.clone(),
        items,
        items_view,
        status: turn.status.clone(),
        error: turn.error.clone(),
        started_at: turn.started_at,
        completed_at: turn.completed_at,
        duration_ms: turn.duration_ms,
        timing: if items_view == TurnItemsView::Full {
            turn.timing.clone()
        } else {
            None
        },
        surfaced_result: turn.surfaced_result.clone(),
    }
}

fn page_bounds(
    len: usize,
    anchor_index: Option<usize>,
    include_anchor: Option<bool>,
    sort_direction: SortDirection,
) -> (usize, usize) {
    match (sort_direction, anchor_index, include_anchor) {
        (SortDirection::Asc, Some(anchor), Some(true)) => (anchor, len),
        (SortDirection::Asc, Some(anchor), _) => (anchor.saturating_add(1), len),
        (SortDirection::Asc, None, _) => (0, len),
        (SortDirection::Desc, Some(anchor), Some(true)) => (0, anchor.saturating_add(1)),
        (SortDirection::Desc, Some(anchor), _) => (0, anchor),
        (SortDirection::Desc, None, _) => (0, len),
    }
}

fn ordered_indexes(
    start: usize,
    end: usize,
    sort_direction: SortDirection,
) -> Box<dyn Iterator<Item = usize>> {
    match sort_direction {
        SortDirection::Asc => Box::new(start..end),
        SortDirection::Desc => Box::new((start..end).rev()),
    }
}

impl ThreadState {
    pub(crate) fn indexed_turns_page(
        &self,
        anchor: Option<(&str, bool)>,
        page_size: usize,
        sort_direction: SortDirection,
        items_view: TurnItemsView,
    ) -> Result<Option<IndexedTurnPage>, ()> {
        if self.turn_index_source_partial {
            return Ok(None);
        }
        self.turn_index
            .page(anchor, page_size, sort_direction, items_view)
    }

    pub(crate) fn indexed_items_page(
        &self,
        turn_id_filter: Option<&str>,
        anchor: Option<(&str, &str, bool)>,
        page_size: usize,
        sort_direction: SortDirection,
    ) -> Result<Option<IndexedItemPage>, ()> {
        if self.turn_index_source_partial {
            return Ok(None);
        }
        self.turn_index
            .items_page(turn_id_filter, anchor, page_size, sort_direction)
    }

    pub(crate) fn command_output_artifact_id(&self, turn_id: &str, item_id: &str) -> Option<&str> {
        if self.turn_index_source_partial || self.has_pending_rollback() {
            return None;
        }
        let location = self.turn_index.item_locations.get(&IndexedItemKey {
            turn_id: turn_id.to_owned(),
            item_id: item_id.to_owned(),
        })?;
        let item = self.turn_index.turns.get(turn_id)?.items.get(location.offset)?;
        let ThreadItem::CommandExecution {
            output_metadata: Some(metadata),
            ..
        } = item
        else {
            return None;
        };
        metadata.raw_output_artifact_id.as_deref()
    }
}
