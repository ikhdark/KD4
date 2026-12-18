use super::ParsedThreadId;
use super::ThreadRequestProcessor;
use super::pages::build_thread_resume_initial_turns_page;
use super::pages::build_thread_resume_initial_turns_page_from_history;
use super::preview_from_rollout_items;
use super::projection::apply_live_subagent_model;
use super::projection::build_thread_from_snapshot;
use super::projection::thread_from_stored_thread;
use super::thread_invalid_request;
use super::unsupported_thread_store_operation;
use codex_app_server_protocol_types::ThreadErrorData;
use codex_app_server_protocol_types::ThreadErrorReason;
use crate::request_processors::Arc;
use crate::request_processors::CodexThread;
use crate::request_processors::InitialHistory;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Path;
use crate::request_processors::PathBuf;
use crate::request_processors::ResponseItem;
use crate::request_processors::Result;
use crate::request_processors::ResumedHistory;
use crate::request_processors::RolloutItem;
use crate::request_processors::StoreReadThreadParams;
use crate::request_processors::StoredThread;
use crate::request_processors::Thread;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadResumeInitialTurnsPageParams;
use crate::request_processors::ThreadStore;
use crate::request_processors::ThreadStoreError;
use crate::request_processors::Turn;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::path_utils;
use crate::request_processors::token_usage_replay::TokenUsageReplaySnapshot;
use crate::request_processors::warn;

pub(super) enum ResumeResponseHistory {
    Resumed(InitialHistory),
    Forked {
        preview: String,
        turns: Option<Vec<Turn>>,
        token_usage_snapshot: Option<Box<TokenUsageReplaySnapshot>>,
    },
}

pub(super) fn prepare_resume_response_history(
    thread_history: InitialHistory,
    include_turns: bool,
    initial_turns_page: Option<&ThreadResumeInitialTurnsPageParams>,
) -> Result<
    (
        InitialHistory,
        ResumeResponseHistory,
        Option<codex_app_server_protocol_types::TurnsPage>,
    ),
    JSONRPCErrorError,
> {
    if include_turns || initial_turns_page.is_some() {
        codex_rollout::ensure_rollout_source_integrity(thread_history.get_rollout_items())
            .map_err(|error| internal_error(error.to_string()))?;
    }
    match thread_history {
        InitialHistory::Forked(items) => {
            let preview = preview_from_rollout_items(&items);
            let (turns, token_usage_snapshot) = if include_turns {
                let (turns, token_usage_replay) =
                    crate::request_processors::token_usage_replay::build_turns_with_token_usage_replay(&items);
                let token_usage_snapshot = token_usage_replay.into_snapshot(&turns);
                (Some(turns), token_usage_snapshot)
            } else {
                (None, None)
            };
            let prepared_initial_turns_page = match initial_turns_page {
                Some(params) => Some(if let Some(turns) = turns.as_deref() {
                    build_thread_resume_initial_turns_page(turns, params)?
                } else {
                    build_thread_resume_initial_turns_page_from_history(
                        &items,
                        /*live_turn_id*/ None,
                        /*active_turn*/ None,
                        params,
                    )?
                }),
                None => None,
            };
            Ok((
                InitialHistory::Forked(items),
                ResumeResponseHistory::Forked {
                    preview,
                    turns,
                    token_usage_snapshot: token_usage_snapshot.map(Box::new),
                },
                prepared_initial_turns_page,
            ))
        }
        resumed @ InitialHistory::Resumed(_) => {
            // The cold resume already owns an integrity-checked snapshot. Building
            // its opening page through the store would reread the entire rollout
            // and seed an index that runtime attachment immediately replaces.
            // Keep the page on the same snapshot as the resumed runtime; the
            // caller still revalidates persisted metadata before attachment.
            let prepared_initial_turns_page = initial_turns_page
                .filter(|_| !include_turns)
                .map(|params| {
                    build_thread_resume_initial_turns_page_from_history(
                        resumed.get_rollout_items(),
                        /*live_turn_id*/ None,
                        /*active_turn*/ None,
                        params,
                    )
                })
                .transpose()?;
            let response_history = resumed.clone();
            Ok((
                resumed,
                ResumeResponseHistory::Resumed(response_history),
                prepared_initial_turns_page,
            ))
        }
        history @ (InitialHistory::New | InitialHistory::Cleared) => {
            let response_history = history.clone();
            Ok((
                history,
                ResumeResponseHistory::Resumed(response_history),
                None,
            ))
        }
    }
}

