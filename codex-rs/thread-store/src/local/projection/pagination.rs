use std::sync::Arc;

use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnItemsView;
use codex_app_server_protocol::TurnStatus;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SortDirection;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::OwnedSemaphorePermit;

use super::LocalThreadProjection;
use super::LocalThreadProjectionEntry;
use super::LocalThreadStore;
use super::ProjectedItem;
use super::ProjectedItemKey;
use super::ProjectedTurn;
use super::projection_invariant_error;
use super::read_cache::TrimUnloadedOnDrop;
use super::read_cache::initialize_from_store;
use super::read_cache::release_read_projection;
use super::read_cache::validate_thread_visibility;
use crate::ItemPage;
use crate::ListItemsParams;
use crate::ListTurnsParams;
use crate::StoredThreadItem;
use crate::StoredTurn;
use crate::StoredTurnError;
use crate::StoredTurnItemsView;
use crate::StoredTurnStatus;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::TurnPage;

pub(in crate::local) async fn list_turns(
    store: &LocalThreadStore,
    params: ListTurnsParams,
) -> ThreadStoreResult<TurnPage> {
    require_positive_page_size(params.page_size)?;
    let anchor = params
        .cursor
        .as_deref()
        .map(parse_turn_cursor)
        .transpose()?;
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
    let anchor = params
        .cursor
        .as_deref()
        .map(parse_item_cursor)
        .transpose()?;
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
        anchor: Option<TurnCursor>,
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
        anchor: Option<ItemCursor>,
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
        anchor: Option<&TurnCursor>,
    ) -> ThreadStoreResult<TurnPage> {
        if self.source_partial {
            return Err(ThreadStoreError::Conflict {
                message: "rollout history has known reconstruction gaps; turn view is incomplete"
                    .into(),
            });
        }
        let anchor_index =
            anchor.and_then(|anchor| self.turn_positions.get(&anchor.turn_id).copied());
        if anchor.is_some() && anchor_index.is_none() {
            return Err(ThreadStoreError::InvalidRequest {
                message: "invalid cursor: anchor turn is no longer present".to_string(),
            });
        }

        let (start, end) = page_bounds(
            self.turn_order.len(),
            anchor_index,
            anchor.map(|anchor| anchor.include_anchor),
            params.sort_direction,
        );
        let has_more = end - start > params.page_size;
        let turns = ordered_page_indexes(start, end, params.sort_direction)
            .take(params.page_size)
            .map(|index| self.materialize_turn(&self.turn_order[index], params.items_view))
            .collect::<ThreadStoreResult<Vec<_>>>()?;
        let backwards_cursor = turns
            .first()
            .map(|turn| serialize_turn_cursor(turn.turn_id.as_str(), true))
            .transpose()?;
        let next_cursor = if has_more {
            turns
                .last()
                .map(|turn| serialize_turn_cursor(turn.turn_id.as_str(), false))
                .transpose()?
        } else {
            None
        };

        Ok(TurnPage {
            turns,
            next_cursor,
            backwards_cursor,
        })
    }

    fn list_items(
        &self,
        params: &ListItemsParams,
        anchor: Option<&ItemCursor>,
    ) -> ThreadStoreResult<ItemPage> {
        self.require_complete_item_view()?;
        let mut page_items = Vec::new();
        let has_more;
        if let Some(turn_id) = params.turn_id.as_deref() {
            let turn = self.item_turn(params.thread_id, turn_id)?;
            let anchor_index = anchor.and_then(|anchor| {
                (anchor.turn_id == turn_id)
                    .then(|| turn.item_indexes.get(&anchor.item_id).copied())
                    .flatten()
            });
            if anchor.is_some() && anchor_index.is_none() {
                return Err(ThreadStoreError::InvalidRequest {
                    message: "invalid cursor: anchor item is no longer present".to_string(),
                });
            }

            let (start, end) = page_bounds(
                turn.items.len(),
                anchor_index,
                anchor.map(|anchor| anchor.include_anchor),
                params.sort_direction,
            );
            has_more = end - start > params.page_size;
            page_items.reserve(params.page_size.min(end - start));
            for index in
                ordered_page_indexes(start, end, params.sort_direction).take(params.page_size)
            {
                page_items.push(self.materialize_item(turn_id, &turn.items[index])?);
            }
        } else {
            let anchor_index = anchor.and_then(|anchor| {
                self.item_positions
                    .get(&ProjectedItemKey {
                        turn_id: anchor.turn_id.clone(),
                        item_id: anchor.item_id.clone(),
                    })
                    .copied()
            });
            if anchor.is_some() && anchor_index.is_none() {
                return Err(ThreadStoreError::InvalidRequest {
                    message: "invalid cursor: anchor item is no longer present".to_string(),
                });
            }

            let (start, end) = page_bounds(
                self.item_order.len(),
                anchor_index,
                anchor.map(|anchor| anchor.include_anchor),
                params.sort_direction,
            );
            has_more = end - start > params.page_size;
            page_items.reserve(params.page_size.min(end - start));
            for index in
                ordered_page_indexes(start, end, params.sort_direction).take(params.page_size)
            {
                let key = &self.item_order[index];
                let item = self
                    .turns
                    .get(&key.turn_id)
                    .and_then(|turn| {
                        turn.item_indexes
                            .get(&key.item_id)
                            .and_then(|index| turn.items.get(*index))
                    })
                    .ok_or_else(|| {
                        projection_invariant_error("item order contains an unknown projected item")
                    })?;
                page_items.push(self.materialize_item(key.turn_id.as_str(), item)?);
            }
        }
        let backwards_cursor = page_items
            .first()
            .map(|item| serialize_item_cursor(item, true))
            .transpose()?;
        let next_cursor = if has_more {
            page_items
                .last()
                .map(|item| serialize_item_cursor(item, false))
                .transpose()?
        } else {
            None
        };

        Ok(ItemPage {
            items: page_items,
            next_cursor,
            backwards_cursor,
        })
    }

    fn require_complete_item_view(&self) -> ThreadStoreResult<()> {
        if self.source_partial {
            return Err(ThreadStoreError::Conflict {
                message: "rollout history has known reconstruction gaps; item view is incomplete"
                    .into(),
            });
        }
        Ok(())
    }

    fn item_turn(&self, thread_id: ThreadId, turn_id: &str) -> ThreadStoreResult<&ProjectedTurn> {
        self.turns
            .get(turn_id)
            .ok_or_else(|| ThreadStoreError::InvalidRequest {
                message: format!("turn {turn_id} is not present in thread {thread_id}"),
            })
    }

    fn command_output_artifact_id(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
        item_id: &str,
    ) -> ThreadStoreResult<Option<String>> {
        self.require_complete_item_view()?;
        let turn = self.item_turn(thread_id, turn_id)?;
        let Some(index) = turn.item_indexes.get(item_id) else {
            return Ok(None);
        };
        let item = turn.items.get(*index).ok_or_else(|| {
            projection_invariant_error("projected item index is out of bounds")
        })?;
        Ok(match &item.item {
            ThreadItem::CommandExecution {
                output_metadata: Some(metadata),
                ..
            } => metadata.raw_output_artifact_id.clone(),
            _ => None,
        })
    }

    fn materialize_item(
        &self,
        turn_id: &str,
        item: &ProjectedItem,
    ) -> ThreadStoreResult<StoredThreadItem> {
        Ok(StoredThreadItem {
            turn_id: Some(turn_id.to_string()),
            item_key: item.item.id().to_string(),
            item_ordinal: item.ordinal,
            item_created_at_ms: i64::try_from(item.ordinal).unwrap_or(i64::MAX),
            materialized_thread_item_json: Vec::new(),
            materialized_thread_item: Some(item.item.clone()),
        })
    }

    fn materialize_turn(
        &self,
        turn_id: &str,
        items_view: StoredTurnItemsView,
    ) -> ThreadStoreResult<StoredTurn> {
        let projected = self.turns.get(turn_id).ok_or_else(|| {
            projection_invariant_error("turn order contains an unknown projected turn")
        })?;
        let metadata = projected.metadata.as_ref();
        let (items, api_items_view) = match items_view {
            StoredTurnItemsView::NotLoaded => (Vec::new(), TurnItemsView::NotLoaded),
            StoredTurnItemsView::Summary => {
                (summary_items(&projected.items), TurnItemsView::Summary)
            }
            StoredTurnItemsView::Full => (
                projected
                    .items
                    .iter()
                    .map(|item| item.item.clone())
                    .collect(),
                TurnItemsView::Full,
            ),
        };
        let status = metadata
            .map(|metadata| metadata.status.clone())
            .unwrap_or(TurnStatus::InProgress);
        let turn = Turn {
            id: turn_id.to_string(),
            items,
            items_view: api_items_view,
            status: status.clone(),
            error: metadata.and_then(|metadata| metadata.error.clone()),
            started_at: metadata.and_then(|metadata| metadata.started_at),
            completed_at: metadata.and_then(|metadata| metadata.completed_at),
            duration_ms: metadata.and_then(|metadata| metadata.duration_ms),
            timing: if matches!(items_view, StoredTurnItemsView::Full) {
                metadata.and_then(|metadata| metadata.timing.clone())
            } else {
                None
            },
            surfaced_result: metadata.and_then(|metadata| metadata.surfaced_result.clone()),
        };

        Ok(StoredTurn {
            turn_id: turn_id.to_string(),
            items: Vec::new(),
            metadata_json: None,
            turn_created_at_ms: None,
            items_view,
            status: stored_turn_status(&status),
            error: turn.error.as_ref().map(|error| StoredTurnError {
                message: error.message.clone(),
                additional_details: error.additional_details.clone(),
            }),
            started_at: turn.started_at,
            completed_at: turn.completed_at,
            duration_ms: turn.duration_ms,
            materialized_turn: Some(turn),
        })
    }
}

