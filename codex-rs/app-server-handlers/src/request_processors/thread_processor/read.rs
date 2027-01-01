use super::ThreadRequestProcessor;
use super::history_store::history_not_loaded;
use super::history_store::MAX_HISTORY_READS;
use super::history_store::history_projection_failed;
use super::history_store::history_read_pause;
use super::projection::apply_live_subagent_model;
use super::projection::build_thread_from_loaded_snapshot;
use super::projection::is_spawned_subagent;
use super::projection::thread_from_stored_thread;
use super::thread_invalid_request;
use codex_app_server_protocol_types::ThreadErrorReason;
use crate::request_processors::AgentStatus;
use crate::request_processors::Arc;
use crate::request_processors::CodexThread;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::RolloutItem;
use crate::request_processors::SortDirection;
use crate::request_processors::StoreReadThreadParams;
use crate::request_processors::Thread;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadReadParams;
use crate::request_processors::ThreadReadResponse;
use crate::request_processors::ThreadState;
use crate::request_processors::ThreadStoreError;
use crate::request_processors::Turn;
use crate::request_processors::TurnItemsView;
use crate::request_processors::build_turns_from_persisted_items;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::set_thread_status_and_interrupt_stale_turns;
use crate::request_processors::thread_access::parse_thread_id_for_request;
use codex_state::thread_not_found;

pub(super) fn thread_not_read(err: &impl std::fmt::Display) -> String {
    format!("failed to read thread: {err}")
}

impl ThreadRequestProcessor {
    pub(crate) async fn thread_read(
        &self,
        params: ThreadReadParams,
    ) -> Result<ThreadReadResponse, JSONRPCErrorError> {
        let ThreadReadParams {
            thread_id,
            include_turns,
        } = params;

        let thread_uuid = parse_thread_id_for_request(&thread_id)?;

        let thread = self
            .read_thread_view(thread_uuid, include_turns)
            .await
            .map_err(thread_read_view_error)?;
        Ok(ThreadReadResponse { thread })
    }

    /// Builds the API view for `thread/read` from persisted metadata plus optional live state.
    async fn read_thread_view(
        &self,
        thread_id: ThreadId,
        include_turns: bool,
    ) -> Result<Thread, ThreadReadViewError> {
        let loaded_thread = self.thread_manager.get_thread(thread_id).await.ok();
        let mut thread = if include_turns {
            if let Some(loaded_thread) = loaded_thread.as_ref() {
                // Loaded thread with turns: use persisted metadata when it exists,
                // but reconstruct turns from the live ThreadStore history.
                let persisted_thread = self
                    .load_persisted_thread_for_read(thread_id, /*include_turns*/ false)
                    .await?;
                self.load_live_thread_view(
                    thread_id,
                    include_turns,
                    loaded_thread,
                    persisted_thread,
                )
                .await?
            } else if let Some(thread) = self
                .load_persisted_thread_for_read(thread_id, include_turns)
                .await?
            {
                // Unloaded thread with turns: load metadata and history together
                // from the ThreadStore.
                thread
            } else {
                return Err(ThreadReadViewError::ClassifiedInvalidRequest {
                    message: thread_not_found(&thread_id),
                    reason: ThreadErrorReason::NotFound,
                });
            }
        } else if let Some(mut thread) = self
            .load_persisted_thread_for_read(thread_id, include_turns)
            .await?
        {
            if let Some(loaded_thread) = loaded_thread.as_ref() {
                thread.session_id = loaded_thread.session_configured().session_id.to_string();
                if is_spawned_subagent(&thread) {
                    apply_live_subagent_model(&mut thread, &loaded_thread.config_snapshot().await);
                }
            }
            thread
        } else if let Some(loaded_thread) = loaded_thread.as_ref() {
            // Loaded metadata-only read before persistence is materialized: build
            // the response from the live thread snapshot.
            self.load_live_thread_view(
                thread_id,
                include_turns,
                loaded_thread,
                /*persisted_thread*/ None,
            )
            .await?
        } else {
            return Err(ThreadReadViewError::ClassifiedInvalidRequest {
                message: thread_not_found(&thread_id),
                reason: ThreadErrorReason::NotFound,
            });
        };

        let listener_live_turn_id = if let Some(state) = self.thread_state_manager.existing_thread_state(thread_id).await {
            let state = state.lock().await;
            state.has_live_in_progress_turn().then(|| state.in_progress_turn_id().map(str::to_owned)).flatten()
        } else {
            None
        };
        let core_live_turn_id = if let Some(loaded_thread) = loaded_thread.as_ref() {
            if matches!(loaded_thread.agent_status().await, AgentStatus::Running) {
                loaded_thread.active_turn_id().await
            } else { None }
        } else {
            None
        };

        let thread_status = self
            .thread_watch_manager
            .loaded_status_for_thread(&thread.id)
            .await;

        set_thread_status_and_interrupt_stale_turns(
            &mut thread,
            thread_status,
            listener_live_turn_id.as_deref().or(core_live_turn_id.as_deref()),
        );
        Ok(thread)
    }

