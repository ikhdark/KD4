use std::time::Duration;

use codex_code_mode::CellId;
use codex_code_mode::RuntimeResponse;
use codex_protocol::items::DynamicToolCallItem;
use codex_protocol::items::DynamicToolCallStatus;
use codex_protocol::items::TurnItem;

use super::ExecContext;

const FAILED_CELL_ITEM_NAMESPACE: &str = "codex.internal";
const FAILED_CELL_ITEM_TOOL: &str = "code_mode_cell";
const MAX_FAILED_CELL_ERROR_BYTES: usize = 4_096;
const FAILED_CELL_ERROR_TRUNCATION_MARKER: &str = "\n… [truncated]";

/// Host observation is not a rollback. Route failure through packet formatting
/// so known effects and outstanding call identities survive observer cleanup.
pub(in crate::tools::code_mode) fn observation_error_response(cell_id: &CellId, error: String) -> RuntimeResponse {
    RuntimeResponse::Result {
        cell_id: cell_id.clone(),
        content_items: Vec::new(),
        error_text: Some(format!("Host observation failed: {error}. The enclosing cell state is uncertain; completed nested effects were not rolled back. Do not replay the cell.")),
        output_loss: None,
    }
}

pub(in crate::tools::code_mode) fn runtime_response_is_terminal(response: &RuntimeResponse) -> bool {
    matches!(
        response,
        RuntimeResponse::Terminated { .. } | RuntimeResponse::Result { .. }
    )
}

pub(in crate::tools::code_mode) fn failed_code_mode_cell_item(
    call_id: &str,
    response: &RuntimeResponse,
    observation_failed: bool,
    duration: Duration,
) -> Option<DynamicToolCallItem> {
    let (cell_id, state, status, error) = match response {
        RuntimeResponse::Result {
            cell_id,
            error_text: Some(error),
            ..
        } if observation_failed => (
            cell_id.as_str(),
            "in_progress",
            DynamicToolCallStatus::InProgress,
            Some(bounded_failed_cell_error(error)),
        ),
        RuntimeResponse::Result {
            cell_id,
            error_text: Some(error),
            ..
        } => (
            cell_id.as_str(),
            "failed",
            DynamicToolCallStatus::Failed,
            Some(failed_cell_diagnostic(call_id, error)),
        ),
        RuntimeResponse::Terminated { cell_id, .. } => (
            cell_id.as_str(),
            "terminated",
            DynamicToolCallStatus::Failed,
            Some("code-mode cell terminated before completion".to_string()),
        ),
        RuntimeResponse::Yielded { cell_id, .. } => (
            cell_id.as_str(),
            "in_progress",
            DynamicToolCallStatus::InProgress,
            None,
        ),
        RuntimeResponse::ExplicitYield { cell_id, .. } => (
            cell_id.as_str(),
            "yielded",
            DynamicToolCallStatus::InProgress,
            None,
        ),
        RuntimeResponse::Result {
            cell_id,
            error_text: None,
            ..
        } => (
            cell_id.as_str(),
            "completed",
            DynamicToolCallStatus::Completed,
            None,
        ),
    };

    // A terminal cell has a known empty content list: its payload is carried by
    // the tool response, not this lifecycle item. Match the persisted response
    // event's Vec so live and replayed full history serialize identically.
    // In-progress cells still have unknown content.
    let content_items = match status {
        DynamicToolCallStatus::InProgress | DynamicToolCallStatus::Cancelled | DynamicToolCallStatus::Unknown => None,
        DynamicToolCallStatus::Completed | DynamicToolCallStatus::Failed => Some(Vec::new()),
    };
    Some(DynamicToolCallItem {
        id: format!("code-mode-cell:{cell_id}"),
        namespace: Some(FAILED_CELL_ITEM_NAMESPACE.to_string()),
        tool: FAILED_CELL_ITEM_TOOL.to_string(),
        arguments: serde_json::json!({
            "call_id": call_id,
            "cell_id": cell_id,
            "state": state,
        }),
        success: match status {
            DynamicToolCallStatus::InProgress | DynamicToolCallStatus::Cancelled | DynamicToolCallStatus::Unknown => None,
            DynamicToolCallStatus::Completed => Some(true),
            DynamicToolCallStatus::Failed => Some(false),
        },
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
            "{diagnostic}\nCell owner: {call_id}. Check the tool result for recovery details; do not replay the cell."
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
    let mut end = content_limit.min(error.len());
    while end > 0 && !error.is_char_boundary(end) {
        end -= 1;
    }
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
