use crate::CreateProjectParams;
use crate::CreatedProject;
use crate::DeletedProject;
use crate::ListProjectsParams;
use crate::MoveProjectParams;
use crate::ProjectMoveOutcome;
use codex_git_utils::RepositoryContext;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::ThreadHistoryMode;
use std::any::Any;
use std::future::Future;
use std::pin::Pin;

use codex_rollout::DiagnosticOriginSource;

use crate::AppendThreadItemsParams;
use crate::ArchiveThreadParams;
use crate::CreateThreadParams;
use crate::DeleteThreadParams;
use crate::ItemPage;
use crate::ListItemsParams;
use crate::ListThreadsParams;
use crate::ListTurnsParams;
use crate::LoadThreadHistoryParams;
use crate::ReadThreadByRolloutPathParams;
use crate::ReadThreadParams;
use crate::ResumeThreadParams;
use crate::SearchThreadsParams;
use crate::StoredProject;
use crate::StoredProjectsPage;
use crate::StoredThread;
use crate::StoredThreadHistory;
use crate::ThreadPage;
use crate::ThreadSearchPage;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::TurnPage;
use crate::UpdateProjectParams;
use crate::UpdateThreadMetadataParams;
use crate::UpdatedProject;

/// Future returned by [`ThreadStore`] operations.
pub type ThreadStoreFuture<'a, T> = Pin<Box<dyn Future<Output = ThreadStoreResult<T>> + Send + 'a>>;

/// Storage-neutral thread persistence boundary.
///
/// `LiveThread` serializes mutations and durability barriers per live handle. Stores must
/// preserve submission order for accepted operations, including work that continues after
/// cancellation. An error or cancelled future does not prove that no items were accepted;
/// callers must not blindly replay an append batch.
pub trait ThreadStore: Any + Send + Sync {
    /// Return this store as [`Any`] for implementation-owned escape hatches.
    fn as_any(&self) -> &dyn Any;

    /// Returns the history mode to use when history does not carry a persisted mode.
    ///
    /// The default is legacy so existing stores stay compatible. Stores whose durable contract is
    /// already paginated should override this instead of relying on core to infer storage behavior.
    fn default_history_mode(&self) -> ThreadHistoryMode {
        ThreadHistoryMode::Legacy
    }

    /// Creates a new live thread.
    fn create_thread(&self, params: CreateThreadParams) -> ThreadStoreFuture<'_, ()>;

