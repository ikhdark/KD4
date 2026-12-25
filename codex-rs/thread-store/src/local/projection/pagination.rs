//! Owns reading pages and items of a thread's durable history.

use std::sync::Arc;

use codex_app_server_protocol_projection::HistoryItemCursor;
use codex_app_server_protocol_projection::HistoryPageCursors;
use codex_app_server_protocol_projection::HistoryPageError;
use codex_app_server_protocol_projection::HistoryTurnCursor;
use codex_app_server_protocol_projection::UnknownTurn;
use codex_app_server_protocol_projection::parse_history_cursor;
use codex_protocol::ThreadId;
use tokio::sync::OwnedSemaphorePermit;

use super::LocalThreadProjection;
use super::LocalThreadProjectionEntry;
use super::LocalThreadStore;
use super::read_cache::TrimUnloadedOnDrop;
use super::read_cache::initialize_from_store;
use super::read_cache::release_read_projection;
use super::read_cache::validate_thread_visibility;
use crate::ItemPage;
use crate::ListItemsParams;
use crate::ListTurnsParams;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::TurnPage;

pub(in crate::local) async fn list_turns(
    store: &LocalThreadStore,
    params: ListTurnsParams,
) -> ThreadStoreResult<TurnPage> {
    require_positive_page_size(params.page_size)?;
    let anchor = parse_history_cursor(params.cursor.as_deref())
        .map_err(|message| ThreadStoreError::InvalidRequest { message })?;
    let rollout_path =
        validate_thread_visibility(store, params.thread_id, params.include_archived).await?;
    let (projection, operation, unloaded) = initialize_from_store(
        store,
        params.thread_id,
        params.include_archived,
        rollout_path,
    )
    .await?;
    let cancelled_read = TrimUnloadedOnDrop::new(store, &projection, unloaded);
    let page = projection.list_turns(params, anchor, operation).await;
    release_read_projection(store, projection, cancelled_read).await;
    page
}

pub(in crate::local) async fn list_items(
    store: &LocalThreadStore,
    params: ListItemsParams,
) -> ThreadStoreResult<ItemPage> {
    require_positive_page_size(params.page_size)?;
    let anchor = parse_history_cursor(params.cursor.as_deref())
        .map_err(|message| ThreadStoreError::InvalidRequest { message })?;
    let rollout_path =
        validate_thread_visibility(store, params.thread_id, params.include_archived).await?;
    let (projection, operation, unloaded) = initialize_from_store(
        store,
        params.thread_id,
        params.include_archived,
        rollout_path,
    )
    .await?;
    let cancelled_read = TrimUnloadedOnDrop::new(store, &projection, unloaded);
    let page = projection.list_items(params, anchor, operation).await;
    release_read_projection(store, projection, cancelled_read).await;
    page
}

pub(in crate::local) async fn command_output_artifact_id(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    turn_id: &str,
    item_id: &str,
) -> ThreadStoreResult<Option<String>> {
    let rollout_path =
        validate_thread_visibility(store, thread_id, /*include_archived*/ true).await?;
    let (projection, operation, unloaded) =
        initialize_from_store(store, thread_id, /*include_archived*/ true, rollout_path).await?;
    // Check custody under the same operation and state pins as item pagination,
    // but clone only the requested artifact ID, not a page of command items.
    let cancelled_read = TrimUnloadedOnDrop::new(store, &projection, unloaded);
    let artifact_id = projection
        .state
        .lock()
        .await
        .command_output_artifact_id(thread_id, turn_id, item_id);
    drop(operation);
    release_read_projection(store, projection, cancelled_read).await;
    artifact_id
}

