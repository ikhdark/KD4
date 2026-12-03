use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;

use chrono::DateTime;
use chrono::Utc;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::DiagnosticOrigins;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::SessionContextWindow;
use codex_protocol::protocol::SessionMeta;
use codex_protocol::protocol::SessionMetaLine;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadSource;
use codex_rollout::DiagnosticOriginSource;
use codex_rollout::is_persisted_rollout_item;

use crate::AppendThreadItemsParams;
use crate::ArchiveThreadParams;
use crate::CreateThreadParams;
use crate::DeleteThreadParams;
use crate::ListThreadsParams;
use crate::LoadThreadHistoryParams;
use crate::ReadThreadByRolloutPathParams;
use crate::ReadThreadParams;
use crate::ResumeThreadParams;
use crate::StoredThread;
use crate::StoredThreadHistory;
use crate::ThreadGitInfoOrigin;
use crate::ThreadMetadataPatch;
use crate::ThreadPersistenceMetadata;
use crate::ThreadPage;
use crate::ThreadRelationFilter;
use crate::ThreadStore;
use crate::ThreadStoreError;
use crate::ThreadStoreFuture;
use crate::ThreadStoreResult;
use crate::UpdateThreadMetadataParams;
use crate::error::reject_paginated_history_mode;
use crate::types::canonical_history_mode_from_rollout_items;

static IN_MEMORY_THREAD_STORES: OnceLock<Mutex<HashMap<String, Arc<InMemoryThreadStore>>>> =
    OnceLock::new();

fn stores() -> &'static Mutex<HashMap<String, Arc<InMemoryThreadStore>>> {
    IN_MEMORY_THREAD_STORES.get_or_init(|| Mutex::new(HashMap::new()))
}


