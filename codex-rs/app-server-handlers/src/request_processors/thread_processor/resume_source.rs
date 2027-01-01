use super::ParsedThreadId;
use super::ThreadRequestProcessor;
use super::pages::build_thread_resume_initial_turns_page_from_history;
use super::projection::apply_live_subagent_model;
use super::projection::thread_from_stored_thread;
use super::read::thread_not_read;
use super::thread_invalid_request;
use codex_app_server_protocol_types::ThreadErrorData;
use codex_app_server_protocol_types::ThreadErrorReason;
use crate::request_processors::Arc;
use crate::request_processors::CodexErr;
use crate::request_processors::CodexThread;
use crate::request_processors::InitialHistory;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Path;
use crate::request_processors::PathBuf;
use crate::request_processors::Result;
use crate::request_processors::ResumedHistory;
use crate::request_processors::StoreReadThreadParams;
use crate::request_processors::StoredThread;
use crate::request_processors::Thread;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadResumeInitialTurnsPageParams;
use crate::request_processors::ThreadStoreError;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::path_utils;
use crate::request_processors::thread_lifecycle::history_task_failed;
use crate::request_processors::token_usage_replay::TokenUsageReplaySnapshot;
use crate::request_serialization::THREAD_PATH_ADMISSION_TIMED_OUT;
use crate::request_serialization::THREAD_PATH_PREPARATION_TIMED_OUT;
use codex_core::missing_persisted_history;


pub(super) fn prepare_resume_response_history(
    thread_history: InitialHistory,
    include_turns: bool,
    initial_turns_page: Option<&ThreadResumeInitialTurnsPageParams>,
) -> Result<
    (InitialHistory, Option<codex_app_server_protocol_types::TurnsPage>),
    JSONRPCErrorError,
