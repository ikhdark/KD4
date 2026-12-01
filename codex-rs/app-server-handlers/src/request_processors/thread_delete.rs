//! `thread/delete` request handling.

use tracing::Instrument;
use super::thread_processor::unsupported_thread_store_operation;
use super::ClientResponsePayload;
use super::ConnectionRequestId;
use super::JSONRPCErrorError;
use super::Result;
use super::ServerNotification;
use super::StoreDeleteThreadParams;
use super::StoreReadThreadParams;
use super::ThreadDeleteParams;
use super::ThreadDeleteResponse;
use super::ThreadDeletedNotification;
use super::ThreadId;
use super::ThreadRequestProcessor;
use super::ThreadStoreError;
use super::error;
use super::internal_error;
use super::invalid_request;
use super::warn;

impl ThreadRequestProcessor {
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Keep exclusive thread-list admission through the durable deletion boundary"
    )]
    pub(crate) async fn thread_delete(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadDeleteParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let processor = self.clone();
        // Retain custody after commit even if the originating RPC is cancelled:
        // dispatch exact-instance cleanup and publish every completed deletion.
        self.background_tasks
            .spawn(
                async move {
                    let mut deleted_thread_ids = Vec::new();
                    let result = {
                        let _thread_list_state_permit =
                            processor.acquire_thread_list_state_permit().await;
                        processor
                            .thread_delete_response(params, &mut deleted_thread_ids)
                            .await
                    };
                    if !deleted_thread_ids.is_empty() {
                        let retire_processor = processor.clone();
                        let retire_ids = deleted_thread_ids.clone();
                        // The removal guard has permanently fenced these IDs.
                        // This tracked owner can retry without retaining global
                        // admission or delaying the durable deletion receipt.
                        drop(processor.background_tasks.spawn(
                            async move {
                                futures::future::join_all(retire_ids.into_iter().map(|thread_id| {
                                    retire_processor.prepare_thread_for_removal(thread_id)
                                }))
                                .await;
                            }
                            .instrument(tracing::Span::current()),
                        ));
                    }
                    // Let log entries buffered for the deleted threads settle before the
                    // response is published, but only for a bounded time: the flush is
                    // queued behind every pending insert batch and each batch can wait out
                    // the SQLite busy timeout, so a locked logs database must not hold the
                    // response (or the thread/deleted notifications) back indefinitely.
                    // Deletion is already committed, and the durable deletion fence drops
                    // late entries for deleted threads, so proceeding is safe.
                    if !deleted_thread_ids.is_empty()
                        && let Some(log_db) = processor.log_db.as_ref()
                        && let Err(err) = log_db
                            .flush_within(codex_state::log_db::REQUEST_FLUSH_TIMEOUT)
                            .await
                    {
                        tracing::warn!(%err, "failed to flush SQLite logs");
                    }
                    match result {
                        Ok(response) => {
                            processor
                                .outgoing
                                .send_response(request_id.clone(), response)
                                .await;
                            processor
                                .send_thread_deleted_notifications(deleted_thread_ids)
                                .await;
                            Ok(None)
                        }
                        Err(error) if !deleted_thread_ids.is_empty() => {
                            processor.outgoing.send_error(request_id, error).await;
                            processor
                                .send_thread_deleted_notifications(deleted_thread_ids)
                                .await;
                            Ok(None)
                        }
                        Err(error) => Err(error),
                    }
                }
                .instrument(tracing::Span::current()),
            )
            .await
            .map_err(|error| internal_error(format!("delete task failed: {error}")))?
    }

    async fn thread_delete_response(
        &self,
        params: ThreadDeleteParams,
        deleted_thread_ids: &mut Vec<ThreadId>,
    ) -> Result<ThreadDeleteResponse, JSONRPCErrorError> {
        let thread_id = ThreadId::from_string(&params.thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;

        let (mut removal_guard, thread_ids) = self
            .thread_manager
            .begin_agent_subtree_removal(thread_id)
            .await
            .map_err(|err| internal_error(format!("failed to fence subtree deletion: {err}")))?;

        self.validate_root_thread_delete(thread_id, thread_ids.len() > 1)
            .await?;
        let mut delete_order: Vec<_> = thread_ids.iter().skip(1).rev().copied().collect();
        delete_order.push(thread_id);

        for thread_id_to_delete in delete_order.iter().copied() {
            match self
                .thread_store
                .preflight_delete_thread(StoreDeleteThreadParams {
                    thread_id: thread_id_to_delete,
                })
                .await
            {
                Ok(()) | Err(ThreadStoreError::ThreadNotFound { .. }) => {}
                Err(err) => return Err(thread_store_delete_error(err)),
            }
        }

        // Keep addressable runtime ownership while shutdown is uncertain. No
        // durable deletion (including staging) may precede this subtree barrier.
        for thread_id_to_delete in delete_order.iter().copied() {
            self.quiesce_thread_for_removal(thread_id_to_delete).await?;
        }

        if let Some(local_store) = self
            .thread_store
            .as_any()
            .downcast_ref::<codex_thread_store::LocalThreadStore>()
        {
            let staged_delete = local_store
                .stage_thread_deletes(delete_order.as_slice())
                .await
                .map_err(thread_store_delete_error)?;
            if let Some(state_db) = self.state_db.as_ref()
                && let Err(err) = state_db
                    .delete_thread_subtree_strict(thread_id, delete_order.as_slice())
                    .await
            {
                staged_delete.rollback().await;
                return Err(internal_error(format!(
                    "failed to delete app-server state for {thread_id}: {err}"
                )));
            }
            let database_committed = self.state_db.is_some();
            if database_committed {
                // The primary transaction is already irreversible. Carry
                // its receipt even if finishing the filesystem stage fails.
                removal_guard.commit(delete_order.as_slice());
                deleted_thread_ids.extend(delete_order.iter().copied());
            }
            staged_delete
                .commit(database_committed)
                .await
                .map_err(thread_store_delete_error)?;
            if !database_committed {
                // A failed filesystem commit restored the staged rollouts and
                // must not retire their in-process ownership.
                removal_guard.commit(delete_order.as_slice());
                deleted_thread_ids.extend(delete_order);
            }
            return Ok(ThreadDeleteResponse {});
        }

        let mut completed_thread_ids = Vec::new();
        for thread_id_to_delete in delete_order.iter().copied() {
            match self
                .thread_store
                .delete_thread(StoreDeleteThreadParams {
                    thread_id: thread_id_to_delete,
                })
                .await
            {
                Ok(()) => {}
                Err(ThreadStoreError::ThreadNotFound { .. }) => {
                    warn!(
                        "thread {thread_id_to_delete} was already missing while deleting {thread_id}"
                    );
                }
                Err(err) => {
                    self.cleanup_deleted_thread_state(completed_thread_ids.as_slice(), thread_id)
                        .await;
                    return Err(thread_store_delete_error(err));
                }
            }
            removal_guard.commit_thread(thread_id_to_delete);
            completed_thread_ids.push(thread_id_to_delete);
            deleted_thread_ids.push(thread_id_to_delete);
        }

        if let Some(state_db) = self.state_db.as_ref() {
            state_db
                .delete_threads_strict(completed_thread_ids.as_slice())
                .await
                .map_err(|err| {
                    internal_error(format!(
                        "failed to delete app-server state for {thread_id}: {err}"
                    ))
                })?;
        }

        Ok(ThreadDeleteResponse {})
    }

    async fn cleanup_deleted_thread_state(
        &self,
        thread_ids: &[ThreadId],
        root_thread_id: ThreadId,
    ) {
        if thread_ids.is_empty() {
            return;
        }
        let Some(state_db) = self.state_db.as_ref() else {
            return;
        };
        if let Err(err) = state_db.delete_threads_strict(thread_ids).await {
            error!(
                "failed to clean up app-server state for partially deleted subtree {root_thread_id}: {err}"
            );
        }
    }

    async fn send_thread_deleted_notifications(&self, deleted_thread_ids: Vec<ThreadId>) {
        for thread_id in deleted_thread_ids {
            self.outgoing
                .send_server_notification(ServerNotification::ThreadDeleted(
                    ThreadDeletedNotification {
                        thread_id: thread_id.to_string(),
                    },
                ))
                .await;
        }
    }

    async fn validate_root_thread_delete(
        &self,
        thread_id: ThreadId,
        has_descendants: bool,
    ) -> Result<(), JSONRPCErrorError> {
        if let Ok(thread) = self.thread_manager.get_thread(thread_id).await {
            if !thread.config_snapshot().await.ephemeral {
                return Ok(());
            }
            return Err(invalid_request(format!(
                "thread is not persisted and cannot be deleted: {thread_id}"
            )));
        }
        match self
            .thread_store
            .read_thread(StoreReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: false,
            })
            .await
        {
            Ok(_) => Ok(()),
            Err(ThreadStoreError::ThreadNotFound { .. }) => {
                if has_descendants {
                    return Ok(());
                }
                let Some(state_db) = self.state_db.as_ref() else {
                    return Err(thread_store_delete_error(
                        ThreadStoreError::ThreadNotFound { thread_id },
                    ));
                };
                if state_db
                    .get_thread(thread_id)
                    .await
                    .map_err(|err| {
                        internal_error(format!(
                            "failed to read app-server state for {thread_id}: {err}"
                        ))
                    })?
                    .is_some()
                {
                    Ok(())
                } else {
                    Err(thread_store_delete_error(
                        ThreadStoreError::ThreadNotFound { thread_id },
                    ))
                }
            }
            Err(err) => Err(thread_store_delete_error(err)),
        }
    }
}

fn thread_store_delete_error(err: ThreadStoreError) -> JSONRPCErrorError {
    match err {
        ThreadStoreError::ThreadNotFound { thread_id } => {
            invalid_request(format!("thread not found: {thread_id}"))
        }
        ThreadStoreError::InvalidRequest { message } => invalid_request(message),
        ThreadStoreError::Unsupported { operation } => {
            unsupported_thread_store_operation(operation)
        }
        err => internal_error(format!("failed to delete thread: {err}")),
    }
}
