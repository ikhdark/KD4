//! Owns storing the full result of a nested call.

use codex_code_mode::CellId;
use codex_code_mode::command_outcome::CommandOutcome;
use codex_protocol::artifact::script_pages::MAX_INLINE_RUNTIME_RESULT_BYTES;
use codex_protocol::tool_failure::ToolExecutionState;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::ToolName;
use futures::FutureExt;
use serde_json::Value as JsonValue;

use super::compaction::is_complete_structured_read;
use super::compaction::is_complete_text_read;
use super::preview::bounded_failed_nested_text;
use super::super::ExecContext;
use super::super::packet_admission::InlineResult;

pub(super) const INLINE_RECOVERY_BYTES: u64 = 2 * 1024;

// Read only the authority fields. Decoding the full envelope would require
// unrelated optional details and copy potentially large recovery payloads.
fn effect_free_failure(failure: &JsonValue) -> Option<(ToolFailureCode, ToolExecutionState)> {
    if !super::super::no_effects(failure) {
        return None;
    }
    Some((super::super::receipt_status(&failure["code"])?, super::super::receipt_status(&failure["execution_state"])?))
}

/// Move a bulky settled result out of a retained packet, not out of custody.
pub(in crate::tools::code_mode) async fn retain_bulk_settled_result(exec: &ExecContext, entry: &mut JsonValue) {
    use crate::tools::command_output_artifact::ToolOutputArtifactId;
    use crate::tools::command_output_artifact::create_canonical_output_artifact_with_id;

    let Some(result) = entry.pointer("/outcome/result") else {
        return;
    };
    let summary_keys: &[&str] = match (entry["failed"].as_bool(), entry["tool_name"].as_str()) {
        (Some(false), Some("apply_patch"))
            if result["success"] == true && result["changes_exact"] == true
                && result["outcome"] == codex_code_mode::PatchOutcome::Committed.as_str() && result["operation_id"].is_string()
                && result["manifest"].is_array() =>
        {
            &["operation_id", "outcome", "environment_id", "changes_exact"]
        }
        (Some(false), Some(tool))
            if codex_code_mode::is_command_name(tool)
                && CommandOutcome::from_receipt(result).closed()
                && result["output_drained"] == true
                && result["exit_code"] == 0
                && result["error"].is_null()
                && result["tool_failure"].is_null()
                && result["pending_deferred_completions"].is_null()
                && result["output_reference"]["capture_complete"] == true =>
        {
            &[
                "execution_state",
                "process_exited",
                "exit_code",
                "output_drained",
                "output_reference",
            ]
        }
        (Some(false), Some("read_file"))
            if result["read_mode"] == "byte_ranges"
                && result["complete"] == true
                && matches!(result["encoding"].as_str(), Some("hex" | "base64")) =>
        {
            &[
                "path",
                "environment_id",
                "read_mode",
                "complete",
                "file_bytes",
                "file_revision",
                "readback_sha256",
            ]
        }
        (Some(false), Some("read_file"))
            if is_complete_text_read(result) =>
        {
            &[
                "path", "environment_id", "source_sha256", "canonical_bytes", "total_lines",
                "complete", "file_complete", "source_encoding", "module_resolution", "git_source",
            ]
        }
        (Some(false), Some("read_file"))
            if is_complete_structured_read(result) =>
        {
            &["path", "environment_id", "source_sha256", "complete", "file_complete"]
        }
        (Some(true), Some(tool))
            if effect_free_failure(&result["tool_failure"]).is_some_and(|(code, execution)| {
                (codex_code_mode::is_read_name(tool) || tool == "list_files")
                    && matches!(code, ToolFailureCode::InvalidInput | ToolFailureCode::Failed)
                    && matches!(execution, ToolExecutionState::NotStarted | ToolExecutionState::Completed)
                    || result["payload_authority"] == "requested"
                        && code == ToolFailureCode::InvalidInput
                        && execution == ToolExecutionState::NotStarted
            }) && result["tool_failure"]["live_operations"].as_array().is_some_and(Vec::is_empty) =>
        {
            &["tool_failure", "payload_authority"]
        }
        _ => return,
    };
    let canonical = codex_tools::CanonicalToolResult::json(result.clone());
    // The operation-history envelope can push a plain NotFound beyond the
    // generic spill threshold. Keep its small exact receipt in the packet
    // rather than blocking error delivery on an artifact transaction.
    let inline_limit = if entry["tool_name"] == "read_file"
        && result["tool_failure"]["details"]["kind"] == "native_read_not_found"
    {
        4 * 1024
    } else {
        INLINE_RECOVERY_BYTES
    };
    if canonical.exact_bytes <= inline_limit {
        return;
    }
    let mut summary: serde_json::Map<String, JsonValue> = summary_keys
        .iter()
        .filter_map(|key| result.get(*key).map(|value| ((*key).to_string(), value.clone())))
        .collect();
    if entry["tool_name"] == "apply_patch" {
        summary.insert("do_not_replay".into(), true.into());
        summary.insert("review".into(), "unverified".into());
        if let Some(entries) = result["manifest"].as_array() {
            summary.insert("endpoint_count".into(), entries.len().into());
            let endpoints = entries.iter().take(3).map(|e| serde_json::json!({
                "path": e["path"], "after": e["after"],
            })).collect::<Vec<_>>();
            if serde_json::to_vec(&endpoints).is_ok_and(|bytes| bytes.len() <= 768) {
                summary.insert("first_endpoints".into(), endpoints.into());
            }
        }
    }
    // Keep the typed cause, correction, and any actionable retry history
    // inline. Spill only if the normal failure projection pays for the locator.
    if entry["failed"] == true
        && (!codex_code_mode::omit_first_failure_history(&mut summary)
            || serde_json::to_vec(&summary).map_or(true, |bytes| {
                (bytes.len() as u64).saturating_add(1024) >= canonical.exact_bytes
            }))
    {
        return;
    }
    let artifact = create_canonical_output_artifact_with_id(
        &exec.turn.config.codex_home,
        &exec.session.thread_id.to_string(),
        &canonical,
        ToolOutputArtifactId::new(),
    )
    .await;
    let Some(id) = artifact.artifact_id().filter(|_| artifact.complete) else {
        // The inline copy was already admitted; never trade it for a failed
        // or pending artifact write.
        return;
    };
    if let Some(call_id) = entry["call_id"].as_str() {
        exec.session
            .register_tool_artifact_origin(
                id.clone(),
                call_id.to_owned(),
                canonical.exact_bytes,
                canonical.sha256.clone(),
            )
            .await;
    }
    entry["outcome"] = serde_json::json!({
        "summary": summary,
        "artifact_id": id,
        "canonical_sha256": canonical.sha256,
        "canonical_bytes": canonical.exact_bytes,
        "recovery": byte_recovery(Some(&id), canonical.exact_bytes),
    });
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::tools::code_mode) enum CanonicalRetention {
    Pending,
    Complete,
}

