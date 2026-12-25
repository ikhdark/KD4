//! Owns publishing a wait result with its cursor as one recoverable delivery.

// A wait may stop observing capture while artifact I/O is still in
// progress. Keep a guard in the tracked producer and its returned value so
// a deadline or forced abort cannot strand an unpublished artifact.
pub(super) struct PendingWakeArtifact {
    pub(super) artifact: crate::tools::command_output_artifact::CanonicalOutputArtifact,
    cleanup: Option<(tokio_util::task::TaskTracker, std::path::PathBuf, String)>,
}

impl PendingWakeArtifact {
    pub(super) async fn capture(
        session: &crate::session::session::Session,
        home: &std::path::Path,
        canonical: codex_tools::CanonicalToolResult,
    ) -> Result<Self, tokio::sync::oneshot::error::RecvError> {
        let tracker = session.terminal_tasks.clone();
        let home = home.to_path_buf();
        let thread_id = session.thread_id.to_string();
        let (captured, receipt) = tokio::sync::oneshot::channel();
        session.terminal_tasks.spawn(async move {
            let artifact = crate::tools::command_output_artifact::create_durable_recovery_artifact(
                &home, &thread_id, &canonical,
            ).await;
            // If the receiver is gone, drop the guard before this producer
            // leaves the tracker so shutdown also owns the cleanup.
            let _ = captured.send(Self { artifact, cleanup: Some((tracker, home, thread_id)) });
        });
        receipt.await
    }

    pub(super) fn retain(&mut self) {
        self.cleanup = None;
    }
}

impl Drop for PendingWakeArtifact {
    fn drop(&mut self) {
        if !self.artifact.complete {
            return;
        }
        if let Some((tracker, home, thread_id)) = self.cleanup.take()
            && let Some(id) = self.artifact.id
        {
            tracker.spawn(async move {
                if let Err(error) = crate::tools::command_output_artifact::release_unpublished_durable_receipt_artifact(
                    &home, &thread_id, id,
                ).await {
                    tracing::warn!(target: super::WAIT_TRACE_TARGET, %error, "wait_agent abandoned delivery cleanup failed");
                }
            });
        }
    }
}
