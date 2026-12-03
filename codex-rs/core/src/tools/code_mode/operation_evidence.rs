//! Passive, owner-produced nested operation receipts for capture/export.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use codex_code_mode::CellId;
use codex_code_mode::CodeModeToolKind;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::ToolName;
use futures::FutureExt;
use serde_json::Value as JsonValue;

use crate::tools::context::ToolPayload;

use super::ExecContext;

pub(super) const MAX_INLINE_RECEIPT_BYTES: usize = 64 * 1024;

pub(super) type ExactResultArtifact = Arc<std::sync::OnceLock<(String, String, u64)>>;

/// Try the inline encoding without allocating or traversing a full copy of
/// the receipt that will instead be archived by the canonical artifact owner.
fn inline_receipt_text(evidence: &JsonValue) -> Option<String> {
    struct InlineReceipt(Vec<u8>);

    impl io::Write for InlineReceipt {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > MAX_INLINE_RECEIPT_BYTES.saturating_sub(self.0.len()) {
                return Err(io::Error::other("operation receipt exceeds its inline limit"));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut output = InlineReceipt(Vec::new());
    serde_json::to_writer(&mut output, evidence).ok()?;
    String::from_utf8(output.0).ok()
}

pub(super) fn publish(
    exec: &ExecContext,
    cell_id: &CellId,
    call_id: &str,
    parent_call_id: Option<&str>,
    runtime_tool_call_id: &str,
    tool_name: &ToolName,
    payload: &ToolPayload,
    result: Arc<JsonValue>,
    failed: bool,
    duration: Duration,
    exact_result: Option<ExactResultArtifact>,
    preceding: Option<futures::future::BoxFuture<'static, ()>>,
) -> Option<futures::future::Shared<futures::future::BoxFuture<'static, ()>>> {
    // Keep the executed payload, including hook replacements, and the native
    // result before script-visible compaction. Neither JS prints nor cell/turn
    // completion can substitute for this receipt.
    publish_envelope(
        exec, cell_id, call_id, parent_call_id, runtime_tool_call_id, tool_name,
        payload_json(payload), result, failed, duration, exact_result, preceding,
    )
}

fn payload_json(payload: &ToolPayload) -> JsonValue {
    match payload {
        ToolPayload::Function { arguments } => serde_json::json!({
            "type": "function", "arguments": arguments,
        }),
        ToolPayload::ToolSearch { arguments } => serde_json::json!({
            "type": "tool_search", "arguments": arguments,
        }),
        ToolPayload::Custom { input } => serde_json::json!({
            "type": "custom", "input": input,
        }),
    }
}

/// The packet owner rejected this callback before the dispatch gate. A
/// malformed or unexamined payload has no executed argument identity.
pub(super) fn publish_rejection(
    exec: &ExecContext,
    cell_id: &CellId,
    call_id: &str,
    parent_call_id: Option<&str>,
    runtime_tool_call_id: &str,
    tool_name: &ToolName,
    tool_kind: CodeModeToolKind,
    payload: Option<&ToolPayload>,
    message: &str,
    duration: Duration,
    preceding: Option<futures::future::BoxFuture<'static, ()>>,
) -> Option<futures::future::Shared<futures::future::BoxFuture<'static, ()>>> {
    let payload = payload.map_or_else(
        || match tool_kind {
            CodeModeToolKind::Function if tool_name == &ToolName::plain(codex_tools::TOOL_SEARCH_TOOL_NAME) =>
                serde_json::json!({"type": "tool_search", "arguments": null}),
            CodeModeToolKind::Function => serde_json::json!({"type": "function", "arguments": null}),
            CodeModeToolKind::Freeform => serde_json::json!({"type": "custom", "input": null}),
        },
        payload_json,
    );
    let result = serde_json::json!({
        "tool_failure": ToolFailure::no_effects(ToolFailureCode::InvalidInput, message),
        "payload_authority": "requested",
    });
    publish_envelope(
        exec, cell_id, call_id, parent_call_id, runtime_tool_call_id, tool_name,
        payload, Arc::new(result), true, duration, None, preceding,
    )
}

