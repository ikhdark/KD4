use super::ThreadRequestProcessor;
use super::projection::apply_live_subagent_model;
use super::projection::build_thread_from_loaded_snapshot;
use super::projection::is_spawned_subagent;
use super::projection::thread_from_stored_thread;
use super::thread_invalid_request;
use super::unsupported_thread_store_operation;
use codex_app_server_protocol_types::ThreadErrorReason;
use crate::request_processors::AgentStatus;
use crate::request_processors::Arc;
use crate::request_processors::CodexThread;
use crate::request_processors::ConversationGitInfo;
use crate::request_processors::ConversationSummary;
use crate::request_processors::GetConversationSummaryParams;
use crate::request_processors::GetConversationSummaryResponse;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Path;
use crate::request_processors::Result;
use crate::request_processors::RolloutItem;
use crate::request_processors::SecondsFormat;
use crate::request_processors::SortDirection;
use crate::request_processors::StoreReadThreadParams;
use crate::request_processors::StoredThread;
use crate::request_processors::Thread;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadReadParams;
use crate::request_processors::ThreadReadResponse;
use crate::request_processors::ThreadState;
use crate::request_processors::ThreadStore;
use crate::request_processors::ThreadStoreError;
use crate::request_processors::Turn;
use crate::request_processors::TurnItemsView;
use crate::request_processors::build_legacy_api_turns_from_rollout_items;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::path_utils;
use crate::request_processors::set_thread_status_and_interrupt_stale_turns;
use crate::request_processors::with_thread_spawn_agent_metadata;

impl ThreadRequestProcessor {
    pub(crate) async fn thread_read(
        &self,
        params: ThreadReadParams,
    ) -> Result<ThreadReadResponse, JSONRPCErrorError> {
        let ThreadReadParams {
            thread_id,
            include_turns,
        } = params;

        let thread_uuid = ThreadId::from_string(&thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;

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
                    message: format!("thread not found: {thread_id}"),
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
                message: format!("thread not found: {thread_id}"),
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
            Err(ThreadStoreError::Unsupported { operation }) => {
                Err(ThreadReadViewError::Unsupported(operation))
            }
            Err(err) => Err(ThreadReadViewError::Internal(format!(
                "failed to read thread: {err}"
            ))),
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
        self.apply_thread_read_store_fields(thread_id, &mut thread, include_turns, loaded_thread)
            .await?;
        Ok(thread)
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
                }).await.map_err(|error| ThreadReadViewError::Internal(format!("thread history projection failed: {error}")))??;
                let changed = || ThreadReadViewError::InvalidRequest(
                    "thread history changed during read; retry the request".to_string(),
                );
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

    pub(crate) async fn conversation_summary(
        &self,
        params: GetConversationSummaryParams,
    ) -> Result<GetConversationSummaryResponse, JSONRPCErrorError> {
        let read_result = match params {
            GetConversationSummaryParams::ThreadId { conversation_id } => self
                .thread_store
                .read_thread(StoreReadThreadParams {
                    thread_id: conversation_id,
                    include_archived: true,
                    include_history: false,
                })
                .await
                .map_err(|err| conversation_summary_thread_id_read_error(conversation_id, err)),
            GetConversationSummaryParams::RolloutPath { rollout_path } => self
                .thread_store
                .read_thread_by_rollout_path(
                    rollout_path.clone(),
                    /*include_archived*/ true,
                    /*include_history*/ false,
                )
                .await
                .map_err(|err| conversation_summary_rollout_path_read_error(&rollout_path, err)),
        };

        let stored_thread = read_result?;
        let summary = summary_from_stored_thread(stored_thread);
        Ok(GetConversationSummaryResponse { summary })
    }
}