    async fn load_persisted_thread_for_read(
        &self,
        thread_id: ThreadId,
        include_turns: bool,
    ) -> Result<Option<Thread>, ThreadReadViewError> {
        match self
            .thread_store
            .read_thread(StoreReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: include_turns,
            })
            .await
        {
            Ok(stored_thread) => {
                let (mut thread, history) =
                    thread_from_stored_thread(stored_thread, &self.config.cwd);
                if include_turns && let Some(history) = history {
                    thread.turns = project_thread_read_turns(history.items).await?;
                }
                Ok(Some(thread))
            }
            Err(ThreadStoreError::ThreadNotFound {
                thread_id: missing_thread_id,
            }) if missing_thread_id == thread_id => Ok(None),
            Err(err @ ThreadStoreError::RolloutNotMaterialized { .. }) if include_turns => {
                Err(thread_read_history_load_error(thread_id, err))
            }
            Err(ThreadStoreError::RolloutNotMaterialized { .. }) => {
                Err(ThreadReadViewError::ClassifiedInvalidRequest {
                    message: format!("thread {thread_id} is not materialized yet"),
                    reason: ThreadErrorReason::NotMaterialized,
                })
            }
            Err(ThreadStoreError::InvalidRequest { message }) => {
                Err(ThreadReadViewError::InvalidRequest(message))
            }
            Err(err) => Err(ThreadReadViewError::Internal(thread_not_read(&err))),
        }
    }

    /// Builds a `thread/read` view from a loaded thread plus optional persisted metadata.
    async fn load_live_thread_view(
        &self,
        thread_id: ThreadId,
        include_turns: bool,
        loaded_thread: &Arc<CodexThread>,
        persisted_thread: Option<Thread>,
    ) -> Result<Thread, ThreadReadViewError> {
        let config_snapshot = loaded_thread.config_snapshot().await;
        let fallback_thread =
            build_thread_from_loaded_snapshot(thread_id, &config_snapshot, loaded_thread);
        let has_persisted_metadata = persisted_thread.is_some();
        let mut thread = if let Some(mut thread) = persisted_thread {
            if thread.path.is_none() {
                thread.path = fallback_thread.path.clone();
            }
            thread.session_id.clone_from(&fallback_thread.session_id);
            if fallback_thread.model.is_some() {
                thread.model = fallback_thread.model;
                thread.reasoning_effort = fallback_thread.reasoning_effort;
            }
            thread
        } else {
            fallback_thread
        };
        if !has_persisted_metadata {
            // Keep a single persisted metadata snapshot when one was loaded.
            self.attach_thread_name(thread_id, &mut thread).await;
        }
        let mut reads = 1;
        loop {
            match self
                .apply_thread_read_store_fields(thread_id, &mut thread, include_turns, loaded_thread)
                .await
            {
                // The store never knew this live thread, so nothing was recorded yet.
                Err(ThreadReadViewError::ClassifiedInvalidRequest {
                    reason: ThreadErrorReason::NotMaterialized, ..
                }) if !has_persisted_metadata => return Ok(thread),
                Err(ThreadReadViewError::HistoryChanged) if reads < MAX_HISTORY_READS => {
                    tokio::time::sleep(history_read_pause(reads)).await;
                    reads += 1;
                }
                result => return result.map(|()| thread),
            }
        }
    }

    async fn apply_thread_read_store_fields(
        &self,
        thread_id: ThreadId,
        thread: &mut Thread,
        include_turns: bool,
        loaded_thread: &Arc<CodexThread>,
    ) -> Result<(), ThreadReadViewError> {
        if include_turns {
            let listener = self.thread_state_manager.existing_thread_state(thread_id).await;
            let seed = if let Some(listener) = &listener {
                let state = listener.lock().await;
                state.owns_live_history(loaded_thread).then(|| (
                    state.listener_generation,
                    state.turn_index_history_generation(),
                    state.resume_history_preparation_needs().0,
                ))
            } else {
                None
            };
            let history = loaded_thread
                .load_history(/*include_archived*/ true)
                .await
                .map_err(|err| thread_read_history_load_error(thread_id, err))?;
            if let (Some(listener), Some((generation, history_generation, needs_index))) = (listener, seed) {
                // Preserve read errors and source integrity checks. Overlay
                // listener events that are ahead of the ordered rollout writer.
                let prepared = tokio::task::spawn_blocking(move || {
                    if needs_index {
                        ThreadState::prepare_turn_index(&history.items).map(Some)
                            .map_err(|error| ThreadReadViewError::Internal(error.to_string()))
                    } else {
                        codex_rollout::ensure_rollout_source_integrity(&history.items)
                            .map_err(|error| ThreadReadViewError::Internal(error.to_string()))?;
                        Ok(None)
                    }
                }).await.map_err(|error| ThreadReadViewError::Internal(history_projection_failed(&error)))??;
                let changed = || ThreadReadViewError::HistoryChanged;
                let mut state = listener.lock().await;
                if !state.owns_live_history(loaded_thread)
                    || state.listener_generation != generation
                    || !state.history_seed_is_current(history_generation)
                {
                    return Err(changed());
                }
                if let Some(index) = prepared {
                    state.try_seed_prepared_turn_index(Ok(index), history_generation).map_err(|()| changed())?;
                }
                thread.turns = state.resume_turns_snapshot(usize::MAX, SortDirection::Asc, TurnItemsView::Full)
                    .ok_or_else(changed)?.turns;
            } else {
                thread.turns = project_thread_read_turns(history.items).await?;
            }
        }

        Ok(())
    }
}