fn stores_guard() -> MutexGuard<'static, HashMap<String, Arc<InMemoryThreadStore>>> {
    match stores().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Recorded call counts for [`InMemoryThreadStore`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InMemoryThreadStoreCalls {
    pub create_thread: usize,
    pub resume_thread: usize,
    pub append_items_requests: usize,
    pub append_items: usize,
    pub append_items_ordered: usize,
    /// Appends that arrived through the owned [`AppendThreadItemsParams`] API.
    pub append_owned_item_batches: usize,
    /// Appends that arrived through the borrowed already-filtered API.
    pub append_borrowed_item_batches: usize,
    /// Rollout items copied out of owned requests (now zero with in-place filtering).
    pub owned_items_copied: usize,
    pub persist_thread: usize,
    pub flush_thread: usize,
    pub shutdown_thread: usize,
    pub discard_thread: usize,
    pub load_history: usize,
    pub read_thread: usize,
    pub read_thread_with_history: usize,
    pub read_thread_by_rollout_path: usize,
    pub list_threads: usize,
    pub update_thread_metadata: usize,
    pub archive_thread: usize,
    pub unarchive_thread: usize,
    pub delete_thread: usize,
}

/// In-memory [`ThreadStore`] implementation for tests and debug configs.
///
/// Test and debug configs can select this store by id, letting tests exercise
/// config-driven non-local persistence without requiring the real remote gRPC
/// service.
#[derive(Default)]
pub struct InMemoryThreadStore {
    state: tokio::sync::Mutex<InMemoryThreadStoreState>,
}

#[derive(Default)]
struct InMemoryThreadStoreState {
    calls: InMemoryThreadStoreCalls,
    created_threads: HashMap<ThreadId, Arc<CreatedThread>>,
    histories: HashMap<ThreadId, Arc<HistoryBatch>>,
    last_history_revision: u64,
    metadata_updates: HashMap<ThreadId, ThreadMetadataPatch>,
    rollout_paths: HashMap<PathBuf, ThreadId>,
}

/// A compact creation record whose allocation also identifies an incarnation
/// across append preparation. History owns the startup-only payloads.
struct CreatedThread {
    session_id: SessionId,
    extra_config: Option<crate::ExtraConfig>,
    forked_from_id: Option<ThreadId>,
    parent_thread_id: Option<ThreadId>,
    source: SessionSource,
    thread_source: Option<ThreadSource>,
    history_mode: ThreadHistoryMode,
    metadata: ThreadPersistenceMetadata,
}

// Appends publish immutable batches, so a reader can capture the exact history and
// metadata under the same guard without cloning any rollout items under that guard.
struct HistoryBatch {
    previous: Option<Arc<Self>>,
    revision: Option<u64>,
    start: usize,
    items: Vec<RolloutItem>,
    diagnostic_origins: DiagnosticOrigins,
}

impl HistoryBatch {
    fn end(&self) -> usize {
        self.start + self.items.len()
    }
}

impl Drop for HistoryBatch {
    fn drop(&mut self) {
        // Release an unshared suffix iteratively rather than recursing once per append.
        let mut previous = self.previous.take();
        while let Some(batch) = previous {
            let Some(mut batch) = Arc::into_inner(batch) else {
                break;
            };
            previous = batch.previous.take();
        }
    }
}

impl InMemoryThreadStoreState {
    fn register_rollout_path(&mut self, path: &Path, thread_id: ThreadId) -> ThreadStoreResult<()> {
        if let Some(&owner) = self.rollout_paths.get(path) {
            if owner != thread_id {
                return Err(ThreadStoreError::Conflict {
                    message: format!("rollout path {} is already registered to thread {owner}", path.display()),
                });
            }
        } else {
            self.rollout_paths.insert(path.to_path_buf(), thread_id);
        }
        Ok(())
    }

    fn created_thread(&self, thread_id: ThreadId) -> ThreadStoreResult<&Arc<CreatedThread>> {
        self.created_threads.get(&thread_id).ok_or(ThreadStoreError::ThreadNotFound { thread_id })
    }

    fn require_same_incarnation(&self, thread_id: ThreadId, previous: &Arc<CreatedThread>) -> ThreadStoreResult<()> {
        if Arc::ptr_eq(self.created_thread(thread_id)?, previous) {
            Ok(())
        } else {
            Err(ThreadStoreError::Conflict {
                message: format!("thread {thread_id} was recreated during append preparation"),
            })
        }
    }

    fn append_history(
        &mut self,
        thread_id: ThreadId,
        items: Vec<RolloutItem>,
        diagnostic_origins: DiagnosticOrigins,
    ) {
        let previous = self.histories.get(&thread_id).cloned();
        let start = previous.as_deref().map_or(0, HistoryBatch::end);
        // Revision allocation and head publication share the history lock. Keep
        // the counter across deletion so recreating a thread never reuses a token.
        let revision = self.last_history_revision.checked_add(1);
        self.last_history_revision = revision.unwrap_or(u64::MAX);
        self.histories.insert(
            thread_id,
            Arc::new(HistoryBatch {
                previous,
                revision,
                start,
                items,
                diagnostic_origins,
            }),
        );
    }
}

fn materialize_history(thread_id: ThreadId, head: Option<&HistoryBatch>) -> StoredThreadHistory {
    let mut batches = Vec::new();
    let mut current = head;
    while let Some(batch) = current {
        batches.push(batch);
        current = batch.previous.as_deref();
    }
    let mut items = Vec::with_capacity(head.map_or(0, HistoryBatch::end));
    let mut diagnostic_origins = DiagnosticOrigins::new();
    for batch in batches.into_iter().rev() {
        items.extend_from_slice(&batch.items);
        diagnostic_origins.extend(
            batch
                .diagnostic_origins
                .iter()
                .map(|(index, origin)| (batch.start + *index, origin.clone())),
        );
    }
    StoredThreadHistory {
        thread_id,
        items,
        diagnostic_origins,
    }
}

impl InMemoryThreadStore {
    /// Returns the store associated with `id`, creating it if needed.
    pub fn for_id(id: impl Into<String>) -> Arc<Self> {
        let id = id.into();
        let mut stores = stores_guard();
        stores
            .entry(id)
            .or_insert_with(|| Arc::new(Self::default()))
            .clone()
    }

    /// Removes a shared in-memory store for `id`.
    pub fn remove_id(id: &str) -> Option<Arc<Self>> {
        stores_guard().remove(id)
    }

    /// Returns the calls observed by this store.
    pub async fn calls(&self) -> InMemoryThreadStoreCalls {
        self.state.lock().await.calls.clone()
    }


    async fn create_thread(&self, params: CreateThreadParams) -> ThreadStoreResult<()> {
        reject_paginated_history_mode(params.history_mode)?;
        let mut state = self.state.lock().await;
        state.calls.create_thread += 1;
        if state.created_threads.contains_key(&params.thread_id) {
            return Err(ThreadStoreError::Conflict {
                message: format!("thread {} already exists", params.thread_id),
            });
        }
        let created_at = Utc::now();
        let session_meta = SessionMeta {
            session_id: params.session_id,
            id: params.thread_id,
            timestamp: created_at.to_rfc3339(),
            forked_from_id: params.forked_from_id,
            parent_thread_id: params.parent_thread_id,
            cwd: params.metadata.cwd.clone().unwrap_or_default(),
            agent_nickname: params.source.get_nickname(),
            agent_role: params.source.get_agent_role(),
            agent_path: params.source.get_agent_path().map(Into::into),
            originator: params.originator,
            source: params.source.clone(),
            thread_source: params.thread_source.clone(),
            model_provider: Some(params.metadata.model_provider.clone()),
            base_instructions: Some(params.base_instructions),
            dynamic_tools: (!params.dynamic_tools.is_empty()).then_some(params.dynamic_tools),
            selected_capability_roots: params.selected_capability_roots,
            history_mode: params.history_mode,
            multi_agent_version: params.multi_agent_version,
            context_window: Some(SessionContextWindow::new(params.initial_window_id)),
            ..SessionMeta::default()
        };
        state.append_history(
            params.thread_id,
            vec![RolloutItem::SessionMeta(SessionMetaLine {
                meta: session_meta,
                git: None,
            })],
            DiagnosticOrigins::new(),
        );
        state.metadata_updates.insert(
            params.thread_id,
            ThreadMetadataPatch {
                created_at: Some(created_at),
                updated_at: Some(created_at),
                advance_recency_at: Some(created_at),
                agent_nickname: Some(params.source.get_nickname()),
                agent_role: Some(params.source.get_agent_role()),
                agent_path: Some(params.source.get_agent_path().map(Into::into)),
                ..Default::default()
            },
        );
        state.created_threads.insert(params.thread_id, Arc::new(CreatedThread {
            session_id: params.session_id,
            extra_config: params.extra_config,
            forked_from_id: params.forked_from_id,
            parent_thread_id: params.parent_thread_id,
            source: params.source,
            thread_source: params.thread_source,
            history_mode: params.history_mode,
            metadata: params.metadata,
        }));
        Ok(())
    }

    async fn resume_thread(&self, params: ResumeThreadParams) -> ThreadStoreResult<()> {
        let mut state = self.state.lock().await;
        state.calls.resume_thread += 1;
        require_thread(&state, params.thread_id)?;
        let history_mode = params
            .history
            .as_deref()
            .map(Vec::as_slice)
            .map(canonical_history_mode_from_rollout_items)
            .unwrap_or_else(|| history_mode_from_state(&state, params.thread_id));
        reject_paginated_history_mode(history_mode)?;
        if let Some(history) = params.history
            && let Some(RolloutItem::SessionMeta(meta)) = history
                .iter()
                .find(|item| matches!(item, RolloutItem::SessionMeta(_)))
            && meta.meta.id != params.thread_id
        {
            return Err(ThreadStoreError::InvalidRequest {
                message: "resume history belongs to a different thread".to_string(),
            });
        }
        if let Some(rollout_path) = params.rollout_path {
            state.register_rollout_path(&rollout_path, params.thread_id)?;
            state
                .metadata_updates
                .entry(params.thread_id)
                .or_default()
                .rollout_path = Some(rollout_path);
        }
        Ok(())
    }

    async fn append_items_with_ordering(
        &self,
        mut params: AppendThreadItemsParams,
        ordered: bool,
    ) -> ThreadStoreResult<()> {
        if params.items.is_empty() {
            return Ok(());
        }
        let created = {
            let mut state = self.state.lock().await;
            state.calls.append_items_requests += 1;
            state.calls.append_owned_item_batches += 1;
            Arc::clone(state.created_thread(params.thread_id)?)
        };
        params.items.retain(|item| is_persisted_rollout_item(item, created.history_mode));
        let mut state = self.state.lock().await;
        state.require_same_incarnation(params.thread_id, &created)?;
        if params.items.is_empty() {
            return Ok(());
        }
        state.calls.append_items += 1;
        if ordered {
            state.calls.append_items_ordered += 1;
        }
        state.append_history(params.thread_id, params.items, DiagnosticOrigins::new());
        Ok(())
    }

    async fn append_persisted_items_with_ordering(
        &self,
        thread_id: ThreadId,
        items: &[RolloutItem],
        ordered: bool,
        origins: DiagnosticOriginSource,
    ) -> ThreadStoreResult<()> {
        if items.is_empty() {
            return Ok(());
        }
        let created = {
            let mut state = self.state.lock().await;
            state.calls.append_items_requests += 1;
            state.calls.append_borrowed_item_batches += 1;
            Arc::clone(state.created_thread(thread_id)?)
        };
        let stored_items = items.to_vec();
        let mut state = self.state.lock().await;
        state.require_same_incarnation(thread_id, &created)?;
        state.calls.append_items += 1;
        if ordered {
            state.calls.append_items_ordered += 1;
        }
        let mut diagnostic_origins = DiagnosticOrigins::new();
        if !matches!(&origins, DiagnosticOriginSource::Unknown) {
            let timestamp = Utc::now();
            for (index, item) in items.iter().enumerate() {
                if let Some(origin) = origins.origin_for(index, item, timestamp) {
                    diagnostic_origins.insert(index, origin);
                }
            }
        }
        state.append_history(thread_id, stored_items, diagnostic_origins);
        Ok(())
    }

    async fn load_history(
        &self,
        params: LoadThreadHistoryParams,
    ) -> ThreadStoreResult<StoredThreadHistory> {
        let mut state = self.state.lock().await;
        state.calls.load_history += 1;
        let history =
            state
                .histories
                .get(&params.thread_id)
                .cloned()
                .ok_or(ThreadStoreError::ThreadNotFound {
                    thread_id: params.thread_id,
                })?;
        let history_mode = history_mode_from_state(&state, params.thread_id);
        reject_paginated_history_mode(history_mode)?;
        drop(state);
        Ok(materialize_history(params.thread_id, Some(&history)))
    }

    async fn read_thread(&self, params: ReadThreadParams) -> ThreadStoreResult<StoredThread> {
        let mut state = self.state.lock().await;
        state.calls.read_thread += 1;
        if params.include_history {
            state.calls.read_thread_with_history += 1;
            reject_paginated_history_mode(history_mode_from_state(&state, params.thread_id))?;
        }
        read_thread_with_snapshot(state, params.thread_id, params.include_history)
    }

    async fn read_thread_by_rollout_path(
        &self,
        params: ReadThreadByRolloutPathParams,
    ) -> ThreadStoreResult<StoredThread> {
        let mut state = self.state.lock().await;
        state.calls.read_thread_by_rollout_path += 1;
        let Some(thread_id) = state.rollout_paths.get(&params.rollout_path).copied() else {
            return Err(ThreadStoreError::InvalidRequest {
                message: format!(
                    "in-memory thread store does not know rollout path {}",
                    params.rollout_path.display()
                ),
            });
        };
        if params.include_history {
            reject_paginated_history_mode(history_mode_from_state(&state, thread_id))?;
        }
        read_thread_with_snapshot(state, thread_id, params.include_history)
    }

    async fn list_threads(&self, params: ListThreadsParams) -> ThreadStoreResult<ThreadPage> {
        if params.project_id.is_some() {
            return Err(ThreadStoreError::Unsupported {
                operation: "projects",
            });
        }
        if params.cursor.is_some() {
            return Err(ThreadStoreError::Unsupported {
                operation: "in_memory_thread_list_pagination",
            });
        }
        if params.storage_mode != crate::ThreadListStorageMode::PreferStateDb {
            return Err(ThreadStoreError::Unsupported {
                operation: "in_memory_thread_list_storage_mode",
            });
        }
        let mut state = self.state.lock().await;
        state.calls.list_threads += 1;
        let mut page = ThreadPage {
            items: Vec::new(),
            next_cursor: None,
            backwards_cursor: None,
            item_backwards_cursors: HashMap::new(),
        };
        if params.archived {
            return Ok(page);
        }

        let descendants = match params.relation_filter.as_ref() {
            Some(ThreadRelationFilter::DescendantsOf(ancestor_thread_id)) => {
                Some(descendants_of(&state, *ancestor_thread_id))
            }
            _ => None,
        };
        let mut matching_ids = Vec::new();
        for (&thread_id, created) in &state.created_threads {
            if let Some(ThreadRelationFilter::DirectChildrenOf(parent_thread_id)) =
                params.relation_filter.as_ref()
                && created.parent_thread_id != Some(*parent_thread_id)
            {
                continue;
            }
            if descendants
                .as_ref()
                .is_some_and(|descendants| !descendants.contains(&thread_id))
            {
                continue;
            }
            let metadata = state.metadata_updates.get(&thread_id);
            if !ListingFields::new(created, metadata).matches(&params) {
                continue;
            }
            if matching_ids.len() == params.page_size {
                return Err(ThreadStoreError::Unsupported {
                    operation: "in_memory_thread_list_pagination",
                });
            }
            matching_ids.push(thread_id);
        }
        page.items = matching_ids
            .into_iter()
            .map(|thread_id| stored_thread_from_state(&state, thread_id))
            .collect::<ThreadStoreResult<Vec<_>>>()?;
        drop(state);
        page.items.sort_by(|left, right| {
            let timestamp = |thread: &StoredThread| match params.sort_key {
                crate::ThreadSortKey::CreatedAt => thread.created_at,
                crate::ThreadSortKey::UpdatedAt => thread.updated_at,
                crate::ThreadSortKey::RecencyAt => thread.recency_at,
            };
            let order = timestamp(left)
                .cmp(&timestamp(right))
                .then_with(|| left.thread_id.cmp(&right.thread_id));
            match params.sort_direction {
                crate::SortDirection::Asc => order,
                crate::SortDirection::Desc => order.reverse(),
            }
        });
        Ok(page)
    }

    async fn apply_metadata_patch(
        &self,
        mut params: UpdateThreadMetadataParams,
    ) -> ThreadStoreResult<tokio::sync::MutexGuard<'_, InMemoryThreadStoreState>> {
        if params.patch.project_id.is_some() {
            return Err(ThreadStoreError::Unsupported {
                operation: "projects",
            });
        }
        let mut state = self.state.lock().await;
        state.calls.update_thread_metadata += 1;
        require_thread(&state, params.thread_id)?;
        if let Some(path) = params.patch.rollout_path.as_ref() {
            state.register_rollout_path(path, params.thread_id)?;
        }
        let committed = state.metadata_updates.entry(params.thread_id).or_default();
        if let Some(created_at) = params.patch.created_at.or(committed.created_at) {
            if let Some(updated_at) = params.patch.updated_at.as_mut() {
                *updated_at = (*updated_at).max(created_at);
            }
        }
        if let (Some(old), Some(next)) = (&committed.git_info, &mut params.patch.git_info) {
            let origins = &params.patch.git_info_origin;
            if old.sha.is_some() && origins.sha == ThreadGitInfoOrigin::HistoricalFill {
                next.sha = None;
            }
            if old.branch.is_some() && origins.branch == ThreadGitInfoOrigin::HistoricalFill {
                next.branch = None;
            }
            if old.origin_url.is_some() && origins.origin_url == ThreadGitInfoOrigin::HistoricalFill {
                next.origin_url = None;
            }
        }
        committed.merge(params.patch);
        Ok(state)
    }

    async fn delete_thread(&self, params: DeleteThreadParams) -> ThreadStoreResult<()> {
        let mut state = self.state.lock().await;
        state.calls.delete_thread += 1;
        let history = state.histories.remove(&params.thread_id);
        state.created_threads.remove(&params.thread_id);
        state.metadata_updates.remove(&params.thread_id);
        state
            .rollout_paths
            .retain(|_, thread_id| *thread_id != params.thread_id);
        drop(state);
        if history.is_some() {
            Ok(())
        } else {
            Err(ThreadStoreError::ThreadNotFound {
                thread_id: params.thread_id,
            })
        }
    }
}

