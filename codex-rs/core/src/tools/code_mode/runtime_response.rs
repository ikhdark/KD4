//! Runtime observation, packet assembly, and cell lifecycle history.

use codex_code_mode::CellId;
use codex_code_mode::RuntimeResponse;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_tools::can_request_original_image_detail;
use serde_json::Value as JsonValue;

use crate::tools::context::FunctionToolOutput;
use crate::tools::context::HandlerDisposition;

use super::ExecContext;
use super::MAX_LISTED_UNSETTLED_NESTED_CALLS;
use super::VISIBLE_OUTPUT_TRUNCATED_KEY;
use codex_code_mode::command_outcome::{CommandOutcome, ExecutionState};
use super::command_control::refresh_ready_command_states;
use super::delivery::ValidatedDelivery;
use super::nested_results::bounded_serialized_json;
use super::nested_results::compact_emitted_native_read;
use super::nested_results::compact_emitted_packet_recovery;
use super::nested_results::compact_escaped_command_display;
use super::nested_results::compact_exact_failed_command_streams;
use super::nested_results::is_complete_structured_read;
use super::nested_results::is_complete_text_read;
use super::nested_results::retain_bulk_settled_result;
use super::response_projection::format_runtime_response;
use super::response_projection::merge_code_mode_signal;

mod lifecycle;
mod recovery_index;

pub(super) use lifecycle::bounded_failed_cell_error;
pub(super) use lifecycle::emit_failed_code_mode_cell_item;
pub(super) use lifecycle::failed_code_mode_cell_item;
pub(super) use lifecycle::observation_error_response;
pub(super) use lifecycle::publish_code_mode_cell_item;

/// Packaged exec output, the nested call ids it delivered, and the delivery
/// decision consumed by `attach_delivery`.
pub(super) type RuntimeResponseOutput = (
    FunctionToolOutput,
    Vec<String>,
    Result<Option<ValidatedDelivery>, JsonValue>,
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
            "notice": "Historical cell input only; no nested mutation observed. Recover draft text with tools.read_tool_output({artifact_id,selectors}). Do not execute the source or replay the cell. Recheck anchors and hashes before applying."
        }}).to_string(),
    })
}

// A packet drains on yield, but the admitted count spans the entire cell.
// A missing sibling (or just its bounded excerpt) cannot prove uniqueness.
fn reported_failure_ordinal(packet: &mut super::CodeModePacketReceipt, error: &str) -> Option<usize> {
    if !packet.owner_observed
        || packet.omitted_nested_result_count != 0
        || !packet.unsettled_nested_calls.is_empty()
        || packet.nested_results.len() != packet.nested_calls_admitted
    {
        return None;
    }
    for result in &mut packet.nested_results {
        if !result.failed || result.failure_identity.is_some() {
            continue;
        }
        if result.output_truncated {
            return None;
        }
        // Small failures carry the whole envelope instead of a sidecar.
        // Compare both sizes under the same bridge projection, not substring
        // matches against the script error or a stack frame.
        let Ok(JsonValue::Object(mut envelope)) = serde_json::from_str(&result.output) else {
            return None;
        };
        if envelope.len() != 1 || !envelope.get("tool_failure").is_some_and(JsonValue::is_object) {
            return None;
        }
        codex_code_mode::omit_first_failure_history(&mut envelope);
        result.failure_identity = Some(JsonValue::Object(envelope));
    }
    super::nested_results::unique_reported_native_failure(&packet.nested_results, error)
}

