//! Nested-result recovery, bounded previews, and exact duplicate detection.

use codex_code_mode::CellId;
use codex_code_mode::command_outcome::CommandOutcome;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::tool_failure::{ToolExecutionState, ToolFailureCode};
use codex_tools::ToolName;
use futures::FutureExt;
use serde_json::Value as JsonValue;
use sha2::Digest;
use sha2::Sha256;

use crate::FunctionCallError;

use super::BoundedJsonWriter;
use super::CodeModeNestedResultEvidence;
use super::ExecContext;
use super::packet_admission::InlineResult;

mod compaction;
pub(super) mod script;

pub(super) use compaction::compact_emitted_native_read;
pub(super) use compaction::compact_emitted_packet_recovery;
pub(super) use compaction::compact_escaped_command_display;
pub(super) use compaction::compact_exact_failed_command_streams;
pub(super) use compaction::is_complete_text_read;
pub(super) use compaction::is_complete_structured_read;

const SERIALIZATION_FAILURE: &str = "<nested result could not be serialized>";

pub(super) fn bounded_serialized_json(value: &JsonValue) -> (String, bool, usize) {
    let mut writer = BoundedJsonWriter::new(MAX_RETAINED_NESTED_RESULT_BYTES);
    if serde_json::to_writer(&mut writer, value).is_err() {
        return (SERIALIZATION_FAILURE.to_string(), false, 0);
    }
    writer.finish()
}

/// Retain a *failed* nested result within the same byte budget, keeping both
/// ends of the message instead of only its head.
///
/// The harness composes a rejection as cause-then-remedy: "Validation busy:
/// holder command ... Resume the existing operation rather than relaunching",
/// "unable to read ...\nPossible existing paths (not verified replacements):
/// ...", "Reason: PowerShell reported invalid script syntax ... Use: Correct
/// the script syntax". A head-only bound keeps the cause and drops the remedy,
/// so the model is told what went wrong with no stated way forward.
///
/// Saved sessions show this is the common case, not an edge case: of 96
/// recorded failed nested entries, 70 were truncated with no remedy text left
/// and `recovery_available: false`.
///
/// The budget is unchanged. Successful results keep the existing head-only
/// behaviour: their tail is ordinary payload, not guidance.
pub(super) fn bounded_failed_nested_json(value: &JsonValue) -> (String, bool, usize) {
    let budget = failure_excerpt_budget(MAX_RETAINED_NESTED_RESULT_BYTES);
    let mut writer = BoundedJsonWriter::new(MAX_RETAINED_NESTED_RESULT_BYTES);
    writer.tail_limit = budget.1;
    if serde_json::to_writer(&mut writer, value).is_err() {
        return (SERIALIZATION_FAILURE.to_string(), false, 0);
    }
    if writer.total_bytes <= writer.limit {
        return writer.finish();
    }
    let mut tail = std::mem::take(&mut writer.tail);
    // The tail may start in the middle of a UTF-8 byte sequence. The
    // serializer's complete stream is UTF-8, so only that prefix can be invalid.
    let bytes = tail.make_contiguous();
    let start = bytes.iter().take_while(|byte| (**byte & 0b1100_0000) == 0b1000_0000).count();
    let tail = std::str::from_utf8(&bytes[start..]).unwrap_or_default();
    let (head, _, total) = writer.finish();
    let head_end = floor_char_boundary(&head, budget.0);
    (format!("{}{ELISION}{tail}", &head[..head_end]), true, total)
}

