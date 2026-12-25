//! Owns how many tokens a cell may deliver.

use crate::session::turn_context::TurnContext;
use super::ExecContext;
use codex_code_mode::CellId;
use codex_verification::intervention::PacketKind;
use serde_json::Value as JsonValue;
use crate::tools::code_mode::CodeModeService;
use crate::tools::code_mode::command_state::command_owns_work;
use crate::tools::code_mode::packet::CodeModePacketReceipt;

pub(crate) const CELL_RECOVERY_NOTICE_RESERVE_TOKENS: usize = 192;

pub(crate) fn packet_output_limit(turn: &TurnContext) -> usize {
    let ceiling = codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL;
    turn.config.tool_output_token_limit.unwrap_or(ceiling).min(ceiling)
}

impl ExecContext {
    pub(super) fn packet_output_limit(&self) -> usize {
        packet_output_limit(&self.turn)
    }

    /// The soft target for showing this packet.
    pub(super) fn display_token_limit(
        &self,
        packet: &CodeModePacketReceipt,
        packet_kind: PacketKind,
        canonical_states: &[JsonValue],
        completed_cleanly: bool,
        (max_output_tokens, explicit_limit): (Option<usize>, Option<usize>),
        hard_limit: usize,
    ) -> usize {
        // A `cell_recovery` read may have raised the cell's recorded budget.
        let requested = max_output_tokens
            .unwrap_or(codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL)
            .max(packet.output_budget.unwrap_or_default())
            .min(hard_limit);
        // This changes only the soft display target. The canonical body, explicit
        // budgets and exact recovery paths keep the original limits.
        if completed_cleanly && explicit_limit.is_none()
            && !packet.output_budget_explicit && packet.tool_output_recovery_count == 0
            && packet.process_handles.is_empty() && !packet.pending_effects_possible()
            && canonical_states.iter().all(|s| !command_owns_work(s))
        {
            self.turn.interventions.projection_limit(packet_kind, requested)
        } else { requested }
    }
}

impl CodeModeService {
    pub(crate) fn record_output_budget(&self, cell_id: &CellId, budget: Option<usize>, explicit: bool) {
        let mut admission = self.lock_packets();
        admission.restore_terminal(cell_id.as_str());
        if let Some(metrics) = admission.cells.get_mut(cell_id.as_str())
            && budget.is_some()
        {
            metrics.output_budget = budget;
            metrics.output_budget_explicit = explicit;
        }
    }

    /// Gives a `cell_recovery` read's `tokens` room beyond the cell's own
    /// budget, up to the exec ceiling. Kept for the cell like a pragma.
    pub(crate) fn raise_output_budget(&self, cell_id: &str, tokens: usize) {
        if let Some(metrics) = self.lock_packets()
            .cells
            .get_mut(cell_id)
        {
            let base = metrics
                .output_budget
                .unwrap_or_default()
                .max(codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL);
            metrics.output_budget = Some(
                base.saturating_add(tokens)
                    .min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL),
            );
        }
    }

    pub(crate) fn output_budget(&self, cell_id: &str) -> Option<usize> {
        let admission = self.lock_packets();
        admission.metrics(cell_id).and_then(|metrics| metrics.output_budget)
    }

    /// How many tokens of the cell one nested result may take.
    pub(super) fn nested_result_budget(&self, cell_id: &str) -> usize {
        // Earlier prints must not erase a later command's JavaScript result. The
        // outer projection bounds and retains the combined printed output; shrinking
        // the tool result here can discard small, unspilled output before it reaches
        // that boundary. Keep the cell-sized per-result cap and envelope reserve.
        codex_code_mode::nested_result_budget(
            self.output_budget(cell_id)
                .unwrap_or(codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL)
                .min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL),
        )
    }
}
