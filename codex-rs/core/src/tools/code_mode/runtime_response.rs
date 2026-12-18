//! Runtime observation, packet assembly, and cell lifecycle history.

use std::time::Duration;

use codex_code_mode::CellId;
use codex_code_mode::RuntimeResponse;
use codex_protocol::items::DynamicToolCallItem;
use codex_protocol::items::DynamicToolCallStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_tools::can_request_original_image_detail;
use serde_json::Value as JsonValue;

use crate::tools::context::FunctionToolOutput;

use super::ExecContext;
use super::MAX_LISTED_UNSETTLED_NESTED_CALLS;
use super::VISIBLE_OUTPUT_TRUNCATED_KEY;
use super::command_control::cancellation_confirmed;
use super::command_control::refresh_ready_command_states;
use super::execute_handler;
use super::nested_results::bounded_serialized_json;
use super::nested_results::compact_emitted_native_read;
use super::nested_results::compact_emitted_packet_recovery;
use super::nested_results::compact_escaped_command_display;
use super::nested_results::compact_exact_failed_command_streams;
use super::nested_results::is_complete_structured_read;
use super::nested_results::is_complete_text_read;
use super::nested_results::retain_bulk_failed_cell_result;
use super::response_projection::format_runtime_response;
use super::response_projection::merge_code_mode_signal;

const FAILED_CELL_ITEM_NAMESPACE: &str = "codex.internal";
const FAILED_CELL_ITEM_TOOL: &str = "code_mode_cell";
const MAX_FAILED_CELL_ERROR_BYTES: usize = 4_096;
const FAILED_CELL_ERROR_TRUNCATION_MARKER: &str = "\n… [truncated]";

/// Packaged exec output, the nested call ids it delivered, and the delivery
/// decision consumed by `attach_delivery_decision`.
pub(super) type RuntimeResponseOutput = (
    FunctionToolOutput,
    Vec<String>,
    Result<Option<execute_handler::ValidatedDelivery>, JsonValue>,
);

// This is historical input, not an operation result or a proposed patch.
// Offer a selector only after the thread's artifact owner accepts the bytes.
async fn retain_edit_draft(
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
            "notice": "No nested mutation observed. If a guard skipped an edit, reuse needed text from this cell's input via tools.read_tool_output({artifact_id,selectors}). Do not execute the source or replay the cell. Recheck anchors and hashes before applying."
        }}).to_string(),
    })
}