pub(super) fn bounded_failed_nested_text(full: &str) -> (String, bool, usize) {
    if full.len() <= MAX_RETAINED_NESTED_RESULT_BYTES {
        return (full.to_string(), false, full.len());
    }
    // Spend the budget on a head and a tail with an explicit elision between
    // them. The result is deliberately not valid JSON: it is a diagnostic
    // projection, and the recovery directory remains the structured route.
    let (head_budget, tail_budget) = failure_excerpt_budget(MAX_RETAINED_NESTED_RESULT_BYTES);
    let head_end = floor_char_boundary(full, head_budget);
    let tail_start = ceil_char_boundary(full, full.len().saturating_sub(tail_budget));
    if tail_start <= head_end {
        return (
            full[..floor_char_boundary(full, MAX_RETAINED_NESTED_RESULT_BYTES)].to_string(),
            true,
            full.len(),
        );
    }
    (
        format!("{}{ELISION}{}", &full[..head_end], &full[tail_start..]),
        true,
        full.len(),
    )
}

fn failure_excerpt_budget(limit: usize) -> (usize, usize) {
    let budget = limit.saturating_sub(ELISION.len());
    (budget / 2, budget - budget / 2)
}

/// Marks where the middle of a bounded failure message was removed.
const ELISION: &str = "… [middle omitted; see nested_result_recovery_directory] …";

/// Clamp `index` to `text` and move it down to a character boundary, so a slice
/// never splits a multi-byte character.
fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

const MAX_RETAINED_NESTED_RESULT_BYTES: usize = 1_024;
const MAX_RETAINED_FAILURE_IDENTITY_BYTES: usize = 16 * 1_024;
const INLINE_RECOVERY_BYTES: u64 = 2 * 1024;

pub(super) fn nested_result_content_items(
    nested_results: Vec<CodeModeNestedResultEvidence>,
    presentations: &std::collections::BTreeMap<usize, (String, bool)>,
) -> Vec<FunctionCallOutputContentItem> {
    nested_results
        .into_iter()
        .map(|result| {
            let (text, output_truncated) = presentations.get(&result.ordinal)
                .map(|(text, truncated)| (text.as_str(), *truncated))
                .unwrap_or((&result.output, result.output_truncated));
            let value = serde_json::from_str(text)
                .unwrap_or_else(|_| JsonValue::String(text.to_owned()));
            let value = model_visible_nested_result(&ToolName::plain(&result.tool_name), value);
            FunctionCallOutputContentItem::InputText {
                text: serde_json::json!({
                    "call_id": result.call_id,
                    "tool_name": result.tool_name,
                    "output_truncated": output_truncated,
                    "result": value,
                })
                .to_string(),
            }
        })
        .collect()
}

/// An intact recovery directory can replace the same command's inline preview.
pub(super) fn directory_covers_command(
    preview: &CodeModeNestedResultEvidence,
    entry: &JsonValue,
) -> bool {
    if !preview.failed || entry["failed"] != true
        || entry["call_id"].as_str() != Some(preview.call_id.as_str())
        || entry["tool_name"].as_str() != Some(preview.tool_name.as_str())
        || !codex_code_mode::is_command_name(&preview.tool_name)
    {
        return false;
    }
    let result = &entry["outcome"]["result"];
    if !CommandOutcome::from_receipt(result).closed()
        || result["output_drained"] != true || result["output_complete"] != true
        || !result["tool_failure"].is_null()
        || !result["output"].is_string() || !result["exit_code"].as_i64().is_some_and(|code| code != 0)
    {
        return false;
    }
    // Match the actual command renderer, not just the ends of a long
    // message. Overflow controls must stay independently visible.
    let (rendered, _, overflow) = retained_nested_output(
        /*native_command*/ true, result, String::new(),
    );
    overflow.is_none() && rendered == preview.output
}

// Read only the authority fields. Decoding the full envelope would require
// unrelated optional details and copy potentially large recovery payloads.
fn effect_free_failure(failure: &JsonValue) -> Option<(ToolFailureCode, ToolExecutionState)> {
    if !super::no_effects(failure) {
        return None;
    }
    Some((super::receipt_status(&failure["code"])?, super::receipt_status(&failure["execution_state"])?))
}

