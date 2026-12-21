//! Conversation diagnostics for failures that have no terminal cell or
//! nested-operation item. Never turn an observation failure into a cell end.

use std::sync::Arc;

use codex_protocol::items::DynamicToolCallItem;
use codex_protocol::items::DynamicToolCallStatus;
use codex_protocol::items::TurnItem;
use serde_json::Value;

use super::ExecContext;
use super::runtime_response::bounded_failed_cell_error;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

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

/// Take only diagnostic fields from the producer, before retention can
/// replace the native result with an artifact reference. Never serialize
/// payloads, recovery handles, successful read bodies or operation history.
pub(super) fn nested_diagnostic(result: &Value) -> String {
    let failure = &result["tool_failure"];
    let reason = [
        &failure["message"],
        &result["error"]["message"],
        &result["error"],
        &result["failure_cause"],
        &result["message"],
        &result["stderr"],
        &result["text"],
        result,
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .find(|s| !s.trim().is_empty())
    .or_else(|| {
        result["results"].as_array()?.iter()
            .find(|row| row["complete"] == false || row["status"] == "error")?
            .get("text")?.as_str()
    });
    let mut parts = Vec::new();
    if let Some(code) = failure["code"].as_str() {
        parts.push(code.to_string());
    }
    if let Some(exit) = result["exit_code"].as_i64() {
        parts.push(format!("Exit {exit}"));
    }
    if let Some(reason) = reason {
        parts.push(bounded_failed_cell_error(reason));
    }
    if parts.is_empty() {
        return "The tool reported failure without a diagnostic message.".into();
    }
    bounded_failed_cell_error(&parts.join(": "))
}