pub(super) enum ThreadReadViewError {
    InvalidRequest(String),
    ClassifiedInvalidRequest {
        message: String,
        reason: ThreadErrorReason,
    },
    Unsupported(&'static str),
    Internal(String),
}

async fn project_thread_read_turns(items: Vec<RolloutItem>) -> Result<Vec<Turn>, ThreadReadViewError> {
    tokio::task::spawn_blocking(move || {
        codex_rollout::ensure_rollout_source_integrity(&items)
            .map_err(|error| ThreadReadViewError::Internal(error.to_string()))?;
        Ok(build_legacy_api_turns_from_rollout_items(&items))
    })
    .await
    .map_err(|error| ThreadReadViewError::Internal(format!("thread history projection failed: {error}")))?
}

pub(super) fn thread_read_view_error(err: ThreadReadViewError) -> JSONRPCErrorError {
    match err {
        ThreadReadViewError::InvalidRequest(message) => invalid_request(message),
        ThreadReadViewError::ClassifiedInvalidRequest { message, reason } => {
            thread_invalid_request(message, reason)
        }
        ThreadReadViewError::Unsupported(operation) => {
            unsupported_thread_store_operation(operation)
        }
        ThreadReadViewError::Internal(message) => internal_error(message),
    }
}

fn thread_read_history_load_error(
    thread_id: ThreadId,
    err: ThreadStoreError,
) -> ThreadReadViewError {
    match err {
        ThreadStoreError::RolloutNotMaterialized { .. } => {
            ThreadReadViewError::ClassifiedInvalidRequest {
                message: format!(
                    "thread {thread_id} is not materialized yet; includeTurns is unavailable before first user message"
                ),
                reason: ThreadErrorReason::NotMaterialized,
            }
        }
        ThreadStoreError::ThreadNotFound {
            thread_id: missing_thread_id,
        } if missing_thread_id == thread_id => ThreadReadViewError::ClassifiedInvalidRequest {
            message: format!(
                "thread {thread_id} is not materialized yet; includeTurns is unavailable before first user message"
            ),
            reason: ThreadErrorReason::NotMaterialized,
        },
        ThreadStoreError::InvalidRequest { message } => {
            ThreadReadViewError::InvalidRequest(message)
        }
        ThreadStoreError::Unsupported { operation } => ThreadReadViewError::Unsupported(operation),
        err => ThreadReadViewError::Internal(format!(
            "failed to load thread history for thread {thread_id}: {err}"
        )),
    }
}

fn conversation_summary_thread_id_read_error(
    conversation_id: ThreadId,
    err: ThreadStoreError,
) -> JSONRPCErrorError {
    match err {
        ThreadStoreError::Unsupported { operation } => {
            unsupported_thread_store_operation(operation)
        }
        ThreadStoreError::ThreadNotFound { thread_id } if thread_id == conversation_id => {
            conversation_summary_not_found_error(conversation_id)
        }
        ThreadStoreError::InvalidRequest { message } => invalid_request(message),
        err => internal_error(format!(
            "failed to load conversation summary for {conversation_id}: {err}"
        )),
    }
}

fn conversation_summary_not_found_error(conversation_id: ThreadId) -> JSONRPCErrorError {
    thread_invalid_request(
        format!("no rollout found for conversation id {conversation_id}"),
        ThreadErrorReason::NotFound,
    )
}

fn conversation_summary_rollout_path_read_error(
    path: &Path,
    err: ThreadStoreError,
) -> JSONRPCErrorError {
    match err {
        err @ ThreadStoreError::RolloutNotMaterialized { .. } => {
            thread_invalid_request(err.to_string(), ThreadErrorReason::NotMaterialized)
        }
        ThreadStoreError::InvalidRequest { message } => invalid_request(message),
        ThreadStoreError::Unsupported { operation } => {
            unsupported_thread_store_operation(operation)
        }
        err => internal_error(format!(
            "failed to load conversation summary from {}: {}",
            path.display(),
            err
        )),
    }
}

fn summary_from_stored_thread(
    thread: StoredThread,
) -> ConversationSummary {
    let path = thread.rollout_path.unwrap_or_default();
    let source = with_thread_spawn_agent_metadata(
        thread.source,
        thread.agent_nickname.clone(),
        thread.agent_role.clone(),
    );
    let git_info = thread.git_info.map(|git| ConversationGitInfo {
        sha: git.commit_hash.map(|sha| sha.0),
        branch: git.branch,
        origin_url: git.repository_url,
    });
    ConversationSummary {
        conversation_id: thread.thread_id,
        path,
        preview: thread.preview,
        // Preserve millisecond precision from the thread store so thread/list cursors
        // round-trip the same ordering key used by pagination queries.
        timestamp: Some(
            thread
                .created_at
                .to_rfc3339_opts(SecondsFormat::Millis, true),
        ),
        updated_at: Some(
            thread
                .updated_at
                .to_rfc3339_opts(SecondsFormat::Millis, true),
        ),
        model_provider: thread.model_provider,
        cwd: path_utils::normalize_for_native_workdir(thread.cwd.as_path()),
        cli_version: thread.cli_version,
        source,
        git_info,
    }
}
