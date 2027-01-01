//! Owns cutting a page of turns or items from the index.

use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnItemsView;
use codex_protocol::protocol::SortDirection;

use super::ItemKey;
use super::TurnItemIndex;
use crate::HistoryItemCursor;
use crate::HistoryTurnCursor;
use crate::PackedTiming;
use crate::clone_turn_with_items_view;
use crate::history_page_indexes;

#[derive(Debug)]
pub struct IndexedTurnPage {
    pub turns: Vec<Turn>,
    pub more_turns_available: bool,
}

#[derive(Debug)]
pub struct IndexedItemPage {
    pub items: Vec<IndexedThreadItem>,
    pub more_items_available: bool,
}

#[derive(Debug)]
pub struct IndexedThreadItem {
    pub turn_id: String,
    pub item: ThreadItem,
}

/// The answer to a request for the items of a turn that the index does not have.
#[derive(Clone, Copy, Debug)]
pub enum UnknownTurn {
    Reject,
    EmptyPage,
}

#[derive(Clone, Copy, Debug)]
pub enum HistoryPageError {
    StaleTurnCursor,
    StaleItemCursor,
    /// Only with [`UnknownTurn::Reject`].
    UnknownTurn,
}

impl std::fmt::Display for HistoryPageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::StaleTurnCursor => "invalid cursor: anchor turn is no longer present",
            Self::StaleItemCursor => "invalid cursor: anchor item is no longer present",
            Self::UnknownTurn => "turn is not present in this thread",
        })
    }
}

impl TurnItemIndex {
    pub fn turns_page(
        &self,
        anchor: Option<&HistoryTurnCursor>,
        page_size: usize,
        sort_direction: SortDirection,
        items_view: TurnItemsView,
    ) -> Result<IndexedTurnPage, HistoryPageError> {
        let position = anchor.and_then(|anchor| self.turn_position(&anchor.turn_id));
        if anchor.is_some() && position.is_none() {
            // Only a rollback removes turns, and always the newest ones. So what is left is older
            // than the anchor: all of it follows in descending order, and nothing in ascending.
            return match sort_direction {
                SortDirection::Desc => self.turns_page(None, page_size, sort_direction, items_view),
                SortDirection::Asc => Ok(IndexedTurnPage { turns: Vec::new(), more_turns_available: false }),
            };
        }
        let indexes = history_page_indexes(
            self.order.len(),
            position,
            anchor.map(|anchor| anchor.include_anchor),
            sort_direction == SortDirection::Desc,
        )
        .ok_or(HistoryPageError::StaleTurnCursor)?;
        let mut turns = indexes.filter_map(|index| self.turns.get(&self.order[index]));
        Ok(IndexedTurnPage {
            turns: turns
                .by_ref()
                .take(page_size)
                .map(|turn| {
                    let mut turn = clone_turn_with_items_view(turn, items_view);
                    if items_view == TurnItemsView::Full {
                        turn.timing = self.timings.get(&turn.id).and_then(PackedTiming::timing);
                    }
                    turn
                })
                .collect(),
            more_turns_available: turns.next().is_some(),
        })
    }

    pub fn items_page(
        &self,
        turn_id: Option<&str>,
        unknown_turn: UnknownTurn,
        anchor: Option<&HistoryItemCursor>,
        page_size: usize,
        sort_direction: SortDirection,
    ) -> Result<IndexedItemPage, HistoryPageError> {
        let turn = turn_id.and_then(|turn_id| self.turns.get(turn_id));
        if turn_id.is_some() && turn.is_none() && matches!(unknown_turn, UnknownTurn::Reject) {
            return Err(HistoryPageError::UnknownTurn);
        }
        let anchor_location = anchor
            .filter(|anchor| turn_id.is_none_or(|turn_id| turn_id == anchor.turn_id))
            .and_then(|anchor| {
                self.item_locations.get(&ItemKey {
                    turn_id: anchor.turn_id.clone(),
                    item_id: anchor.item_id.clone(),
                })
            });
        if let Some(anchor) = anchor
            && turn_id.is_none() && !self.turns.contains_key(&anchor.turn_id)
        {
            // As for turns: the whole turn went with a rollback.
            return match sort_direction {
                SortDirection::Desc => self.items_page(None, unknown_turn, None, page_size, sort_direction),
                SortDirection::Asc => Ok(IndexedItemPage { items: Vec::new(), more_items_available: false }),
            };
        }
        // A page of one turn counts within the turn, any other within the thread.
        let (len, anchor_index) = if turn_id.is_some() {
            (
                turn.map_or(0, |turn| turn.items.len()),
                anchor_location.map(|location| location.offset),
            )
        } else {
            (
                self.item_order.len(),
                anchor_location.map(|location| location.position),
            )
        };
        let indexes = history_page_indexes(
            len,
            anchor_index,
            anchor.map(|anchor| anchor.include_anchor),
            sort_direction == SortDirection::Desc,
        )
        .ok_or(HistoryPageError::StaleItemCursor)?;
        let mut items = indexes.filter_map(|index| match turn {
            Some(turn) => Some((turn.id.as_str(), turn.items.get(index)?)),
            None => {
                let key = self.item_order.get(index)?;
                let offset = self.item_locations.get(key)?.offset;
                let item = self.turns.get(&key.turn_id)?.items.get(offset)?;
                Some((key.turn_id.as_str(), item))
            }
        });
        Ok(IndexedItemPage {
            items: items
                .by_ref()
                .take(page_size)
                .map(|(turn_id, item)| IndexedThreadItem {
                    turn_id: turn_id.to_string(),
                    item: item.clone(),
                })
                .collect(),
            more_items_available: items.next().is_some(),
        })
    }
}
