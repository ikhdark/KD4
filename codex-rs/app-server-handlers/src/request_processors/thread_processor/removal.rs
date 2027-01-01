//! Owns clearing app-server state for a thread that is going away.

use super::ThreadRequestProcessor;
use super::super::Arc;
use super::super::CodexErr;
use super::super::CodexThread;
use super::super::Duration;
use super::super::ListenerTaskContext;
use super::super::Result;
use super::super::thread_lifecycle::clear_retired_thread_state;
use super::super::THREAD_SHUTDOWN_TIMEOUT;
use super::super::ThreadId;
use super::super::retry_owned_thread_retirement;
use super::super::wait_for_thread_shutdown;
use super::super::warn;

impl ListenerTaskContext {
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
        // Only the task owning an unload may release its closing marker.
        clear_retired_thread_state(
            &self.outgoing,
            &self.thread_state_manager,
            &self.thread_watch_manager,
            self.thread_queue_processor.as_ref(),
            thread_id,
            deleted,
        )
        .await;
    }
}

/// How long an accepted archive or delete waits for a thread that has not stopped yet.
pub(super) const STOPPING_THREAD_LIMIT: Duration = Duration::from_secs(120);

impl ThreadRequestProcessor {
    /// Waits until a thread that was told to stop has settled, so that its removal can be planned
    /// again. The caller holds no permit. False if the time is up or the server closes.
    pub(super) async fn wait_for_stopping_thread(
        &self,
        thread: &CodexThread,
        deadline: tokio::time::Instant,
    ) -> bool {
        const LOOK_AGAIN: Duration = Duration::from_secs(1);
        let settled = thread.wait_for_orderly_retirement();
        tokio::pin!(settled);
        loop {
            // Shutdown waits for this task, so it must notice that the server closes.
            if self.background_tasks.is_closed() || tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::select! {
                result = &mut settled => {
                    if result.is_err() {
                        tokio::time::sleep(LOOK_AGAIN).await;
                    }
                    return true;
                }
                () = tokio::time::sleep(LOOK_AGAIN) => {}
            }
        }
    }

    pub(super) async fn retire_subtree_thread_runtime(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
        deleted: bool,
    ) -> Result<bool, CodexErr> {
        let context = self.listener_task_context();
        let context = &context;
        self.thread_manager
            .retire_thread_with_cleanup(
                thread_id,
                expected_thread,
                THREAD_SHUTDOWN_TIMEOUT,
                /*allow_confirmed_loop_failure*/ false,
                |_, replacement_present| async move {
                    if !replacement_present {
                        context.cleanup_retired_thread_state(thread_id, deleted).await;
                    }
                },
            )
            .await
    }

    /// Hands back the thread if it has not stopped yet.
    pub(super) async fn quiesce_thread_for_removal(
        &self,
        thread_id: ThreadId,
    ) -> Result<(), Arc<CodexThread>> {
        if let Ok(conversation) = self.thread_manager.get_thread(thread_id).await
            && wait_for_thread_shutdown(&conversation).await.is_err()
        {
            return Err(conversation);
        }
        Ok(())
    }

    pub(super) async fn prepare_thread_for_removal(&self, thread_id: ThreadId) {
        // The durable commit permanently fences this ID before handing its
        // physical owner to the post-commit retirement task. It can disappear,
        // but no replacement can be installed.
        if let Some(thread) = self.thread_manager.committed_thread_cleanup_owner(thread_id).await {
            if !retry_owned_thread_retirement(thread_id, || {
                self.retire_subtree_thread_runtime(thread_id, &thread, /*deleted*/ true)
            })
            .await
            {
                warn!(target: super::LOG_TARGET, %thread_id, "preserving unexpected replacement during committed thread teardown");
            }
        } else {
            self.listener_task_context()
                .finalize_thread_teardown_with_disposition(thread_id, /*deleted*/ true)
                .await;
        }
    }
}