impl ThreadRequestProcessor {
    /// Resolve the selected rollout through the store, not the server process's
    /// current directory or physical file spelling. This is only a queue key:
    /// the handler still performs its normal authoritative reads and checks.
    pub(crate) async fn prepare_thread_path_identity(
        &self,
        path: PathBuf,
        explicit_resume_id: Option<ThreadId>,
    ) -> Result<ThreadId, JSONRPCErrorError> {
        static RESOLVERS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> =
            std::sync::OnceLock::new();
        const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
        let permit = tokio::time::timeout(
            TIMEOUT,
            Arc::clone(RESOLVERS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(4))))
                .acquire_owned(),
        )
        .await
        .map_err(|_| invalid_request("thread path preparation admission timed out"))?
        .map_err(|_| internal_error("thread path preparation capacity closed"))?;
        let thread_manager = Arc::clone(&self.thread_manager);
        let thread_store = Arc::clone(&self.thread_store);
        let resolution = tokio::spawn(async move {
            // Keep the bound with the resolver even if the caller times out or
            // disconnects while a thread-store operation is still in progress.
            let _permit = permit;
            if let Some(thread_id) = explicit_resume_id
                && thread_manager.get_thread(thread_id).await.is_ok()
            {
                return Ok(thread_id);
            }
            thread_store
                .thread_id_at_rollout_path(path)
                .await
                .map_err(thread_store_resume_read_error)
        });
        tokio::time::timeout(TIMEOUT, resolution)
            .await
            .map_err(|_| invalid_request("thread path preparation timed out; request not dispatched"))?
            .map_err(|error| internal_error(format!("thread path preparation failed: {error}")))?
    }

    #[tracing::instrument(target = "codex_app_server_handlers::request_processors::thread_processor", level = "trace", skip_all)]
    pub(super) async fn resume_thread_from_history(
        &self,
        history: Vec<ResponseItem>,
    ) -> Result<InitialHistory, JSONRPCErrorError> {
        if history.is_empty() {
            return Err(invalid_request("history must not be empty"));
        }
        Ok(InitialHistory::Forked(
            history.into_iter().map(RolloutItem::ResponseItem).collect(),
        ))
    }

    #[tracing::instrument(target = "codex_app_server_handlers::request_processors::thread_processor", level = "trace", skip_all)]
    pub(super) async fn resume_thread_from_rollout(
        &self,
        thread_id: &ParsedThreadId,
        path: Option<&PathBuf>,
    ) -> Result<(InitialHistory, StoredThread), JSONRPCErrorError> {
        let mut stored_thread = self
            .read_stored_thread_for_resume(thread_id, path, /*include_history*/ true)
            .await?;
        let history = self
            .stored_thread_to_initial_history(&mut stored_thread)
            .await?;
        Ok((history, stored_thread))
    }

    pub(super) fn resume_rollout_paths_match(&self, requested_path: &Path, active_path: &Path) -> bool {
        // LocalThreadStore resolves relative rollout paths against codex_home.
        let resolved_path = requested_path
            .is_relative()
            .then(|| self.config.codex_home.join(requested_path));
        path_utils::paths_match_after_normalization(
            codex_rollout::plain_rollout_path(resolved_path.as_deref().unwrap_or(requested_path)),
            codex_rollout::plain_rollout_path(active_path),
        )
    }

    pub(super) async fn read_stored_thread_for_resume(
        &self,
        thread_id: &ParsedThreadId,
        path: Option<&PathBuf>,
        include_history: bool,
    ) -> Result<StoredThread, JSONRPCErrorError> {
        let result = if let Some(path) = path {
            self.thread_store
                .read_thread_by_rollout_path(
                    path.clone(),
                    /*include_archived*/ true,
                    include_history,
                )
                .await
        } else {
            let existing_thread_id = thread_id.required()?;
            let params = StoreReadThreadParams {
                thread_id: existing_thread_id,
                include_archived: true,
                include_history,
            };
            self.thread_store.read_thread(params).await
        };

        let result = match result {
            Err(err @ ThreadStoreError::ThreadNotFound { thread_id }) => {
                let Ok(thread) = self.thread_manager.get_thread(thread_id).await else {
                    return Err(thread_store_resume_read_error(err));
                };
                if let Some(path) = path
                    && !thread
                        .rollout_path()
                        .is_some_and(|active_path| self.resume_rollout_paths_match(path, &active_path))
                {
                    return Err(thread_store_resume_read_error(err));
                }

                // Explicit reattachment needs an authoritative history snapshot even
                // before the first turn. Settle the existing writer, never create a
                // replacement runtime or synthesize empty history on a failed read.
                // The recorder refuses to recreate a vanished materialized file.
                self.thread_store
                    .persist_thread(thread_id)
                    .await
                    .map_err(thread_store_resume_read_error)?;
                if let Some(path) = path {
                    // Do not silently switch from an explicit path to lookup by ID.
                    match self
                        .thread_store
                        .read_thread_by_rollout_path(
                            path.clone(),
                            /*include_archived*/ true,
                            include_history,
                        )
                        .await
                    {
                        Ok(thread) if thread.thread_id != thread_id => Err(err),
                        result => result,
                    }
                } else {
                    self.thread_store
                        .read_thread(StoreReadThreadParams {
                            thread_id,
                            include_archived: true,
                            include_history,
                        })
                        .await
                }
            }
            Err(err @ ThreadStoreError::RolloutNotMaterialized { .. }) if !include_history => {
                // Desktop sends the rollout path returned with the thread metadata.
                // Before the first turn it can name a deferred live writer, not a
                // file yet. Only that writer may materialize it; keep validating
                // the requested path and identity after persistence.
                if let Some(path) = path
                    && let Some(id) = thread_id.valid()
                    && let Ok(thread) = self.thread_manager.get_thread(id).await
                    && thread.is_running()
                    && let Some(live_path) = thread.rollout_path()
                    && self.resume_rollout_paths_match(path, &live_path)
                {
                    match self.thread_store.persist_thread(id).await {
                        Ok(()) => match self
                            .thread_store
                            .read_thread_by_rollout_path(
                                path.clone(),
                                /*include_archived*/ true,
                                /*include_history*/ false,
                            )
                            .await
                        {
                            Ok(thread) if thread.thread_id != id => Err(err),
                            result => result,
                        },
                        Err(error) => {
                            warn!(target: "codex_app_server_handlers::request_processors::thread_processor", %id, %error, "failed to materialize live thread rollout for resume");
                            Err(err)
                        }
                    }
                } else {
                    Err(err)
                }
            }
            other => other,
        };
        let stored_thread = result.map_err(thread_store_resume_read_error)?;
        if stored_thread.archived_at.is_some() {
            let thread_id = stored_thread.thread_id;
            return Err(invalid_request(format!(
                "session {thread_id} is archived. Unarchive it in Desktop or call `thread/unarchive` with this threadId before resuming."
            )));
        }

        Ok(stored_thread)
    }

    #[tracing::instrument(target = "codex_app_server_handlers::request_processors::thread_processor", level = "trace", skip_all)]
    async fn stored_thread_to_initial_history(
        &self,
        stored_thread: &mut StoredThread,
    ) -> Result<InitialHistory, JSONRPCErrorError> {
        let thread_id = stored_thread.thread_id;
        let history = stored_thread
            .history
            .take()
            .ok_or_else(|| {
                internal_error(format!(
                    "thread {thread_id} did not include persisted history"
                ))
            })?;
        Ok(InitialHistory::Resumed(ResumedHistory {
            conversation_id: thread_id,
            history: Arc::new(history.items),
            rollout_path: stored_thread.rollout_path.clone(),
            diagnostic_origins: history.diagnostic_origins,
        }))
    }

    pub(super) fn stored_thread_to_api_thread(
        &self,
        stored_thread: StoredThread,
        include_turns: bool,
    ) -> Thread {
        self.stored_thread_to_api_thread_with_token_usage(
            stored_thread,
            include_turns,
        )
        .0
    }

    pub(super) fn stored_thread_to_api_thread_with_token_usage(
        &self,
        stored_thread: StoredThread,
        include_turns: bool,
    ) -> (Thread, Option<TokenUsageReplaySnapshot>) {
        let (mut thread, history) =
            thread_from_stored_thread(stored_thread, &self.config.cwd);
        let token_usage_snapshot = include_turns
            .then(|| {
                let items = history
                    .as_ref()
                    .map(|history| history.items.as_slice())
                    .unwrap_or_default();
                crate::request_processors::thread_lifecycle::populate_thread_turns_from_history_with_token_usage(
                    &mut thread,
                    items,
                    /*active_turn*/ None,
                )
            })
            .flatten();
        (thread, token_usage_snapshot)
    }

    pub(super) async fn read_stored_thread_for_new_fork(
        &self,
        thread_id: ThreadId,
        include_history: bool,
    ) -> Result<StoredThread, JSONRPCErrorError> {
        self.thread_store
            .read_thread(StoreReadThreadParams {
                thread_id,
                include_archived: true,
                include_history,
            })
            .await
            .map_err(thread_store_resume_read_error)
    }

    pub(super) async fn load_thread_from_resume_source_or_send_internal(
        &self,
        thread_id: ThreadId,
        thread: &CodexThread,
        response_history: &mut ResumeResponseHistory,
        rollout_path: Option<&Path>,
        resume_source_thread: Option<StoredThread>,
        include_turns: bool,
    ) -> std::result::Result<(Thread, Option<TokenUsageReplaySnapshot>), String> {
        let config_snapshot = thread.config_snapshot().await;
        let session_id = thread.session_configured().session_id.to_string();
        let thread = match response_history {
            ResumeResponseHistory::Resumed(InitialHistory::Resumed(resumed)) => {
                if let Some(stored_thread) = resume_source_thread {
                    let source_updated_at = stored_thread.updated_at;
                    let source_recency_at = stored_thread.recency_at;
                    let mut stored_thread =
                        if let Some(rollout_path) = stored_thread.rollout_path.clone() {
                            self.thread_store
                                .read_thread_by_rollout_path(
                                    rollout_path,
                                    /*include_archived*/ true,
                                    /*include_history*/ false,
                                )
                                .await
                                .unwrap_or(StoredThread {
                                    history: None,
                                    ..stored_thread
                                })
                        } else {
                            self.thread_store
                                .read_thread(StoreReadThreadParams {
                                    thread_id: stored_thread.thread_id,
                                    include_archived: true,
                                    include_history: false,
                                })
                                .await
                                .unwrap_or(StoredThread {
                                    history: None,
                                    ..stored_thread
                                })
                        };
                    // Starting the resumed runtime can refresh the store before the response is
                    // assembled. Resume itself must not count as user activity, so preserve the
                    // timestamps observed by the initial read.
                    stored_thread.updated_at = source_updated_at;
                    stored_thread.recency_at = source_recency_at;
                    Ok(thread_from_stored_thread(
                        stored_thread,
                        &self.config.cwd,
                    )
                    .0)
                } else {
                    match self
                        .thread_store
                        .read_thread(StoreReadThreadParams {
                            thread_id: resumed.conversation_id,
                            include_archived: true,
                            include_history: false,
                        })
                        .await
                    {
                        Ok(stored_thread) => Ok(thread_from_stored_thread(
                            stored_thread,
                            &self.config.cwd,
                        )
                        .0),
                        Err(read_err) => {
                            Err(format!("failed to read thread from store: {read_err}"))
                        }
                    }
                }
            }
            ResumeResponseHistory::Forked { preview, .. } => {
                let mut thread = build_thread_from_snapshot(
                    thread_id,
                    session_id.clone(),
                    &config_snapshot,
                    rollout_path.map(Into::into),
                    thread.fallback_metadata_timestamps(),
                );
                thread.preview = preview.clone();
                Ok(thread)
            }
            ResumeResponseHistory::Resumed(
                InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_),
            ) => Err(format!(
                "failed to build resume response for thread {thread_id}: initial history missing"
            )),
        };
        let mut thread = thread?;
        thread.id = thread_id.to_string();
        thread.session_id = session_id;
        thread.path = rollout_path.map(Path::to_path_buf);
        apply_live_subagent_model(&mut thread, &config_snapshot);
        let token_usage_snapshot = match (include_turns, &mut *response_history) {
            (true, ResumeResponseHistory::Resumed(history)) => {
                // Resumed history shares its rollout Vec through Arc. Preserve
                // token replay semantics without reducing it on an async worker.
                let history = history.clone();
                let (prepared_thread, snapshot) = tokio::task::spawn_blocking(move || {
                    let mut thread = thread;
                    let snapshot = crate::request_processors::thread_lifecycle::populate_thread_turns_from_history_with_token_usage(
                        &mut thread,
                        history.get_rollout_items(),
                        /*active_turn*/ None,
                    );
                    (thread, snapshot)
                })
                .await
                .map_err(|error| format!("thread resume history task failed: {error}"))?;
                thread = prepared_thread;
                snapshot
            }
            (
                true,
                ResumeResponseHistory::Forked {
                    turns,
                    token_usage_snapshot,
                    ..
                },
            ) => {
                thread.turns = turns.take().unwrap_or_default();
                token_usage_snapshot.take().map(|snapshot| *snapshot)
            }
            (false, _) => None,
        };
        if matches!(response_history, ResumeResponseHistory::Forked { .. }) {
            self.attach_thread_name(thread_id, &mut thread).await;
        }
        Ok((thread, token_usage_snapshot))
    }
}

fn thread_store_resume_read_error(err: ThreadStoreError) -> JSONRPCErrorError {
    match err {
        ThreadStoreError::InvalidRequest { message } => invalid_request(message),
        ThreadStoreError::Unsupported { operation } => {
            unsupported_thread_store_operation(operation)
        }
        ThreadStoreError::ThreadNotFound { thread_id } => thread_invalid_request(
            format!("no rollout found for thread id {thread_id}"),
            ThreadErrorReason::NotFound,
        ),
        err @ ThreadStoreError::RolloutNotMaterialized { .. } => {
            thread_invalid_request(err.to_string(), ThreadErrorReason::NotMaterialized)
        }
        err => internal_error(format!("failed to read thread: {err}")),
    }
}

pub(super) fn resume_parent_dependency(error: &JSONRPCErrorError) -> Option<ThreadId> {
    let data = error.data.as_ref()?;
    let classified: ThreadErrorData = serde_json::from_value(data.clone()).ok()?;
    if classified.reason != ThreadErrorReason::ParentNotLoaded {
        return None;
    }
    ThreadId::from_string(data.get("parentThreadId")?.as_str()?).ok()
}
