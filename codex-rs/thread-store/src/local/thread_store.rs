//! Owns the operations a thread store offers its callers.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use codex_git_utils::RepositoryContext;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_rollout::DiagnosticOriginSource;
use codex_rollout::RolloutBatchAdmission;

use super::LocalThreadStore;
use super::archive_thread;
use super::delete_thread;
use super::list_threads;
use super::live_writer;
use super::projects;
use super::projection;
use super::read_thread;
use super::search_threads;
use super::unarchive_thread;
use super::update_thread_metadata;
use crate::ArchiveThreadParams;
use crate::CreateProjectParams;
use crate::CreateThreadParams;
use crate::CreatedProject;
use crate::DeleteThreadParams;
use crate::DeletedProject;
use crate::ListProjectsParams;
use crate::ListThreadsParams;
use crate::LoadThreadHistoryParams;
use crate::MoveProjectParams;
use crate::ProjectMoveOutcome;
use crate::ReadThreadParams;
use crate::SearchThreadsParams;
use crate::StoredProject;
use crate::StoredProjectsPage;
use crate::StoredThread;
use crate::StoredThreadHistory;
use crate::ThreadPage;
use crate::ThreadSearchPage;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::UpdateProjectParams;
use crate::UpdateThreadMetadataParams;
use crate::UpdatedProject;

/// The operations box their futures so that a caller's future stays small.
type ThreadStoreFuture<'a, T> = Pin<Box<dyn Future<Output = ThreadStoreResult<T>> + Send + 'a>>;

async fn append_to_projection(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    items: &[RolloutItem],
    origins: DiagnosticOriginSource,
) -> ThreadStoreResult<()> {
    if items.is_empty() {
        return Ok(());
    }
    let (recorder, projection, operation) = projection::live_entry(store, thread_id).await?;
    let store = store.clone();
    let items = items.to_vec();
    // The operation permit bounds this to one admitted worker per thread.
    // Cancellation may drop the observer, never the queue/projection handoff.
    tokio::spawn(async move {
        let _operation = operation;
        match live_writer::append_persisted_items_ordered_with_origins(
            &store, thread_id, &recorder, items, &origins,
        ).await? {
            RolloutBatchAdmission::Accepted(items) => {
                projection.append_pending(items).await;
                Ok(())
            }
            RolloutBatchAdmission::Partial { accepted, error } => {
                // A later successful barrier commits the accepted prefix.
                // An error does not permit projecting or replaying the suffix.
                projection.append_pending(accepted).await;
                Err(crate::error::thread_store_io_error(error))
            }
            RolloutBatchAdmission::Rejected(error) => Err(crate::error::thread_store_io_error(error)),
        }
    })
    .await
    .map_err(|error| ThreadStoreError::Internal {
        message: format!("append handoff failed: {error}"),
    })?
}

