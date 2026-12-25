//! Conversation diagnostics for failures that have no terminal cell or
//! nested-operation item. Never turn an observation failure into a cell end.

mod diagnostic_text;

use std::sync::Arc;

use codex_protocol::items::DynamicToolCallItem;
use codex_protocol::items::DynamicToolCallStatus;
use codex_protocol::items::TurnItem;

use super::ExecContext;
use super::runtime_response::bounded_failed_cell_error;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
pub(in crate::tools) use diagnostic_text::bounded_stderr;
pub(super) use diagnostic_text::nested_diagnostic;

/// The same wire call ID can recur across attempts. A new diagnostic must
/// neither replace a previous failure nor complete the operation it describes.
pub(in crate::tools) fn report(
    session: &Arc<Session>,
    turn: &Arc<TurnContext>,
    tool: &str,
    call_id: &str,
    cell: Option<&str>,
    message: &str,
) {
    let item = DynamicToolCallItem {
        id: format!("code-mode-failure:{}", uuid::Uuid::now_v7()),
        namespace: Some("codex.internal".into()),
        tool: "code_mode_failure".into(),
        arguments: serde_json::json!({"tool_name": tool, "call_id": call_id, "cell_id": cell}),
        status: DynamicToolCallStatus::Failed,
        success: Some(false),
        error: Some(bounded_failed_cell_error(message)),
        content_items: Some(Vec::new()),
        duration: None,
    };
    // Synchronous admission and cancellation paths cannot wait on UI I/O.
    // Use the same session-owned publication lifetime as the cell.
    let owner = Arc::clone(session);
    let turn = Arc::clone(turn);
    session.terminal_tasks.spawn(async move {
        owner.emit_turn_item_completed(&turn, TurnItem::DynamicToolCall(item)).await;
    });
}

impl ExecContext {
    pub(super) fn report_failure(&self, tool: &str, call: &str, cell: &str, message: &str) {
        report(&self.session, &self.turn, tool, call, Some(cell), message);
    }

    pub(super) fn report_observation_failure(&self, call: &str, outcome: &codex_code_mode::WaitOutcome) {
        use codex_code_mode::RuntimeResponse;
        use codex_code_mode::WaitOutcome;
        let (WaitOutcome::LiveCell(response) | WaitOutcome::MissingCell(response)) = outcome;
        if let RuntimeResponse::Result { cell_id, error_text: Some(error), .. } = response {
            self.report_failure("cell observation", call, cell_id.as_str(), error);
        }
    }
}