impl ThreadStore for InMemoryThreadStore {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn create_thread(&self, params: CreateThreadParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(InMemoryThreadStore::create_thread(self, params))
    }

    fn resume_thread(&self, params: ResumeThreadParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(InMemoryThreadStore::resume_thread(self, params))
    }

    fn append_items(&self, params: AppendThreadItemsParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(InMemoryThreadStore::append_items_with_ordering(
            self, params, false,
        ))
    }

    fn append_items_ordered(&self, params: AppendThreadItemsParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(InMemoryThreadStore::append_items_with_ordering(
            self, params, true,
        ))
    }

    fn append_persisted_items<'a>(
        &'a self,
        thread_id: ThreadId,
        items: &'a [RolloutItem],
    ) -> ThreadStoreFuture<'a, ()> {
        Box::pin(InMemoryThreadStore::append_persisted_items_with_ordering(
            self, thread_id, items, false, DiagnosticOriginSource::Unknown,
        ))
    }

    fn append_persisted_items_ordered<'a>(
        &'a self,
        thread_id: ThreadId,
        items: &'a [RolloutItem],
    ) -> ThreadStoreFuture<'a, ()> {
        Box::pin(InMemoryThreadStore::append_persisted_items_with_ordering(
            self, thread_id, items, true, DiagnosticOriginSource::Unknown,
        ))
    }

    fn append_persisted_items_ordered_with_origins<'a>(
        &'a self,
        thread_id: ThreadId,
        items: &'a [RolloutItem],
        origins: DiagnosticOriginSource,
    ) -> ThreadStoreFuture<'a, ()> {
        Box::pin(InMemoryThreadStore::append_persisted_items_with_ordering(
            self, thread_id, items, true, origins,
        ))
    }

    fn persist_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            state.calls.persist_thread += 1;
            require_thread(&state, thread_id)
        })
    }

    fn flush_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            state.calls.flush_thread += 1;
            require_thread(&state, thread_id)
        })
    }

    fn shutdown_thread(&self, _thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            state.calls.shutdown_thread += 1;
            Ok(())
        })
    }

    fn discard_thread(&self, _thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            self.state.lock().await.calls.discard_thread += 1;
            Ok(())
        })
    }

    fn load_history(
        &self,
        params: LoadThreadHistoryParams,
    ) -> ThreadStoreFuture<'_, StoredThreadHistory> {
        Box::pin(InMemoryThreadStore::load_history(self, params))
    }

    fn read_thread(&self, params: ReadThreadParams) -> ThreadStoreFuture<'_, StoredThread> {
        Box::pin(InMemoryThreadStore::read_thread(self, params))
    }

    fn read_thread_by_rollout_path(
        &self,
        params: ReadThreadByRolloutPathParams,
    ) -> ThreadStoreFuture<'_, StoredThread> {
        Box::pin(InMemoryThreadStore::read_thread_by_rollout_path(
            self, params,
        ))
    }

    fn list_threads(&self, params: ListThreadsParams) -> ThreadStoreFuture<'_, ThreadPage> {
        Box::pin(InMemoryThreadStore::list_threads(self, params))
    }

    fn history_revision(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, Option<u64>> {
        Box::pin(async move {
            let state = self.state.lock().await;
            let head = state
                .histories
                .get(&thread_id)
                .ok_or(ThreadStoreError::ThreadNotFound { thread_id })?;
            Ok(head.revision)
        })
    }

    fn update_thread_metadata(
        &self,
        params: UpdateThreadMetadataParams,
    ) -> ThreadStoreFuture<'_, StoredThread> {
        Box::pin(async move {
            let thread_id = params.thread_id;
            let state = self.apply_metadata_patch(params).await?;
            stored_thread_from_state(&state, thread_id)
        })
    }

    fn update_thread_metadata_ack(
        &self,
        params: UpdateThreadMetadataParams,
    ) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            let thread_id = params.thread_id;
            let state = self.apply_metadata_patch(params).await?;
            thread_timestamps(thread_id, state.metadata_updates.get(&thread_id))?;
            Ok(())
        })
    }

    fn archive_thread(&self, _params: ArchiveThreadParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            self.state.lock().await.calls.archive_thread += 1;
            Err(ThreadStoreError::Unsupported {
                operation: "in_memory_archive_thread",
            })
        })
    }

    fn unarchive_thread(&self, params: ArchiveThreadParams) -> ThreadStoreFuture<'_, StoredThread> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            state.calls.unarchive_thread += 1;
            // In-memory threads are always active, so unarchive is idempotent.
            stored_thread_from_state(&state, params.thread_id)
        })
    }

    fn delete_thread(&self, params: DeleteThreadParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(InMemoryThreadStore::delete_thread(self, params))
    }
}

