//! `thread/archive` request handling: the thread and every spawned descendant.

use std::collections::VecDeque;

use super::SUBTREE_PREFLIGHT_CONCURRENCY;
use super::ThreadRequestProcessor;
use super::removal::STOPPING_THREAD_LIMIT;
use super::resume_source::rollout_not_found;
use super::subtree_follow_up::SubtreeFollowUp;
use super::thread_identity::invalid_session_id;
use super::thread_invalid_request;
use codex_app_server_protocol_types::ThreadErrorReason;
use crate::request_processors::Arc;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::CodexThread;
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
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::thread_list_state::SubtreeDelivery;
use crate::request_processors::warn;
use futures::StreamExt as _;
use futures::stream::FuturesOrdered;
use tracing::Instrument;

fn archive_not_fenced(err: &impl std::fmt::Display) -> String {
    format!("failed to fence subtree archive: {err}")
}

/// Which descendants one pass archives.
#[derive(Clone, Copy)]
pub(super) enum ArchiveScope<'a> {
    Subtree,
    /// The ones an earlier pass could not archive, and only while the root is still archived.
    LeftOver(&'a [ThreadId]),
}

enum ArchiveFailure {
    /// Nothing was archived, because this thread has not stopped yet.
    StillStopping(Arc<CodexThread>),
    Refused(JSONRPCErrorError),
}

/// Descendants that stay unarchived after their root.
#[derive(Default)]
struct LeftBehind {
    retry: Vec<ThreadId>,
    /// Another attempt cannot help these.
    failures: Vec<serde_json::Value>,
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
                    let deadline = tokio::time::Instant::now() + STOPPING_THREAD_LIMIT;
                    loop {
                        processor
                            .thread_manager
                            .await_agent_subtree_removal_coverage()
                            .await
                            .map_err(|err| internal_error(archive_not_fenced(&err)))?;
                        let (_delivery, archived_thread_ids, result) =
                            processor.archive_pass(thread_id, ArchiveScope::Subtree).await;
                        match result {
                            Ok(left) => {
                                match partial_archive_error(&archived_thread_ids, left.failures) {
                                    Some(error) => processor.outgoing.send_error(request_id, error).await,
                                    None => {
                                        processor
                                            .outgoing
                                            .send_response(request_id, ThreadArchiveResponse {})
                                            .await;
                                    }
                                }
                                processor.send_thread_archived(archived_thread_ids).await;
                                processor.follow_up_subtree(thread_id, left.retry, SubtreeFollowUp::Archive);
                                return Ok(None);
                            }
                            Err(ArchiveFailure::StillStopping(thread)) => {
                                // Others can use the thread list while this one stops.
                                drop(_delivery);
                                if !processor.wait_for_stopping_thread(&thread, deadline).await {
                                    return Err(internal_error(format!(
                                        "thread {thread_id} writer did not quiesce; archive was not performed"
                                    )));
                                }
                            }
                            Err(ArchiveFailure::Refused(error)) => return Err(error),
                        }
                    }
                }
                .instrument(tracing::Span::current()),
            )
            .await
            .map_err(|error| internal_error(format!("archive task failed: {error}")))?
    }

    /// Archives descendants that an earlier pass left behind. Returns the ones still left.
    pub(super) async fn archive_left_over(
        &self,
        root: ThreadId,
        descendants: &[ThreadId],
    ) -> Vec<ThreadId> {
        let (_delivery, archived_thread_ids, result) =
            self.archive_pass(root, ArchiveScope::LeftOver(descendants)).await;
        self.send_thread_archived(archived_thread_ids).await;
        match result {
            Ok(left) => left.retry,
            Err(ArchiveFailure::StillStopping(_)) => descendants.to_vec(),
            Err(ArchiveFailure::Refused(error)) => {
                warn!(target: super::LOG_TARGET, %root, message = %error.message, "could not archive remaining descendants");
                descendants.to_vec()
            }
        }
    }

    async fn send_thread_archived(&self, thread_ids: Vec<ThreadId>) {
        for thread_id in thread_ids {
            self.outgoing
                .send_server_notification(ServerNotification::ThreadArchived(
                    ThreadArchivedNotification {
                        thread_id: thread_id.to_string(),
                    },
                ))
                .await;
        }
    }

    /// One pass under exclusive admission. The returned delivery guard orders the messages.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Archive is an exclusive thread-list mutation; hold the permit until it completes"
    )]
    async fn archive_pass(
        &self,
        thread_id: ThreadId,
        scope: ArchiveScope<'_>,
    ) -> (SubtreeDelivery, Vec<ThreadId>, Result<LeftBehind, ArchiveFailure>) {
        let delivery = self.thread_list_state_permit.acquire_mutation_delivery().await;
        let mut archived_thread_ids = Vec::new();
        let mut related_thread_ids = Vec::new();
        let result = {
            let _thread_list_state_permit = self.acquire_thread_list_state_permit().await;
            self.archive_subtree(thread_id, scope, &mut archived_thread_ids, &mut related_thread_ids)
                .await
        };
        let delivery = self.thread_list_state_permit.finish_subtree_delivery(
            delivery,
            thread_id,
            related_thread_ids
                .into_iter()
                .chain(archived_thread_ids.iter().copied()),
        );
        (delivery, archived_thread_ids, result)
    }

    async fn prepare_thread_for_archive(&self, thread_id: ThreadId) -> Result<(), Arc<CodexThread>> {
        if let Ok(thread) = self.thread_manager.get_thread(thread_id).await {
            let retired = self
                .retire_subtree_thread_runtime(thread_id, &thread, /*deleted*/ false)
                .await;
            if !matches!(retired, Ok(true)) {
                return Err(thread);
            }
        } else {
            self.listener_task_context().finalize_thread_teardown(thread_id).await;
        }
        Ok(())
    }

    async fn archive_subtree(
        &self,
        thread_id: ThreadId,
        scope: ArchiveScope<'_>,
        archived_thread_ids: &mut Vec<ThreadId>,
        related_thread_ids: &mut Vec<ThreadId>,
    ) -> Result<LeftBehind, ArchiveFailure> {
        // Reuse deletion's reversible admission fence. Never commit it: an
        // archived thread must remain resumable after unarchive.
        let (_archive_fence, mut thread_ids) = self
            .thread_manager
            .begin_agent_subtree_removal_if_covered(thread_id)
            .await
            .map_err(|err| ArchiveFailure::Refused(internal_error(archive_not_fenced(&err))))?;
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
            .map_err(|err| ArchiveFailure::Refused(thread_store_archive_error("archive", err)))?;
        if let ArchiveScope::LeftOver(descendants) = scope {
            if root.archived_at.is_none() {
                // The user restored the root, so its descendants stay too.
                return Ok(LeftBehind::default());
            }
            thread_ids.retain(|id| *id == thread_id || descendants.contains(id));
        } else if root.archived_at.is_none() {
            self.prepare_thread_for_archive(thread_id)
                .await
                .map_err(ArchiveFailure::StillStopping)?;
            self.thread_store
                .archive_thread(StoreArchiveThreadParams { thread_id })
                .await
                .map_err(|err| ArchiveFailure::Refused(thread_store_archive_error("archive", err)))?;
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
        let mut left = LeftBehind::default();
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
            let archive = self.archive_descendant(descendant_thread_id, archived);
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
                    let retry = error.as_ref().is_none_or(may_archive_later);
                    let message = error.map_or_else(
                        || "the thread is still stopping".to_string(),
                        |error| thread_store_archive_error("archive", error).message,
                    );
                    warn!(target: "codex_app_server_handlers::request_processors::thread_processor", %descendant_thread_id, %message, retry,
                        "spawned descendant archive incomplete");
                    if retry {
                        left.retry.push(descendant_thread_id);
                    } else {
                        left.failures.push(serde_json::json!({
                            "threadId": descendant_thread_id.to_string(),
                            "message": message,
                        }));
                    }
                }
            }
        }
        Ok(left)
    }

    /// Whether this call archived the descendant. An error without a cause: it has not stopped yet.
    async fn archive_descendant(
        &self,
        thread_id: ThreadId,
        archived: Option<bool>,
    ) -> Result<bool, Option<ThreadStoreError>> {
        let archived = match archived {
            Some(archived) => archived,
            None => self
                .thread_store
                .read_thread(StoreReadThreadParams {
                    thread_id,
                    include_archived: true,
                    include_history: false,
                })
                .await
                .map_err(Some)?
                .archived_at
                .is_some(),
        };
        if archived {
            return Ok(false);
        }
        self.prepare_thread_for_archive(thread_id).await.map_err(|_| None)?;
        self.thread_store
            .archive_thread(StoreArchiveThreadParams { thread_id })
            .await
            .map_err(Some)?;
        Ok(true)
    }
}

