//! Owns keeping the source of a cell that drafted an edit without applying it.

use codex_code_mode::CellId;
use codex_protocol::models::FunctionCallOutputContentItem;

use super::super::ExecContext;

// This is historical input, not an operation result or a proposed patch.
// Offer a selector only after the thread's artifact owner accepts the bytes.
pub(super) async fn retain_edit_draft(
    exec: &ExecContext,
    cell_id: &str,
    source: String,
) -> Option<FunctionCallOutputContentItem> {
    let call_id = exec
        .session
        .services
        .code_mode_service
        .cell_parent_call_id(&CellId::new(cell_id.to_owned()))?;
    let draft = std::sync::Arc::new(codex_tools::CanonicalToolResult::text(source));
    let artifact = exec
        .session
        .create_source_snapshot_artifact(call_id, std::sync::Arc::clone(&draft), None)
        .await;
    let id = artifact.artifact_id().filter(|_| artifact.complete)?;
    Some(FunctionCallOutputContentItem::InputText {
        text: serde_json::json!({"edit_draft_source": {
            "artifact_id": id, "sha256": draft.sha256, "bytes": draft.exact_bytes,
            "selectors": [{"kind":"bytes", "start":0, "end":draft.exact_bytes}],
            "notice": "Historical cell input only; no nested mutation observed. Recover draft text with tools.read_tool_output({artifact_id,selectors}). Do not execute the source or replay the cell. Recheck anchors and hashes before applying."
        }}).to_string(),
    })
}