    /// Creates a thread while reusing Git metadata already observed by the caller.
    ///
    /// The default preserves standalone store behavior. Implementations that persist the same
    /// metadata can override this to avoid rediscovery.
    fn create_thread_with_repository_context(
        &self,
        params: CreateThreadParams,
        _repository_context: Option<RepositoryContext>,
    ) -> ThreadStoreFuture<'_, ()> {
        self.create_thread(params)
    }

    /// Reopens an existing thread for live appends.
    fn resume_thread(&self, params: ResumeThreadParams) -> ThreadStoreFuture<'_, ()>;

    /// Appends raw rollout items to a live thread.
    ///
    /// Implementations should apply the shared rollout persistence policy before writing durable
    /// replay history and before updating any implementation-owned projections.
    fn append_items(&self, params: AppendThreadItemsParams) -> ThreadStoreFuture<'_, ()>;

    /// Appends raw rollout items in stream order without requiring an immediate durability
    /// barrier. Stores that do not buffer writes may use the ordinary append contract.
    fn append_items_ordered(&self, params: AppendThreadItemsParams) -> ThreadStoreFuture<'_, ()> {
        self.append_items(params)
    }

    /// Appends items that the caller has already reduced to the shared persistence policy.
    ///
    /// The default preserves compatibility with stores that only implement the raw-item API.
    fn append_persisted_items<'a>(
        &'a self,
        thread_id: ThreadId,
        items: &'a [RolloutItem],
    ) -> ThreadStoreFuture<'a, ()> {
        self.append_items(AppendThreadItemsParams {
            thread_id,
            items: items.to_vec(),
        })
    }

    /// Ordered counterpart to [`ThreadStore::append_persisted_items`].
    fn append_persisted_items_ordered<'a>(
        &'a self,
        thread_id: ThreadId,
        items: &'a [RolloutItem],
    ) -> ThreadStoreFuture<'a, ()> {
        self.append_items_ordered(AppendThreadItemsParams {
            thread_id,
            items: items.to_vec(),
        })
    }

    /// Ordered canonical append with explicit diagnostic provenance custody.
    /// Compatibility stores without provenance retain their existing append behavior.
    fn append_persisted_items_ordered_with_origins<'a>(
        &'a self,
        thread_id: ThreadId,
        items: &'a [RolloutItem],
        _origins: DiagnosticOriginSource,
    ) -> ThreadStoreFuture<'a, ()> {
        self.append_persisted_items_ordered(thread_id, items)
    }

    /// Materializes the thread if persistence is lazy, then persists all queued items.
    fn persist_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()>;

    /// Flushes all queued items and returns once they are durable/readable.
    fn flush_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()>;

    /// Like [`Self::flush_thread`], and also waits for a stable-storage barrier so the items
    /// survive an operating-system crash. Callers use it at terminal checkpoints only. Stores
    /// without a separate barrier fall back to `flush_thread`.
    fn flush_thread_durable(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        self.flush_thread(thread_id)
    }

    /// Flushes pending items and closes the live thread writer.
    fn shutdown_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()>;

    /// Discards the live thread writer without forcing pending in-memory items to become durable.
    ///
    /// Core calls this when session initialization fails after a live writer has been created.
    /// Implementations should release any live writer resources for the thread while preserving
    /// already-durable thread data.
    fn discard_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()>;

    /// Loads persisted history for resume, fork, rollback, and memory jobs.
    /// Queued ordered appends may be absent until a successful persistence barrier. Recovery
    /// callers must establish that barrier before trusting negative history evidence.
    fn load_history(
        &self,
        params: LoadThreadHistoryParams,
    ) -> ThreadStoreFuture<'_, StoredThreadHistory>;

    /// Reads a thread summary and optionally its persisted history.
    fn read_thread(&self, params: ReadThreadParams) -> ThreadStoreFuture<'_, StoredThread>;

    /// Reads a rollout-backed thread by path when the store supports path-addressed lookups.
    ///
    /// Deprecated: new callers should use [`ThreadStore::read_thread`] instead.
    fn read_thread_by_rollout_path(
        &self,
        params: ReadThreadByRolloutPathParams,
    ) -> ThreadStoreFuture<'_, StoredThread>;

    /// Resolve a path-addressed request to the same identity used by a full read.
    /// This is an admission hint; callers must still revalidate before acting.
    fn thread_id_at_rollout_path(
        &self,
        rollout_path: std::path::PathBuf,
    ) -> ThreadStoreFuture<'_, ThreadId> {
        Box::pin(async move {
            self.read_thread_by_rollout_path(ReadThreadByRolloutPathParams {
                rollout_path,
                include_archived: true,
                include_history: false,
            })
            .await
            .map(|thread| thread.thread_id)
        })
    }

    /// Whether this store supports durable host-owned projects.
    fn supports_projects(&self) -> bool {
        false
    }

    fn list_projects(
        &self,
        _params: ListProjectsParams,
    ) -> ThreadStoreFuture<'_, StoredProjectsPage> {
        Box::pin(async {
            Err(ThreadStoreError::Unsupported {
                operation: "project/list",
            })
        })
    }

    fn read_project(&self, _project_id: String) -> ThreadStoreFuture<'_, Option<StoredProject>> {
        Box::pin(async {
            Err(ThreadStoreError::Unsupported {
                operation: "project/read",
            })
        })
    }

    fn create_project(
        &self,
        _params: CreateProjectParams,
    ) -> ThreadStoreFuture<'_, CreatedProject> {
        Box::pin(async {
            Err(ThreadStoreError::Unsupported {
                operation: "project/create",
            })
        })
    }

    fn update_project(
        &self,
        _params: UpdateProjectParams,
    ) -> ThreadStoreFuture<'_, Option<UpdatedProject>> {
        Box::pin(async {
            Err(ThreadStoreError::Unsupported {
                operation: "project/update",
            })
        })
    }

    fn move_project(
        &self,
        _params: MoveProjectParams,
    ) -> ThreadStoreFuture<'_, Option<ProjectMoveOutcome>> {
        Box::pin(async {
            Err(ThreadStoreError::Unsupported {
                operation: "project/move",
            })
        })
    }

    fn delete_project(&self, _project_id: String) -> ThreadStoreFuture<'_, Option<DeletedProject>> {
        Box::pin(async {
            Err(ThreadStoreError::Unsupported {
                operation: "project/delete",
            })
        })
    }

    /// Lists stored threads matching the supplied filters.
    fn list_threads(&self, params: ListThreadsParams) -> ThreadStoreFuture<'_, ThreadPage>;

    /// Searches stored threads and returns search-only preview metadata.
    fn search_threads(
        &self,
        _params: SearchThreadsParams,
    ) -> ThreadStoreFuture<'_, ThreadSearchPage> {
        Box::pin(async {
            Err(ThreadStoreError::Unsupported {
                operation: "thread/search",
            })
        })
    }

    /// Lists turns within a stored thread.
    fn list_turns(&self, _params: ListTurnsParams) -> ThreadStoreFuture<'_, TurnPage> {
        Box::pin(async {
            Err(ThreadStoreError::Unsupported {
                operation: "list_turns",
            })
        })
    }

    /// Lists persisted items within a stored thread, optionally filtered to a turn.
    fn list_items(&self, _params: ListItemsParams) -> ThreadStoreFuture<'_, ItemPage> {
        Box::pin(async {
            Err(ThreadStoreError::Unsupported {
                operation: "list_items",
            })
        })
    }

    /// Resolves the retained artifact attached to the current stored command item.
    ///
    /// Use the same visibility as an item listing with archived threads included.
    /// Return `None` for an absent item or one without retained output, and report
    /// unsupported stores and unreadable or missing history separately.
    fn command_output_artifact_id(
        &self,
        _thread_id: ThreadId,
        _turn_id: String,
        _item_id: String,
    ) -> ThreadStoreFuture<'_, Option<String>> {
        Box::pin(async {
            Err(ThreadStoreError::Unsupported {
                operation: "command_output_artifact_id",
            })
        })
    }

    /// Returns an optional revision for caching a projection of full history reads.
    ///
    /// A revision is scoped to this store instance and thread and must change on
    /// every change to readable history or its visibility, including recreation.
    /// Callers must check it around a cache fill. `None` means a store cannot
    /// attest an unchanged history and callers must not cache it.
    fn history_revision(&self, _thread_id: ThreadId) -> ThreadStoreFuture<'_, Option<u64>> {
        Box::pin(async { Ok(None) })
    }

    /// Applies a literal metadata patch and returns the updated thread.
    ///
    /// Implementations should apply the supplied fields directly. Policy such as deciding whether
    /// an append-derived preview should be emitted belongs above the store.
    fn update_thread_metadata(
        &self,
        params: UpdateThreadMetadataParams,
    ) -> ThreadStoreFuture<'_, StoredThread>;

    /// Applies a metadata patch when the caller only needs acknowledgement, not a thread summary.
    ///
    /// The default preserves existing stores' update and error semantics. Overrides may omit
    /// constructing the unused summary, but must retain commit, compatibility and fallback work.
    fn update_thread_metadata_ack(
        &self,
        params: UpdateThreadMetadataParams,
    ) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move { self.update_thread_metadata(params).await.map(|_| ()) })
    }

    /// True means committed; false means durable history remains usable but the
    /// caller must retain its coalesced metadata patch for a later barrier.
    fn update_thread_metadata_applied(
        &self,
        params: UpdateThreadMetadataParams,
    ) -> ThreadStoreFuture<'_, bool> {
        Box::pin(async move { self.update_thread_metadata_ack(params).await.map(|()| true) })
    }

    /// Archives a thread.
    fn archive_thread(&self, params: ArchiveThreadParams) -> ThreadStoreFuture<'_, ()>;

    /// Unarchives a thread and returns its updated metadata.
    fn unarchive_thread(&self, params: ArchiveThreadParams) -> ThreadStoreFuture<'_, StoredThread>;

    /// Deletes a thread's persisted rollout data and associated metadata.
    fn delete_thread(&self, params: DeleteThreadParams) -> ThreadStoreFuture<'_, ()>;

    /// Checks whether deleting a thread can begin without mutating persisted state.
    ///
    /// Callers that delete related threads as one operation use this to reject a known failure
    /// before stopping any live thread or deleting any member of the group.
    fn preflight_delete_thread(&self, params: DeleteThreadParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            self.read_thread(ReadThreadParams {
                thread_id: params.thread_id,
                include_archived: true,
                include_history: false,
            })
            .await
            .map(|_| ())
        })
    }
}