pub(in crate::tools::code_mode) enum RecoveryView {
    Packet,
    Transport,
}

pub(in crate::tools::code_mode) fn byte_recovery(id: Option<&str>, bytes: u64) -> JsonValue {
    serde_json::json!({"tool":"read_tool_output","arguments":{
        "artifact_id":id, "selectors":[{"kind":"bytes", "start":0, "end":bytes}]
    }})
}

pub(in crate::tools::code_mode) fn artifact_reference(id: &str, sha256: &str, bytes: u64) -> JsonValue {
    serde_json::json!({
        "artifact_id":id, "canonical_sha256":sha256, "canonical_bytes":bytes,
        "recovery":byte_recovery(Some(id), bytes),
    })
}

// The transport needs the canonical size; the packet only promises an
// owner-issued route until storage has settled. Neither is retry authority.
pub(in crate::tools::code_mode) fn pending_reference(id: Option<&str>, bytes: u64, view: RecoveryView) -> JsonValue {
    let mut reference = serde_json::json!({"artifact_id":id});
    if matches!(view, RecoveryView::Transport) {
        reference["canonical_bytes"] = bytes.into();
    }
    reference["canonical_retention"] = serde_json::json!(CanonicalRetention::Pending);
    reference["retry_safe"] = false.into();
    reference["recovery"] = byte_recovery(id, bytes);
    reference
}

