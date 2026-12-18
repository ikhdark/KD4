use super::ThreadRequestProcessor;
use super::history_store::HistoryProjection;
use super::history_store::thread_list_history_load_error;
use super::pages::apply_thread_turns_items_view;
use super::pages::normalize_thread_turns_status;
use super::pages::parse_thread_turns_cursor;
use super::pages::serialize_thread_turns_cursor;
use super::read::thread_read_view_error;
use super::thread_page_size;
use crate::request_processors::AgentStatus;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::SortDirection;
use crate::request_processors::StoreListItemsParams;
use crate::request_processors::StoreListTurnsParams;
use crate::request_processors::StoreSortDirection;
use crate::request_processors::StoreStoredTurnItemsView;
use crate::request_processors::StoreStoredTurnStatus;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadItem;
use crate::request_processors::ThreadItemsListParams;
use crate::request_processors::ThreadItemsListResponse;
use crate::request_processors::ThreadResumeInitialTurnsPageParams;
use crate::request_processors::ThreadState;
use crate::request_processors::ThreadStore;
use crate::request_processors::ThreadStoreError;
use crate::request_processors::ThreadTurnsListParams;
use crate::request_processors::ThreadTurnsListResponse;
use crate::request_processors::Turn;
use crate::request_processors::TurnError;
use crate::request_processors::TurnItemsView;
use crate::request_processors::TurnStatus;
use crate::request_processors::build_legacy_api_turns_from_rollout_items;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;