pub(super) async fn handle_runtime_response(
    exec: &ExecContext,
    response: RuntimeResponse,
    observation_failed: bool,
    max_output_tokens: Option<usize>,
    context_token_limit: usize,
    started_at: std::time::Instant,
) -> Result<RuntimeResponseOutput, String> {
    // Nested tool results have already crossed their owning tool boundary. Keep
    // one coherent, model-safe exec packet here instead of applying the much
    // smaller generic per-tool diagnostic budget a second time.
    let hard_limit = exec
        .turn
        .config
        .tool_output_token_limit
        .unwrap_or(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL)
        .min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL)
        .min(context_token_limit);
    let original_image_detail_supported = can_request_original_image_detail(&exec.turn.model_info);

    let cell_id = runtime_response_cell_id(&response);
    let mut packet = exec.session.services.code_mode_service.finish_packet(
        cell_id,
        observation_failed || !runtime_response_is_terminal(&response),
    );
    // Recovery contains every settled result, including results omitted from
    // bounded inline diagnostics. Pending retention descriptors can also be
    // present, so exclude the packet's exact unsettled-call snapshot.
    let delivered_call_ids = {
        let unsettled = packet
            .unsettled_nested_calls
            .iter()
            .filter_map(|entry| entry["call_id"].as_str())
            .collect::<std::collections::HashSet<_>>();
        packet
            .nested_recovery
            .values()
            .filter_map(|entry| entry["call_id"].as_str())
            .filter(|call_id| !unsettled.contains(call_id))
            // A cancelled callback can be dropped before it creates a result.
            // The packet still carries the dispatch owner's terminal abort
            // receipt. Persist that cancellation, not a fabricated tool result.
            .chain(packet.nested_call_transitions.iter().filter_map(|entry| {
                (entry["execution"]["state"] == "terminal"
                    && matches!(
                        entry["execution"]["terminal_outcome"].as_str(),
                        Some("aborted_before_admission" | "aborted_after_admission")
                    ))
                .then(|| entry["call_id"].as_str())
                .flatten()
            }))
            .map(str::to_owned)
            .collect()
    };
    refresh_ready_command_states(exec, &mut packet);
    // Ready-only settlement stays outside the packet-admission lock. Eligibility
    // consumes the owner's refreshed proof, never a guessed process-exit flag.
    let delivery = exec.session.services.code_mode_service.delivery_for_response(
        &CellId::new(cell_id.to_string()),
        &exec.turn,
        &response,
        &packet.command_states,
    );
    tracing::info!(
        target: "codex.code_mode.packet",
        cell_id,
        post_tool_use_feedback_count = packet.post_tool_use_feedback.len(),
        retained_nested_result_count = packet.nested_results.len(),
        omitted_nested_result_count = packet.omitted_nested_result_count,
        "code-mode packet admission receipt"
    );
    let quiet_code_mode_result = matches!(&response, RuntimeResponse::Result {
        content_items, error_text: None, output_loss: None, ..
    } if content_items.is_empty())
        && packet.post_tool_use_feedback.is_empty()
        && packet.unsettled_nested_calls.is_empty()
        && packet.command_states.is_empty();
    let mut post_tool_use_feedback = packet.post_tool_use_feedback;
    if !packet.nested_call_transitions.is_empty() {
        let notice = if !observation_failed && runtime_response_is_terminal(&response)
            && packet.nested_call_transitions.iter().all(|entry| entry["effects"] == "none")
        {
            "These invocations had no external effects. Reuse retained results and address only work still needed."
        } else {
            match &response {
                RuntimeResponse::Yielded { .. } | RuntimeResponse::ExplicitYield { .. } => {
                    "Invocation state from the dispatch owner; terminal does not prove child-process exit or rollback. Resume this cell through its existing handle; do not relaunch its work."
                }
                RuntimeResponse::Result { .. } | RuntimeResponse::Terminated { .. } => {
                    "Invocation state from the dispatch owner; terminal does not prove child-process exit or rollback. The cell has ended. Inspect retained results and independently issued live handles; do not resume or replay the cell."
                }
            }
        };
        post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({"nested_call_transitions": packet.nested_call_transitions,
                "notice": notice}).to_string(),
        });
    }
    let pending_effects_possible = packet.unsettled_nested_calls.iter().any(|entry| entry["effects"] != "none");
    let cancelled_nested_calls = matches!(&response, RuntimeResponse::Terminated { .. }).then(|| {
        let mut calls = packet.nested_recovery.values().map(|entry| {
            // Reuse the existing exact-artifact index instead of placing a
            // second full successful read into non-spillable native metadata.
            let mut entry = compact_emitted_packet_recovery(entry.clone(), "");
            let failed = entry["failed"].as_bool().or_else(|| packet.nested_results.iter()
                .find(|result| Some(result.call_id.as_str()) == entry["call_id"].as_str())
                .map(|result| result.failed));
            let aborted = entry.pointer("/outcome/result/status").and_then(JsonValue::as_str) == Some("aborted");
            entry["disposition"] = match failed.filter(|_| !aborted) {
                Some(false) => "settled_success", Some(true) => "settled_failure", None => "unresolved",
            }.into();
            entry
        }).collect::<Vec<_>>();
        calls.extend(packet.unsettled_nested_calls.iter().map(|entry| {
            let mut entry = entry.clone();
            entry["disposition"] = "unresolved".into();
            entry
        }));
        serde_json::json!({"calls":calls,"retry_safe":false})
    });
    let needs_retained_results = response_needs_retained_nested_results(&response);
    let mut nested_presentations = std::collections::BTreeMap::new();
    let mut nested_recovery_preview = None;
    let mut preserve_emitted_prefix_offsets = false;
    let nested_results = if needs_retained_results {
        let content_items = match &response {
            RuntimeResponse::Result { content_items, .. }
            | RuntimeResponse::Terminated { content_items, .. }
            | RuntimeResponse::Yielded { content_items, .. }
            | RuntimeResponse::ExplicitYield { content_items, .. } => content_items,
        };
        let emitted_text = content_items
            .iter()
            .filter_map(|item| match item {
                codex_code_mode::FunctionCallOutputContentItem::InputText { text }
                | codex_code_mode::FunctionCallOutputContentItem::AttributedText { text, .. } => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        for (ordinal, entry) in &mut packet.nested_recovery {
            if let Some(presentation) = compact_emitted_native_read(entry, &emitted_text) {
                let (text, truncated, _) = bounded_serialized_json(&presentation);
                nested_presentations.insert(*ordinal, (text, truncated));
                entry["outcome"]["result"] = presentation;
            }
        }
        // A clean, silent plan cell needs a status receipt, not a failed-cell
        // recovery dump of the request and checklist. Keep the original packet
        // for every error, interruption, inventory and non-inline result.
        if matches!(&response, RuntimeResponse::Result { error_text: None, output_loss: None, .. })
            && !observation_failed && packet.omitted_nested_result_count == 0
        {
            for result in &packet.nested_results {
                if result.failed || !result.output_truncated || result.tool_name != "update_plan" {
                    continue;
                }
                let Some(raw) = packet.nested_recovery.get(&result.ordinal)
                    .and_then(|entry| entry.pointer("/outcome/result")) else { continue };
                if !raw["revision"].is_string() || !raw["unresolved"].is_array()
                    || raw.get("inventory").is_some() || raw.get("remaining_requirements").is_some()
                    || raw.get("step_revisions").is_some() || raw.get("tool_failure").is_some()
                {
                    continue;
                }
                let mut summary = serde_json::json!({"view":"plan_status"});
                for key in ["revision", "effect", "changed", "step_ids", "unresolved", "completion_authority"] {
                    if let Some(value) = raw.get(key) {
                        summary[key] = value.clone();
                    }
                }
                if let Some(pending) = raw.get("pending").and_then(JsonValue::as_object) {
                    for (id, row) in pending {
                        summary["pending"][id] = serde_json::json!({
                            "kind":row["kind"], "next_operation":row["next_operation"]
                        });
                    }
                }
                let (text, truncated, _) = bounded_serialized_json(&summary);
                if !truncated {
                    nested_presentations.insert(result.ordinal, (text, false));
                }
            }
        }
        if packet.omitted_nested_result_count > 0
            || packet
                .nested_results
                .iter()
                .any(|result| result.output_truncated
                    && !(result.tool_name == "update_plan" && nested_presentations.contains_key(&result.ordinal)))
        {
            let emitted = emitted_text.join("\n");
            let script_failed = matches!(
                &response,
                RuntimeResponse::Result {
                    error_text: Some(_),
                    ..
                }
            );
            // The priority diagnostic can already carry the entire native
            // rejection. Never infer identity from a bounded preview.
            let reported = match &response {
                RuntimeResponse::Result { error_text: Some(error), .. } => error
                    .strip_prefix("Error: ")
                    .or_else(|| error.strip_prefix("Unhandled promise rejection: Error: "))
                    .and_then(|body| body.lines().next())
                    .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok()),
                _ => None,
            };
            let mut directory = Vec::with_capacity(packet.nested_recovery.len());
            for (ordinal, entry) in packet.nested_recovery {
                // A retained text or structured selection already has an exact recovery
                // recipe. Keep its source identity, not a truncated graph preview.
                let read_summary = if script_failed
                    && entry["failed"] == false
                    && entry["tool_name"] == "read_file"
                    && let Some(result) = entry.pointer("/outcome/result")
                    && result["retained_artifact_complete"] == true
                    && (is_complete_structured_read(result) || is_complete_text_read(result))
                {
                    Some(serde_json::json!({
                        "path": result["path"],
                        "environment_id": result["environment_id"],
                        "source_sha256": result["source_sha256"],
                        "complete": result["complete"],
                        "file_complete": result["file_complete"],
                        "canonical_bytes": result["canonical_bytes"],
                        "total_lines": result["total_lines"],
                    }))
                } else {
                    None
                };
                let mut entry = compact_emitted_packet_recovery(entry, &emitted);
                // Preserve the existing inline references for bytes already
                // printed by the script. Spill only an unprojected result.
                if let Some(result) = entry.pointer("/outcome/result") {
                    let has_emitted_prefix = ["stdout", "stderr", "output"]
                        .iter()
                        .any(|key| result[*key].get("emitted_prefix").is_some());
                    preserve_emitted_prefix_offsets |= has_emitted_prefix;
                    if script_failed && !has_emitted_prefix {
                        retain_bulk_failed_cell_result(exec, &mut entry).await;
                    }
                }
                if script_failed
                    && entry["failed"] == false
                    && entry["outcome"]["recovery"]["tool"] == "read_tool_output"
                    && entry["outcome"]["recovery"]["arguments"]["artifact_id"]
                        == entry["outcome"]["artifact_id"]
                    && entry["outcome"]["artifact_id"].is_string()
                {
                    if let Some(summary) = read_summary {
                        entry["outcome"]["summary"] = summary;
                    }
                    if entry["outcome"]["summary"].is_object() {
                        nested_presentations.entry(ordinal).or_insert_with(|| (
                            serde_json::json!({"see":"nested_result_recovery_directory: matching call_id, outcome.summary and outcome.recovery"}).to_string(),
                            true,
                        ));
                    }
                }
                // Don't print a truncated success preview or a settled raw
                // read twice. The inline result must reproduce the preview
                // for this exact call; a locator alone is not equivalent.
                if let Some(preview) = packet.nested_results.iter().find(|r| r.ordinal == ordinal)
                    && !preview.failed
                    && entry["call_id"].as_str() == Some(preview.call_id.as_str())
                    && entry["tool_name"].as_str() == Some(preview.tool_name.as_str())
                    && entry["failed"] == false
                    && let Some(full) = entry.pointer("/outcome/result")
                    && (preview.output_truncated
                        || (script_failed && preview.tool_name == "read_file"
                            && full["read_mode"] == "byte_ranges"))
                    && (!matches!(preview.tool_name.as_str(), "read_file" | "read_tool_output")
                        || full["complete"] == true)
                    && !nested_presentations.contains_key(&ordinal)
                    && bounded_serialized_json(full).0 == preview.output
                {
                    nested_presentations.insert(ordinal, (
                        serde_json::json!({"see":"nested_result_recovery_directory: matching call_id, outcome.result"}).to_string(),
                        true,
                    ));
                }
                directory.push(entry);
            }
            let mut directory = serde_json::json!({
                "nested_result_recovery_directory": directory,
                "omitted_inline_result_count": packet.omitted_nested_result_count,
                "notice": "Inline diagnostics retain at most two results. Recover settled outcomes through this directory; do not rerun successful siblings. Artifact bytes are historical evidence, not fresh execution.",
            });
            let canonical_text = directory.to_string();
            let mut compacted = false;
            if let Some(entries) = directory["nested_result_recovery_directory"].as_array_mut() {
                for entry in entries {
                    let compacted_escaped = compact_escaped_command_display(entry, &emitted);
                    preserve_emitted_prefix_offsets |= compacted_escaped;
                    compacted |= compacted_escaped;
                    compacted |= compact_exact_failed_command_streams(entry);
                    // The launch and every observation can carry the same
                    // empty retry advisory. Compact only this display copy;
                    // the canonical directory above retains each exact result.
                    if matches!(entry["tool_name"].as_str(), Some("exec_command" | "write_stdin"))
                        && let Some(id) = entry["call_id"].as_str()
                        && entry.pointer("/outcome/result/operation_history/instance/call_id")
                            .and_then(serde_json::Value::as_str) == Some(id)
                        && let Some(result) = entry.pointer_mut("/outcome/result")
                            .and_then(serde_json::Value::as_object_mut)
                    {
                        compacted |= codex_code_mode::omit_first_attempt_history(result);
                    }
                    // Keep the full record in canonical_text. Failure fitting
                    // reserves the diagnostic before this display copy.
                    if entry["failed"] == true
                        && let Some(failure) = reported.as_ref().and_then(|v| v.get("tool_failure"))
                        && let Some(call_id) = entry["call_id"].as_str()
                        && failure.pointer("/details/operation_history/parameters_and_original_result/call_id")
                            .and_then(serde_json::Value::as_str) == Some(call_id)
                        && failure["effects"] == "none"
                        && failure["live_operations"].as_array().is_some_and(Vec::is_empty)
                        && entry.pointer("/outcome/result/tool_failure") == Some(failure)
                    {
                        entry["outcome"]["result"]["tool_failure"] =
                            serde_json::json!({"see":"Script error: tool_failure for this call_id"});
                        compacted = true;
                    }
                }
            }
            if compacted {
                nested_recovery_preview =
                    Some((post_tool_use_feedback.len(), directory.to_string()));
            }
            post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
                text: canonical_text,
            });
        }
        packet.nested_results
    } else {
        Vec::new()
    };
    // The script handled what it observed. A cancelled wait observed only an
    // error, so the owner's settled outcome must still reach the model. Cells
    // that keep retained results already carry it in those results.
    if !needs_retained_results {
        post_tool_use_feedback.extend(packet.unobserved_settlements);
        if packet.omitted_unobserved_settlement_count > 0 {
            post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
                text: serde_json::json!({
                    "omitted_unobserved_nested_settlements": packet.omitted_unobserved_settlement_count,
                    "retry_safe": false,
                })
                .to_string(),
            });
        }
    }
    // A finished script is not the outcome of nested calls it stopped waiting
    // for. Name them so the model inspects their effects instead of replaying.
    if !matches!(
        &response,
        RuntimeResponse::Yielded { .. } | RuntimeResponse::ExplicitYield { .. }
    ) && !packet.unsettled_nested_calls.is_empty()
    {
        post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({"unsettled_nested_calls": {
                "count": packet.unsettled_nested_calls.len(),
                "calls": packet
                    .unsettled_nested_calls
                    .iter()
                    .take(MAX_LISTED_UNSETTLED_NESTED_CALLS)
                    .collect::<Vec<_>>(),
                "retry_safe": false,
                "notice": if pending_effects_possible {
                    "Some nested calls had not settled when the cell ended and may have effects. Inspect current state for calls not marked effects:none before retrying, and do not replay the cell."
                } else {
                    "These read-only calls had not returned when the cell ended. They had no external effects; reissue only reads still needed."
                },
            }})
            .to_string(),
        });
    }
    // Host lifecycle state stays in the canonical record. Only live handles
    // need a separate inline receipt when the script did not print them.
    let canonical_states = packet.command_states;
    let completed_cleanly = matches!(
        &response,
        RuntimeResponse::Result {
            error_text: None,
            output_loss: None,
            ..
        }
    );
    let mut draft_available = false;
    if completed_cleanly && !observation_failed && packet.owner_observed
        && packet.unsettled_nested_calls.is_empty()
        && packet.settled_no_effect_calls == packet.nested_calls_admitted
        && canonical_states.is_empty()
        && let Some(source) = packet.edit_draft
        && let Some(notice) = retain_edit_draft(exec, cell_id, source).await
    {
        post_tool_use_feedback.push(notice);
        draft_available = true;
    }
    for state in &canonical_states {
        // A script printing only result.output must not hide a crashed or
        // unstarted command behind later successful output.
        if (state["exit_code"].as_i64().is_some_and(|code| code != 0)
            && !((state["search_no_match"] == true || (state["outcome"] == "differences_found" && state["success"] == true)) && state["exit_code"] == 1)
            && !cancellation_confirmed(state))
            || state["execution_state"] == "unknown"
            || state["execution_state"] == "not_started"
            || state.get("error").is_some_and(|error| !error.is_null())
        {
            let mut failure = serde_json::json!({
                "call_id": state["call_id"],
                "exit_code": state["exit_code"],
                "execution_state": state["execution_state"],
            });
            // Never abbreviate an unknown or contradictory lifecycle fact.
            if state["execution_state"] != "exited" || state["process_exited"] != true {
                failure["process_exited"] = state["process_exited"].clone();
            }
            if let Some(error) = state.get("error").filter(|error| !error.is_null()) {
                failure["error"] = serde_json::json!(
                    error.as_str().map(|error| codex_utils_string::truncate_middle_chars(error, 1_024))
                );
            }
            // A script may emit only the combined display text, without
            // the exact per-pipe evidence collected by the command owner.
            if let Some(diagnostic) = state.get("mixed_search") {
                let mut summary = diagnostic.clone();
                if let Some(fields) = summary.as_object_mut() {
                    fields.remove("stdout_ref");
                }
                failure["mixed_search"] = summary;
                if let Some(id) = state.get("raw_output_artifact_id").filter(|id| id.is_string()) {
                    failure["raw_output_artifact_id"] = id.clone();
                }
            }
            post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
                text: serde_json::json!({"nested_command_failure": failure}).to_string(),
            });
        }
    }
    // A `cell_recovery` read may have raised the cell's recorded budget.
    let requested = max_output_tokens
        .unwrap_or(codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL)
        .max(packet.output_budget.unwrap_or_default())
        .min(hard_limit);
    let completed_cell_id = cell_id.to_string();
    let mut output = format_runtime_response(
        response,
        observation_failed,
        requested,
        hard_limit,
        original_image_detail_supported,
        started_at,
        post_tool_use_feedback,
        nested_results,
        nested_presentations,
        nested_recovery_preview,
        preserve_emitted_prefix_offsets,
        packet.first_required_terminal,
        (packet.tool_output_recovery_count > 0 && !packet.output_budget_explicit)
            .then_some(hard_limit),
        &canonical_states,
        completed_cleanly,
        packet.nested_calls_admitted == 0,
        !pending_effects_possible && canonical_states.is_empty()
            && packet.settled_no_effect_calls + packet.unsettled_nested_calls.len() == packet.nested_calls_admitted,
    );
    // A terminal cell is not proof that nested callbacks or processes settled.
    // The existing cumulative owner accounting can prove the no-effects case.
    if packet.owner_observed
        && completed_cleanly
        && !observation_failed
        && canonical_states.is_empty()
        && packet.unsettled_nested_calls.is_empty()
        && packet.settled_no_effect_calls == packet.nested_calls_admitted
        && let Some(signal) = output.sampling_request_signal.as_mut()
    {
        signal[super::INTERRUPTION_CHECKPOINT_SIGNAL] = JsonValue::Bool(true);
    }
    if quiet_code_mode_result && !draft_available {
        output = merge_code_mode_signal(output, serde_json::json!({"quiet_code_mode_result": true}));
    }
    // The cell budget is the only projection in-cell recovery crosses after
    // its own bounded read, so a truncated delivery reduced that evidence again.
    if packet.tool_output_recovery_count > 0
        && output.essential_inline.get(VISIBLE_OUTPUT_TRUNCATED_KEY) == Some(&JsonValue::Bool(true))
    {
        exec.turn
            .turn_timing_state
            .record_tool_output_recovery_retruncation();
    }
    if completed_cleanly && !needs_retained_results {
        // The script consumed its recovery results and emitted its own result.
        // Keep drain accounting without appending raw recovered pages to that
        // computed answer. Failed, silent, and yielded cells retain the fallback.
        let service = &exec.session.services.code_mode_service;
        let receipts = service
            .owner_drained_continuation_snapshot(&completed_cell_id)
            .into_iter()
            .map(|continuation| continuation.receipt)
            .collect::<Vec<_>>();
        output.deterministic_continuation_receipts.extend(receipts);
    }
    output.essential_inline.insert(
        "nested_commands".into(),
        JsonValue::Array(canonical_states.clone()),
    );
    if !canonical_states.is_empty()
        && let Some(canonical) = &mut output.canonical_body
    {
        canonical.push(FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({"nested_commands": canonical_states}).to_string(),
        });
    }
    if let Some(calls) = cancelled_nested_calls {
        output.essential_inline.insert("cancelled_nested_calls".into(), calls);
    }
    Ok((output, delivered_call_ids, delivery))
}