pub(in crate::tools::code_mode) struct FailedDispatchRetention {
    pub(in crate::tools::code_mode) work: futures::future::BoxFuture<'static, ()>,
    pub(in crate::tools::code_mode) exact: Option<super::super::operation_evidence::ExactResultArtifact>,
    pub(in crate::tools::code_mode) transport_receipt: Option<JsonValue>,
}

pub(in crate::tools::code_mode) fn retention_failure(output: &str, output_truncated: bool) -> JsonValue {
    serde_json::json!({
        "output": output,
        "output_truncated": output_truncated,
        "recovery_available": !output_truncated,
        "notice": "Canonical retention failed; do not replay effects.",
    })
}

// Storage can finish in a later packet than the dispatch transition.
fn retained_settlement(mut entry: JsonValue, dispatch_aborted: bool) -> JsonValue {
    if dispatch_aborted {
        entry["dispatch_aborted"] = JsonValue::Bool(true);
    }
    entry
}

pub(in crate::tools::code_mode) async fn settle_packet_recovery(
    exec: &ExecContext,
    cell_id: &CellId,
    packet_ordinal: usize,
    settlement: JsonValue,
    dispatch_aborted: bool,
) {
    let settlement = retained_settlement(settlement, dispatch_aborted);
    if !exec.session.services.code_mode_service.record_packet_recovery(
        cell_id, packet_ordinal, settlement.clone(),
    ) {
        // Do not recreate a closed runtime cell. The already-issued
        // artifact id resolves successful storage; failures get an
        // explicit terminal settlement rather than permanent pending.
        exec.session.send_event(&exec.turn,
            codex_protocol::protocol::EventMsg::Warning(codex_protocol::protocol::WarningEvent {
                message: format!("Settled retained result for closed Code Mode cell {cell_id}: {settlement}. Do not replay effects."),
            })).await;
    }
}

