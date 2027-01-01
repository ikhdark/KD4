use super::ThreadRequestProcessor;
use super::read::ThreadReadViewError;
use super::read::thread_not_read;
use super::read::thread_read_view_error;
use super::super::thread_access::thread_not_loaded;
use codex_app_server_protocol_projection::HistoryPageError;
use codex_app_server_protocol_types::ThreadErrorReason;
use crate::request_processors::Arc;
use crate::request_processors::Duration;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Mutex;
use crate::request_processors::Result;
use crate::request_processors::RolloutItem;
use crate::request_processors::StoreReadThreadParams;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadState;
use crate::request_processors::ThreadStoreError;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::thread_state::PreparedTurnIndex;

pub(super) type HistoryProjection = Arc<Mutex<ThreadState>>;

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

/// How often a page is taken again after its history changed underneath.
pub(super) const MAX_HISTORY_READS: u32 = 4;

/// The pause before the next read, which lets a rollback in progress finish.
pub(super) fn history_read_pause(reads: u32) -> Duration {
    Duration::from_millis(50) * 4_u32.pow(reads.saturating_sub(1))
}

enum PageFailure {
    /// The listener was replaced, the thread unloaded or a rollback is pending.
    HistoryChanged,
    Failed(JSONRPCErrorError),
}

impl From<JSONRPCErrorError> for PageFailure {
    fn from(error: JSONRPCErrorError) -> Self {
        Self::Failed(error)
    }
}

fn check_page_listener(state: &ThreadState, generation: Option<u64>) -> Result<(), PageFailure> {
    if let Some(generation) = generation
        && (state.listener_generation != generation
            || !state.listener_active()
            || state.has_pending_rollback())
    {
        return Err(PageFailure::HistoryChanged);
    }
    Ok(())
}

pub(super) fn history_projection_failed(error: &impl std::fmt::Display) -> String {
    format!("thread history projection failed: {error}")
}

impl ThreadRequestProcessor {
    pub(super) async fn indexed_history_page<P>(
        &self,
        thread_id: ThreadId,
        kind: HistoryPageKind,
        existing: Option<(HistoryProjection, u64)>,
        read: impl Fn(&ThreadState) -> Result<Option<P>, HistoryPageError>,
    ) -> Result<P, JSONRPCErrorError> {
        let mut existing = existing;
        let mut reads = 1;
        loop {
            match self.read_history_page(thread_id, kind, existing, &read).await {
                Ok(page) => return Ok(page),
                Err(PageFailure::Failed(error)) => return Err(error),
                Err(PageFailure::HistoryChanged) if reads >= MAX_HISTORY_READS => {
                    return Err(history_changed());
                }
                Err(PageFailure::HistoryChanged) => {}
            }
            tokio::time::sleep(history_read_pause(reads)).await;
            reads += 1;
            existing = self.live_history_state(thread_id).await;
        }
    }

    async fn read_history_page<P>(
        &self,
        thread_id: ThreadId,
        kind: HistoryPageKind,
        existing: Option<(HistoryProjection, u64)>,
        read: &impl Fn(&ThreadState) -> Result<Option<P>, HistoryPageError>,
    ) -> Result<P, PageFailure> {
        let (thread_state, listener_generation) = match existing {
            Some((state, generation)) => (state, Some(generation)),
            None => (HistoryProjection::default(), None),
        };
        let page = |state: &ThreadState| {
            read(state).map_err(|error| invalid_request(error.to_string()))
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
                Some(message) if state.history_seed_is_current(history_generation) => {
                    PageFailure::Failed(internal_error(message))
                }
                _ => PageFailure::HistoryChanged,
            })?;
        let page = page(&state)?.ok_or_else(|| internal_error(match kind {
            HistoryPageKind::Turns => "seeded turn index was not initialized",
            HistoryPageKind::Items => "seeded item index was not initialized",
        }))?;
        Ok(page)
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
            .map_err(|error| internal_error(history_projection_failed(&error)))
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
            Err(err) => {
                return Err(ThreadReadViewError::Internal(thread_not_read(&err)));
            }
        }

        let thread = self
            .thread_manager
            .get_thread(thread_id)
            .await
            .map_err(|_| ThreadReadViewError::ClassifiedInvalidRequest {
                message: thread_not_loaded(&thread_id),
                reason: ThreadErrorReason::NotLoaded,
            })?;
        let history = match thread.load_history(/*include_archived*/ true).await {
            // The store never knew this live thread, so nothing was recorded yet.
            Err(ThreadStoreError::RolloutNotMaterialized { .. }) => return Ok(Vec::new()),
            history => history,
        };
        history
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

pub(super) fn history_not_loaded(thread_id: &impl std::fmt::Display, err: &impl std::fmt::Display) -> String {
    format!("failed to load thread history for thread {thread_id}: {err}")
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
        err => ThreadReadViewError::Internal(history_not_loaded(&thread_id, &err)),
    }
}
