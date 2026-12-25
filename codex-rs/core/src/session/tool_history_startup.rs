//! Owns bringing the completed-tool ledger into a starting session.

use codex_conversation::tool_history::ToolHistoryLoadOutcome;

use super::startup_warnings::StartupWarnings;
use crate::session::*;

/// Returns `None` when this start restores no completed-tool history.
pub(super) async fn load_initial_tool_history(
    config: &Config,
    restores_initial_tool_history: bool,
    tool_history_fork_source: Option<ThreadId>,
    thread_id: ThreadId,
) -> Option<ToolHistoryLoadOutcome> {
    if !config.completed_tool_history_projection || !restores_initial_tool_history {
        return None;
    }
    Some(if let Some(source_thread_id) = tool_history_fork_source {
        crate::tool_history::load_tool_history_state_for_fork(
            config.codex_home.as_path(),
            &source_thread_id.to_string(),
        )
        .await
    } else {
        crate::tool_history::load_tool_history_state_for_initialization(
            config.codex_home.as_path(),
            &thread_id.to_string(),
        )
        .await
    })
}

/// Installs the loaded ledger and returns whether this session may only read it.
pub(super) fn install_initial_tool_history(
    state: &mut SessionState,
    initial_tool_history: Option<ToolHistoryLoadOutcome>,
    tool_history_fork_source: Option<ThreadId>,
    startup_warnings: &mut StartupWarnings,
) -> bool {
    let mut tool_history_read_only = false;
    if let Some(tool_history) = initial_tool_history {
        // Only a change this load made (checkpointed prefix, quarantined
        // ledger) is recorded once; a source every load reports again
        // (unsupported, unreadable, unretired) is delivered live only.
        let one_shot = tool_history.warning_is_one_shot();
        let (tool_history, ledger_warning) = tool_history.into_state_and_warning();
        if let Some(mut message) = ledger_warning {
            // A recurring warning means the unreadable, unsupported or
            // unretired source is still in place. Never write a partial
            // mirror over it, even if access changes during the session.
            // A fork writes to its own ledger, not the warned-about parent.
            tool_history_read_only = !one_shot && tool_history_fork_source.is_none();
            if tool_history_read_only {
                message.push_str(". Completed-tool history is read-only for this session.");
            }
            tracing::warn!(target: "codex_core::session::session", "{message}");
            if one_shot {
                startup_warnings.push_for_thread_state(message);
            } else {
                startup_warnings.push(message);
            }
        }
        state.set_tool_history_state(tool_history);
    }
    tool_history_read_only
}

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
