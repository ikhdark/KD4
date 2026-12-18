use super::ThreadRequestProcessor;
use super::read::ThreadReadViewError;
use super::read::thread_read_view_error;
use codex_app_server_protocol_types::ThreadErrorReason;
use crate::request_processors::Arc;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Mutex;
use crate::request_processors::Result;
use crate::request_processors::RolloutItem;
use crate::request_processors::StoreReadThreadParams;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadState;
use crate::request_processors::ThreadStore;
use crate::request_processors::ThreadStoreError;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use tokio::sync::OnceCell;

const MAX_FALLBACK_HISTORY_PROJECTIONS: usize = 8;

pub(super) type HistoryProjection = Arc<Mutex<ThreadState>>;
type SharedHistoryProjection = Arc<OnceCell<HistoryProjection>>;

pub(super) struct FallbackHistoryProjection {
    pub(super) thread_id: ThreadId,
    revision: u64,
    pub(super) projection: SharedHistoryProjection,
}

impl ThreadRequestProcessor {
    pub(super) async fn fallback_history_state(
        &self,
        thread_id: ThreadId,
        operation: &'static str,
        existing: Option<(HistoryProjection, u64)>,
    ) -> Result<(HistoryProjection, Option<u64>), JSONRPCErrorError> {
        if let Some((state, generation)) = existing {
            return Ok((state, Some(generation)));
        }
        let state = self.versioned_history_projection(thread_id, operation)
            .await?
            .unwrap_or_default();
        Ok((state, None))
    }

    // Only stores that can name immutable history generations may share
    // fallback projections across requests. In-flight pages own their chosen
    // snapshot; new pages re-read the revision before using any cached index.
    async fn versioned_history_projection(
        &self,
        thread_id: ThreadId,
        operation: &'static str,
    ) -> Result<Option<HistoryProjection>, JSONRPCErrorError> {
        let Ok(Some(revision)) = self.thread_store.history_revision(thread_id).await else {
            // Preserve the underlying read's error classification and live
            // fallback when revision discovery is unavailable.
            return Ok(None);
        };
        self.history_projection_at_revision(thread_id, operation, revision)
            .await
            .map(Some)
    }

    pub(super) async fn history_projection_at_revision(
        &self,
        thread_id: ThreadId,
        operation: &'static str,
        revision: u64,
    ) -> Result<HistoryProjection, JSONRPCErrorError> {
        let (projection, evicted) = {
            let mut cache = self.fallback_history_projections.lock().await;
            if let Some(position) = cache
                .iter()
                .position(|entry| entry.thread_id == thread_id && entry.revision == revision)
            {
                let Some(entry) = cache.remove(position) else {
                    unreachable!("located cache entry");
                };
                let projection = Arc::clone(&entry.projection);
                cache.push_back(entry);
                (projection, None)
            } else {
                let projection = SharedHistoryProjection::default();
                let evicted = if cache.len() >= MAX_FALLBACK_HISTORY_PROJECTIONS {
                    cache.pop_front()
                } else {
                    None
                };
                cache.push_back(FallbackHistoryProjection {
                    thread_id,
                    revision,
                    projection: Arc::clone(&projection),
                });
                (projection, evicted)
            }
        };
        // A large evicted projection need not be destroyed under cache admission.
        drop(evicted);
        let projection = projection
            .get_or_try_init(|| async {
                let history = self
                    .load_thread_list_history(thread_id, operation)
                    .await
                    .map_err(thread_read_view_error)?;
                let prepared = tokio::task::spawn_blocking(move || {
                    ThreadState::prepare_turn_index(&history)
                })
                .await
                .map_err(|error| internal_error(format!("thread history projection failed: {error}")))?;
                let changed = || invalid_request(
                    "thread history changed during pagination; retry the request",
                );
                if self.thread_store.history_revision(thread_id).await.ok().flatten()
                    != Some(revision)
                {
                    return Err(changed());
                }
                let mut state = ThreadState::default();
                let seed_generation = state.turn_index_history_generation();
                state
                    .try_seed_prepared_turn_index(prepared, seed_generation)
                    .map_err(|()| changed())?;
                Ok::<_, JSONRPCErrorError>(Arc::new(Mutex::new(state)))
            })
            .await?;
        Ok(Arc::clone(projection))
    }

    pub(super) async fn load_thread_list_history(
        &self,
        thread_id: ThreadId,
        operation: &'static str,
    ) -> Result<Vec<RolloutItem>, ThreadReadViewError> {
        match self
            .thread_store
            .read_thread(StoreReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: true,
            })
            .await
        {
            Ok(stored_thread) => {
                let history = stored_thread.history.ok_or_else(|| {
                    ThreadReadViewError::Internal(format!(
                        "thread store did not return history for thread {thread_id}"
                    ))
                })?;
                codex_rollout::ensure_rollout_source_integrity(&history.items)
                    .map_err(|error| ThreadReadViewError::Internal(error.to_string()))?;
                return Ok(history.items);
            }
            Err(ThreadStoreError::ThreadNotFound {
                thread_id: missing_thread_id,
            }) if missing_thread_id == thread_id => {}
            Err(err @ ThreadStoreError::RolloutNotMaterialized { .. }) => {
                return Err(thread_list_history_load_error(thread_id, operation, err));
            }
            Err(ThreadStoreError::InvalidRequest { message }) => {
                return Err(ThreadReadViewError::InvalidRequest(message));
            }
            Err(ThreadStoreError::Unsupported { operation }) => {
                return Err(ThreadReadViewError::Unsupported(operation));
            }
            Err(err) => {
                return Err(ThreadReadViewError::Internal(format!(
                    "failed to read thread: {err}"
                )));
            }
        }

        let thread = self
            .thread_manager
            .get_thread(thread_id)
            .await
            .map_err(|_| ThreadReadViewError::ClassifiedInvalidRequest {
                message: format!("thread not loaded: {thread_id}"),
                reason: ThreadErrorReason::NotLoaded,
            })?;
        thread
            .load_history(/*include_archived*/ true)
            .await
            .and_then(|history| {
                codex_rollout::ensure_rollout_source_integrity(&history.items).map_err(
                    |error| ThreadStoreError::Conflict {
                        message: error.to_string(),
                    },
                )?;
                Ok(history.items)
            })
            .map_err(|err| thread_list_history_load_error(thread_id, operation, err))
    }
}

pub(super) fn thread_list_history_load_error(
    thread_id: ThreadId,
    operation: &'static str,
    err: ThreadStoreError,
) -> ThreadReadViewError {
    match err {
        ThreadStoreError::RolloutNotMaterialized { .. } => {
            ThreadReadViewError::ClassifiedInvalidRequest {
                message: format!(
                    "thread {thread_id} is not materialized yet; {operation} is unavailable before first user message"
                ),
                reason: ThreadErrorReason::NotMaterialized,
            }
        }
        ThreadStoreError::ThreadNotFound { .. } => ThreadReadViewError::ClassifiedInvalidRequest {
            message: format!(
                "thread {thread_id} was not found; check the thread ID and selected session store before retrying {operation}"
            ),
            reason: ThreadErrorReason::NotFound,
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
