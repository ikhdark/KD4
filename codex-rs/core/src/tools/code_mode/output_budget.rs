//! Owns how many tokens a cell may deliver.

use crate::session::turn_context::TurnContext;
use super::ExecContext;
use codex_code_mode::CellId;
use crate::tools::code_mode::CodeModeService;

pub(crate) const CELL_RECOVERY_NOTICE_RESERVE_TOKENS: usize = 192;

pub(crate) fn packet_output_limit(turn: &TurnContext) -> usize {
    let ceiling = codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL;
    turn.config.tool_output_token_limit.unwrap_or(ceiling).min(ceiling)
}

impl ExecContext {
    pub(super) fn packet_output_limit(&self) -> usize {
        packet_output_limit(&self.turn)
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
}
