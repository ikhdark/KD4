//! `thread/delete` request handling.

use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use tracing::Instrument;
use super::thread_processor::SUBTREE_PREFLIGHT_CONCURRENCY;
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
                    let thread_id = ThreadId::from_string(&params.thread_id)
                        .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;
                    processor
                        .thread_manager
                        .await_agent_subtree_removal_coverage()
                        .await
                        .map_err(|err| internal_error(format!("failed to fence subtree deletion: {err}")))?;
                    let delivery = processor
                        .thread_list_state_permit
                        .acquire_mutation_delivery()
                        .await;
                    let mut deleted_thread_ids = Vec::new();
                    let mut related_thread_ids = Vec::new();
                    let result = {
                        let _thread_list_state_permit =
                            processor.acquire_thread_list_state_permit().await;
                        processor
                            .thread_delete_response(
                                thread_id,
                                &mut deleted_thread_ids,
                                &mut related_thread_ids,
                            )
                            .await
                    };
                    let _delivery = processor.thread_list_state_permit.finish_subtree_delivery(
                        delivery,
                        thread_id,
                        related_thread_ids
                            .into_iter()
                            .chain(deleted_thread_ids.iter().copied()),
                    );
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
        thread_id: ThreadId,
        deleted_thread_ids: &mut Vec<ThreadId>,
        related_thread_ids: &mut Vec<ThreadId>,
    ) -> Result<ThreadDeleteResponse, JSONRPCErrorError> {
        let (mut removal_guard, mut levels) = self
            .thread_manager
            .begin_agent_subtree_removal_levels_if_covered(thread_id)
            .await
            .map_err(|err| internal_error(format!("failed to fence subtree deletion: {err}")))?;

        // Preserve the original deepest-first storage and receipt order.
        // Keep depth boundaries only for the runtime quiescence barrier.
        self.validate_root_thread_delete(thread_id, levels.len() > 1)
            .await?;
        levels.reverse();
        for level in &mut levels {
            level.reverse();
        }
        let delete_order: Vec<_> = levels.iter().flatten().copied().collect();
        // Keep one sentinel member over the bound so the delivery owner
        // can distinguish an oversized subtree from a smaller complete set.
        related_thread_ids.extend(
            delete_order
                .iter()
                .take(super::thread_list_state::MAX_SUBTREE_DELIVERY_KEYS + 1)
                .copied(),
        );

        // Preflight is read-only. Buffer it in delete order to surface the
        // same first failure, before stopping or deleting any thread.
        {
            let mut preflights = futures::stream::iter(delete_order.iter().copied())
                .map(|thread_id| {
                    self.thread_store
                        .preflight_delete_thread(StoreDeleteThreadParams { thread_id })
                })
                .buffered(SUBTREE_PREFLIGHT_CONCURRENCY);
            while let Some(result) = preflights.next().await {
                match result {
                    Ok(()) | Err(ThreadStoreError::ThreadNotFound { .. }) => {}
                    Err(err) => return Err(thread_store_delete_error(err)),
                }
            }
        }

        // Only same-depth peers share this bounded shutdown window. Refill
        // it as peers finish so one slow peer doesn't block a free slot.
        // On the first observed failure, stop admission and drain the peers
        // already admitted. Report the earliest failure in storage order;
        // never start an ancestor after a descendant failure.
        // No durable deletion (including staging) precedes the full barrier.
        for level in levels {
            let retire = |(index, id)| async move {
                (index, self.quiesce_thread_for_removal(id).await)
            };
            let mut remaining = level.into_iter().enumerate();
            let mut running: FuturesUnordered<_> = remaining
                .by_ref()
                .take(SUBTREE_PREFLIGHT_CONCURRENCY)
                .map(retire)
                .collect();
            let mut failure = None;
            while let Some((index, outcome)) = running.next().await {
                if let Err(error) = outcome {
                    if failure.as_ref().is_none_or(|(first, _)| index < *first) {
                        failure = Some((index, error));
                    }
                } else if failure.is_none()
                    && let Some(next) = remaining.next()
                {
                    running.push(retire(next));
                }
            }
            if let Some((_, error)) = failure {
                return Err(error);
            }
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
