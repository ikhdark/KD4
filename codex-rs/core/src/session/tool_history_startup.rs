//! Owns bringing the completed-tool ledger into a starting session.

use crate::session::*;

impl Session {
    pub(crate) async fn finalize_initial_tool_history_state(
        &self,
        codex_home: &std::path::Path,
        fork_source_thread_id: Option<ThreadId>,
    ) -> CodexResult<()> {
        let _tool_history_io_permit = self.acquire_tool_history_io_permit().await?;
        let mut snapshot = self.state.lock().await.tool_history_state();
        if let Some(source_thread_id) = fork_source_thread_id {
            let (reminted, dropped_candidates) =
                crate::tool_history::remint_tool_history_state_for_fork(
                    codex_home,
                    &source_thread_id.to_string(),
                    &self.thread_id.to_string(),
                    snapshot,
                )
                .await
                .map_err(CodexErr::Fatal)?;
            snapshot = reminted;
            if dropped_candidates != 0 {
                tracing::warn!(target: "codex_core::session",
                    dropped_candidates,
                    source_thread_id = %source_thread_id,
                    target_thread_id = %self.thread_id,
                    "forked completed-tool history fell back to bounded canonical outputs"
                );
            }
        }
        // Add/validate the new protections before persistence, but never release
        // prior protections until the replacement ledger has committed.
        let reconciled = crate::tool_history::prepare_tool_history_state(
            codex_home,
            &self.thread_id.to_string(),
            snapshot,
        )
        .await
        .map_err(|error| {
            CodexErr::Fatal(format!(
                "completed-tool evidence could not be verified; original history retained: {error}"
            ))
        })?;
        crate::tool_history::persist_tool_history_state(
            codex_home,
            &self.thread_id.to_string(),
            &reconciled,
        )
        .await
        .map_err(|error| {
            CodexErr::Fatal(format!(
                "failed to persist initial completed-tool history: {error}"
            ))
        })?;
        self.state
            .lock()
            .await
            .set_tool_history_state(reconciled.clone());
        self.tool_history_persistence
            .replace_mirror(reconciled.clone())
            .await;
        crate::tools::command_output_artifact::prune_active_tool_history_artifact_protection(
            codex_home,
            &self.thread_id.to_string(),
            &reconciled.artifact_references(),
        )
        .await
        .map_err(|error| {
            CodexErr::Fatal(format!(
                "failed to finalize initial tool-history artifact cleanup: {error}"
            ))
        })?;
        Ok(())
    }
}
