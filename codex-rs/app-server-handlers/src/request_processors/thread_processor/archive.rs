use std::collections::VecDeque;

use super::SUBTREE_PREFLIGHT_CONCURRENCY;
use super::ThreadRequestProcessor;
use super::projection::thread_from_stored_thread;
use super::resume_source::rollout_not_found;
use super::thread_identity::invalid_session_id;
use super::thread_invalid_request;
use codex_app_server_protocol_types::ThreadErrorReason;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::ServerNotification;
use crate::request_processors::StoreArchiveThreadParams;
use crate::request_processors::StoreReadThreadParams;
use crate::request_processors::ThreadArchiveParams;
use crate::request_processors::ThreadArchiveResponse;
use crate::request_processors::ThreadArchivedNotification;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadStoreError;
use crate::request_processors::ThreadUnarchiveParams;
use crate::request_processors::ThreadUnarchiveResponse;
use crate::request_processors::ThreadUnarchivedNotification;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::resolve_thread_status;
use crate::request_processors::warn;
use futures::StreamExt as _;
use futures::stream::FuturesOrdered;
use tracing::Instrument;

fn archive_not_fenced(err: &impl std::fmt::Display) -> String {
    format!("failed to fence subtree archive: {err}")
}

impl ThreadRequestProcessor {
    pub(crate) async fn thread_archive(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadArchiveParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let processor = self.clone();
        // A committed archive owns shutdown, teardown, and notifications even if
        // its originating connection cancels the request while those awaits run.
        self.background_tasks
            .spawn(
                async move {
                    let thread_id = ThreadId::from_string(&params.thread_id)
                        .map_err(|err| invalid_request(invalid_session_id(&err)))?;
                    processor
                        .thread_manager
                        .await_agent_subtree_removal_coverage()
                        .await
                        .map_err(|err| internal_error(archive_not_fenced(&err)))?;
                    let delivery = processor
                        .thread_list_state_permit
                        .acquire_mutation_delivery()
                        .await;
                    let mut archived_thread_ids = Vec::new();
                    let mut related_thread_ids = Vec::new();
                    let result = processor
                        .thread_archive_inner(
                            thread_id,
                            &mut archived_thread_ids,
                            &mut related_thread_ids,
                        )
                        .await;
                    let _delivery = processor.thread_list_state_permit.finish_subtree_delivery(
                        delivery,
                        thread_id,
                        related_thread_ids
                            .into_iter()
                            .chain(archived_thread_ids.iter().copied()),
                    );
                    match result {
                        Ok(response) => {
                            processor.outgoing.send_response(request_id, response).await;
                        }
                        Err(error) if archived_thread_ids.is_empty() => return Err(error),
                        Err(error) => {
                            processor.outgoing.send_error(request_id, error).await;
                        }
                    }
                    for thread_id in archived_thread_ids {
                        processor
                            .outgoing
                            .send_server_notification(ServerNotification::ThreadArchived(
                                ThreadArchivedNotification {
                                    thread_id: thread_id.to_string(),
                                },
                            ))
                            .await;
                    }
                    Ok(None)
                }
                .instrument(tracing::Span::current()),
            )
            .await
            .map_err(|error| internal_error(format!("archive task failed: {error}")))?
    }

    pub(crate) async fn thread_unarchive(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadUnarchiveParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let thread_id = ThreadId::from_string(&params.thread_id)
            .map_err(|err| invalid_request(invalid_session_id(&err)))?;
        let delivery = self
            .thread_list_state_permit
            .acquire_thread_mutation_delivery(thread_id)
            .await;
        let permit = self.acquire_owned_thread_list_state_permit().await;
        let processor = self.clone();
        self.background_tasks
            .spawn(
                async move {
                    let _delivery = delivery;
                    let (response, notification) =
                        processor.thread_unarchive_inner(thread_id).await?;
                    drop(permit);
                    processor.outgoing.send_response(request_id, response).await;
                    processor
                        .outgoing
                        .send_server_notification(ServerNotification::ThreadUnarchived(notification))
                        .await;
                    Ok(None)
                }
                .instrument(tracing::Span::current()),
            )
            .await
            .map_err(|error| internal_error(format!("unarchive task failed: {error}")))?
    }