/// Host observation is not a rollback. Route failure through packet formatting
/// so known effects and outstanding call identities survive observer cleanup.
pub(super) fn observation_error_response(cell_id: &CellId, error: String) -> RuntimeResponse {
    RuntimeResponse::Result {
        cell_id: cell_id.clone(),
        content_items: Vec::new(),
        error_text: Some(format!("Host observation failed: {error}. The enclosing cell state is uncertain; completed nested effects were not rolled back. Do not replay the cell.")),
        output_loss: None,
    }
}

pub(super) fn runtime_response_is_terminal(response: &RuntimeResponse) -> bool {
    matches!(
        response,
        RuntimeResponse::Terminated { .. } | RuntimeResponse::Result { .. }
    )
}

pub(super) fn failed_code_mode_cell_item(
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
            Some(bounded_failed_cell_error(error)),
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

fn bounded_failed_cell_error(error: &str) -> String {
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

pub(super) async fn emit_failed_code_mode_cell_item(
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

pub(super) async fn publish_code_mode_cell_item(exec: &ExecContext, item: DynamicToolCallItem) {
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

pub(super) fn attach_pending_retention(output: &mut FunctionToolOutput, cell_id: &CellId, call_id: &str) {
    if let Some(signal) = output.sampling_request_signal.as_mut().and_then(JsonValue::as_object_mut) {
        signal.remove(super::INTERRUPTION_CHECKPOINT_SIGNAL);
    }
    let receipt = serde_json::json!({"canonical_retention": {
        "status": "pending", "cell_id": cell_id.as_str(), "observation_call_id": call_id,
        "retry_safe": false,
        "notice": "The terminal response is captured, but accepted canonical storage has not settled. Its existing writer still owns the evidence; do not replay external effects."
    }});
    output.essential_inline.insert(
        "canonical_retention".into(),
        receipt["canonical_retention"].clone(),
    );
    let item = FunctionCallOutputContentItem::InputText {
        text: receipt.to_string(),
    };
    output.body.push(item.clone());
    if let Some(canonical) = &mut output.canonical_body {
        canonical.push(item);
    }
}

pub(super) fn runtime_response_cell_id(response: &RuntimeResponse) -> &str {
    match response {
        RuntimeResponse::Yielded { cell_id, .. }
        | RuntimeResponse::ExplicitYield { cell_id, .. }
        | RuntimeResponse::Terminated { cell_id, .. }
        | RuntimeResponse::Result { cell_id, .. } => cell_id.as_str(),
    }
}

fn response_needs_retained_nested_results(response: &RuntimeResponse) -> bool {
    match response {
        // Progress and synthetic activity are not acknowledgment of nested
        // effects. Hand their receipts to the model before draining the packet.
        RuntimeResponse::Yielded { .. } | RuntimeResponse::ExplicitYield { .. } => true,
        RuntimeResponse::Terminated { .. } => true,
        RuntimeResponse::Result {
            content_items,
            error_text,
            output_loss,
            ..
        } => error_text.is_some() || output_loss.is_some() || content_items.is_empty(),
    }
}
