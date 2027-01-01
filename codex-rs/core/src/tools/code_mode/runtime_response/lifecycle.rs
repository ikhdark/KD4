use std::time::Duration;

use codex_code_mode::CellId;
use codex_code_mode::CellState;
use codex_code_mode::RuntimeResponse;
use codex_protocol::items::DynamicToolCallItem;
use codex_protocol::items::DynamicToolCallStatus;
use codex_protocol::items::TurnItem;

use super::ExecContext;
use crate::tools::code_mode::nested_results::script_error_body;
use crate::tools::parallel::is_input_change_refusal;

const CELL_STATE_UNCERTAIN: &str =
    "The enclosing cell state is uncertain; completed nested effects were not rolled back. Do not replay the cell.";
const CELL_RESULT_RECOVERY: &str =
    "Check the tool result for recovery details; do not replay the cell.";

const FAILED_CELL_ITEM_NAMESPACE: &str = "codex.internal";
const FAILED_CELL_ITEM_TOOL: &str = "code_mode_cell";
const MAX_FAILED_CELL_ERROR_BYTES: usize = 4_096;
const FAILED_CELL_ERROR_TRUNCATION_MARKER: &str = "\n… [truncated]";

/// Only the host writes this item, so its state is not something a script claimed.
pub(crate) fn is_code_mode_cell_item(item: &DynamicToolCallItem) -> bool {
    item.namespace.as_deref() == Some(FAILED_CELL_ITEM_NAMESPACE) && item.tool == FAILED_CELL_ITEM_TOOL
}

/// Host observation is not a rollback. Route failure through packet formatting
/// so known effects and outstanding call identities survive observer cleanup.
pub(in crate::tools::code_mode) fn observation_error_response(cell_id: &CellId, error: String) -> RuntimeResponse {
    RuntimeResponse::Result {
        cell_id: cell_id.clone(),
        content_items: Vec::new(),
        error_text: Some(format!("Host observation failed: {error}. {CELL_STATE_UNCERTAIN}")),
        output_loss: None,
        stored_keys: None,
    }
}

/// Use the uncaught failure, not a refusal elsewhere in the packet that the script handled.
pub(in crate::tools::code_mode) fn observed_cell_state(response: &RuntimeResponse) -> CellState {
    use super::super::response_projection::{helper_failure_receipt, matches_helper_evidence};
    let RuntimeResponse::Result { error_text: Some(error), content_items, .. } = response else {
        return response.state();
    };
    if script_error_body(error).is_some_and(is_input_change_refusal) {
        return CellState::Interrupted;
    }
    // Helpers can attach the same structured refusal inline or in a retained item.
    let evidence = if let Some(receipt) = helper_failure_receipt(error) {
        content_items.iter().rev().find_map(|item| match item {
            codex_code_mode::FunctionCallOutputContentItem::InputText { text }
                if receipt["attachment"] == "evidence" && matches_helper_evidence(&receipt, text) => Some(text),
            _ => None,
        })
    } else {
        Some(error)
    };
    if evidence.and_then(|text| text.split_once(codex_code_mode::HELPER_EVIDENCE_HEADER))
        .is_some_and(|(_, body)| is_input_change_refusal(body))
    {
        CellState::Interrupted
    } else {
        CellState::Failed
    }
}

pub(in crate::tools::code_mode) fn failed_code_mode_cell_item(
    call_id: &str,
    response: &RuntimeResponse,
    observation_failed: bool,
    duration: Duration,
) -> Option<DynamicToolCallItem> {
    let cell_id = response.cell_id().as_str();
    let mut state = observed_cell_state(response);
    let error = match response {
        RuntimeResponse::Result { error_text: Some(error), .. } if observation_failed => {
            state = CellState::InProgress;
            Some(bounded_failed_cell_error(error))
        }
        RuntimeResponse::Result { error_text: Some(error), .. } => {
            Some(failed_cell_diagnostic(call_id, error))
        }
        RuntimeResponse::Terminated { .. } => Some("code-mode cell terminated before completion".to_string()),
        RuntimeResponse::Result { error_text: None, .. }
        | RuntimeResponse::Yielded { .. }
        | RuntimeResponse::ExplicitYield { .. } => None,
    };
    let (status, success) = match state {
        CellState::InProgress | CellState::Yielded => (DynamicToolCallStatus::InProgress, None),
        CellState::Failed | CellState::Terminated => (DynamicToolCallStatus::Failed, Some(false)),
        CellState::Completed => (DynamicToolCallStatus::Completed, Some(true)),
        CellState::Interrupted => (DynamicToolCallStatus::Cancelled, None),
    };

    // A terminal cell has a known empty content list: its payload is carried by
    // the tool response, not this lifecycle item. Match the persisted response
    // event's Vec so live and replayed full history serialize identically.
    // In-progress cells still have unknown content.
    let content_items = state.is_terminal().then(Vec::new);
    Some(DynamicToolCallItem {
        id: format!("code-mode-cell:{cell_id}"),
        namespace: Some(FAILED_CELL_ITEM_NAMESPACE.to_string()),
        tool: FAILED_CELL_ITEM_TOOL.to_string(),
        arguments: serde_json::json!({
            "call_id": call_id,
            "cell_id": cell_id,
            "state": state,
        }),
        success,
        status,
        content_items,
        error,
        duration: Some(duration),
    })
}

// The lifecycle item is published before output retention. Show the diagnostic
// and owner, not the private evidence-matching envelope or a promised artifact.
fn failed_cell_diagnostic(call_id: &str, error: &str) -> String {
    if let Some(receipt) = super::super::response_projection::helper_failure_receipt(error)
        && let Some(diagnostic) = receipt["diagnostic"].as_str().filter(|s| !s.trim().is_empty())
    {
        return bounded_failed_cell_error(&format!(
            "{diagnostic}\nCell owner: {call_id}. {CELL_RESULT_RECOVERY}"
        ));
    }
    bounded_failed_cell_error(error)
}

pub(in crate::tools::code_mode) fn bounded_failed_cell_error(error: &str) -> String {
    if error.len() <= MAX_FAILED_CELL_ERROR_BYTES {
        return error.to_string();
    }

    let content_limit =
        MAX_FAILED_CELL_ERROR_BYTES.saturating_sub(FAILED_CELL_ERROR_TRUNCATION_MARKER.len());
    let end = error.floor_char_boundary(content_limit);
    format!("{}{}", &error[..end], FAILED_CELL_ERROR_TRUNCATION_MARKER)
}

pub(in crate::tools::code_mode) async fn emit_failed_code_mode_cell_item(
    exec: &ExecContext,
    call_id: &str,
    response: &RuntimeResponse,
    observation_failed: bool,
    started_at: std::time::Instant,
) {
    let Some(item) = failed_code_mode_cell_item(call_id, response, observation_failed, started_at.elapsed()) else {
        return;
    };
    publish_code_mode_cell_item(exec, item).await;
}

pub(in crate::tools::code_mode) async fn publish_code_mode_cell_item(exec: &ExecContext, item: DynamicToolCallItem) {
    if item.status == DynamicToolCallStatus::InProgress {
        exec.session
            .emit_turn_item_started(exec.turn.as_ref(), &TurnItem::DynamicToolCall(item))
            .await;
    } else {
        exec.session
            .emit_turn_item_completed(exec.turn.as_ref(), TurnItem::DynamicToolCall(item))
            .await;
    }
}