fn require_thread(state: &InMemoryThreadStoreState, thread_id: ThreadId) -> ThreadStoreResult<()> {
    if state.created_threads.contains_key(&thread_id) {
        Ok(())
    } else {
        Err(ThreadStoreError::ThreadNotFound { thread_id })
    }
}

fn read_thread_with_snapshot(
    state: tokio::sync::MutexGuard<'_, InMemoryThreadStoreState>,
    thread_id: ThreadId,
    include_history: bool,
) -> ThreadStoreResult<StoredThread> {
    let mut thread = stored_thread_from_state(&state, thread_id)?;
    if include_history {
        let history = state.histories.get(&thread_id).cloned();
        drop(state);
        thread.history = Some(materialize_history(thread_id, history.as_deref()));
    }
    Ok(thread)
}

fn descendants_of(state: &InMemoryThreadStoreState, ancestor_thread_id: ThreadId) -> HashSet<ThreadId> {
    let mut children: HashMap<ThreadId, Vec<ThreadId>> = HashMap::new();
    for (&thread_id, created) in &state.created_threads {
        if let Some(parent) = created.parent_thread_id {
            children.entry(parent).or_default().push(thread_id);
        }
    }
    let mut subtree = HashSet::from([ancestor_thread_id]);
    let mut pending = vec![ancestor_thread_id];
    while let Some(parent) = pending.pop() {
        for child in children.get(&parent).into_iter().flatten() {
            if subtree.insert(*child) {
                pending.push(*child);
            }
        }
    }
    subtree.remove(&ancestor_thread_id);
    subtree
}

