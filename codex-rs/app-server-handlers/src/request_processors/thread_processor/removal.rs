//! Owns clearing app-server state for a thread that is going away.

use super::ThreadRequestProcessor;
use super::super::Arc;
use super::super::CodexErr;
use super::super::CodexThread;
use super::super::JSONRPCErrorError;
use super::super::Result;
use super::super::THREAD_SHUTDOWN_TIMEOUT;
use super::super::ThreadId;
use super::super::internal_error;
use super::super::retry_owned_thread_retirement;
use super::super::wait_for_thread_shutdown;
use super::super::warn;

impl ThreadRequestProcessor {
    /// Clears app-server state after a failed setup was rolled back, unless a
    /// thread is still loaded under that ID. Returns that thread.
    pub(super) async fn finalize_failed_thread_setup(
        &self,
        thread_id: ThreadId,
        rollback_succeeded: bool,
    ) -> Option<Arc<CodexThread>> {
        let still_loaded = if rollback_succeeded {
            None
        } else {
            self.thread_manager.get_thread(thread_id).await.ok()
        };
        if still_loaded.is_none() {
            self.finalize_thread_teardown(thread_id).await;
        }
        still_loaded
    }

    pub(super) async fn finalize_thread_teardown(&self, thread_id: ThreadId) {
        self.finalize_thread_teardown_with_disposition(thread_id, /*deleted*/ false)
            .await;
    }

    async fn finalize_thread_teardown_with_disposition(&self, thread_id: ThreadId, deleted: bool) {
        self.thread_manager
            .cleanup_absent_thread_with(thread_id, || {
                self.cleanup_retired_thread_state(thread_id, deleted)
            })
            .await;
    }

    async fn cleanup_retired_thread_state(&self, thread_id: ThreadId, deleted: bool) {
        if let Some(queue) = &self.thread_queue_processor {
            if deleted {
                queue.retire_deleted_thread(thread_id).await;
            } else {
                queue.retire_thread(thread_id).await;
            }
        }
        // Only the task owning an unload may release its closing marker.
        self.outgoing
            .cancel_requests_for_thread(thread_id, /*error*/ None)
            .await;
        self.thread_state_manager
            .remove_thread_state(thread_id)
            .await;
        self.thread_watch_manager
            .remove_thread(&thread_id.to_string())
            .await;
    }

    pub(super) async fn retire_subtree_thread_runtime(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
        deleted: bool,
    ) -> Result<bool, CodexErr> {
        self.thread_manager
            .retire_thread_with_cleanup(
                thread_id,
                expected_thread,
                THREAD_SHUTDOWN_TIMEOUT,
                /*allow_confirmed_loop_failure*/ false,
                |_, replacement_present| async move {
                    if !replacement_present {
                        self.cleanup_retired_thread_state(thread_id, deleted).await;
                    }
                },
            )
            .await
    }

    pub(super) async fn quiesce_thread_for_removal(
        &self,
        thread_id: ThreadId,
    ) -> Result<(), JSONRPCErrorError> {
        if let Ok(conversation) = self.thread_manager.get_thread(thread_id).await
            && wait_for_thread_shutdown(&conversation).await.is_err()
        {
            return Err(internal_error(format!(
                "thread {thread_id} shutdown or persistence retirement is unconfirmed; deletion was not performed"
            )));
        }
        Ok(())
    }

    pub(super) async fn prepare_thread_for_removal(&self, thread_id: ThreadId) {
        // The durable commit permanently fences this ID before handing its
        // physical owner to the post-commit retirement task. It can disappear,
        // but no replacement can be installed.
        let mut evicted = Vec::new();
        self.fallback_history_projections.lock().await.retain(|entry| {
            if entry.thread_id == thread_id {
                evicted.push(Arc::clone(&entry.projection));
                false
            } else {
                true
            }
        });
        drop(evicted);
        if let Some(thread) = self.thread_manager.committed_thread_cleanup_owner(thread_id).await {
            if !retry_owned_thread_retirement(thread_id, || {
                self.retire_subtree_thread_runtime(thread_id, &thread, /*deleted*/ true)
            })
            .await
            {
                warn!(target: super::LOG_TARGET, %thread_id, "preserving unexpected replacement during committed thread teardown");
            }
        } else {
            self.finalize_thread_teardown_with_disposition(thread_id, /*deleted*/ true)
                .await;
        }
    }
}