> {
    if include_turns || initial_turns_page.is_some() {
        codex_rollout::ensure_rollout_source_integrity(thread_history.get_rollout_items())
            .map_err(|error| internal_error(error.to_string()))?;
    }
    // The cold resume already owns an integrity-checked snapshot. Building
    // its opening page through the store would reread the entire rollout
    // and seed an index that runtime attachment immediately replaces.
    // Keep the page on the same snapshot as the resumed runtime; the
    // caller still revalidates persisted metadata before attachment.
    let prepared_initial_turns_page = initial_turns_page
        .filter(|_| !include_turns)
        .map(|params| {
            build_thread_resume_initial_turns_page_from_history(thread_history.get_rollout_items(), params)
        })
        .transpose()?;
    Ok((thread_history, prepared_initial_turns_page))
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
        .map_err(|_| invalid_request(THREAD_PATH_ADMISSION_TIMED_OUT))?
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
            .map_err(|_| invalid_request(THREAD_PATH_PREPARATION_TIMED_OUT))?
            .map_err(|error| internal_error(format!("thread path preparation failed: {error}")))?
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
            Err(err @ (ThreadStoreError::ThreadNotFound { .. }
                | ThreadStoreError::RolloutNotMaterialized { .. })) => {
                let thread_id = match &err {
                    ThreadStoreError::ThreadNotFound { thread_id } => *thread_id,
                    _ => match path {
                        Some(path) => self.thread_store.thread_id_at_rollout_path(path.clone())
                            .await.map_err(thread_store_resume_read_error)?,
                        None => thread_id.required()?,
                    },
                };
                let Ok(thread) = self.thread_manager.get_thread(thread_id).await else {
                    return Err(thread_store_resume_read_error(err));
                };
                if !thread.is_running()
                    || path.is_some_and(|path| !thread.rollout_path().is_some_and(|active_path| {
                        self.resume_rollout_paths_match(path, &active_path)
                    }))
                {
                    return Err(thread_store_resume_read_error(err));
                }

                // Explicit reattachment needs an authoritative history snapshot even
                // before the first turn. Settle the existing writer, never create a
                // replacement runtime or synthesize empty history on a failed read.
                // The recorder refuses to recreate a vanished materialized file.
                thread.persist_for_reattachment()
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
                internal_error(missing_persisted_history(&thread_id))
            })?;
        Ok(InitialHistory::Resumed(ResumedHistory {
            conversation_id: thread_id,
            history: Arc::new(history.items),
            rollout_path: stored_thread.rollout_path.clone(),
            diagnostic_origins: history.diagnostic_origins,
        }))
    }

    pub(super) async fn read_stored_thread_for_new_fork(
        &self,
        thread_id: ThreadId,
    ) -> Result<StoredThread, JSONRPCErrorError> {
        self.thread_store
            .read_thread(StoreReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: false,
            })
            .await
            .map_err(thread_store_resume_read_error)
    }

    pub(super) async fn load_thread_from_resume_source(
        &self,
        thread_id: ThreadId,
        thread: &CodexThread,
        response_history: &InitialHistory,
        rollout_path: Option<&Path>,
        resume_source_thread: StoredThread,
        include_turns: bool,
    ) -> std::result::Result<(Thread, Option<TokenUsageReplaySnapshot>), String> {
        let config_snapshot = thread.config_snapshot().await;
        let session_id = thread.session_configured().session_id.to_string();
        let current = if let Some(rollout_path) = resume_source_thread.rollout_path.clone() {
            self.thread_store
                .read_thread_by_rollout_path(
                    rollout_path,
                    /*include_archived*/ true,
                    /*include_history*/ false,
                )
                .await
        } else {
            self.thread_store
                .read_thread(StoreReadThreadParams {
                    thread_id: resume_source_thread.thread_id,
                    include_archived: true,
                    include_history: false,
                })
                .await
        };
        // Starting the resumed runtime can refresh the store before the response is
        // assembled. Resume itself must not count as user activity, so preserve the
        // timestamps observed by the initial read.
        let stored_thread = StoredThread {
            updated_at: resume_source_thread.updated_at,
            recency_at: resume_source_thread.recency_at,
            ..current.unwrap_or(StoredThread { history: None, ..resume_source_thread })
        };
        let (mut thread, _) = thread_from_stored_thread(stored_thread, &self.config.cwd);
        thread.id = thread_id.to_string();
        thread.session_id = session_id;
        thread.path = rollout_path.map(Path::to_path_buf);
        apply_live_subagent_model(&mut thread, &config_snapshot);
        if !include_turns {
            return Ok((thread, None));
        }
        // Resumed history shares its rollout Vec through Arc. Preserve
        // token replay semantics without reducing it on an async worker.
        let history = response_history.clone();
        tokio::task::spawn_blocking(move || {
            let snapshot = crate::request_processors::thread_lifecycle::populate_thread_turns_from_history_with_token_usage(
                &mut thread,
                history.get_rollout_items(),
            );
            (thread, snapshot)
        })
        .await
        .map_err(|error| history_task_failed(&error))
    }
}

pub(super) fn rollout_not_found(thread_id: &impl std::fmt::Display) -> String {
    format!("no rollout found for thread id {thread_id}")
}

fn thread_store_resume_read_error(err: ThreadStoreError) -> JSONRPCErrorError {
    match err {
        ThreadStoreError::InvalidRequest { message } => invalid_request(message),
        ThreadStoreError::ThreadNotFound { thread_id } => thread_invalid_request(
            rollout_not_found(&thread_id),
            ThreadErrorReason::NotFound,
        ),
        err @ ThreadStoreError::RolloutNotMaterialized { .. } => {
            thread_invalid_request(err.to_string(), ThreadErrorReason::NotMaterialized)
        }
        err => internal_error(thread_not_read(&err)),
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

pub(super) fn resume_failed(err: &impl std::fmt::Display) -> String {
    format!("error resuming thread: {err}")
}

/// `resume_parent_dependency` reads the parent back from this error.
pub(super) fn parent_not_loaded_error(err: &CodexErr, parent_id: ThreadId) -> JSONRPCErrorError {
    let mut error = thread_invalid_request(
        resume_failed(&err),
        ThreadErrorReason::ParentNotLoaded,
    );
    if let Some(serde_json::Value::Object(data)) = error.data.as_mut() {
        data.insert("parentThreadId".to_string(), serde_json::json!(parent_id));
    }
    error
}