/// Effective fields shared by summary construction and the borrowed listing filters.
struct ListingFields<'a> {
    preview: &'a str,
    title: Option<&'a str>,
    name: Option<&'a str>,
    model_provider: &'a str,
    cwd: &'a Path,
    source: &'a SessionSource,
}

impl<'a> ListingFields<'a> {
    fn new(created: &'a CreatedThread, metadata: Option<&'a ThreadMetadataPatch>) -> Self {
        Self {
            preview: metadata
                .and_then(|metadata| metadata.preview.as_deref())
                .unwrap_or_default(),
            title: metadata.and_then(|metadata| metadata.title.as_deref()),
            name: metadata.and_then(|metadata| metadata.name.as_ref()?.as_deref()),
            model_provider: metadata
                .and_then(|metadata| metadata.model_provider.as_deref())
                .unwrap_or(&created.metadata.model_provider),
            cwd: metadata
                .and_then(|metadata| metadata.cwd.as_deref())
                .or(created.metadata.cwd.as_deref())
                .unwrap_or_else(|| Path::new("")),
            source: metadata
                .and_then(|metadata| metadata.source.as_ref())
                .unwrap_or(&created.source),
        }
    }

    fn matches(&self, params: &ListThreadsParams) -> bool {
        (params.allowed_sources.is_empty() || params.allowed_sources.contains(self.source))
            && params.model_providers.as_ref().is_none_or(|providers| {
                providers.is_empty()
                    || providers.iter().any(|provider| provider.as_str() == self.model_provider)
            })
            && params
                .cwd_filters
                .as_ref()
                .is_none_or(|cwds| cwds.iter().any(|cwd| cwd.as_path() == self.cwd))
            && params.search_term.as_deref().is_none_or(|term| {
                self.preview.contains(term)
                    || self.title.is_some_and(|title| title.contains(term))
                    || self.name.is_some_and(|name| name.contains(term))
            })
    }
}

