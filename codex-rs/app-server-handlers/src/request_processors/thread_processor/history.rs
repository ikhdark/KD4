use super::ThreadRequestProcessor;
use super::history_store::HistoryPageKind;
use super::history_store::HistoryProjection;
use super::history_store::thread_list_history_load_error;
use super::pages::cursor_not_serialized;
use super::pages::normalize_thread_turns_status;
use super::pages::finish_indexed_turns_page;
use super::read::thread_read_view_error;
use super::thread_page_size;
use crate::request_processors::AgentStatus;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::SortDirection;
use crate::request_processors::StoreListItemsParams;
use crate::request_processors::StoreListTurnsParams;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadItemsListParams;
use crate::request_processors::ThreadItemsListResponse;
use crate::request_processors::ThreadStoreError;
use crate::request_processors::ThreadTurnsListParams;
use crate::request_processors::ThreadTurnsListResponse;
use crate::request_processors::TurnItemsView;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::thread_access::parse_thread_id_for_request;
use codex_app_server_protocol_projection::HistoryPageCursors;
use codex_app_server_protocol_projection::parse_history_cursor;

impl ThreadRequestProcessor {
    pub(super) async fn live_history_state(&self, thread_id: ThreadId) -> Option<(HistoryProjection, u64)> {
        let state = self.thread_state_manager.existing_thread_state(thread_id).await?;
        let loaded = self.thread_manager.get_thread(thread_id).await.ok()?;
        let generation = {
            let guard = state.lock().await;
            if !guard.owns_live_history(&loaded) || !guard.has_indexed_history() {
                return None;
            }
            guard.listener_generation
        };
        Some((state, generation))
    }

    async fn core_live_turn_id(&self, thread_id: ThreadId) -> Option<String> {
        let thread = self.thread_manager.get_thread(thread_id).await.ok()?;
        if matches!(thread.agent_status().await, AgentStatus::Running) {
            thread.active_turn_id().await
        } else {
            None
        }
    }

    pub(crate) async fn thread_turns_list(
        &self,
        params: ThreadTurnsListParams,
    ) -> Result<ThreadTurnsListResponse, JSONRPCErrorError> {
        let ThreadTurnsListParams {
            thread_id,
            cursor,
            limit,
            sort_direction,
            items_view,
        } = params;
        let thread_uuid = parse_thread_id_for_request(&thread_id)?;
        let page_size = thread_page_size(limit);
        let sort_direction = sort_direction.unwrap_or(SortDirection::Desc);
        let items_view = items_view.unwrap_or(TurnItemsView::Summary);
        let thread_state = self.live_history_state(thread_uuid).await;
        if thread_state.is_none() {
            match self
                .thread_store
                .list_turns(StoreListTurnsParams {
                    thread_id: thread_uuid,
                    include_archived: true,
                    cursor: cursor.clone(),
                    page_size,
                    sort_direction: sort_direction.into(),
                    items_view,
                })
                .await
            {
                Ok(mut page) => {
                    let live_turn_id = self.core_live_turn_id(thread_uuid).await;
                    normalize_thread_turns_status(&mut page.turns, live_turn_id.as_deref());
                    return Ok(ThreadTurnsListResponse {
                        data: page.turns,
                        next_cursor: page.next_cursor,
                        backwards_cursor: page.backwards_cursor,
                    });
                }
                // Store absence of a loaded thread means its rollout is not
                // materialized; the live history path below
                // classifies that instead of reporting the thread as missing.
                Err(ThreadStoreError::ThreadNotFound {
                    thread_id: missing_thread_id,
                }) if missing_thread_id == thread_uuid
                    && self.thread_manager.get_thread(thread_uuid).await.is_ok() => {}
                Err(err) => {
                    return Err(thread_read_view_error(thread_list_history_load_error(
                        thread_uuid,
                        HistoryPageKind::Turns,
                        err,
                    )));
                }
            }
        }
        // The store decodes the cursor of its own page. Decode it here only when
        // the listener or its seeded index owns the page.
        let anchor = parse_history_cursor(cursor.as_deref()).map_err(invalid_request)?;
        let (page, indexed_live_turn_id) = self
            .indexed_history_page(thread_uuid, HistoryPageKind::Turns, thread_state, |state| {
                let page = state.indexed_turns_page(
                    anchor.as_ref(),
                    page_size,
                    sort_direction,
                    items_view,
                )?;
                Ok(page.map(|page| {
                    let live_turn_id = if state.has_live_in_progress_turn() {
                        state.in_progress_turn_id().map(str::to_owned)
                    } else {
                        None
                    };
                    (page, live_turn_id)
                }))
            })
            .await?;
        let core_live_turn_id = self.core_live_turn_id(thread_uuid).await;
        let live_turn_id = indexed_live_turn_id.as_deref().or(core_live_turn_id.as_deref());
        finish_indexed_turns_page(page, live_turn_id)
    }

