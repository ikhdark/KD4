//! Owns whether a refused final answer earns one more generation.

use crate::tasks::TurnTaskResult;

pub(super) fn rejected_completion_result(defer_pending_input: bool) -> TurnTaskResult {
    TurnTaskResult {
        stop_cause: None,
        last_agent_message: None,
        accepted_final_message: None,
        // Rejected output remains in tool/history evidence, not accepted output.
        surfaced_result: None,
        reconciled_final_epoch: None,
        completion_assessment: None,
        required_tool_terminal: None,
        defer_pending_input,
    }
}