    async fn prepare_thread_for_archive(
        &self,
        thread_id: ThreadId,
    ) -> Result<(), JSONRPCErrorError> {
        if let Ok(thread) = self.thread_manager.get_thread(thread_id).await {
            let retired = self
                .retire_subtree_thread_runtime(thread_id, &thread, /*deleted*/ false)
                .await;
            if !matches!(retired, Ok(true)) {
                return Err(internal_error(format!(
                    "thread {thread_id} writer did not quiesce; archive was not performed"
                )));
            }
        } else {
            self.listener_task_context().finalize_thread_teardown(thread_id).await;
        }
        Ok(())
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Archive is an exclusive thread-list mutation; hold the permit until it completes"
    )]
    async fn thread_archive_inner(
        &self,
        thread_id: ThreadId,
        archived_thread_ids: &mut Vec<ThreadId>,
        related_thread_ids: &mut Vec<ThreadId>,
    ) -> Result<ThreadArchiveResponse, JSONRPCErrorError> {
        let _thread_list_state_permit = self.acquire_thread_list_state_permit().await;
        self.thread_archive_response(thread_id, archived_thread_ids, related_thread_ids)
            .await
    }

    async fn thread_archive_response(
        &self,
        thread_id: ThreadId,
        archived_thread_ids: &mut Vec<ThreadId>,
        related_thread_ids: &mut Vec<ThreadId>,
    ) -> Result<ThreadArchiveResponse, JSONRPCErrorError> {
        // Reuse deletion's reversible admission fence. Never commit it: an
        // archived thread must remain resumable after unarchive.
        let (_archive_fence, thread_ids) = self
            .thread_manager
            .begin_agent_subtree_removal_if_covered(thread_id)
            .await
            .map_err(|err| internal_error(archive_not_fenced(&err)))?;
        // Keep one sentinel member over the bound so the delivery owner
        // can distinguish an oversized subtree from a smaller complete set.
        related_thread_ids.extend(
            thread_ids
                .iter()
                .take(crate::request_processors::thread_list_state::MAX_SUBTREE_DELIVERY_KEYS + 1)
                .copied(),
        );
        let root = self
            .thread_store
            .read_thread(StoreReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: false,
            })
            .await
            .map_err(|err| thread_store_archive_error("archive", err))?;
        if root.archived_at.is_none() {
            self.prepare_thread_for_archive(thread_id).await?;
            self.thread_store
                .archive_thread(StoreArchiveThreadParams { thread_id })
                .await
                .map_err(|err| thread_store_archive_error("archive", err))?;
            archived_thread_ids.push(thread_id);
        }

        // Only row-scoped reads can run alongside an earlier rollout move.
        // Full-index coverage can depend on that move settling.
        let preflight = |id| async move {
            (id, self.thread_store.preflight_archived_status(id).await)
        };
        let mut descendants = thread_ids.into_iter().skip(1).rev();
        let mut pending = FuturesOrdered::new();
        for id in descendants.by_ref().take(SUBTREE_PREFLIGHT_CONCURRENCY) {
            pending.push_back(preflight(id));
        }
        let mut ready = VecDeque::new();
        let mut failures = Vec::new();
        loop {
            let next = match ready.pop_front() {
                Some(row) => Some(row),
                None => pending.next().await,
            };
            let Some((descendant_thread_id, archived)) = next else {
                break;
            };
            // Replace exactly the consumed row; pending and ready together
            // stay within the same bounded lookahead window.
            if let Some(id) = descendants.next() {
                pending.push_back(preflight(id));
            }
            let archive = async {
                let archived = match archived {
                    Some(archived) => archived,
                    None => self.thread_store
                        .read_thread(StoreReadThreadParams {
                            thread_id: descendant_thread_id,
                            include_archived: true,
                            include_history: false,
                        })
                        .await
                        .map_err(|err| thread_store_archive_error("archive", err))?
                        .archived_at.is_some(),
                };
                if archived {
                    return Ok(false);
                }
                self.prepare_thread_for_archive(descendant_thread_id).await?;
                self.thread_store
                    .archive_thread(StoreArchiveThreadParams {
                        thread_id: descendant_thread_id,
                    })
                    .await
                    .map_err(|err| thread_store_archive_error("archive", err))?;
                Ok::<_, JSONRPCErrorError>(true)
            };
            tokio::pin!(archive);
            // Keep polling already-issued reads: a suspended read can own a
            // SQLite connection the archive needs for its move witness.
            let result = loop {
                tokio::select! {
                    biased;
                    result = &mut archive => break result,
                    Some(row) = pending.next(), if !pending.is_empty() => ready.push_back(row),
                }
            };
            match result {
                Ok(true) => archived_thread_ids.push(descendant_thread_id),
                Ok(false) => {}
                Err(error) => {
                    warn!(target: "codex_app_server_handlers::request_processors::thread_processor", %descendant_thread_id, message = %error.message,
                        "spawned descendant archive incomplete");
                    failures.push(serde_json::json!({
                        "threadId": descendant_thread_id.to_string(),
                        "message": error.message,
                    }));
                }
            }
        }
        if !failures.is_empty() {
            let failed_thread_ids = failures
                .iter()
                .filter_map(|failure| failure.get("threadId").cloned())
                .collect::<Vec<_>>();
            let mut error = internal_error(
                "subtree archive incomplete; retry thread/archive to finish remaining descendants",
            );
            error.data = Some(serde_json::json!({
                "reason": "partialArchive",
                "archivedThreadIds": archived_thread_ids,
                "failedThreadIds": failed_thread_ids,
                "failures": failures,
                "retryable": true,
            }));
            return Err(error);
        }
        Ok(ThreadArchiveResponse {})
    }

    async fn thread_unarchive_inner(
        &self,
        thread_id: ThreadId,
    ) -> Result<(ThreadUnarchiveResponse, ThreadUnarchivedNotification), JSONRPCErrorError> {
        let (response, thread_id) = self.thread_unarchive_response(thread_id).await?;
        Ok((response, ThreadUnarchivedNotification { thread_id }))
    }

    async fn thread_unarchive_response(
        &self,
        thread_id: ThreadId,
    ) -> Result<(ThreadUnarchiveResponse, String), JSONRPCErrorError> {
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
        let thread_id = thread.id.clone();
        Ok((ThreadUnarchiveResponse { thread }, thread_id))
    }
}

fn thread_store_archive_error(operation: &str, err: ThreadStoreError) -> JSONRPCErrorError {
    match err {
        ThreadStoreError::ThreadNotFound { thread_id } => thread_invalid_request(
            rollout_not_found(&thread_id),
            ThreadErrorReason::NotFound,
        ),
        ThreadStoreError::InvalidRequest { message } => invalid_request(message),
        err => internal_error(format!("failed to {operation} session: {err}")),
    }
}
