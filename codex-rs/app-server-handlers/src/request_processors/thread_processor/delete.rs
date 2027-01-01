//! `thread/delete` request handling.

use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use tracing::Instrument;
use super::SUBTREE_PREFLIGHT_CONCURRENCY;
use super::removal::STOPPING_THREAD_LIMIT;
use crate::request_processors::Arc;
use crate::request_processors::CodexThread;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::ServerNotification;
use crate::request_processors::StoreDeleteThreadParams;
use crate::request_processors::StoreReadThreadParams;
use crate::request_processors::ThreadDeleteParams;
use crate::request_processors::ThreadDeleteResponse;
use crate::request_processors::ThreadDeletedNotification;
use crate::request_processors::ThreadId;
use super::ThreadRequestProcessor;
use crate::request_processors::ThreadStoreError;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::thread_access::parse_thread_id_for_request;
use codex_state::thread_not_found;

fn deletion_not_fenced(err: &impl std::fmt::Display) -> String {
    format!("failed to fence subtree deletion: {err}")
}

enum DeleteFailure {
    /// Nothing was deleted, because this thread has not stopped yet.
    StillStopping(ThreadId, Arc<CodexThread>),
    Refused(JSONRPCErrorError),
}

impl From<JSONRPCErrorError> for DeleteFailure {
    fn from(error: JSONRPCErrorError) -> Self {
        Self::Refused(error)
    }
}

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
                    let thread_id = parse_thread_id_for_request(&params.thread_id)?;
                    let deadline = tokio::time::Instant::now() + STOPPING_THREAD_LIMIT;
                    let (delivery, deleted_thread_ids, related_thread_ids, result) = loop {
                        processor
                            .thread_manager
                            .await_agent_subtree_removal_coverage()
                            .await
                            .map_err(|err| internal_error(deletion_not_fenced(&err)))?;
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
                                    params.archived_only,
                                    &mut deleted_thread_ids,
                                    &mut related_thread_ids,
                                )
                                .await
                        };
                        let result = match result {
                            Ok(response) => Ok(response),
                            Err(DeleteFailure::Refused(error)) => Err(error),
                            Err(DeleteFailure::StillStopping(stopping_id, thread)) => {
                                // Nothing is deleted yet. Others can use the thread list while
                                // this one stops.
                                drop(delivery);
                                if processor.wait_for_stopping_thread(&thread, deadline).await {
                                    continue;
                                }
                                return Err(internal_error(format!(
                                    "thread {stopping_id} shutdown or persistence retirement is unconfirmed; deletion was not performed"
                                )));
                            }
                        };
                        break (delivery, deleted_thread_ids, related_thread_ids, result);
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
                        tracing::warn!(target: "codex_app_server_handlers::request_processors::thread_delete", %err, "failed to flush SQLite logs");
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
        archived_only: bool,
        deleted_thread_ids: &mut Vec<ThreadId>,
        related_thread_ids: &mut Vec<ThreadId>,
    ) -> Result<ThreadDeleteResponse, DeleteFailure> {
        let (mut removal_guard, mut levels) = self
            .thread_manager
            .begin_agent_subtree_removal_levels_if_covered(thread_id)
            .await
            .map_err(|err| internal_error(deletion_not_fenced(&err)))?;

        // Preserve the original deepest-first storage and receipt order.
        // Keep depth boundaries only for the runtime quiescence barrier.
        if archived_only {
            if self.state_db.is_none() {
                return Err(internal_error("cannot verify archive state without the thread index").into());
            }
        } else {
            self.validate_root_thread_delete(thread_id, levels.len() > 1)
                .await?;
        }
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
                .take(crate::request_processors::thread_list_state::MAX_SUBTREE_DELIVERY_KEYS + 1)
                .copied(),
        );

        // Preflight is read-only. Buffer it in delete order to surface the
        // same first failure, before stopping or deleting any thread.
        {
            let mut preflights = futures::stream::iter(delete_order.iter().copied())
                .map(|thread_id| async move {
                    if archived_only {
                        let stored = self.thread_store.read_thread(StoreReadThreadParams {
                            thread_id,
                            include_archived: true,
                            include_history: false,
                        }).await?;
                        if stored.archived_at.is_none() {
                            return Err(ThreadStoreError::InvalidRequest {
                                message: format!("thread is not archived: {thread_id}"),
                            });
                        }
                    }
                    self.thread_store
                        .preflight_delete_thread(StoreDeleteThreadParams { thread_id })
                        .await
                })
                .buffered(SUBTREE_PREFLIGHT_CONCURRENCY);
            while let Some(result) = preflights.next().await {
                match result {
                    Ok(()) => {}
                    Err(ThreadStoreError::ThreadNotFound { .. }) if !archived_only => {}
                    Err(err) => return Err(thread_store_delete_error(err).into()),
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
                (index, self.quiesce_thread_for_removal(id).await.map_err(|thread| (id, thread)))
            };
            let mut remaining = level.into_iter().enumerate();
            let mut running: FuturesUnordered<_> = remaining
                .by_ref()
                .take(SUBTREE_PREFLIGHT_CONCURRENCY)
                .map(retire)
                .collect();
            let mut failure = None;
            while let Some((index, outcome)) = running.next().await {
                if let Err(stopping) = outcome {
                    if failure.as_ref().is_none_or(|(first, _)| index < *first) {
                        failure = Some((index, stopping));
                    }
                } else if failure.is_none()
                    && let Some(next) = remaining.next()
                {
                    running.push(retire(next));
                }
            }
            if let Some((_, (id, thread))) = failure {
                return Err(DeleteFailure::StillStopping(id, thread));
            }
        }

        let mut staged_delete = self
            .thread_store
            .stage_thread_deletes(delete_order.as_slice())
            .await
            .map_err(thread_store_delete_error)?;
        if archived_only && let Err(err) = staged_delete.verify_archived_only().await {
            staged_delete.rollback().await;
            return Err(thread_store_delete_error(err).into());
        }
        if let Some(state_db) = self.state_db.as_ref()
            && let Err(err) = staged_delete
                .database_decision(async {
                    if archived_only {
                        state_db.delete_archived_thread_subtree_strict(thread_id, &delete_order).await
                    } else {
                        state_db.delete_thread_subtree_strict(thread_id, &delete_order).await
                    }
                })
                .await
        {
            staged_delete.rollback().await;
            return Err(internal_error(format!(
                "failed to delete app-server state for {thread_id}: {err}"
            ))
            .into());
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
        Ok(ThreadDeleteResponse {})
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
        if self.thread_manager.get_thread(thread_id).await.is_ok() {
            return Ok(());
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
            invalid_request(thread_not_found(&thread_id))
        }
        ThreadStoreError::InvalidRequest { message } => invalid_request(message),
        err => internal_error(format!("failed to delete thread: {err}")),
    }
}