/// Move a bulky settled result out of a retained packet, not out of custody.
pub(super) async fn retain_bulk_settled_result(exec: &ExecContext, entry: &mut JsonValue) {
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
pub(super) enum CanonicalRetention {
    Pending,
    Complete,
}

pub(super) enum RecoveryView {
    Packet,
    Transport,
}

pub(super) fn byte_recovery(id: Option<&str>, bytes: u64) -> JsonValue {
    serde_json::json!({"tool":"read_tool_output","arguments":{
        "artifact_id":id, "selectors":[{"kind":"bytes", "start":0, "end":bytes}]
    }})
}

pub(super) fn artifact_reference(id: &str, sha256: &str, bytes: u64) -> JsonValue {
    serde_json::json!({
        "artifact_id":id, "canonical_sha256":sha256, "canonical_bytes":bytes,
        "recovery":byte_recovery(Some(id), bytes),
    })
}

// The transport needs the canonical size; the packet only promises an
// owner-issued route until storage has settled. Neither is retry authority.
pub(super) fn pending_reference(id: Option<&str>, bytes: u64, view: RecoveryView) -> JsonValue {
    let mut reference = serde_json::json!({"artifact_id":id});
    if matches!(view, RecoveryView::Transport) {
        reference["canonical_bytes"] = bytes.into();
    }
    reference["canonical_retention"] = serde_json::json!(CanonicalRetention::Pending);
    reference["retry_safe"] = false.into();
    reference["recovery"] = byte_recovery(id, bytes);
    reference
}

pub(super) use codex_protocol::artifact::script_pages::MAX_INLINE_RUNTIME_RESULT_BYTES;

pub(super) struct FailedDispatchRetention {
    pub(super) work: futures::future::BoxFuture<'static, ()>,
    pub(super) exact: Option<super::operation_evidence::ExactResultArtifact>,
    pub(super) transport_receipt: Option<JsonValue>,
}

pub(super) fn retention_failure(output: &str, output_truncated: bool) -> JsonValue {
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

pub(super) async fn settle_packet_recovery(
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

pub(super) fn retain_failed_dispatch_result(
    identity: super::operation_evidence::CallIdentity<'_>,
    packet_ordinal: usize,
    dispatch: &crate::tools::context::ToolDispatchState,
    result: std::sync::Arc<JsonValue>,
    message: &str,
) -> Option<FailedDispatchRetention> {
    let super::operation_evidence::CallIdentity {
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
    let exact: Option<super::operation_evidence::ExactResultArtifact> =
        (result_bytes >= super::operation_evidence::MAX_INLINE_RECEIPT_BYTES)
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

/// Retained evidence of a completed nested call: a command's exit code and
/// output, otherwise the bounded result JSON.
pub(super) fn retained_nested_output(
    native_command: bool,
    result_value: &JsonValue,
    retained_json: String,
) -> (String, bool, Option<JsonValue>) {
    let failure = &result_value["tool_failure"];
    let failure_reference = failure.pointer("/details/output_reference")
        .filter(|reference| reference.is_object());
    let command_text = native_command
        .then(|| result_value["output"].as_str())
        .flatten();
    if failure_reference.is_none() && command_text.is_none() {
        return (retained_json, false, None);
    }

    let mut controls = serde_json::Map::new();
    if let Some(reference) = failure_reference {
        // This cancellation can be the only visible observation. Keep the
        // owner's exact continuation and output reference independently parseable.
        controls.insert("output_reference".into(), reference.clone());
        controls.insert("live_operations".into(), failure["live_operations"].clone());
    } else {
        for key in ["exit_code", "execution_state", "process_exited", "session_id",
                    "session_capabilities", "output_reference"] {
            if let Some(value) = result_value.get(key) {
                controls.insert(key.into(), value.clone());
            }
        }
        if failure.is_object() {
            let mut compact = serde_json::Map::new();
            for key in ["code", "execution_state", "dispatch_state", "effects", "retry_safe",
                        "live_operations"] {
                if let Some(value) = failure.get(key) {
                    compact.insert(key.into(), value.clone());
                }
            }
            controls.insert("tool_failure".into(), JsonValue::Object(compact));
        }
    }
    let controls = JsonValue::Object(controls);
    let (compact_controls, overflow, _) = bounded_serialized_json(&controls);
    let rendered = match (command_text, failure_reference) {
        (Some(text), None) => {
            let mut rendered = format!("exit_code: {}\n", result_value["exit_code"]);
            if let Some(error) = result_value["error"].as_str()
                .or_else(|| failure["message"].as_str())
            {
                rendered.push_str(error);
                rendered.push('\n');
            }
            rendered.push_str(text);
            if let Some(repair) = result_value["repair"].as_str() {
                rendered.push('\n');
                rendered.push_str(repair);
            } else if let Some(action) = failure["safe_next_actions"].as_array()
                .and_then(|actions| actions.last())
                .and_then(JsonValue::as_str)
            {
                rendered.push('\n');
                rendered.push_str(action);
            }
            rendered
        }
        _ => retained_json,
    };
    if overflow || compact_controls.len() == MAX_RETAINED_NESTED_RESULT_BYTES {
        // Do not cut a tool-issued handle in half. Route unusual large controls
        // through the settlement's own structured field and exact packet custody,
        // not the nominally bounded diagnostic preview.
        return (bounded_nested_preview(&rendered, MAX_RETAINED_NESTED_RESULT_BYTES), true, Some(controls));
    }
    let budget = MAX_RETAINED_NESTED_RESULT_BYTES.saturating_sub(compact_controls.len() + 1);
    let body = bounded_nested_preview(&rendered, budget);
    let truncated = body.len() < rendered.len();
    (format!("{compact_controls}\n{body}"), truncated, None)
}

fn bounded_nested_preview(text: &str, budget: usize) -> String {
    if text.len() <= budget {
        return text.to_owned();
    }
    if budget < ELISION.len() {
        return text[..floor_char_boundary(text, budget)].to_owned();
    }
    let (head_budget, tail_budget) = failure_excerpt_budget(budget);
    let head = floor_char_boundary(text, head_budget);
    let tail = ceil_char_boundary(text, text.len() - tail_budget);
    format!("{}{ELISION}{}", &text[..head], &text[tail..])
}

/// Exact identities let bounded fallback diagnostics recognize already printed commands.
#[expect(
    clippy::expect_used,
    reason = "serializing a string to an in-memory JSON string has no fallible keys or custom serializer; preserve exact escaped fingerprints"
)]
pub(super) fn nested_output_fingerprints(
    native_command: bool,
    value: &JsonValue,
) -> Vec<(String, usize, [u8; 32])> {
    if !native_command
        || value["repair"]
            .as_str()
            .is_some_and(|repair| !repair.is_empty())
    {
        return Vec::new();
    }
    let Some(output) = value["output"].as_str().filter(|output| output.len() >= 32) else {
        return Vec::new();
    };
    let escaped = serde_json::to_string(output).expect("string serialization");
    [output, &escaped[1..escaped.len() - 1]]
        .into_iter()
        .map(|text| {
            (
                text.chars().take(32).collect(),
                text.len(),
                Sha256::digest(text.as_bytes()).into(),
            )
        })
        .collect()
}

/// Identical display bodies cannot identify two independent failures. Keep
/// both receipts rather than guessing which native call caused the exception.
pub(super) fn unique_reported_native_failure(results: &[CodeModeNestedResultEvidence], error: &str) -> Option<usize> {
    if let [first, second] = results
        && first.failed && second.failed && first.failure_identity.is_some()
        && first.failure_identity == second.failure_identity
    {
        return None;
    }
    let mut matches = results.iter().filter(|result|
        result.failed && result.failure_identity.is_some()
            && nested_failure_already_reported(result, error));
    let ordinal = matches.next()?.ordinal;
    matches.next().is_none().then_some(ordinal)
}

pub(super) fn script_error_body(error: &str) -> Option<&str> {
    error.strip_prefix("Error: ")
        .or_else(|| error.strip_prefix("Unhandled promise rejection: Error: "))
}

/// Match the complete display identity, not a lossy bounded excerpt. Reuse
/// the classifier's decoded envelope and stream comparison without allocating
/// another diagnostic string. Canonical receipts never serialize this sidecar.
fn nested_failure_already_reported(result: &CodeModeNestedResultEvidence, error: &str) -> bool {
    let Some(identity) = result.failure_identity.as_ref() else {
        return error.contains(result.output.as_str());
    };
    let Some(body) = script_error_body(error) else {
        return false;
    };
    struct MatchPrefix<'a>(&'a [u8]);
    impl std::io::Write for MatchPrefix<'_> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if !self.0.starts_with(bytes) {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            self.0 = &self.0[bytes.len()..];
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut matcher = MatchPrefix(body.as_bytes());
    serde_json::to_writer(&mut matcher, identity).is_ok()
        && matcher.0.first().is_none_or(|byte| *byte == b'\n')
}

/// Whether the script already printed this retained result before the cell
/// ended. `text(result)` shows it JSON-escaped and `text(result.output)`
/// verbatim. Require the entire bounded payload, not matching ends: siblings
/// can share wrappers while carrying different diagnostics in the middle.
pub(super) fn nested_result_already_emitted(result: &CodeModeNestedResultEvidence, emitted: &str) -> bool {
    if result
        .output_fingerprints
        .iter()
        .any(|(prefix, bytes, digest)| {
            // Repetition must not turn fallback deduplication into quadratic work.
            // Uncertain matches keep their diagnostic rather than dropping evidence.
            emitted.match_indices(prefix).take(32).any(|(start, _)| {
                emitted
                    .as_bytes()
                    .get(start..start.saturating_add(*bytes))
                    .is_some_and(|candidate| <[u8; 32]>::from(Sha256::digest(candidate)) == *digest)
            })
        })
    {
        return true;
    }
    // A short result costs little to repeat and is weak evidence of printing.
    const MIN_PAYLOAD_BYTES: usize = 32;
    let matches_output = |output: &str| {
        let payload = match output
            .strip_prefix("exit_code: ")
            .and_then(|rest| rest.split_once('\n'))
        {
            Some((_, output)) => output,
            None => output,
        };
        if payload.len() < MIN_PAYLOAD_BYTES {
            return false;
        }
        emitted.contains(payload)
            || serde_json::to_string(payload)
                .is_ok_and(|escaped| emitted.contains(&escaped[1..escaped.len() - 1]))
    };
    matches_output(&result.output)
        || serde_json::from_str(&result.output)
            .ok()
            .and_then(|raw| {
                codex_code_mode::model_visible_tool_result(
                    &ToolName::plain(&result.tool_name),
                    &raw,
                )
            })
            .is_some_and(|projected| matches_output(&projected.to_string()))
}

// Presentation only: never use this projection for a JavaScript tool return.
fn model_visible_nested_result(tool: &ToolName, value: JsonValue) -> JsonValue {
    codex_code_mode::model_visible_tool_result(tool, &value).unwrap_or(value)
}

/// Preserve the display identity of a large typed error without reading
/// settlement or recovery data back from its formatted message.
pub(super) fn nested_failure_delivery_identity(error: &FunctionCallError, rendered_bytes: usize) -> Option<JsonValue> {
    if rendered_bytes <= MAX_RETAINED_NESTED_RESULT_BYTES
        || rendered_bytes > MAX_RETAINED_FAILURE_IDENTITY_BYTES
    {
        return None;
    }
    let mut object = serde_json::Map::new();
    object.insert("tool_failure".to_string(), serde_json::to_value(error.failure()).ok()?);
    codex_code_mode::omit_first_failure_history(&mut object);
    Some(JsonValue::Object(object))
}