pub(super) async fn handle_runtime_response(
    exec: &ExecContext,
    response: RuntimeResponse,
    observation_failed: bool,
    max_output_tokens: Option<usize>,
    context_token_limit: usize,
    started_at: std::time::Instant,
    (boundary, explicit_limit): (&'static str, Option<usize>),
) -> Result<RuntimeResponseOutput, String> {
    // Nested tool results have already crossed their owning tool boundary. Keep
    // one coherent, model-safe exec packet here instead of applying the much
    // smaller generic per-tool diagnostic budget a second time.
    let hard_limit = exec.packet_output_limit().min(context_token_limit);
    let original_image_detail_supported = can_request_original_image_detail(&exec.turn.model_info);

    let cell_id = response.cell_id().as_str();
    let terminal = response.is_terminal();
    let mut packet = exec.session.services.code_mode_service.finish_packet(
        cell_id,
        observation_failed || !terminal,
    );
    // Retention can replace the inline result with an artifact descriptor.
    // Dispatch still owns the terminal outcome for both representations.
    let aborted_call_ids = packet.nested_call_transitions.iter()
        .filter(|entry| crate::tools::context::ToolDispatchState::observation_is_aborted(&entry["execution"]))
        .filter_map(|entry| entry["call_id"].as_str().map(str::to_owned))
        .collect::<std::collections::HashSet<_>>();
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
            .map(str::to_owned)
            .chain(aborted_call_ids.iter().cloned())
            .collect()
    };
    // Ready-only settlement acknowledges output and retires the handle. A
    // yielded or unobserved script may still collect those bytes itself.
    if !observation_failed && terminal {
        refresh_ready_command_states(exec, &mut packet);
    }
    // Ready-only settlement stays outside the packet-admission lock. Eligibility
    // consumes the owner's refreshed proof, never a guessed process-exit flag.
    let service = &exec.session.services.code_mode_service;
    let review = if terminal {
        service.delivery_review(cell_id, exec).await
    } else {
        None
    };
    let delivery = service.delivery_for_response(
        &CellId::new(cell_id.to_string()),
        &exec.turn,
        &response,
        &packet.command_states,
        review,
    );
    tracing::info!(
        target: "codex.code_mode.packet",
        cell_id,
        post_tool_use_feedback_count = packet.post_tool_use_feedback.len(),
        retained_nested_result_count = packet.nested_results.len(),
        omitted_nested_result_count = packet.omitted_nested_result_count,
        "code-mode packet admission receipt"
    );
    let completed_cleanly = matches!(&response, RuntimeResponse::Result {
        error_text: None, output_loss: None, ..
    });
    let packet_kind = codex_verification::intervention::PacketKind::classify(
        packet.tool_output_recovery_count > 0,
        !packet.command_states.is_empty(),
        packet.nested_recovery.values().any(|entry|
            entry["tool_name"].as_str().is_some_and(codex_code_mode::is_read_name)),
    );
    let quiet_code_mode_result = completed_cleanly && response.content_items().is_empty()
        && packet.post_tool_use_feedback.is_empty()
        && packet.unsettled_nested_calls.is_empty()
        && packet.command_states.is_empty();
    let reported_failure = match &response {
        RuntimeResponse::Result { error_text: Some(error), .. } if !observation_failed => {
            reported_failure_ordinal(&mut packet, error)
        }
        _ => None,
    };
    let mut post_tool_use_feedback = packet.post_tool_use_feedback;
    if !packet.nested_call_transitions.is_empty() {
        let notice = if observation_failed {
            "Cell state is unknown. Inspect the existing cell and operation handles; do not replay the cell."
        } else if terminal
            && packet.nested_call_transitions.iter().all(super::no_effects)
        {
            "These invocations had no external effects. Reuse retained results and address only work still needed."
        } else {
            macro_rules! dispatch_notice {
                ($action:literal) => {
                    concat!("Invocation state from the dispatch owner; terminal does not prove child-process exit or rollback. ", $action)
                };
            }
            if terminal {
                dispatch_notice!("The cell has ended. Inspect retained results and independently issued live handles; do not resume or replay the cell.")
            } else {
                dispatch_notice!("Resume this cell through its existing handle; do not relaunch its work.")
            }
        };
        post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({"nested_call_transitions": packet.nested_call_transitions,
                "notice": notice}).to_string(),
        });
    }
    let pending_effects_possible = !packet.unsettled_nested_calls.iter().all(super::no_effects);
    let cancelled_nested_calls = matches!(&response, RuntimeResponse::Terminated { .. }).then(|| {
        let mut pending = packet.unsettled_nested_calls.iter()
            .filter_map(|call| Some((call["call_id"].as_str()?, call)))
            .collect::<std::collections::BTreeMap<_, _>>();
        let mut calls = packet.nested_recovery.values().map(|entry| {
            // Reuse the existing exact-artifact index instead of placing a
            // second full successful read into non-spillable native metadata.
            let mut entry = entry.clone();
            let _ = compact_emitted_packet_recovery(&mut entry, "");
            // Recovery can precede callback completion. Preserve the evidence
            // but do not report a second, settled disposition for a pending call.
            if let Some(call) = entry["call_id"].as_str().and_then(|id| pending.remove(id)) {
                if let (Some(row), Some(identity)) = (entry.as_object_mut(), call.as_object()) {
                    for (key, value) in identity {
                        row.entry(key.clone()).or_insert_with(|| value.clone());
                    }
                }
                entry["disposition"] = serde_json::json!(HandlerDisposition::Unresolved);
                return entry;
            }
            let failed = entry["failed"].as_bool().or_else(|| packet.nested_results.iter()
                .find(|result| Some(result.call_id.as_str()) == entry["call_id"].as_str())
                .map(|result| result.failed));
            let aborted = entry["dispatch_aborted"] == true
                || entry["call_id"].as_str().is_some_and(|id| aborted_call_ids.contains(id))
                || entry.pointer("/outcome/result/status").and_then(JsonValue::as_str)
                    == Some(crate::tools::context::AbortedToolOutput::STATUS);
            entry["disposition"] = serde_json::json!(match failed.filter(|_| !aborted) {
                Some(false) => HandlerDisposition::SettledSuccess,
                Some(true) => HandlerDisposition::SettledFailure,
                None => HandlerDisposition::Unresolved,
            });
            entry
        }).collect::<Vec<_>>();
        calls.extend(packet.unsettled_nested_calls.iter().filter(|entry| {
            entry["call_id"].as_str().is_none_or(|id| pending.contains_key(id))
        }).map(|entry| {
            let mut entry = entry.clone();
            entry["disposition"] = serde_json::json!(HandlerDisposition::Unresolved);
            entry
        }));
        serde_json::json!({"calls":calls,"retry_safe":false})
    });
    // Progress and synthetic activity are not acknowledgment of nested
    // effects. Hand their receipts to the model before draining the packet.
    let needs_retained_results = !completed_cleanly || response.content_items().is_empty();
    let mut nested_presentations = std::collections::BTreeMap::new();
    let mut nested_recovery_preview = None;
    let mut directory_identity = None;
    let mut covered_commands = Vec::new();
    let mut preserve_emitted_prefix_offsets = false;
    let nested_results = if needs_retained_results {
        let content_items = response.content_items();
        let script_error = match &response {
            RuntimeResponse::Result { error_text, .. } => error_text.as_deref(),
            _ => None,
        };
        let mut emitted_text = content_items
            .iter()
            .filter_map(|item| match item {
                codex_code_mode::FunctionCallOutputContentItem::InputText { text }
                | codex_code_mode::FunctionCallOutputContentItem::AttributedText { text, .. } => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        // The projection moves this attachment to the end of the canonical
        // artifact. It cannot back an earlier-cell-output byte reference.
        if let Some(error) = script_error
            && let Some(helper) = super::response_projection::helper_failure_receipt(error)
            && let Some(prefix) = helper["evidence_prefix"].as_str()
            && let Some(bytes) = helper["evidence_bytes"].as_u64()
            && let Some(index) = emitted_text.iter().rposition(|text| {
                text.starts_with(prefix) && text.len() as u64 == bytes
            })
        {
            emitted_text.remove(index);
        }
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
        if completed_cleanly && !observation_failed && packet.omitted_nested_result_count == 0 {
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
                for key in ["revision", "effect", "changed", "step_ids", "unresolved", "completion_authority", "candidate_review"] {
                    if let Some(value) = raw.get(key) {
                        summary[key] = value.clone();
                    }
                }
                if let Some(pending) = raw.get("pending").and_then(JsonValue::as_object) {
                    for (id, row) in pending {
                        // Never replace the exact dispatch binding or recovery
                        // guidance with a lossy summary marked as complete. If
                        // this does not fit, retain the normal directory below.
                        summary["pending"][id] = if row["kind"] == serde_json::json!(
                            codex_protocol::plan_tool::pending::Kind::Delegation
                        ) {
                            row.clone()
                        } else {
                            serde_json::json!({"kind":row["kind"], "next_operation":row["next_operation"]})
                        };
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
            let script_failed = script_error.is_some();
            // An intact, call-bound failure also identifies itself directly.
            let reported = script_error.and_then(super::nested_results::script_error_body)
                .and_then(|body| body.lines().next())
                .and_then(|line| serde_json::from_str::<JsonValue>(line).ok());
            let projected_call = reported_failure
                .and_then(|ordinal| packet.nested_results.iter().find(|r| r.ordinal == ordinal))
                .map(|result| result.call_id.as_str());
            let mut directory = Vec::with_capacity(packet.nested_recovery.len());
            for (ordinal, mut entry) in packet.nested_recovery {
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
                let original = compact_emitted_packet_recovery(&mut entry, &emitted);
                if let Some(result) = entry.pointer("/outcome/result") {
                    let has_emitted_prefix = ["stdout", "stderr", "output"]
                        .iter()
                        .any(|key| result[*key].get("emitted_prefix").is_some());
                    // A yield can interrupt a batch after large commands have
                    // settled. Keep their bounded previews and exact recovery
                    // instead of clipping a second copy of the command streams.
                    // Never spill a live handle or an unsettled transition.
                    let settled_command = entry["failed"] == false
                        && entry["tool_name"].as_str().is_some_and(codex_code_mode::is_command_name)
                        && entry["call_id"].as_str().is_some_and(|id| {
                            !packet.unsettled_nested_calls.iter().any(|call| call["call_id"] == id)
                        });
                    if (script_failed || settled_command) && (!has_emitted_prefix || original.is_some()) {
                        // Never persist a reference into a potentially clipped
                        // display as the standalone native result.
                        let projected = original.map(|raw| {
                            std::mem::replace(&mut entry["outcome"]["result"], raw)
                        });
                        retain_bulk_settled_result(exec, &mut entry).await;
                        if let Some(projected) = projected
                            && let Some(result) = entry.pointer_mut("/outcome/result")
                        {
                            *result = projected;
                        }
                    }
                    preserve_emitted_prefix_offsets |= has_emitted_prefix
                        && entry.pointer("/outcome/result").is_some();
                }
                if script_failed && !nested_presentations.contains_key(&ordinal)
                    && packet.nested_results.iter().any(|preview| preview.ordinal == ordinal
                        && super::nested_results::directory_covers_command(preview, &entry))
                {
                    covered_commands.push(ordinal);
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
                    && (!codex_code_mode::is_read_name(&preview.tool_name)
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
            directory_identity = Some(recovery_index::DirectoryIdentity::new(&canonical_text));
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
                    if entry["tool_name"].as_str().is_some_and(codex_code_mode::is_command_name)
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
                        && let Some(call_id) = entry["call_id"].as_str()
                        && let Some(failure) = entry.pointer("/outcome/result/tool_failure")
                        && failure.pointer("/details/operation_history/parameters_and_original_result/call_id")
                            .and_then(JsonValue::as_str) == Some(call_id)
                        && super::no_effects(failure)
                        && failure["live_operations"].as_array().is_some_and(Vec::is_empty)
                        && (reported.as_ref().and_then(|v| v.get("tool_failure")) == Some(failure)
                            || projected_call == Some(call_id))
                    {
                        entry["outcome"]["result"]["tool_failure"] =
                            serde_json::json!({"see":"Script error: tool_failure for this call_id"});
                        compacted = true;
                    }
                }
            }
            if script_failed {
                compacted |= recovery_index::compact(&mut directory);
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
    if terminal && !packet.unsettled_nested_calls.is_empty() {
        post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({"unsettled_nested_calls": {
                "count": packet.unsettled_nested_calls.len(),
                "calls": packet
                    .unsettled_nested_calls
                    .iter()
                    .take(MAX_LISTED_UNSETTLED_NESTED_CALLS)
                    .collect::<Vec<_>>(),
                "retry_safe": false,
                "notice": if observation_failed {
                    "These calls were unsettled at observation. The cell may still own them; inspect the existing handles before any further work. Do not replay the cell."
                } else if pending_effects_possible {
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
    let mut canonical_states = packet.command_states;
    let mut observations = Vec::new();
    for state in &mut canonical_states {
        if let Some(JsonValue::Array(prior)) = state.as_object_mut()
            .and_then(|fields| fields.remove("prior_command_observations"))
        {
            observations.extend(prior);
        }
    }
    // A failed helper can return plain text or an envelope, and the local
    // store can decline a draft. Neither error shape proves draft custody.
    // Retain only the bounded historical input, never executable retry state.
    let settled_without_effects = !observation_failed
        && packet.owner_observed
        && canonical_states.is_empty()
        && packet.unsettled_nested_calls.is_empty()
        && packet.settled_no_effect_calls == packet.nested_calls_admitted;
    let mut draft_available = false;
    if settled_without_effects
        && let Some(source) = packet.edit_draft
        && matches!(&response, RuntimeResponse::Result { output_loss: None, .. })
        && let Some(notice) = retain_edit_draft(exec, cell_id, source).await
    {
        post_tool_use_feedback.push(notice);
        draft_available = true;
    }
    for state in observations.iter().chain(&canonical_states) {
        // A script printing only result.output must not hide a crashed or
        // unstarted command behind later successful output.
        let facts = CommandOutcome::from_receipt(state);
        if facts.closed() && !facts.failure
            && (facts.drained == Some(false) || facts.shutdown_pending()
                || (!facts.cancelled() && state["completion_recovered"] == true && state["success"].is_null()))
        {
            post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
                text: serde_json::json!({"nested_command_unverified": {
                    "call_id": state["call_id"], "exit_code": state["exit_code"],
                    "completion_recovered": state["completion_recovered"],
                    "success": state["success"], "shutdown": facts.shutdown,
                    "output_drained": facts.drained,
                }}).to_string(),
            });
        } else if facts.failure
            || (facts.closed() && !facts.control_succeeded())
            || matches!(state["execution_state"].as_str().and_then(ExecutionState::from_wire),
                Some(ExecutionState::Unknown | ExecutionState::NotStarted))
        {
            let mut failure = serde_json::json!({
                "call_id": state["call_id"],
                "exit_code": state["exit_code"],
                "execution_state": state["execution_state"],
            });
            super::command_state::copy_workspace_timeout(state, &mut failure);
            if let Some(outcome) = facts.result {
                failure["outcome"] = outcome.as_str().into();
            }
            // The owner can reject a command independently of its exit status.
            if state["success"] == false && state["exit_code"] == 0 {
                failure["success"] = false.into();
            }
            // Never abbreviate an unknown or contradictory lifecycle fact.
            if !facts.exited {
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
    // This changes only the soft display target. The canonical body, explicit
    // budgets and exact recovery paths keep the original limits.
    let requested = if completed_cleanly && explicit_limit.is_none()
        && !packet.output_budget_explicit && packet.tool_output_recovery_count == 0
        && packet.process_handles.is_empty() && !pending_effects_possible
        && canonical_states.iter().all(|s| !super::command_owns_work(s))
    {
        exec.turn.interventions.projection_limit(packet_kind, requested)
    } else { requested };
    // Keep earlier call-specific evidence in the canonical record as well
    // as the visible controls, without restoring superseded live handles.
    if !observations.is_empty() {
        observations.append(&mut canonical_states);
        canonical_states = observations;
    }
    let completed_cell_id = cell_id.to_string();
    let (mut output, mut budget) = format_runtime_response(
        response,
        observation_failed,
        requested,
        hard_limit,
        original_image_detail_supported,
        started_at,
        post_tool_use_feedback,
        nested_results,
        reported_failure,
        nested_presentations,
        nested_recovery_preview,
        &covered_commands,
        preserve_emitted_prefix_offsets,
        packet.first_required_terminal,
        (packet.tool_output_recovery_count > 0 && !packet.output_budget_explicit)
            .then_some(hard_limit),
        &canonical_states,
        &packet.process_handles,
        completed_cleanly,
        // A repeated or restored terminal observation can lack the original
        // dispatch packet. Missing counters are not proof of zero effects.
        packet.owner_observed && packet.nested_calls_admitted == 0,
        packet.owner_observed && !pending_effects_possible && canonical_states.is_empty()
            && packet.settled_no_effect_calls + packet.unsettled_nested_calls.len() == packet.nested_calls_admitted,
    );
    if output.essential_inline.get(VISIBLE_OUTPUT_TRUNCATED_KEY) == Some(&JsonValue::Bool(true))
        && let Some(identity) = directory_identity
        && let Some(items) = &output.canonical_body
        && let Some(locator) = identity.locator(items)
    {
        output.essential_inline.insert("nested_result_directory".into(), locator);
    }
    if let Some(bytes) = budget.consumed_bytes {
        exec.turn.interventions.projected(packet_kind, bytes);
    }
    budget.boundary = boundary;
    budget.requested = explicit_limit;
    budget.configured = exec.turn.config.tool_output_token_limit.and_then(|n| i64::try_from(n).ok());
    exec.turn.turn_timing_state.record_budget_decisions(
        &exec.turn.model_info.slug,
        exec.turn.model_context_window(),
        Some(&completed_cell_id),
        &[budget],
    );
    // A terminal cell is not proof that nested callbacks or processes settled.
    // The existing cumulative owner accounting can prove the no-effects case.
    if completed_cleanly && settled_without_effects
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
    // Cancellation can win even after the host has returned an ordinary
    // response. Keep identities in native metadata, never infer them from text.
    if !packet.process_handles.is_empty() {
        output.essential_inline.insert(
            super::CodeModeService::NESTED_PROCESS_IDENTITIES.into(),
            serde_json::json!(packet.process_handles),
        );
    }
    if let Some(calls) = cancelled_nested_calls {
        output.essential_inline.insert("cancelled_nested_calls".into(), calls);
    }
    Ok((output, delivered_call_ids, delivery))
}

pub(super) fn attach_pending_retention(output: &mut FunctionToolOutput, cell_id: &CellId, call_id: &str) {
    if let Some(signal) = output.sampling_request_signal.as_mut().and_then(JsonValue::as_object_mut) {
        signal.remove(super::INTERRUPTION_CHECKPOINT_SIGNAL);
    }
    let receipt = serde_json::json!({"canonical_retention": {
        "status": super::nested_results::CanonicalRetention::Pending,
        "cell_id": cell_id.as_str(), "observation_call_id": call_id,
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
