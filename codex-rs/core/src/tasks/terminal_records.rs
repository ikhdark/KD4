//! Owns saving a turn's outstanding records before its terminal event.

use crate::session::turn_context::TurnContext;
use crate::tasks::Session;
use crate::tasks::TerminalFinalization;
use crate::tasks::TurnTerminalOutcome;
use std::sync::Arc;
use tracing::warn;

pub(crate) const RECORD_NOT_SAVED: &str = "not durably saved";

/// A turn whose record could not be saved still happened; only crash-safe
/// resumption of its final state is in doubt. Name the turn so diagnostics
/// cannot be mistaken for the persistence outcome of a queued successor.
pub(crate) fn unsaved_turn_record_warning(turn_id: &str, unsaved: &str) -> String {
    format!(
        "Turn {turn_id} ended, but its record was {RECORD_NOT_SAVED}: {unsaved}. Its effects stand; resuming this thread after a crash or restart may not show that turn's final state."
    )
}

impl Session {
    pub(super) async fn save_outstanding_records(
        self: &Arc<Self>,
        finalization: &mut TerminalFinalization,
        turn_context: &Arc<TurnContext>,
    ) -> Vec<String> {
        let mut unsaved_records = Vec::new();
        if let Err(err) = self
            .flush_rollout_after_ordered_commits(turn_context)
            .await
        {
            warn!(target: "codex_core::tasks",
                turn_id = %turn_context.sub_id,
                "failed to flush rollout before terminal event: {err}"
            );
            unsaved_records.push(format!("conversation history ({err})"));
        }
        if matches!(finalization.outcome, TurnTerminalOutcome::Aborted(_))
            && let Err(err) = self.revoke_pending_turn_input(&turn_context.sub_id, &finalization.turn_state).await
        {
            warn!(target: "codex_core::tasks", turn_id = %turn_context.sub_id, "failed to revoke cancelled input receipts: {err}");
            unsaved_records.push(format!("cancelled input receipts ({err})"));
        }
        if let Err(err) = self
            .persist_missing_call_outputs_durable(turn_context)
            .await
        {
            warn!(target: "codex_core::tasks",
                turn_id = %turn_context.sub_id,
                "failed to persist missing tool outputs before terminal event: {err}"
            );
            unsaved_records.push(format!("synthesized tool outputs ({err})"));
        }
        if let Err(err) = self.flush_tool_history_persistence().await {
            warn!(target: "codex_core::tasks", turn_id = %turn_context.sub_id, "failed to checkpoint tool history before terminal event: {err}");
            unsaved_records.push(format!("tool history ({err})"));
        }
        unsaved_records
    }
}
