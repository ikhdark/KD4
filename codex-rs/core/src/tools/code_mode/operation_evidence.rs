//! Passive, owner-produced nested operation receipts for capture/export.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use codex_code_mode::CellId;
use codex_code_mode::CodeModeToolKind;
use codex_protocol::tool_failure::ToolFailure;
use codex_tools::ToolName;
use codex_tools::ToolOutputOutcome;
use codex_tools::builtin_specs::UPDATE_PLAN_TOOL_NAME;
use futures::FutureExt;
use serde_json::Value as JsonValue;

use crate::tools::context::ToolPayload;

use super::ExecContext;

const RECEIPT_RETENTION_FAILED: &str =
    "Native operation receipt retention failed; do not replay effects.";

pub(super) const MAX_INLINE_RECEIPT_BYTES: usize = 64 * 1024;

pub(super) type ExactResultArtifact = Arc<std::sync::OnceLock<(String, String, u64)>>;

/// The nonzero exit an otherwise successful interaction observed. The command's
/// own item records that failure; the interaction did what it was asked.
fn child_failure_exit(result: &JsonValue) -> Option<i64> {
    use codex_code_mode::command_outcome::{CommandExit, CommandOutcome};
    let facts = CommandOutcome::from_receipt(result);
    (facts.exited && facts.exit == CommandExit::Failure
        && result["error"].is_null() && result["tool_failure"].is_null())
        .then(|| result["exit_code"].as_i64())
        .flatten()
}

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

/// Keep diagnostic fields beside an out-of-line receipt. The reference
/// remains authoritative; never copy file bodies, command output or arguments
/// into the projection, or drop individual ranges to fit the inline bound.
fn result_diagnostics(result: &JsonValue, read: bool, failed: bool) -> Option<JsonValue> {
    if failed {
        let failure = result.get("tool_failure")?.as_object()?;
        let mut diagnostic = serde_json::json!({
            "code": failure.get("code").and_then(JsonValue::as_str),
            "execution_state": failure.get("execution_state").and_then(JsonValue::as_str),
            "details": {"handler_refusal": result.pointer("/tool_failure/details/handler_refusal")
                .and_then(JsonValue::as_str)},
        });
        if let Some(message) = failure.get("message").and_then(JsonValue::as_str).filter(|s| s.len() <= 4096) {
            diagnostic["message"] = JsonValue::String(message.to_owned());
        }
        return Some(serde_json::json!({"tool_failure": diagnostic}));
    }
    if !read || result["complete"] != true || result["unchanged"] == true
        || !result["tool_failure"].is_null()
    {
        return None;
    }
    let rows = result["results"].as_array()?;
    if rows.is_empty() || rows.len() > MAX_INLINE_RECEIPT_BYTES / 100 {
        return None;
    }
    let mut ranges = Vec::with_capacity(rows.len());
    for row in rows {
        let kind = row.pointer("/selector/kind")?.as_str()?;
        if !matches!(kind, "lines" | "bytes") || !codex_tool_artifacts::ToolOutputSelectorResult::is_complete_row(row) {
            return None;
        }
        ranges.push(serde_json::json!({
            "selector": {"kind": kind}, "complete": row["complete"], "status": row["status"],
            "canonical_range": row["canonical_range"], "exact_bytes": row["exact_bytes"],
        }));
    }
    let mut fields = serde_json::json!({"results": ranges});
    for key in ["complete", "canonical_uri", "source_sha256",
        "readback_sha256", "source_encoding", "read_mode", "encoding"]
    {
        if let Some(value) = result.get(key) {
            fields[key] = value.clone();
        }
    }
    Some(fields)
}

fn reference_text(mut reference: JsonValue, diagnostics: Option<JsonValue>) -> Option<String> {
    if let Some(fields) = diagnostics {
        reference["result_scope"] = JsonValue::String("diagnostic_fields_only".to_owned());
        reference["result"] = fields;
        if let Some(text) = inline_receipt_text(&reference) {
            return Some(text);
        }
        // Never displace an existing inline reference with a larger projection.
        let map = reference.as_object_mut()?;
        map.remove("result");
        map.remove("result_scope");
    }
    inline_receipt_text(&reference)
}

#[derive(Clone, Copy)]
pub(super) struct CallIdentity<'a> {
    pub(super) exec: &'a ExecContext,
    pub(super) cell_id: &'a CellId,
    pub(super) call_id: &'a str,
    pub(super) parent_call_id: Option<&'a str>,
    pub(super) runtime_tool_call_id: &'a str,
    pub(super) tool_name: &'a ToolName,
    pub(super) native_name: Option<&'a str>,
}

pub(super) async fn wait_for_previous(
    previous: Option<super::PacketRetentionTail>,
    cancellation: &codex_code_mode::NestedCancellation,
) {
    if let Some(previous) = previous {
        tokio::select! {
            biased;
            _ = previous => {}
            _ = cancellation.token().cancelled() => {}
        }
    }
}