impl ThreadRequestProcessor {
    async fn live_history_state(&self, thread_id: ThreadId) -> Option<(HistoryProjection, u64)> {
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

    fn check_page_listener(state: &ThreadState, generation: Option<u64>) -> Result<(), JSONRPCErrorError> {
        if let Some(generation) = generation
            && (state.listener_generation != generation || !state.listener_active() || state.has_pending_rollback())
        {
            return Err(invalid_request("thread history changed during pagination; retry the request"));
        }
        Ok(())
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
        let thread_uuid = ThreadId::from_string(&thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;
        let page_size = thread_page_size(limit);
        let sort_direction = sort_direction.unwrap_or(SortDirection::Desc);
        let items_view = items_view.unwrap_or(TurnItemsView::Summary);
        let anchor = cursor
            .as_deref()
            .map(parse_thread_turns_cursor)
            .transpose()?;
        let thread_state = self.live_history_state(thread_uuid).await;
        if thread_state.is_none() {
            match self
                .thread_store
                .list_turns(StoreListTurnsParams {
                    thread_id: thread_uuid,
                    include_archived: true,
                    cursor: cursor.clone(),
                    page_size,
                    sort_direction: match sort_direction {
                        SortDirection::Asc => StoreSortDirection::Asc,
                        SortDirection::Desc => StoreSortDirection::Desc,
                    },
                    items_view: match items_view {
                        TurnItemsView::NotLoaded => StoreStoredTurnItemsView::NotLoaded,
                        TurnItemsView::Summary => StoreStoredTurnItemsView::Summary,
                        TurnItemsView::Full => StoreStoredTurnItemsView::Full,
                    },
                })
                .await
            {
                Ok(page) => {
                    let mut turns = page
                        .turns
                        .into_iter()
                        .map(|stored| {
                            if let Some(turn) = stored.materialized_turn {
                                return Ok(turn);
                            }
                            if let Some(metadata) = stored.metadata_json.as_deref() {
                                return serde_json::from_slice::<Turn>(metadata).map_err(|err| {
                                    internal_error(format!(
                                        "failed to deserialize stored turn {}: {err}",
                                        stored.turn_id
                                    ))
                                });
                            }

                            codex_rollout::ensure_rollout_source_integrity(&stored.items)
                                .map_err(|error| internal_error(error.to_string()))?;
                            let mut reconstructed =
                                build_legacy_api_turns_from_rollout_items(&stored.items);
                            if let Some(turn) = reconstructed
                                .drain(..)
                                .find(|turn| turn.id == stored.turn_id)
                            {
                                return Ok(turn);
                            }
                            Ok(Turn {
                                id: stored.turn_id,
                                items: Vec::new(),
                                items_view: match stored.items_view {
                                    StoreStoredTurnItemsView::NotLoaded => TurnItemsView::NotLoaded,
                                    StoreStoredTurnItemsView::Summary => TurnItemsView::Summary,
                                    StoreStoredTurnItemsView::Full => TurnItemsView::Full,
                                },
                                status: match stored.status {
                                    StoreStoredTurnStatus::Completed => TurnStatus::Completed,
                                    StoreStoredTurnStatus::Interrupted => TurnStatus::Interrupted,
                                    StoreStoredTurnStatus::Failed => TurnStatus::Failed,
                                    StoreStoredTurnStatus::InProgress => TurnStatus::InProgress,
                                },
                                error: stored.error.map(|error| TurnError {
                                    message: error.message,
                                    codex_error_info: None,
                                    additional_details: error.additional_details,
                                }),
                                started_at: stored.started_at,
                                completed_at: stored.completed_at,
                                duration_ms: stored.duration_ms,
                                timing: None,
                                surfaced_result: None,
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    let loaded_thread = self.thread_manager.get_thread(thread_uuid).await.ok();
                    let live_turn_id = match loaded_thread.as_ref() {
                        Some(thread) if matches!(thread.agent_status().await, AgentStatus::Running) => thread.active_turn_id().await,
                        _ => None,
                    };
                    normalize_thread_turns_status(
                        &mut turns,
                        live_turn_id.as_deref(),
                    );
                    apply_thread_turns_items_view(&mut turns, items_view);
                    return Ok(ThreadTurnsListResponse {
                        data: turns,
                        next_cursor: page.next_cursor,
                        backwards_cursor: page.backwards_cursor,
                    });
                }
                Err(ThreadStoreError::Unsupported { .. }) => {}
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
                        "thread/turns/list",
                        err,
                    )));
                }
            }
        }
        let (thread_state, listener_generation) = self
            .fallback_history_state(thread_uuid, "thread/turns/list", thread_state)
            .await?;
        let (indexed_page, indexed_live_in_progress, history_generation) = {
            let state = thread_state.lock().await;
            Self::check_page_listener(&state, listener_generation)?;
            (
                state.indexed_turns_page(
                    anchor
                        .as_ref()
                        .map(|anchor| (anchor.turn_id.as_str(), anchor.include_anchor)),
                    page_size,
                    sort_direction,
                    items_view,
                ),
                state.has_live_in_progress_turn().then(|| state.in_progress_turn_id().map(str::to_owned)).flatten(),
                state.turn_index_history_generation(),
            )
        };
        let (mut page, indexed_live_in_progress) = match indexed_page {
            Ok(Some(page)) => (page, indexed_live_in_progress),
            Ok(None) => {
                let items = self
                    .load_thread_list_history(thread_uuid, "thread/turns/list")
                    .await
                    .map_err(thread_read_view_error)?;
                let prepared = tokio::task::spawn_blocking(move || {
                    crate::thread_state::ThreadState::prepare_turn_index(&items)
                })
                .await
                .map_err(|error| internal_error(format!("thread history projection failed: {error}")))?;
                let mut state = thread_state.lock().await;
                Self::check_page_listener(&state, listener_generation)?;
                state
                    .try_seed_prepared_turn_index(prepared, history_generation)
                    .map_err(|()| {
                        invalid_request(
                            "thread history changed during pagination; retry the request",
                        )
                    })?;
                let page = state
                    .indexed_turns_page(
                        anchor
                            .as_ref()
                            .map(|anchor| (anchor.turn_id.as_str(), anchor.include_anchor)),
                        page_size,
                        sort_direction,
                        items_view,
                    )
                    .map_err(|()| {
                        invalid_request("invalid cursor: anchor turn is no longer present")
                    })?
                    .ok_or_else(|| internal_error("seeded turn index was not initialized"))?;
                (page, state.has_live_in_progress_turn().then(|| state.in_progress_turn_id().map(str::to_owned)).flatten())
            }
            Err(()) => {
                return Err(invalid_request(
                    "invalid cursor: anchor turn is no longer present",
                ));
            }
        };

        let loaded_thread = self.thread_manager.get_thread(thread_uuid).await.ok();
        let core_live_turn_id = match loaded_thread.as_ref() {
            Some(thread) if matches!(thread.agent_status().await, AgentStatus::Running) => thread.active_turn_id().await,
            _ => None,
        };
        let live_turn_id = indexed_live_in_progress.as_deref().or(core_live_turn_id.as_deref());
        normalize_thread_turns_status(&mut page.turns, live_turn_id);
        let backwards_cursor = page
            .turns
            .first()
            .map(|turn| serialize_thread_turns_cursor(&turn.id, /*include_anchor*/ true))
            .transpose()?;
        let next_cursor = if page.more_turns_available {
            page.turns
                .last()
                .map(|turn| serialize_thread_turns_cursor(&turn.id, /*include_anchor*/ false))
                .transpose()?
        } else {
            None
        };
        Ok(ThreadTurnsListResponse {
            data: page.turns,
            next_cursor,
            backwards_cursor,
        })
    }

    pub(super) async fn initial_turns_page_for_thread(
        &self,
        thread_id: ThreadId,
        params: &ThreadResumeInitialTurnsPageParams,
    ) -> Result<codex_app_server_protocol_types::TurnsPage, JSONRPCErrorError> {
        self.thread_turns_list(ThreadTurnsListParams {
            thread_id: thread_id.to_string(),
            cursor: None,
            limit: params.limit,
            sort_direction: params.sort_direction,
            items_view: params.items_view,
        })
        .await
        .map(Into::into)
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
        let thread_id = ThreadId::from_string(&thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;
        let page_size = thread_page_size(limit);
        let sort_direction = sort_direction.unwrap_or(SortDirection::Asc);
        let thread_state = self.live_history_state(thread_id).await;
        let stored_page = if thread_state.is_some() {
            Err(ThreadStoreError::Unsupported {
                operation: "list_items_with_live_history",
            })
        } else {
            self.thread_store
                .list_items(StoreListItemsParams {
                    thread_id,
                    turn_id: turn_id.clone(),
                    include_archived: true,
                    cursor: cursor.clone(),
                    page_size,
                    sort_direction: match sort_direction {
                        SortDirection::Asc => StoreSortDirection::Asc,
                        SortDirection::Desc => StoreSortDirection::Desc,
                    },
                })
                .await
        };
        let stored_page = match stored_page {
            Err(ThreadStoreError::ThreadNotFound { thread_id: missing })
                if missing == thread_id && self.thread_manager.get_thread(thread_id).await.is_ok() =>
            {
                Err(ThreadStoreError::Unsupported { operation: "list_items_unmaterialized" })
            }
            other => other,
        };
        let page = match stored_page {
            Ok(page) => page,
            Err(ThreadStoreError::Unsupported { .. }) => {
                // The listener can be ahead of the store even after a turn
                // ends. Use its rollback-aware index or seed it once.
                let anchor = cursor
                    .as_deref()
                    .map(parse_reconstructed_thread_items_cursor)
                    .transpose()?;
                let (thread_state, listener_generation) = self
                    .fallback_history_state(thread_id, "thread/items/list", thread_state)
                    .await?;
                let (indexed_page, history_generation) = {
                    let state = thread_state.lock().await;
                    Self::check_page_listener(&state, listener_generation)?;
                    (
                        state.indexed_items_page(
                            turn_id.as_deref(),
                            anchor.as_ref().map(|anchor| {
                                (
                                    anchor.turn_id.as_str(),
                                    anchor.item_id.as_str(),
                                    anchor.include_anchor,
                                )
                            }),
                            page_size,
                            sort_direction,
                        ),
                        state.turn_index_history_generation(),
                    )
                };
                let page = match indexed_page {
                    Ok(Some(page)) => page,
                    Ok(None) => {
                        let history = self
                            .load_thread_list_history(thread_id, "thread/items/list")
                            .await
                            .map_err(thread_read_view_error)?;
                        let prepared = tokio::task::spawn_blocking(move || {
                            crate::thread_state::ThreadState::prepare_turn_index(&history)
                        })
                        .await
                        .map_err(|error| internal_error(format!("thread history projection failed: {error}")))?;
                        let mut state = thread_state.lock().await;
                        Self::check_page_listener(&state, listener_generation)?;
                        state
                            .try_seed_prepared_turn_index(prepared, history_generation)
                            .map_err(|()| {
                                invalid_request(
                                    "thread history changed during pagination; retry the request",
                                )
                            })?;
                        state
                            .indexed_items_page(
                                turn_id.as_deref(),
                                anchor.as_ref().map(|anchor| {
                                    (
                                        anchor.turn_id.as_str(),
                                        anchor.item_id.as_str(),
                                        anchor.include_anchor,
                                    )
                                }),
                                page_size,
                                sort_direction,
                            )
                            .map_err(|()| {
                                invalid_request("invalid cursor: anchor item is no longer present")
                            })?
                            .ok_or_else(|| {
                                internal_error("seeded item index was not initialized")
                            })?
                    }
                    Err(()) => {
                        return Err(invalid_request(
                            "invalid cursor: anchor item is no longer present",
                        ));
                    }
                };
                let backwards_cursor = page
                    .items
                    .first()
                    .map(|entry| {
                        serialize_reconstructed_thread_items_cursor(
                            &entry.turn_id,
                            entry.item.id(),
                            /*include_anchor*/ true,
                        )
                    })
                    .transpose()?;
                let next_cursor = if page.more_items_available {
                    page.items
                        .last()
                        .map(|entry| {
                            serialize_reconstructed_thread_items_cursor(
                                &entry.turn_id,
                                entry.item.id(),
                                /*include_anchor*/ false,
                            )
                        })
                        .transpose()?
                } else {
                    None
                };
                return Ok(ThreadItemsListResponse {
                    data: page.items.into_iter().map(|entry| entry.item).collect(),
                    next_cursor,
                    backwards_cursor,
                });
            }
            Err(ThreadStoreError::InvalidRequest { message }) => {
                return Err(invalid_request(message));
            }
            Err(err @ ThreadStoreError::ThreadNotFound { .. })
            | Err(err @ ThreadStoreError::RolloutNotMaterialized { .. }) => {
                return Err(thread_read_view_error(thread_list_history_load_error(
                    thread_id,
                    "thread/items/list",
                    err,
                )));
            }
            Err(err) => {
                return Err(internal_error(format!(
                    "failed to list thread items: {err}"
                )));
            }
        };
        let data =
            page.items
                .into_iter()
                .map(|item| {
                    if let Some(projected) = item.materialized_thread_item {
                        return Ok(projected);
                    }
                    serde_json::from_slice::<ThreadItem>(&item.materialized_thread_item_json)
                        .map_err(|err| {
                            internal_error(format!(
                                "failed to deserialize stored thread item {}: {err}",
                                item.item_key
                            ))
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;

        Ok(ThreadItemsListResponse {
            data,
            next_cursor: page.next_cursor,
            backwards_cursor: page.backwards_cursor,
        })
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReconstructedThreadItemsCursor {
    turn_id: String,
    item_id: String,
    include_anchor: bool,
}

fn serialize_reconstructed_thread_items_cursor(
    turn_id: &str,
    item_id: &str,
    include_anchor: bool,
) -> Result<String, JSONRPCErrorError> {
    serde_json::to_string(&ReconstructedThreadItemsCursor {
        turn_id: turn_id.to_string(),
        item_id: item_id.to_string(),
        include_anchor,
    })
    .map_err(|err| internal_error(format!("failed to serialize cursor: {err}")))
}

fn parse_reconstructed_thread_items_cursor(
    cursor: &str,
) -> Result<ReconstructedThreadItemsCursor, JSONRPCErrorError> {
    serde_json::from_str(cursor).map_err(|_| invalid_request(format!("invalid cursor: {cursor}")))
}