pub(in crate::tools::code_mode) fn retain_failed_dispatch_result(
    identity: super::super::operation_evidence::CallIdentity<'_>,
    packet_ordinal: usize,
    dispatch: &crate::tools::context::ToolDispatchState,
    result: std::sync::Arc<JsonValue>,
    message: &str,
) -> Option<FailedDispatchRetention> {
    let super::super::operation_evidence::CallIdentity {
        exec, cell_id, call_id: nested_call_id, tool_name, ..
    } = identity;
    let dispatch_aborted = dispatch.is_aborted();
    let canonical = codex_tools::CanonicalToolResult::json_bytes(&result);
    let service = &exec.session.services.code_mode_service;
    let result_bytes = usize::try_from(canonical.exact_bytes).unwrap_or(usize::MAX);
    let failure = &result["tool_failure"];
    let refusal = effect_free_failure(failure);
    let syntax_refusal = refusal == Some((ToolFailureCode::InvalidSyntax, ToolExecutionState::NotStarted))
        && failure["details"]["handler_refusal"] == "powershell_syntax";
    // A rejected plan transition already describes the conflict and remedy
    // in its script error. Preserve the exact receipt without echoing it.
    let settled_plan_refusal = tool_name == &ToolName::plain("update_plan")
        && refusal == Some((ToolFailureCode::Failed, ToolExecutionState::Completed))
        && failure["live_operations"].as_array().is_some_and(Vec::is_empty);
    let exact_recovery_for_compact_display = syntax_refusal || settled_plan_refusal;
    let inline = || serde_json::json!({
        "call_id":nested_call_id, "tool_name":tool_name.to_string(),
        "failed":true, "outcome":{"result":result.as_ref()},
    });
    // A compact script error does not carry the exact structured receipt.
    // Use the existing full-result owner rather than substituting the summary
    // for this failure in the recovery directory.
    if !exact_recovery_for_compact_display
        && service.try_record_inline_packet_recovery(
            cell_id, packet_ordinal, InlineResult::Canonical { bytes: result_bytes }, inline,
        )
    {
        return None;
    }
    let id = crate::tools::command_output_artifact::ToolOutputArtifactId::new();
    let owner = crate::tools::command_output_artifact::reserve_canonical_retention(
        &exec.turn.config.codex_home, &exec.session.thread_id.to_string(), id,
    );
    let bytes = canonical.exact_bytes;
    let exact: Option<super::super::operation_evidence::ExactResultArtifact> =
        (result_bytes >= super::super::operation_evidence::MAX_INLINE_RECEIPT_BYTES)
            .then(|| std::sync::Arc::new(std::sync::OnceLock::new()));
    let exact_owner = exact.clone();
    let artifact_id = id.to_string();
    let transport_receipt = (result_bytes > MAX_INLINE_RUNTIME_RESULT_BYTES).then(|| {
        serde_json::json!({"result_retained":true, "failed":true, "call_id":nested_call_id,
            "outcome": pending_reference(Some(&artifact_id), bytes, RecoveryView::Transport)})
    });
    service.record_packet_recovery(cell_id, packet_ordinal, serde_json::json!({
        "call_id":nested_call_id, "tool_name":tool_name.to_string(), "failed":true,
        "outcome":pending_reference(Some(&artifact_id), bytes, RecoveryView::Packet),
    }));
    let nested_call_id = nested_call_id.to_owned();
    let tool_name = tool_name.to_string();
    let (retained_output, output_truncated, _) = bounded_failed_nested_text(message);
    let retention_exec = exec.clone();
    let retention_cell = CellId::clone(cell_id);
    let retention = async move {
        let artifact = crate::tools::command_output_artifact::create_canonical_output_artifact_with_id(
            &retention_exec.turn.config.codex_home, &retention_exec.session.thread_id.to_string(),
            &canonical, id,
        ).await;
        owner.settle(&artifact);
        let outcome = if artifact.complete && let Some(id) = artifact.artifact_id() {
            retention_exec.session.register_tool_artifact_origin(
                id.clone(), nested_call_id.clone(), canonical.exact_bytes, canonical.sha256.clone(),
            ).await;
            if let Some(slot) = exact_owner {
                let _ = slot.set((id.clone(), canonical.sha256.clone(), canonical.exact_bytes));
            }
            artifact_reference(&id, &canonical.sha256, canonical.exact_bytes)
        } else if exact_recovery_for_compact_display
            && retention_exec.session.services.code_mode_service.try_record_inline_packet_recovery(
                &retention_cell, packet_ordinal, InlineResult::Canonical { bytes: result_bytes },
                || retained_settlement(serde_json::json!({
                    "call_id":nested_call_id, "tool_name":tool_name,
                    "failed":true, "outcome":{"result":result.as_ref()},
                }), dispatch_aborted),
            )
        {
            return;
        } else {
            retention_failure(&retained_output, output_truncated)
        };
        let settlement = serde_json::json!({"call_id":nested_call_id, "tool_name":tool_name,
            "failed":true, "outcome":outcome});
        settle_packet_recovery(
            &retention_exec, &retention_cell, packet_ordinal, settlement, dispatch_aborted,
        ).await;
    };
    Some(FailedDispatchRetention {
        work: retention.boxed(),
        exact,
        transport_receipt,
    })
}