pub(super) enum ThreadReadViewError {
    /// The listener was replaced or a rollback happened during the read.
    HistoryChanged,
    InvalidRequest(String),
    ClassifiedInvalidRequest {
        message: String,
        reason: ThreadErrorReason,
    },
    Internal(String),
}

async fn project_thread_read_turns(items: Vec<RolloutItem>) -> Result<Vec<Turn>, ThreadReadViewError> {
    tokio::task::spawn_blocking(move || {
        codex_rollout::ensure_rollout_source_integrity(&items)
            .map_err(|error| ThreadReadViewError::Internal(error.to_string()))?;
        Ok(build_turns_from_persisted_items(&items))
    })
    .await
    .map_err(|error| ThreadReadViewError::Internal(history_projection_failed(&error)))?
}

pub(super) fn thread_read_view_error(err: ThreadReadViewError) -> JSONRPCErrorError {
    match err {
        ThreadReadViewError::HistoryChanged => {
            invalid_request("thread history changed during read; retry the request")
        }
        ThreadReadViewError::InvalidRequest(message) => invalid_request(message),
        ThreadReadViewError::ClassifiedInvalidRequest { message, reason } => {
            thread_invalid_request(message, reason)
        }
        ThreadReadViewError::Internal(message) => internal_error(message),
    }
}

fn turns_not_materialized(thread_id: &impl std::fmt::Display) -> String {
    format!("thread {thread_id} is not materialized yet; includeTurns is unavailable before first user message")
}

fn thread_read_history_load_error(
    thread_id: ThreadId,
    err: ThreadStoreError,
) -> ThreadReadViewError {
    match err {
        ThreadStoreError::RolloutNotMaterialized { .. } => {
            ThreadReadViewError::ClassifiedInvalidRequest {
                message: turns_not_materialized(&thread_id),
                reason: ThreadErrorReason::NotMaterialized,
            }
        }
        ThreadStoreError::ThreadNotFound {
            thread_id: missing_thread_id,
        } if missing_thread_id == thread_id => ThreadReadViewError::ClassifiedInvalidRequest {
            message: turns_not_materialized(&thread_id),
            reason: ThreadErrorReason::NotMaterialized,
        },
        ThreadStoreError::InvalidRequest { message } => {
            ThreadReadViewError::InvalidRequest(message)
        }
        err => ThreadReadViewError::Internal(history_not_loaded(&thread_id, &err)),
    }
}
