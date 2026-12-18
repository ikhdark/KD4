use std::path::PathBuf;

use codex_git_utils::RepositoryContext;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_rollout::DiagnosticOriginSource;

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
use crate::AppendThreadItemsParams;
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
use crate::ThreadStore;
use crate::ThreadStoreError;
use crate::ThreadStoreFuture;
use crate::UpdateProjectParams;
use crate::UpdateThreadMetadataParams;
use crate::UpdatedProject;

impl ThreadStore for LocalThreadStore {
    fn create_thread(&self, params: CreateThreadParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            let thread_id = params.thread_id;
            live_writer::initialize(self.clone(), thread_id, |store| async move {
                live_writer::create_thread(&store, params).await
            })
            .await
            .map(drop)
        })
    }

    fn create_thread_with_repository_context(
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

    fn resume_thread(&self, params: ResumeThreadParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move { self.resume_thread_with_history(params).await.map(drop) })
    }

    fn append_items(&self, params: AppendThreadItemsParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            let thread_id = params.thread_id;
            let persisted_items = codex_rollout::persisted_rollout_items(&params.items);
            if persisted_items.is_empty() {
                return Ok(());
            }
            let (recorder, projection, _operation) =
                projection::live_entry(self, thread_id).await?;
            let store = self.clone();
            tokio::spawn(async move {
                let _operation = _operation;
                let persisted_items =
                    live_writer::append_persisted_items_ordered(&store, thread_id, &recorder, persisted_items).await?;
                projection.append_pending(persisted_items).await;
                live_writer::flush_thread(&store, thread_id, &recorder, false).await?;
                projection.commit_pending().await
            })
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("append projection handoff failed: {error}"),
            })?
        })
    }

    fn append_items_ordered(&self, params: AppendThreadItemsParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            let thread_id = params.thread_id;
            let persisted_items = codex_rollout::persisted_rollout_items(&params.items);
            if persisted_items.is_empty() {
                return Ok(());
            }
            let (recorder, projection, _operation) =
                projection::live_entry(self, thread_id).await?;
            let store = self.clone();
            tokio::spawn(async move {
                let _operation = _operation;
                let persisted_items =
                    live_writer::append_persisted_items_ordered(&store, thread_id, &recorder, persisted_items).await?;
                projection.append_pending(persisted_items).await;
                Ok(())
            })
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("ordered append projection handoff failed: {error}"),
            })?
        })
    }

    fn append_persisted_items<'a>(
        &'a self,
        thread_id: ThreadId,
        items: &'a [RolloutItem],
    ) -> ThreadStoreFuture<'a, ()> {
        Box::pin(async move {
            if items.is_empty() {
                return Ok(());
            }
            let (recorder, projection, _operation) =
                projection::live_entry(self, thread_id).await?;
            let store = self.clone();
            let items = items.to_vec();
            tokio::spawn(async move {
                let _operation = _operation;
                let items =
                    live_writer::append_persisted_items_ordered(&store, thread_id, &recorder, items).await?;
                projection.append_pending(items).await;
                live_writer::flush_thread(&store, thread_id, &recorder, false).await?;
                projection.commit_pending().await
            })
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("persisted append projection handoff failed: {error}"),
            })?
        })
    }

    fn append_persisted_items_ordered<'a>(
        &'a self,
        thread_id: ThreadId,
        items: &'a [RolloutItem],
    ) -> ThreadStoreFuture<'a, ()> {
        self.append_persisted_items_ordered_with_origins(thread_id, items, DiagnosticOriginSource::Unknown)
    }

    fn append_persisted_items_ordered_with_origins<'a>(
        &'a self,
        thread_id: ThreadId,
        items: &'a [RolloutItem],
        origins: DiagnosticOriginSource,
    ) -> ThreadStoreFuture<'a, ()> {
        Box::pin(async move {
            if items.is_empty() {
                return Ok(());
            }
            let (recorder, projection, _operation) =
                projection::live_entry(self, thread_id).await?;
            let store = self.clone();
            let items = items.to_vec();
            // The operation permit bounds this to one admitted worker per thread.
            // Cancellation may drop the observer, never the queue/projection handoff.
            tokio::spawn(async move {
                let _operation = _operation;
                let items = live_writer::append_persisted_items_ordered_with_origins(
                    &store, thread_id, &recorder, items, &origins,
                ).await?;
                projection.append_pending(items).await;
                Ok(())
            })
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("append handoff failed: {error}"),
            })?
        })
    }

    fn persist_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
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

    fn flush_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(self.flush_thread_with_durability(thread_id, /*durable*/ false))
    }

    fn flush_thread_durable(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(self.flush_thread_with_durability(thread_id, /*durable*/ true))
    }

    fn shutdown_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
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

    fn discard_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(live_writer::discard_thread(self, thread_id))
    }

    fn load_history(
        &self,
        params: LoadThreadHistoryParams,
    ) -> ThreadStoreFuture<'_, StoredThreadHistory> {
        Box::pin(LocalThreadStore::load_history(self, params))
    }

    fn read_thread(&self, params: ReadThreadParams) -> ThreadStoreFuture<'_, StoredThread> {
        Box::pin(async move { read_thread::read_thread(self, params).await })
    }

    fn read_thread_by_rollout_path(
        &self,
        params: ReadThreadByRolloutPathParams,
    ) -> ThreadStoreFuture<'_, StoredThread> {
        Box::pin(LocalThreadStore::read_thread_by_rollout_path_params(
            self, params,
        ))
    }

    fn thread_id_at_rollout_path(
        &self,
        rollout_path: PathBuf,
    ) -> ThreadStoreFuture<'_, ThreadId> {
        Box::pin(read_thread::thread_id_at_rollout_path(self, rollout_path))
    }

    fn supports_projects(&self) -> bool {
        self.state_db.is_some()
    }

    fn list_projects(
        &self,
        params: ListProjectsParams,
    ) -> ThreadStoreFuture<'_, StoredProjectsPage> {
        Box::pin(async move { projects::list_projects(self, params).await })
    }

    fn read_project(&self, project_id: String) -> ThreadStoreFuture<'_, Option<StoredProject>> {
        Box::pin(async move { projects::read_project(self, project_id).await })
    }

    fn create_project(&self, params: CreateProjectParams) -> ThreadStoreFuture<'_, CreatedProject> {
        Box::pin(async move { projects::create_project(self, params).await })
    }

    fn update_project(
        &self,
        params: UpdateProjectParams,
    ) -> ThreadStoreFuture<'_, Option<UpdatedProject>> {
        Box::pin(async move { projects::update_project(self, params).await })
    }

    fn move_project(
        &self,
        params: MoveProjectParams,
    ) -> ThreadStoreFuture<'_, Option<ProjectMoveOutcome>> {
        Box::pin(async move { projects::move_project(self, params).await })
    }

    fn delete_project(&self, project_id: String) -> ThreadStoreFuture<'_, Option<DeletedProject>> {
        Box::pin(async move { projects::delete_project(self, project_id).await })
    }

    fn list_threads(&self, params: ListThreadsParams) -> ThreadStoreFuture<'_, ThreadPage> {
        Box::pin(async move { list_threads::list_threads(self, params).await })
    }

    fn search_threads(
        &self,
        params: SearchThreadsParams,
    ) -> ThreadStoreFuture<'_, ThreadSearchPage> {
        Box::pin(async move { search_threads::search_threads(self, params).await })
    }

    fn list_turns(&self, params: crate::ListTurnsParams) -> ThreadStoreFuture<'_, crate::TurnPage> {
        Box::pin(async move { projection::list_turns(self, params).await })
    }

    fn list_items(&self, params: crate::ListItemsParams) -> ThreadStoreFuture<'_, crate::ItemPage> {
        Box::pin(async move { projection::list_items(self, params).await })
    }

    fn command_output_artifact_id(
        &self,
        thread_id: ThreadId,
        turn_id: String,
        item_id: String,
    ) -> ThreadStoreFuture<'_, Option<String>> {
        Box::pin(async move {
            projection::command_output_artifact_id(self, thread_id, &turn_id, &item_id).await
        })
    }

    fn update_thread_metadata(
        &self,
        params: UpdateThreadMetadataParams,
    ) -> ThreadStoreFuture<'_, StoredThread> {
        Box::pin(async move { update_thread_metadata::update_thread_metadata(self, params).await })
    }

    fn update_thread_metadata_ack(
        &self,
        params: UpdateThreadMetadataParams,
    ) -> ThreadStoreFuture<'_, ()> {
        Box::pin(
            async move { update_thread_metadata::update_thread_metadata_ack(self, params).await },
        )
    }

    fn update_thread_metadata_applied(
        &self,
        params: UpdateThreadMetadataParams,
    ) -> ThreadStoreFuture<'_, bool> {
        Box::pin(update_thread_metadata::update_thread_metadata_applied(
            self, params,
        ))
    }

    fn archive_thread(&self, params: ArchiveThreadParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move { archive_thread::archive_thread(self, params).await })
    }

    fn unarchive_thread(&self, params: ArchiveThreadParams) -> ThreadStoreFuture<'_, StoredThread> {
        Box::pin(async move { unarchive_thread::unarchive_thread(self, params).await })
    }

    fn delete_thread(&self, params: DeleteThreadParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move { delete_thread::delete_thread(self, params).await })
    }

    fn preflight_delete_thread(&self, params: DeleteThreadParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move { delete_thread::preflight_delete_thread(self, params).await })
    }
}
