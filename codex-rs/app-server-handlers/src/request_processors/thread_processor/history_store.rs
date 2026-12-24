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
use crate::thread_state::PreparedTurnIndex;
use tokio::sync::OnceCell;

const MAX_FALLBACK_HISTORY_PROJECTIONS: usize = 8;

pub(super) type HistoryProjection = Arc<Mutex<ThreadState>>;
type SharedHistoryProjection = Arc<OnceCell<HistoryProjection>>;

pub(super) struct FallbackHistoryProjection {
    pub(super) thread_id: ThreadId,
    revision: u64,
    pub(super) projection: SharedHistoryProjection,
}

#[derive(Clone, Copy)]
pub(super) enum HistoryPageKind {
    Turns,
    Items,
}

impl HistoryPageKind {
    fn operation(self) -> &'static str {
        match self {
            Self::Turns => "thread/turns/list",
            Self::Items => "thread/items/list",
        }
    }
}

fn history_changed() -> JSONRPCErrorError {
    invalid_request("thread history changed during pagination; retry the request")
}

fn check_page_listener(state: &ThreadState, generation: Option<u64>) -> Result<(), JSONRPCErrorError> {
    if let Some(generation) = generation
        && (state.listener_generation != generation
            || !state.listener_active()
            || state.has_pending_rollback())
    {
        return Err(history_changed());
    }
    Ok(())
}

impl ThreadRequestProcessor {
    pub(super) async fn indexed_history_page<P>(
        &self,
        thread_id: ThreadId,
        kind: HistoryPageKind,
        existing: Option<(HistoryProjection, u64)>,
        read: impl Fn(&ThreadState) -> Result<Option<P>, ()>,
    ) -> Result<P, JSONRPCErrorError> {
        let (thread_state, listener_generation) = match existing {
            Some((state, generation)) => (state, Some(generation)),
            None => {
                let state = self.versioned_history_projection(thread_id, kind)
                    .await?
                    .unwrap_or_default();
                (state, None)
            }
        };
        let page = |state: &ThreadState| {
            read(state).map_err(|()| invalid_request(match kind {
                HistoryPageKind::Turns => "invalid cursor: anchor turn is no longer present",
                HistoryPageKind::Items => "invalid cursor: anchor item is no longer present",
            }))
        };
        let history_generation = {
            let state = thread_state.lock().await;
            check_page_listener(&state, listener_generation)?;
            if let Some(page) = page(&state)? {
                return Ok(page);
            }
            state.turn_index_history_generation()
        };

        // Project without the listener lock. Recheck ownership before seeding
        // and take the page in the same critical section as the commit.
        let prepared = self.prepare_history_index(thread_id, kind).await?;
        let mut state = thread_state.lock().await;
        check_page_listener(&state, listener_generation)?;
        let projection_error = prepared.as_ref().err().map(ToString::to_string);
        state
            .try_seed_prepared_turn_index(prepared, history_generation)
            .map_err(|()| match projection_error {
                Some(message) if state.history_seed_is_current(history_generation) => internal_error(message),
                _ => history_changed(),
            })?;
        page(&state)?.ok_or_else(|| internal_error(match kind {
            HistoryPageKind::Turns => "seeded turn index was not initialized",
            HistoryPageKind::Items => "seeded item index was not initialized",
        }))
    }

    async fn prepare_history_index(
        &self,
        thread_id: ThreadId,
        kind: HistoryPageKind,
    ) -> Result<std::io::Result<PreparedTurnIndex>, JSONRPCErrorError> {
        let history = self
            .load_thread_list_history(thread_id, kind)
            .await
            .map_err(thread_read_view_error)?;
        // The state owner handles projection errors alongside generation races.
        tokio::task::spawn_blocking(move || ThreadState::prepare_turn_index(&history))
            .await
            .map_err(|error| internal_error(format!("thread history projection failed: {error}")))
    }

    // Only stores that can name immutable history generations may share
    // fallback projections across requests. In-flight pages own their chosen
    // snapshot; new pages re-read the revision before using any cached index.
    async fn versioned_history_projection(
        &self,
        thread_id: ThreadId,
        kind: HistoryPageKind,
    ) -> Result<Option<HistoryProjection>, JSONRPCErrorError> {
        let Ok(Some(revision)) = self.thread_store.history_revision(thread_id).await else {
            // Preserve the underlying read's error classification and live
            // fallback when revision discovery is unavailable.
            return Ok(None);
        };
        self.history_projection_at_revision(thread_id, kind, revision)
            .await
            .map(Some)
    }

    pub(super) async fn history_projection_at_revision(
        &self,
        thread_id: ThreadId,
        kind: HistoryPageKind,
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
                let prepared = self.prepare_history_index(thread_id, kind).await?;
                if self.thread_store.history_revision(thread_id).await.ok().flatten()
                    != Some(revision)
                {
                    return Err(history_changed());
                }
                let mut state = ThreadState::default();
                let seed_generation = state.turn_index_history_generation();
                let index = prepared.map_err(|error| internal_error(error.to_string()))?;
                state
                    .try_seed_prepared_turn_index(Ok(index), seed_generation)
                    .map_err(|()| history_changed())?;
                Ok::<_, JSONRPCErrorError>(Arc::new(Mutex::new(state)))
            })
            .await?;
        Ok(Arc::clone(projection))
    }

    async fn load_thread_list_history(
        &self,
        thread_id: ThreadId,
        kind: HistoryPageKind,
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
                return Err(thread_list_history_load_error(thread_id, kind, err));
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
            .map_err(|err| thread_list_history_load_error(thread_id, kind, err))
    }
}

pub(super) fn thread_list_history_load_error(
    thread_id: ThreadId,
    kind: HistoryPageKind,
    err: ThreadStoreError,
) -> ThreadReadViewError {
    let operation = kind.operation();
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