fn require_positive_page_size(page_size: usize) -> ThreadStoreResult<()> {
    if page_size == 0 {
        return Err(ThreadStoreError::InvalidRequest {
            message: "page size must be greater than zero".to_string(),
        });
    }
    Ok(())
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

fn ordered_page_indexes(
    start: usize,
    end: usize,
    sort_direction: SortDirection,
) -> Box<dyn Iterator<Item = usize>> {
    match sort_direction {
        SortDirection::Asc => Box::new(start..end),
        SortDirection::Desc => Box::new((start..end).rev()),
    }
}

fn summary_items(items: &[ProjectedItem]) -> Vec<ThreadItem> {
    let first_user_message = items
        .iter()
        .map(|item| &item.item)
        .find(|item| matches!(item, ThreadItem::UserMessage { .. }))
        .cloned();
    let final_agent_message = items
        .iter()
        .rev()
        .map(|item| &item.item)
        .find(|item| matches!(item, ThreadItem::AgentMessage { interruption: None, .. }))
        .cloned();
    match (first_user_message, final_agent_message) {
        (Some(user_message), Some(agent_message)) if user_message.id() != agent_message.id() => {
            vec![user_message, agent_message]
        }
        (Some(user_message), _) => vec![user_message],
        (None, Some(agent_message)) => vec![agent_message],
        (None, None) => Vec::new(),
    }
}

fn stored_turn_status(status: &TurnStatus) -> StoredTurnStatus {
    match status {
        TurnStatus::Completed => StoredTurnStatus::Completed,
        TurnStatus::Interrupted => StoredTurnStatus::Interrupted,
        TurnStatus::Failed => StoredTurnStatus::Failed,
        TurnStatus::InProgress => StoredTurnStatus::InProgress,
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnCursor {
    turn_id: String,
    include_anchor: bool,
}

fn parse_turn_cursor(cursor: &str) -> ThreadStoreResult<TurnCursor> {
    serde_json::from_str(cursor).map_err(|_| ThreadStoreError::InvalidRequest {
        message: format!("invalid cursor: {cursor}"),
    })
}

fn serialize_turn_cursor(turn_id: &str, include_anchor: bool) -> ThreadStoreResult<String> {
    serde_json::to_string(&TurnCursor {
        turn_id: turn_id.to_string(),
        include_anchor,
    })
    .map_err(|err| ThreadStoreError::Internal {
        message: format!("failed to serialize turn cursor: {err}"),
    })
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemCursor {
    turn_id: String,
    item_id: String,
    include_anchor: bool,
}

fn parse_item_cursor(cursor: &str) -> ThreadStoreResult<ItemCursor> {
    serde_json::from_str(cursor).map_err(|_| ThreadStoreError::InvalidRequest {
        message: format!("invalid cursor: {cursor}"),
    })
}

fn serialize_item_cursor(
    item: &StoredThreadItem,
    include_anchor: bool,
) -> ThreadStoreResult<String> {
    serde_json::to_string(&ItemCursor {
        turn_id: item.turn_id.clone().unwrap_or_default(),
        item_id: item.item_key.clone(),
        include_anchor,
    })
    .map_err(|err| ThreadStoreError::Internal {
        message: format!("failed to serialize item cursor: {err}"),
    })
}