fn publish_envelope(
    exec: &ExecContext,
    cell_id: &CellId,
    call_id: &str,
    parent_call_id: Option<&str>,
    runtime_tool_call_id: &str,
    tool_name: &ToolName,
    payload: JsonValue,
    result: Arc<JsonValue>,
    failed: bool,
    duration: Duration,
    exact_result: Option<ExactResultArtifact>,
    preceding: Option<futures::future::BoxFuture<'static, ()>>,
) -> Option<futures::future::Shared<futures::future::BoxFuture<'static, ()>>> {
    let arguments = serde_json::json!({
        "call_id": call_id, "parent_call_id": parent_call_id,
        "parent_cell_id": cell_id.as_str(),
        "runtime_tool_call_id": runtime_tool_call_id,
        "tool_name": tool_name.to_string(),
    });
    let tool_is_launch = tool_name.namespace.is_none() && tool_name.name == "exec_command";
    // These receipts are also native lifecycle boundaries, rather than only
    // passive export evidence. Keep the plan before direct delivery and a
    // yielded command's launch receipt before the next callback can retire it.
    let ordered = (tool_is_launch && result["session_id"].is_number())
        || *tool_name == ToolName::plain("update_plan");
    let session = Arc::clone(&exec.session);
    let turn = Arc::clone(&exec.turn);
    let call_id = call_id.to_string();
    let service = &exec.session.services.code_mode_service;
    let (required_pressure, required) = match preceding {
        Some(work) => {
            let (pressure, tail) = service.queue_packet_retention(&exec.session, cell_id, false, work);
            (pressure, Some(tail))
        }
        None => (None, None),
    };
    let (archive_pressure, archive) = service.queue_packet_retention(
        &exec.session,
        cell_id,
        !ordered,
        async move {
            if let Some(required) = required {
                required.await;
            }
            // Keep the initial view attributable without reopening the result.
            let command_view = (tool_is_launch && result["delivered_view_bytes"].is_u64()
                && result["raw_output_artifact_id"].is_string())
                .then(|| serde_json::json!({
                    "output_artifact_id": result["raw_output_artifact_id"],
                    "delivered_view_bytes": result["delivered_view_bytes"],
                }));
            let reference_text = exact_result.as_ref().and_then(|slot| slot.get()).and_then(
                |(id, sha256, bytes)| {
                    let mut reference = serde_json::json!({
                        "payload": payload,
                        "result_reference": {
                            "artifact_id": id, "canonical_sha256": sha256, "canonical_bytes": bytes,
                            "recovery": {"tool": "read_tool_output", "arguments": {
                                "artifact_id": id, "selectors": [{"kind": "bytes", "start": 0, "end": bytes}],
                            }},
                        },
                    });
                    if let Some(view) = &command_view {
                        reference["command_view"] = view.clone();
                    }
                    inline_receipt_text(&reference)
                },
            );
            let text = if let Some(text) = reference_text {
                text
            } else {
                // Only an inline or fallback receipt needs the full envelope.
                let result = Arc::try_unwrap(result).unwrap_or_else(|result| result.as_ref().clone());
                let evidence = JsonValue::Object([
                    ("payload".to_owned(), payload),
                    ("result".to_owned(), result),
                ].into_iter().collect());
                if let Some(text) = inline_receipt_text(&evidence) {
                    text
                } else {
                let canonical = codex_tools::CanonicalToolResult::json(evidence);
                // A producer's stdout artifact is not the native JSON receipt.
                // Retain this exact envelope with the existing artifact owner.
                let artifact = crate::tools::command_output_artifact::create_canonical_output_artifact_with_id(
                    &turn.config.codex_home,
                    &session.thread_id.to_string(),
                    &canonical,
                    crate::tools::command_output_artifact::ToolOutputArtifactId::new(),
                ).await;
                let content = if artifact.complete && let Some(id) = artifact.artifact_id() {
                    session.register_tool_artifact_origin(
                        id.clone(), call_id.clone(), canonical.exact_bytes, canonical.sha256.clone(),
                    ).await;
                    let mut reference = serde_json::json!({"evidence_reference": {
                        "artifact_id": id, "canonical_sha256": canonical.sha256,
                        "canonical_bytes": canonical.exact_bytes,
                        "recovery": {"tool": "read_tool_output", "arguments": {
                            "artifact_id": id, "selectors": [{"kind": "bytes", "start": 0, "end": canonical.exact_bytes}],
                        }},
                    }});
                    if let Some(view) = command_view {
                        reference["command_view"] = view;
                    }
                    reference
                } else {
                    // Retention failure must not manufacture a successful
                    // receipt or leave an unresolvable reference in the export.
                    serde_json::json!({"evidence_unavailable": true,
                        "canonical_sha256": canonical.sha256,
                        "canonical_bytes": canonical.exact_bytes,
                        "notice": "Native operation receipt retention failed; do not replay effects."})
                };
                content.to_string()
                }
            };
            // Materialized items persist in both legacy and paginated rollouts;
            // a bare DynamicToolCallResponse is transient and would lose this
            // receipt on history export/resume. No actionable request is sent.
            session.emit_turn_item_completed(&turn, codex_protocol::items::TurnItem::DynamicToolCall(
                codex_protocol::items::DynamicToolCallItem {
                    // Commands already publish items under the nested call ID.
                    // Keep this independent receipt from replacing that item.
                    id: format!("code-mode-tool-call:{call_id}"),
                    namespace: Some("codex.internal".to_string()),
                    tool: "code_mode_tool_call".to_string(),
                    arguments,
                    content_items: Some(vec![codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem::InputText {
                        text,
                    }]),
                    status: if failed {
                        codex_protocol::items::DynamicToolCallStatus::Failed
                    } else {
                        codex_protocol::items::DynamicToolCallStatus::Completed
                    },
                    success: Some(!failed),
                    error: None,
                    duration: Some(duration),
                },
            )).await;
        },
    );
    if ordered {
        return Some(archive);
    }
    match (required_pressure, archive_pressure) {
        (Some(required), Some(archive)) => Some(async move {
            futures::future::join(required, archive).await;
        }.boxed().shared()),
        (required, archive) => required.or(archive),
    }
}