impl LocalThreadProjectionEntry {
    async fn list_turns(
        &self,
        params: ListTurnsParams,
        anchor: Option<HistoryTurnCursor>,
        operation: OwnedSemaphorePermit,
    ) -> ThreadStoreResult<TurnPage> {
        let state = Arc::clone(&self.state).lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _operation = operation;
            state.list_turns(&params, anchor.as_ref())
        })
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("local thread projection turn listing failed: {error}"),
            })?
    }

    async fn list_items(
        &self,
        params: ListItemsParams,
        anchor: Option<HistoryItemCursor>,
        operation: OwnedSemaphorePermit,
    ) -> ThreadStoreResult<ItemPage> {
        let state = Arc::clone(&self.state).lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _operation = operation;
            state.list_items(&params, anchor.as_ref())
        })
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("local thread projection item listing failed: {error}"),
            })?
    }
}

impl LocalThreadProjection {
    fn list_turns(
        &self,
        params: &ListTurnsParams,
        anchor: Option<&HistoryTurnCursor>,
    ) -> ThreadStoreResult<TurnPage> {
        self.require_complete_view()?;
        let page = self
            .index
            .turns_page(anchor, params.page_size, params.sort_direction, params.items_view)
            .map_err(|error| ThreadStoreError::InvalidRequest {
                message: error.to_string(),
            })?;
        let cursors = HistoryPageCursors::turns(&page.turns, page.more_turns_available, |turn| &turn.id)
            .map_err(|err| ThreadStoreError::Internal {
                message: format!("failed to serialize turn cursor: {err}"),
            })?;

        Ok(TurnPage {
            turns: page.turns,
            next_cursor: cursors.next_cursor,
            backwards_cursor: cursors.backwards_cursor,
        })
    }

    fn list_items(
        &self,
        params: &ListItemsParams,
        anchor: Option<&HistoryItemCursor>,
    ) -> ThreadStoreResult<ItemPage> {
        self.require_complete_view()?;
        let turn_id = params.turn_id.as_deref();
        let page = self
            .index
            .items_page(
                turn_id,
                UnknownTurn::Reject,
                anchor,
                params.page_size,
                params.sort_direction,
            )
            .map_err(|error| match (error, turn_id) {
                (HistoryPageError::UnknownTurn, Some(turn_id)) => {
                    unknown_turn_error(params.thread_id, turn_id)
                }
                (error, _) => ThreadStoreError::InvalidRequest {
                    message: error.to_string(),
                },
            })?;
        let cursors = HistoryPageCursors::items(&page.items, page.more_items_available, |entry| {
            (&entry.turn_id, entry.item.id())
        })
        .map_err(|err| ThreadStoreError::Internal {
            message: format!("failed to serialize item cursor: {err}"),
        })?;

        Ok(ItemPage {
            items: page.items.into_iter().map(|entry| entry.item).collect(),
            next_cursor: cursors.next_cursor,
            backwards_cursor: cursors.backwards_cursor,
        })
    }

    fn require_complete_view(&self) -> ThreadStoreResult<()> {
        if self.source_partial {
            return Err(ThreadStoreError::Conflict {
                message: "rollout history has known reconstruction gaps; history view is incomplete"
                    .into(),
            });
        }
        self.builder.ensure_unambiguous_turn_ids().map_err(|error| ThreadStoreError::Conflict {
            message: error.to_string(),
        })
    }

    fn command_output_artifact_id(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
        item_id: &str,
    ) -> ThreadStoreResult<Option<String>> {
        self.require_complete_view()?;
        if !self.index.contains_turn(turn_id) {
            return Err(unknown_turn_error(thread_id, turn_id));
        }
        Ok(self
            .index
            .item(turn_id, item_id)
            .and_then(|item| item.command_output_artifact_id())
            .map(str::to_owned))
    }
}

fn unknown_turn_error(thread_id: ThreadId, turn_id: &str) -> ThreadStoreError {
    ThreadStoreError::InvalidRequest {
        message: format!("turn {turn_id} is not present in thread {thread_id}"),
    }
}

pub(in crate::local) fn require_positive_page_size(page_size: usize) -> ThreadStoreResult<()> {
    if page_size == 0 {
        return Err(ThreadStoreError::InvalidRequest {
            message: "page size must be greater than zero".to_string(),
        });
    }
    Ok(())
}