fn may_archive_later(error: &ThreadStoreError) -> bool {
    !matches!(
        error,
        ThreadStoreError::ThreadNotFound { .. }
            | ThreadStoreError::InvalidRequest { .. }
            | ThreadStoreError::RolloutUnreadable(_)
            | ThreadStoreError::Unsupported { .. }
    )
}

/// The root is archived. What failed for good stays named, so that it is not taken as archived.
fn partial_archive_error(
    archived_thread_ids: &[ThreadId],
    failures: Vec<serde_json::Value>,
) -> Option<JSONRPCErrorError> {
    if failures.is_empty() {
        return None;
    }
    let failed_thread_ids = failures
        .iter()
        .filter_map(|failure| failure.get("threadId").cloned())
        .collect::<Vec<_>>();
    let mut error = internal_error("thread archived, but some descendants cannot be archived");
    error.data = Some(serde_json::json!({
        "reason": "partialArchive",
        "archivedThreadIds": archived_thread_ids,
        "failedThreadIds": failed_thread_ids,
        "failures": failures,
        "retryable": false,
    }));
    Some(error)
}

pub(super) fn thread_store_archive_error(operation: &str, err: ThreadStoreError) -> JSONRPCErrorError {
    match err {
        ThreadStoreError::ThreadNotFound { thread_id } => thread_invalid_request(
            rollout_not_found(&thread_id),
            ThreadErrorReason::NotFound,
        ),
        ThreadStoreError::InvalidRequest { message } => invalid_request(message),
        err => internal_error(format!("failed to {operation} session: {err}")),
    }
}