fn thread_timestamps(
    thread_id: ThreadId,
    metadata: Option<&ThreadMetadataPatch>,
) -> ThreadStoreResult<[DateTime<Utc>; 3]> {
    let missing_timestamp = || ThreadStoreError::Internal {
        message: format!("thread {thread_id} is missing its creation timestamps"),
    };
    Ok([
        metadata
            .and_then(|metadata| metadata.created_at)
            .ok_or_else(missing_timestamp)?,
        metadata
            .and_then(|metadata| metadata.updated_at)
            .ok_or_else(missing_timestamp)?,
        metadata
            .and_then(|metadata| metadata.advance_recency_at)
            .ok_or_else(missing_timestamp)?,
    ])
}

fn stored_thread_from_state(
    state: &InMemoryThreadStoreState,
    thread_id: ThreadId,
) -> ThreadStoreResult<StoredThread> {
    let created = state
        .created_threads
        .get(&thread_id)
        .ok_or(ThreadStoreError::ThreadNotFound { thread_id })?;
    let metadata = state.metadata_updates.get(&thread_id);
    let [created_at, updated_at, recency_at] = thread_timestamps(thread_id, metadata)?;
    let listing = ListingFields::new(created, metadata);
    Ok(StoredThread {
        project_id: None,
        thread_id,
        session_id: Some(created.session_id),
        extra_config: created.extra_config.clone(),
        rollout_path: metadata.and_then(|metadata| metadata.rollout_path.clone()),
        forked_from_id: created.forked_from_id,
        parent_thread_id: created.parent_thread_id,
        preview: listing.preview.to_owned(),
        name: listing.name.map(str::to_owned),
        model_provider: listing.model_provider.to_owned(),
        model: metadata.and_then(|metadata| metadata.model.clone()),
        reasoning_effort: metadata.and_then(|metadata| metadata.reasoning_effort.clone().flatten()),
        created_at,
        updated_at,
        recency_at,
        archived_at: None,
        cwd: listing.cwd.to_path_buf(),
        cli_version: metadata
            .and_then(|metadata| metadata.cli_version.clone())
            .unwrap_or_else(|| "test".to_string()),
        source: listing.source.clone(),
        history_mode: created.history_mode,
        thread_source: metadata
            .and_then(|metadata| metadata.thread_source.clone())
            .unwrap_or_else(|| created.thread_source.clone()),
        agent_nickname: metadata.and_then(|metadata| metadata.agent_nickname.clone().flatten()),
        agent_role: metadata.and_then(|metadata| metadata.agent_role.clone().flatten()),
        agent_path: metadata.and_then(|metadata| metadata.agent_path.clone().flatten()),
        git_info: metadata.and_then(git_info_from_patch),
        approval_mode: metadata
            .and_then(|metadata| metadata.approval_mode)
            .unwrap_or(AskForApproval::Never),
        permission_profile: metadata
            .and_then(|metadata| metadata.permission_profile.clone())
            .unwrap_or_else(PermissionProfile::read_only),
        token_usage: metadata.and_then(|metadata| metadata.token_usage.clone()),
        first_user_message: metadata.and_then(|metadata| metadata.first_user_message.clone()),
        history: None,
    })
}

fn history_mode_from_state(
    state: &InMemoryThreadStoreState,
    thread_id: ThreadId,
) -> ThreadHistoryMode {
    state
        .created_threads
        .get(&thread_id)
        .map(|thread| thread.history_mode)
        .unwrap_or_default()
}

fn git_info_from_patch(patch: &ThreadMetadataPatch) -> Option<codex_protocol::protocol::GitInfo> {
    let git_info = patch.git_info.as_ref()?;
    let sha = git_info.sha.clone().flatten();
    let branch = git_info.branch.clone().flatten();
    let origin_url = git_info.origin_url.clone().flatten();
    if sha.is_none() && branch.is_none() && origin_url.is_none() {
        return None;
    }
    Some(codex_protocol::protocol::GitInfo {
        commit_hash: sha.as_deref().map(codex_git_utils::GitSha::new),
        branch,
        repository_url: origin_url,
    })
}