/// `LiveThread` serializes mutations and durability barriers per live handle. The store
/// preserves submission order for accepted operations, including work that continues after
/// cancellation. An error or cancelled future does not prove that no items were accepted;
/// callers must not blindly replay an append batch.
impl LocalThreadStore {
    /// Creates a thread while reusing Git metadata already observed by the caller.
    pub fn create_thread_with_repository_context(
        &self,
        params: CreateThreadParams,
        repository_context: Option<RepositoryContext>,
    ) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            let thread_id = params.thread_id;
            live_writer::initialize(self.clone(), thread_id, |store| async move {
                live_writer::create_thread_with_repository_context(
                    &store,
                    params,
                    repository_context,
                )
                .await
            })
            .await
            .map(drop)
        })
    }

    /// Ordered canonical append with explicit diagnostic provenance custody.
    pub fn append_persisted_items_ordered_with_origins<'a>(
        &'a self,
        thread_id: ThreadId,
        items: &'a [RolloutItem],
        origins: DiagnosticOriginSource,
    ) -> ThreadStoreFuture<'a, ()> {
        Box::pin(append_to_projection(self, thread_id, items, origins))
    }

    /// Materializes the thread if persistence is lazy, then persists all queued items.
    pub fn persist_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            let (recorder, projection, operation) = projection::live_entry(self, thread_id).await?;
            let store = self.clone();
            tokio::spawn(async move {
                let _operation = operation;
                live_writer::persist_thread(&store, thread_id, &recorder).await?;
                projection.commit_pending().await
            })
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("persist projection handoff failed: {error}"),
            })?
        })
    }

    /// Flushes all queued items and returns once they are readable, without a stable-storage barrier.
    pub fn flush_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move { self.flush_thread_with_durability(thread_id, /*durable*/ false).await? })
    }

    /// Like [`Self::flush_thread`], then waits for the rollout and its enrolled payload
    /// bytes to reach stable storage. Namespace synchronization is best effort on Windows.
    pub fn flush_thread_durable(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move { self.flush_thread_with_durability(thread_id, /*durable*/ true).await? })
    }

    /// Flushes pending items and closes the live thread writer.
    pub fn shutdown_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            let (recorder, _projection, operation) = projection::live_entry(self, thread_id).await?;
            let store = self.clone();
            tokio::spawn(async move {
                let _operation = operation;
                live_writer::shutdown_thread(&store, thread_id, Some(recorder)).await
            })
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("shutdown projection handoff failed: {error}"),
            })?
        })
    }

    /// Discards the live thread writer without forcing pending in-memory items to become durable.
    ///
    /// Core calls this when session initialization fails after a live writer has been created.
    /// It releases the live writer resources of the thread and preserves already-durable data.
    pub fn discard_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(live_writer::discard_thread(self, thread_id))
    }

    /// Loads persisted history for resume, fork, rollback, and memory jobs.
    /// Queued ordered appends may be absent until a successful persistence barrier. Recovery
    /// callers must establish that barrier before trusting negative history evidence.
    pub fn load_history(
        &self,
        params: LoadThreadHistoryParams,
    ) -> ThreadStoreFuture<'_, StoredThreadHistory> {
        Box::pin(self.load_history_with_payload_versions(params, None))
    }

    /// What a live writer appended to the history it opened, or `None` if only a full read can tell.
    pub fn history_appended_since_open(
        &self,
        thread_id: ThreadId,
    ) -> ThreadStoreFuture<'_, Option<Vec<RolloutItem>>> {
        Box::pin(async move { projection::appended_since_open(self, thread_id).await })
    }

    /// Read a closed writer's history for custody reconciliation. A live owner
    /// in another process may have unflushed appends; do not infer absence then.
    pub fn load_history_without_live_writer(
        &self,
        params: LoadThreadHistoryParams,
    ) -> ThreadStoreFuture<'_, StoredThreadHistory> {
        Box::pin(async move {
            let _lease = self.acquire_writer_lease(params.thread_id, /*allow_live*/ false).await?;
            self.load_history(params).await
        })
    }

    /// Reads a thread summary and optionally its persisted history.
    pub fn read_thread(&self, params: ReadThreadParams) -> ThreadStoreFuture<'_, StoredThread> {
        Box::pin(async move { read_thread::read_thread(self, params).await })
    }

    /// Resolve a path-addressed request to the same identity used by a full read.
    /// This is an admission hint; callers must still revalidate before acting.
    pub fn thread_id_at_rollout_path(
        &self,
        rollout_path: PathBuf,
    ) -> ThreadStoreFuture<'_, ThreadId> {
        Box::pin(read_thread::thread_id_at_rollout_path(self, rollout_path))
    }

    /// Whether this store has the state database that host-owned projects need.
    pub fn supports_projects(&self) -> bool {
        self.state_db.is_some()
    }

    pub fn list_projects(
        &self,
        params: ListProjectsParams,
    ) -> ThreadStoreFuture<'_, StoredProjectsPage> {
        Box::pin(async move { projects::list_projects(self, params).await })
    }

    pub fn read_project(&self, project_id: String) -> ThreadStoreFuture<'_, Option<StoredProject>> {
        Box::pin(async move { projects::read_project(self, project_id).await })
    }

    pub fn create_project(&self, params: CreateProjectParams) -> ThreadStoreFuture<'_, CreatedProject> {
        Box::pin(async move { projects::create_project(self, params).await })
    }

    pub fn update_project(
        &self,
        params: UpdateProjectParams,
    ) -> ThreadStoreFuture<'_, Option<UpdatedProject>> {
        Box::pin(async move { projects::update_project(self, params).await })
    }

    pub fn move_project(
        &self,
        params: MoveProjectParams,
    ) -> ThreadStoreFuture<'_, Option<ProjectMoveOutcome>> {
        Box::pin(async move { projects::move_project(self, params).await })
    }

    pub fn delete_project(&self, project_id: String) -> ThreadStoreFuture<'_, Option<DeletedProject>> {
        Box::pin(async move { projects::delete_project(self, project_id).await })
    }

    /// Lists stored threads matching the supplied filters.
    pub fn list_threads(&self, params: ListThreadsParams) -> ThreadStoreFuture<'_, ThreadPage> {
        Box::pin(async move { list_threads::list_threads(self, params).await })
    }

    /// Searches stored threads and returns search-only preview metadata.
    pub fn search_threads(
        &self,
        params: SearchThreadsParams,
    ) -> ThreadStoreFuture<'_, ThreadSearchPage> {
        Box::pin(async move { search_threads::search_threads(self, params).await })
    }

    /// Lists turns within a stored thread.
    pub fn list_turns(&self, params: crate::ListTurnsParams) -> ThreadStoreFuture<'_, crate::TurnPage> {
        Box::pin(async move { projection::list_turns(self, params).await })
    }

    /// Lists persisted items within a stored thread, optionally filtered to a turn.
    pub fn list_items(&self, params: crate::ListItemsParams) -> ThreadStoreFuture<'_, crate::ItemPage> {
        Box::pin(async move { projection::list_items(self, params).await })
    }

    /// Resolves the retained artifact attached to the current stored command item.
    ///
    /// Uses the same visibility as an item listing with archived threads included.
    /// Returns `None` for an absent item or one without retained output, and reports
    /// unreadable or missing history separately.
    pub fn command_output_artifact_id(
        &self,
        thread_id: ThreadId,
        turn_id: String,
        item_id: String,
    ) -> ThreadStoreFuture<'_, Option<String>> {
        Box::pin(async move {
            projection::command_output_artifact_id(self, thread_id, &turn_id, &item_id).await
        })
    }

    /// Applies a literal metadata patch and returns the updated thread.
    ///
    /// Policy such as deciding whether an append-derived preview should be emitted belongs
    /// above the store.
    pub fn update_thread_metadata(
        &self,
        params: UpdateThreadMetadataParams,
    ) -> ThreadStoreFuture<'_, StoredThread> {
        Box::pin(async move { update_thread_metadata::update_thread_metadata(self, params).await })
    }

    /// True means committed; false means durable history remains usable but the
    /// caller must retain its coalesced metadata patch for a later barrier.
    pub fn update_thread_metadata_applied(
        &self,
        params: UpdateThreadMetadataParams,
    ) -> ThreadStoreFuture<'_, bool> {
        Box::pin(update_thread_metadata::update_thread_metadata_applied(
            self, params,
        ))
    }

    /// Archives a thread.
    pub fn archive_thread(&self, params: ArchiveThreadParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move { archive_thread::archive_thread(self, params).await })
    }

    /// Unarchives a thread and returns its updated metadata.
    pub fn unarchive_thread(&self, params: ArchiveThreadParams) -> ThreadStoreFuture<'_, StoredThread> {
        Box::pin(async move { unarchive_thread::unarchive_thread(self, params).await })
    }

    /// Checks whether deleting a thread can begin without mutating persisted state.
    ///
    /// Callers that delete related threads as one operation use this to reject a known failure
    /// before stopping any live thread or deleting any member of the group.
    pub fn preflight_delete_thread(&self, params: DeleteThreadParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move { delete_thread::preflight_delete_thread(self, params).await })
    }
}