    pub(crate) async fn thread_items_list(
        &self,
        params: ThreadItemsListParams,
    ) -> Result<ThreadItemsListResponse, JSONRPCErrorError> {
        let ThreadItemsListParams {
            thread_id,
            turn_id,
            cursor,
            limit,
            sort_direction,
        } = params;
        let thread_id = parse_thread_id_for_request(&thread_id)?;
        let page_size = thread_page_size(limit);
        let sort_direction = sort_direction.unwrap_or(SortDirection::Asc);
        let thread_state = self.live_history_state(thread_id).await;
        let stored_page = if thread_state.is_some() {
            Ok(None)
        } else {
            self.thread_store
                .list_items(StoreListItemsParams {
                    thread_id,
                    turn_id: turn_id.clone(),
                    include_archived: true,
                    cursor: cursor.clone(),
                    page_size,
                    sort_direction: sort_direction.into(),
                })
                .await
                .map(Some)
        };
        let page = match stored_page {
            Ok(page) => page,
            Err(ThreadStoreError::ThreadNotFound { thread_id: missing })
                if missing == thread_id && self.thread_manager.get_thread(thread_id).await.is_ok() =>
            {
                None
            }
            Err(ThreadStoreError::InvalidRequest { message }) => {
                return Err(invalid_request(message));
            }
            Err(err @ ThreadStoreError::ThreadNotFound { .. })
            | Err(err @ ThreadStoreError::RolloutNotMaterialized { .. }) => {
                return Err(thread_read_view_error(thread_list_history_load_error(
                    thread_id,
                    HistoryPageKind::Items,
                    err,
                )));
            }
            Err(err) => {
                return Err(internal_error(format!(
                    "failed to list thread items: {err}"
                )));
            }
        };
        let Some(page) = page else {
            // The listener can be ahead of the store even after a turn ends.
            // Use its rollback-aware index or seed it once.
            let anchor = parse_history_cursor(cursor.as_deref()).map_err(invalid_request)?;
            let page = self
                .indexed_history_page(thread_id, HistoryPageKind::Items, thread_state, |state| {
                    state.indexed_items_page(
                        turn_id.as_deref(),
                        anchor.as_ref(),
                        page_size,
                        sort_direction,
                    )
                })
                .await?;
            let cursors = HistoryPageCursors::items(&page.items, page.more_items_available, |entry| {
                (&entry.turn_id, entry.item.id())
            })
            .map_err(|err| internal_error(cursor_not_serialized(&err)))?;
            return Ok(ThreadItemsListResponse {
                data: page.items.into_iter().map(|entry| entry.item).collect(),
                next_cursor: cursors.next_cursor,
                backwards_cursor: cursors.backwards_cursor,
            });
        };
        Ok(ThreadItemsListResponse {
            data: page.items,
            next_cursor: page.next_cursor,
            backwards_cursor: page.backwards_cursor,
        })
    }
}
