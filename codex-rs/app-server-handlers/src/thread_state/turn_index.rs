//! Owns a live thread's turn index with the usage and rollback facts of its turns.

use super::ThreadState;
use codex_app_server_protocol_projection::HistoryItemCursor;
use codex_app_server_protocol_projection::HistoryPageError;
use codex_app_server_protocol_projection::HistoryTurnCursor;
use codex_app_server_protocol_projection::ImplicitRollbackBoundaries;
use codex_app_server_protocol_projection::IndexedItemPage;
use codex_app_server_protocol_projection::IndexedTurnPage;
use codex_app_server_protocol_projection::ThreadHistoryChangeSet;
use codex_app_server_protocol_projection::TurnItemIndex;
use codex_app_server_protocol_projection::UnknownTurn;
use codex_app_server_protocol_types::SortDirection;
use codex_app_server_protocol_types::TurnItemsView;
use std::collections::HashMap;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct ThreadTurnIndex {
    pub(super) initialized: bool,
    pub(super) rollback_eligible_turn_ids: HashSet<String>,
    pub(super) implicit_boundaries: ImplicitRollbackBoundaries,
    pub(super) history: TurnItemIndex,
    pub(super) usage: HashMap<String, codex_protocol::protocol::TokenUsageInfo>,
}

impl ThreadTurnIndex {
    pub(super) fn overlay_boundaries(
        &mut self,
        live: ImplicitRollbackBoundaries,
        live_order: &[String],
        persisted_len: usize,
    ) {
        self.implicit_boundaries.overlay(
            live, live_order, &self.history, persisted_len, &mut self.rollback_eligible_turn_ids,
        );
    }

    pub(super) fn apply_changes(&mut self, changes: ThreadHistoryChangeSet) {
        for turn_id in &changes.removed_turn_ids {
            self.usage.remove(turn_id);
            self.implicit_boundaries.remove_owner(turn_id);
            self.rollback_eligible_turn_ids.remove(turn_id);
        }
        self.history.apply_changes(changes);
    }
}

impl ThreadState {
    fn readable_turn_index(&self) -> Option<&TurnItemIndex> {
        (self.turn_index.initialized && !self.turn_index_source_partial)
            .then_some(&self.turn_index.history)
    }

    pub(crate) fn indexed_turns_page(
        &self,
        anchor: Option<&HistoryTurnCursor>,
        page_size: usize,
        sort_direction: SortDirection,
        items_view: TurnItemsView,
    ) -> Result<Option<IndexedTurnPage>, HistoryPageError> {
        self.readable_turn_index()
            .map(|index| index.turns_page(anchor, page_size, sort_direction.into(), items_view))
            .transpose()
    }

    pub(crate) fn indexed_items_page(
        &self,
        turn_id_filter: Option<&str>,
        anchor: Option<&HistoryItemCursor>,
        page_size: usize,
        sort_direction: SortDirection,
    ) -> Result<Option<IndexedItemPage>, HistoryPageError> {
        self.readable_turn_index()
            .map(|index| {
                index.items_page(
                    turn_id_filter,
                    // The listener may not have seen the turn yet.
                    UnknownTurn::EmptyPage,
                    anchor,
                    page_size,
                    sort_direction.into(),
                )
            })
            .transpose()
    }

    pub(crate) fn command_output_artifact_id(&self, turn_id: &str, item_id: &str) -> Option<&str> {
        if self.turn_index_source_partial || self.has_pending_rollback() {
            return None;
        }
        self.turn_index.history.item(turn_id, item_id)?.command_output_artifact_id()
    }
}