pub(super) fn publish(
    identity: CallIdentity<'_>,
    payload: &ToolPayload,
    result: Arc<JsonValue>,
    outcome: ToolOutputOutcome,
    duration: Duration,
    exact_result: Option<ExactResultArtifact>,
    preceding: Option<futures::future::BoxFuture<'static, ()>>,
) -> Option<super::PacketRetentionTail> {
    // Keep the executed payload, including hook replacements, and the native
    // result before script-visible compaction. Neither JS prints nor cell/turn
    // completion can substitute for this receipt.
    publish_envelope(
        identity,
        payload_json(payload), result, outcome, duration, exact_result, preceding,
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
    identity: CallIdentity<'_>,
    tool_kind: CodeModeToolKind,
    failure: ToolFailure,
    duration: Duration,
    preceding: Option<futures::future::BoxFuture<'static, ()>>,
) -> Option<super::PacketRetentionTail> {
    let payload = match tool_kind {
        CodeModeToolKind::Function if identity.native_name == Some(codex_tools::TOOL_SEARCH_TOOL_NAME) =>
            serde_json::json!({"type": "tool_search", "arguments": null}),
        CodeModeToolKind::Function => serde_json::json!({"type": "function", "arguments": null}),
        CodeModeToolKind::Freeform => serde_json::json!({"type": "custom", "input": null}),
    };
    let result = serde_json::json!({
        "tool_failure": failure,
        "payload_authority": "requested",
    });
    publish_envelope(
        identity,
        payload, Arc::new(result), ToolOutputOutcome::Failure, duration, None, preceding,
    )
}

fn publish_envelope(
    identity: CallIdentity<'_>,
    payload: JsonValue,
    result: Arc<JsonValue>,
    outcome: ToolOutputOutcome,
    duration: Duration,
    exact_result: Option<ExactResultArtifact>,
    preceding: Option<futures::future::BoxFuture<'static, ()>>,
) -> Option<super::PacketRetentionTail> {
    let CallIdentity { exec, cell_id, call_id, parent_call_id, runtime_tool_call_id, tool_name, native_name } = identity;
    let mut arguments = serde_json::json!({
        "call_id": call_id, "parent_call_id": parent_call_id,
        "parent_cell_id": cell_id.as_str(),
        "runtime_tool_call_id": runtime_tool_call_id,
        "tool_name": tool_name.to_string(),
    });
    // A wait-budget acknowledgement completes the bookkeeping call only.
    // Neither boolean value proves a command outcome. Keep the packet skipped
    // for delivery and leave the real timeout with the collector.
    let child_exit = (native_name == Some("write_stdin") && outcome == ToolOutputOutcome::Failure)
        .then(|| child_failure_exit(&result))
        .flatten();
    if let Some(code) = child_exit {
        arguments["child_exit_code"] = code.into();
    }
    let success = match outcome {
        _ if child_exit.is_some() => Some(true),
        ToolOutputOutcome::Success | ToolOutputOutcome::Yielded => Some(true),
        ToolOutputOutcome::Skipped if native_name == Some("write_stdin")
            && result["status_only"] == true && result["build_wait_timeout_recorded"].is_boolean() => None,
        ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut | ToolOutputOutcome::Skipped => Some(false),
    };
    let failed = success == Some(false);
    let tool_is_launch = native_name.is_some_and(codex_code_mode::is_command_launch_name);
    let read = native_name == Some("read_file");
    // These receipts are also native lifecycle boundaries, rather than only
    // passive export evidence. Keep the plan before direct delivery and a
    // yielded command's launch receipt before the next callback can retire it.
    let ordered = (tool_is_launch && result["session_id"].is_number())
        || native_name == Some(UPDATE_PLAN_TOOL_NAME);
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
            let error = failed.then(|| super::failure_ui::nested_diagnostic(&result));
            let retained_text = exact_result.as_ref().and_then(|slot| slot.get()).and_then(
                |(id, sha256, bytes)| {
                    let mut reference = serde_json::json!({
                        "payload": payload,
                        "result_reference": super::nested_results::artifact_reference(id, sha256, *bytes),
                    });
                    if let Some(view) = &command_view {
                        reference["command_view"] = view.clone();
                    }
                    reference_text(reference, result_diagnostics(&result, read, failed))
                },
            );
            let text = if let Some(text) = retained_text {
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
                    let diagnostics = result_diagnostics(&evidence["result"], read, failed);
                    let canonical = codex_tools::CanonicalToolResult::json(evidence);
                    // A producer's stdout artifact is not the native JSON receipt.
                    // Retain this exact envelope with the existing artifact owner.
                    let artifact = crate::tools::command_output_artifact::create_canonical_output_artifact_with_id(
                        &turn.config.codex_home,
                        &session.thread_id.to_string(),
                        &canonical,
                        crate::tools::command_output_artifact::ToolOutputArtifactId::new(),
                    ).await;
                    if artifact.complete && let Some(id) = artifact.artifact_id() {
                        session.register_tool_artifact_origin(
                            id.clone(), call_id.clone(), canonical.exact_bytes, canonical.sha256.clone(),
                        ).await;
                        let mut reference = serde_json::json!({
                            "evidence_reference": super::nested_results::artifact_reference(
                                &id, &canonical.sha256, canonical.exact_bytes,
                            )
                        });
                        if let Some(view) = command_view {
                            reference["command_view"] = view;
                        }
                        reference_text(reference.clone(), diagnostics).unwrap_or_else(|| reference.to_string())
                    } else {
                        // Retention failure must not manufacture a successful
                        // receipt or leave an unresolvable reference in the export.
                        serde_json::json!({"evidence_unavailable": true,
                            "canonical_sha256": canonical.sha256,
                            "canonical_bytes": canonical.exact_bytes,
                            "notice": RECEIPT_RETENTION_FAILED}).to_string()
                    }
                }
            };
            // Materialized items persist in every rollout;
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
                    success,
                    error,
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
