//! `thread/unarchive` request handling: the thread and the descendants its archive took along.

use super::ThreadRequestProcessor;
use super::archive::thread_store_archive_error;
use super::projection::thread_from_stored_thread;
use super::subtree_follow_up::SubtreeFollowUp;
use super::thread_identity::invalid_session_id;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::ServerNotification;
use crate::request_processors::StoreArchiveThreadParams;
use crate::request_processors::StoreReadThreadParams;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadStoreError;
use crate::request_processors::ThreadUnarchiveParams;
use crate::request_processors::ThreadUnarchiveResponse;
use crate::request_processors::ThreadUnarchivedNotification;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::resolve_thread_status;
use crate::request_processors::warn;
use tracing::Instrument;

/// What a restore of descendants did. The restored ones are listed even if the root then fails.
#[derive(Default)]
struct RestoredDescendants {
    restored: Vec<ThreadId>,
    left: Vec<ThreadId>,
}

impl ThreadRequestProcessor {
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Unarchive is an exclusive thread-list mutation; hold the permit until it completes"
    )]
    pub(crate) async fn thread_unarchive(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadUnarchiveParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let thread_id = ThreadId::from_string(&params.thread_id)
            .map_err(|err| invalid_request(invalid_session_id(&err)))?;
        let processor = self.clone();
        self.background_tasks
            .spawn(
                async move {
                    // The affected descendants are only known under the permit.
                    let delivery = processor
                        .thread_list_state_permit
                        .acquire_mutation_delivery()
                        .await;
                    let (descendants, result) = {
                        let _permit = processor.acquire_thread_list_state_permit().await;
                        // While the root is still archived, its time tells which descendants
                        // went with it. An interrupted restore can therefore be repeated.
                        let together = match processor.state_db.as_ref() {
                            Some(state_db) => state_db
                                .descendants_archived_with(thread_id)
                                .await
                                .map_err(|err| {
                                    internal_error(format!("failed to unarchive session: {err}"))
                                })?,
                            None => Vec::new(),
                        };
                        let descendants = processor.unarchive_descendants(&together).await;
                        (descendants, processor.unarchive_root(thread_id).await)
                    };
                    let _delivery = processor.thread_list_state_permit.finish_subtree_delivery(
                        delivery,
                        thread_id,
                        descendants.restored.iter().copied(),
                    );
                    let mut restored = descendants.restored;
                    match result {
                        Ok(response) => {
                            processor.outgoing.send_response(request_id, response).await;
                            restored.insert(0, thread_id);
                            processor.follow_up_subtree(
                                thread_id,
                                descendants.left,
                                SubtreeFollowUp::Unarchive,
                            );
                        }
                        Err(error) => processor.outgoing.send_error(request_id, error).await,
                    }
                    processor.send_thread_unarchived(restored).await;
                    Ok(None)
                }
                .instrument(tracing::Span::current()),
            )
            .await
            .map_err(|error| internal_error(format!("unarchive task failed: {error}")))?
    }

    /// Restores descendants that an earlier unarchive of `root` could not. Returns the ones left.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Unarchive is an exclusive thread-list mutation; hold the permit until it completes"
    )]
    pub(super) async fn unarchive_left_over(
        &self,
        root: ThreadId,
        descendants: &[ThreadId],
    ) -> Vec<ThreadId> {
        let delivery = self.thread_list_state_permit.acquire_mutation_delivery().await;
        let result = {
            let _permit = self.acquire_thread_list_state_permit().await;
            let current = self
                .thread_store
                .read_thread(StoreReadThreadParams {
                    thread_id: root,
                    include_archived: true,
                    include_history: false,
                })
                .await;
            match current {
                // The user archived the root again, so its descendants stay archived.
                Ok(root) if root.archived_at.is_some() => return Vec::new(),
                Err(ThreadStoreError::ThreadNotFound { .. }) => return Vec::new(),
                Err(_) => return descendants.to_vec(),
                Ok(_) => self.unarchive_descendants(descendants).await,
            }
        };
        let _delivery = self.thread_list_state_permit.finish_subtree_delivery(
            delivery,
            root,
            result.restored.iter().copied(),
        );
        self.send_thread_unarchived(result.restored).await;
        result.left
    }

    async fn unarchive_descendants(&self, descendants: &[ThreadId]) -> RestoredDescendants {
        let mut result = RestoredDescendants::default();
        for &thread_id in descendants {
            match self
                .thread_store
                .unarchive_thread(StoreArchiveThreadParams { thread_id })
                .await
            {
                Ok(_) => result.restored.push(thread_id),
                // It is no longer archived, or its file is gone.
                Err(ThreadStoreError::ThreadNotFound { .. }) => {}
                Err(error) => {
                    warn!(target: super::LOG_TARGET, %thread_id, %error, "spawned descendant unarchive incomplete");
                    result.left.push(thread_id);
                }
            }
        }
        result
    }

    async fn send_thread_unarchived(&self, thread_ids: Vec<ThreadId>) {
        for thread_id in thread_ids {
            self.outgoing
                .send_server_notification(ServerNotification::ThreadUnarchived(
                    ThreadUnarchivedNotification {
                        thread_id: thread_id.to_string(),
                    },
                ))
                .await;
        }
    }

    async fn unarchive_root(
        &self,
        thread_id: ThreadId,
    ) -> Result<ThreadUnarchiveResponse, JSONRPCErrorError> {
        let stored_thread = self
            .thread_store
            .unarchive_thread(StoreArchiveThreadParams { thread_id })
            .await
            .map_err(|err| thread_store_archive_error("unarchive", err))?;
        let (mut thread, _) =
            thread_from_stored_thread(stored_thread, &self.config.cwd);
        if let Ok(loaded) = self.thread_manager.get_thread(thread_id).await {
            thread.session_id = loaded.session_configured().session_id.to_string();
        }

        thread.status = resolve_thread_status(
            self.thread_watch_manager
                .loaded_status_for_thread(&thread.id)
                .await,
            /*has_in_progress_turn*/ false,
        );
        Ok(ThreadUnarchiveResponse { thread })
    }
}
