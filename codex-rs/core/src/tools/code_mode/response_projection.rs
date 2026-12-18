//! Budgeted model-facing rendering of runtime packets and their controls.

use std::time::Duration;

use codex_code_mode::RuntimeResponse;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputSkipDisposition;
use codex_tools::sanitize_original_image_detail as sanitize_image_detail_items;
use codex_utils_output_truncation::OutputOutcome;
use serde_json::Value as JsonValue;

use crate::tools::context::FunctionToolOutput;
use crate::tools::context::RequiredToolTerminalCause;

use super::CodeModeNestedResultEvidence;
use super::CodeModeNestedTerminal;
use super::VISIBLE_OUTPUT_TRUNCATED_KEY;
use super::command_control::command_control_receipts;
use super::nested_results::nested_result_already_emitted;
use super::nested_results::nested_result_content_items;
use super::nested_results::unique_reported_native_failure;
use super::response_adapter::into_function_call_output_content_items;
use super::response_adapter::runtime_response_cell_id;

mod budget;

use budget::fit_code_mode_controls;
use budget::omitted_line_selector;
use budget::truncate_code_mode_result_at_lines;

pub(super) fn merge_code_mode_signal(mut output: FunctionToolOutput, signal: JsonValue) -> FunctionToolOutput {
    if let (Some(existing), Some(additional)) = (
        output
            .sampling_request_signal
            .as_mut()
            .and_then(JsonValue::as_object_mut),
        signal.as_object(),
    ) {
        existing.extend(additional.clone());
    } else {
        output.sampling_request_signal = Some(signal);
    }
    output
}

fn fold_nested_required_terminal(
    output: FunctionToolOutput,
    terminal: CodeModeNestedTerminal,
) -> FunctionToolOutput {
    let (output, outcome) = match terminal.cause {
        RequiredToolTerminalCause::Blocked => (
            output.with_skip_disposition(ToolOutputSkipDisposition::BlockingRequiredOperation),
            "blocked",
        ),
        RequiredToolTerminalCause::Failure => {
            (output.with_outcome(ToolOutputOutcome::Failure), "failure")
        }
    };
    // Failed dispatches carry the whole structured failure as their message;
    // the turn's final answer needs only its reason.
    let reason = serde_json::from_str::<JsonValue>(&terminal.message)
        .ok()
        .and_then(|failure| {
            failure
                .pointer("/tool_failure/message")
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        })
        .unwrap_or(terminal.message);
    merge_code_mode_signal(
        output,
        serde_json::json!({
            "outcome": outcome,
            "nested_ordinal": terminal.ordinal,
            "nested_terminal_reason": reason,
        }),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Rendering consumes output budgets, timing, feedback, and terminal evidence together"
)]
pub(super) fn format_runtime_response(
    response: RuntimeResponse,
    execution_unknown: bool,
    requested_tokens: usize,
    hard_limit: usize,
    original_image_detail_supported: bool,
    started_at: std::time::Instant,
    post_tool_use_feedback: Vec<FunctionCallOutputContentItem>,
    nested_results: Vec<CodeModeNestedResultEvidence>,
    nested_presentations: std::collections::BTreeMap<usize, (String, bool)>,
    nested_recovery_preview: Option<(usize, String)>,
    preserve_emitted_prefix_offsets: bool,
    required_terminal: Option<CodeModeNestedTerminal>,
    recovery_whole_limit: Option<usize>,
    command_states: &[JsonValue],
    completed_cleanly: bool,
    no_nested_calls: bool,
    all_nested_calls_without_effects: bool,
) -> FunctionToolOutput {
    let continuation_owner_key = runtime_response_cell_id(&response).to_string();
    let observed_terminal_result = !execution_unknown && matches!(&response, RuntimeResponse::Result { .. });
    let script_status = format_script_status(&response, execution_unknown);
    let output_loss = match &response {
        RuntimeResponse::Result { output_loss, .. } => output_loss.clone(),
        _ => None,
    };
    let yielded = matches!(
        &response,
        RuntimeResponse::Yielded { .. } | RuntimeResponse::ExplicitYield { .. }
    );
    // A yielded cell still owns its work. Publish required failures with its
    // terminal response, even if a nested call finishes just after yielding.
    let required_terminal = if yielded { None } else { required_terminal };
    let (mut content_items, mut attribution, mut outcome, mut success, mut script_error) = match response {
        RuntimeResponse::Yielded { content_items, .. }
        | RuntimeResponse::ExplicitYield { content_items, .. } => {
            let (content_items, attribution) = into_function_call_output_content_items(content_items);
            (content_items, attribution, OutputOutcome::Success, true, None)
        }
        RuntimeResponse::Terminated { content_items, .. } => {
            let (content_items, attribution) = into_function_call_output_content_items(content_items);
            (content_items, attribution, OutputOutcome::Failure, false, None)
        }
        RuntimeResponse::Result {
            content_items,
            error_text,
            ..
        } => {
            let (content_items, attribution) = into_function_call_output_content_items(content_items);
            let success = error_text.is_none();
            let outcome = if success {
                OutputOutcome::Success
            } else {
                OutputOutcome::Failure
            };
            (content_items, attribution, outcome, success, error_text)
        }
    };
    // Only output the script itself produced, before host-generated nested
    // results, settlements, feedback or truncation notices are merged in.
    let script_output_delivered = content_items.iter().any(|item| {
        !matches!(item, FunctionCallOutputContentItem::InputText { text } if text.trim().is_empty())
    });

    // Host-generated helper envelopes identify the exact automatically emitted
    // item. Keep its full evidence under the existing canonical artifact owner,
    // independently of the bounded model diagnostic. Never infer this custody
    // from script-printed marker text or from a partial/admission-lost item.
    let mut helper_failure = script_error.as_deref()
        .and_then(|error| serde_json::from_str::<JsonValue>(error).ok())
        .filter(|receipt| receipt["kind"] == "code_mode_helper_failure" && receipt["version"] == 1);
    let helper_evidence = helper_failure.as_mut().and_then(|receipt| {
        let prefix = receipt["evidence_prefix"].as_str()?;
        let bytes = receipt["evidence_bytes"].as_u64()?;
        let index = content_items.iter().rposition(|item| matches!(item,
            FunctionCallOutputContentItem::InputText { text }
                if text.starts_with(prefix) && text.len() as u64 == bytes))?;
        receipt.as_object_mut()?.remove("evidence_prefix");
        if index < attribution.len() {
            attribution.remove(index);
        }
        Some(content_items.remove(index))
    });
    if let Some(receipt) = &mut helper_failure {
        script_error = Some(receipt["diagnostic"].as_str().unwrap_or("dependency graph failed").to_owned());
        receipt["evidence_output_available"] = JsonValue::Bool(helper_evidence.is_some());
        receipt["notice"] = if receipt["attachment"] == "evidence" {
            "Recover the helper attachment from the canonical cell-output artifact. Verify committed endpoints; do not replay writes.".into()
        } else {
            "All started nodes settled; do not replay completed work. Recover only needed node selectors from the canonical cell-output artifact; unavailable evidence is not permission to rerun effects.".into()
        };
    }

    // Read only the runtime's error envelope, never script-printed output.
    // Reuse the existing nested-result ledger rather than maintaining another
    // effect journal. A returned result proves observation, not rollback.
    let store_commit_failure = script_error
        .as_deref()
        .and_then(|error| serde_json::from_str::<JsonValue>(error).ok())
        .filter(|receipt| {
            receipt.get("kind").and_then(JsonValue::as_str)
                == Some("code_mode_store_commit_failure")
                && receipt.get("version").and_then(JsonValue::as_u64) == Some(1)
        })
        .map(|mut receipt| {
            receipt["automatic_replay_allowed"] = JsonValue::Bool(false);
            receipt["observed_nested_call_ids"] = serde_json::json!(
                nested_results
                    .iter()
                    .map(|result| &result.call_id)
                    .collect::<Vec<_>>()
            );
            // Retention is bounded: absent IDs are unknown, not unexecuted.
            receipt["nested_effect_inventory_complete"] = JsonValue::Bool(false);
            receipt
        });
    let canonical_nested = nested_results
        .iter()
        .map(|result| FunctionCallOutputContentItem::InputText {
            text: serde_json::to_string(result).unwrap_or_default(),
        })
        .collect::<Vec<_>>();
    // An uncaught nested rejection is rethrown as the script error, which
    // already carries its complete message; the retained copy only repeats it.
    // So does a copy of a result the script printed before it failed.
    let emitted = if nested_results.is_empty() {
        String::new()
    } else {
        code_mode_text_content(&content_items)
    };
    let reported_failure_ordinal = script_error.as_deref()
        .and_then(|error| unique_reported_native_failure(&nested_results, error));
    let nested_results = nested_results
        .into_iter()
        .filter(|result| {
            !(result.failed
                && script_error
                    .as_deref()
                    .is_some_and(|error| error.contains(result.output.as_str())
                        || reported_failure_ordinal == Some(result.ordinal)))
        })
        // Structured outlines require the complete delivered projection below;
        // their bounded diagnostic prefix cannot establish result identity.
        .filter(|result| result.printed_read_projection.is_some()
            || !nested_result_already_emitted(result, &emitted))
        .collect::<Vec<_>>();
    // Keep the complete print projection and the exact inline item together.
    // The diagnostic may already be bounded; it cannot establish identity.
    let printed_read_duplicates = nested_results.iter().filter_map(|result| {
        let projection = result.printed_read_projection.as_ref()?;
        let item = nested_result_content_items(vec![result.clone()], &nested_presentations)
            .into_iter().next()?;
        match item {
            FunctionCallOutputContentItem::InputText { text } => Some((projection.clone(), text)),
            _ => None,
        }
    }).collect::<Vec<_>>();
    content_items.extend(nested_result_content_items(nested_results, &nested_presentations));
    let feedback_start = content_items.len();
    content_items.extend(post_tool_use_feedback);
    let mut diagnostic = required_terminal.as_ref().map(|terminal| {
        success = false;
        outcome = match terminal.cause {
            RequiredToolTerminalCause::Blocked => OutputOutcome::Skipped,
            RequiredToolTerminalCause::Failure => OutputOutcome::Failure,
        };
        format!("Required nested tool outcome: {}", terminal.message)
    });
    // A failed host observation cannot prove the absence of nested effects.
    // Store-commit failures keep their own, more restrictive recovery receipt.
    let failed_before_any_call = !execution_unknown
        && no_nested_calls
        && script_error.is_some()
        && store_commit_failure.is_none();
    let without_nested_effects = observed_terminal_result
        && !execution_unknown
        && !no_nested_calls
        && all_nested_calls_without_effects
        && store_commit_failure.is_none();
    let cell_failure_recovery = (!success).then(|| {
        if failed_before_any_call {
            serde_json::json!({
                "nested_effects": "none",
                "next_action": "correct_script_then_resubmit_only_intended_work",
            })
        } else if without_nested_effects {
            serde_json::json!({
                "nested_effects": "none",
                "next_action": "address_failure_and_continue_only_needed_work",
            })
        } else {
            serde_json::json!({
                "nested_effects": "possible",
                "retry_safe": false,
                "next_action": "inspect_retained_results_and_resume_only_unresolved_work",
                "inspect": {
                    "tool": "read_file",
                    "arguments": {
                        "path": "context:resume-state",
                        "resume_filter": {"parent_cell_id": continuation_owner_key},
                    },
                },
            })
        }
    });
    if let Some(error_text) = script_error {
        let script_error = format!("Script error:\n{error_text}");
        match &mut diagnostic {
            Some(diagnostic) => {
                diagnostic.push('\n');
                diagnostic.push_str(&script_error);
            }
            None => diagnostic = Some(script_error),
        }
    }
    if let Some(recovery) = &cell_failure_recovery {
        let guidance = if failed_before_any_call {
            "No nested calls started. Correct the script and resubmit only the intended work."
        } else if without_nested_effects {
            "Nested calls had no external effects. Address the reported failure only if needed; reuse successful results."
        } else {
            "Inspect retained results and live command handles before resuming only failed or unresolved work. Preserve successful siblings; do not replay the cell."
        };
        let diagnostic = diagnostic.get_or_insert_with(String::new);
        if !diagnostic.is_empty() {
            diagnostic.push_str("\n\n");
        }
        diagnostic.push_str(guidance);
        diagnostic.push_str(" Failure does not authorize rerunning benchmarks or expanding scope. Respect the latest user pause or stop.");
        // Keep the same actionable control in the canonical cell output.
        diagnostic.push_str(&format!("\n{{\"cell_failure_recovery\":{recovery}}}"));
    }
    let diagnostic_index = diagnostic.map(|text| {
        // A projected command prefix addresses bytes from the start of
        // emitted cell text. Keep that layout when a receipt uses it; in
        // other failures show the diagnostic before the retained results.
        let index = if preserve_emitted_prefix_offsets { content_items.len() } else { 0 };
        content_items.insert(index, FunctionCallOutputContentItem::InputText { text });
        if index < attribution.len() {
            attribution.insert(index, None);
        }
        index
    });
    sanitize_image_detail_items(original_image_detail_supported, &mut content_items);
    let mut canonical_content_items = content_items.clone();
    canonical_content_items.extend(canonical_nested);
    if let Some((index, text)) = nested_recovery_preview {
        let index = feedback_start + index;
        let index =
            index + usize::from(diagnostic_index.is_some_and(|diagnostic| diagnostic <= index));
        // One serialized JSON line replaces one line. Omission selectors still
        // address the exact canonical directory, not this display projection.
        content_items[index] = FunctionCallOutputContentItem::InputText { text };
    }
    // The saved artifact includes a four-line status prefix (three header lines
    // plus the item separator), and optionally one output-loss metadata line.
    let line_offset = script_status.lines().count() + 3 + usize::from(output_loss.is_some());
    let mut helper_recovery_selector = None;
    if let Some(receipt) = &mut helper_failure {
        if let Some(FunctionCallOutputContentItem::InputText { text }) = &helper_evidence {
            let text_only = canonical_content_items.iter().all(|item|
                matches!(item, FunctionCallOutputContentItem::InputText { .. }));
            let start = text_only.then(|| {
                let prefix = code_mode_text_content(&canonical_content_items);
                // The two summary newlines below precede this canonical-only item.
                line_offset + prefix.bytes().filter(|byte| *byte == b'\n').count()
                    + usize::from(!prefix.is_empty()) + 3
            });
            if let Some(nodes) = receipt["nodes"].as_array_mut() {
                for node in nodes {
                    if let (Some(start), Some(relative)) = (start, node["evidence_line"].as_u64()) {
                        let line = start + relative.saturating_sub(1) as usize;
                        node["selector"] = serde_json::json!({"kind":"lines", "start":line, "end":line});
                    }
                    if let Some(node) = node.as_object_mut() { node.remove("evidence_line"); }
                }
            }
            let selector = match start {
                Some(start) => serde_json::json!({"kind":"lines", "start":start,
                    "end":start + text.lines().count().saturating_sub(1)}),
                None => {
                    // Mixed-modality canonical output is a JSON item array,
                    // not line-oriented text. Address the exact helper item.
                    let index = canonical_content_items.len() + 1 + usize::from(output_loss.is_some());
                    serde_json::json!({"kind":"json_pointer", "pointer":format!("/{index}/text")})
                }
            };
            receipt["evidence_selector"] = selector.clone();
            helper_recovery_selector = Some(selector);
        }
        if let Some(index) = diagnostic_index {
            let summary = format!("\nHelper summary:\n{receipt}");
            if let FunctionCallOutputContentItem::InputText { text } = &mut content_items[index] {
                text.push_str(&summary);
            }
            if let FunctionCallOutputContentItem::InputText { text } = &mut canonical_content_items[index] {
                text.push_str(&summary);
            }
        }
    }
    canonical_content_items.extend(helper_evidence);
    let canonical_text_only = canonical_content_items.iter().all(|item|
        matches!(item, FunctionCallOutputContentItem::InputText { .. }));
    let total_lines = line_offset
        + code_mode_text_content(&canonical_content_items)
            .lines()
            .count();
    let output_loss_item = output_loss.as_ref().map(|loss| {
        FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({
                "output_complete": false,
                "output_loss": loss,
                "discarded_output_recoverable": false,
            }).to_string(),
        }
    });
    let status_item = (yielded || !success).then(|| FunctionCallOutputContentItem::InputText {
        text: script_status.clone(),
    });
    let whole_limit = recovery_whole_limit.filter(|_| success && !yielded);
    let truncate = |items, budget, hard, whole| truncate_code_mode_result_at_lines(
        items, Some(budget), outcome, hard,
        (diagnostic_index, canonical_text_only.then_some((line_offset, total_lines))), whole, &attribution,
    );
    let missing_controls = |items: &[FunctionCallOutputContentItem]| {
        if command_states.is_empty() {
            return Vec::new();
        }
        command_control_receipts(command_states, &code_mode_text_content(items), completed_cleanly)
    };
    let packet_token_limit = requested_tokens.min(hard_limit);
    let fit = |items: Vec<FunctionCallOutputContentItem>, limit: usize, hard: usize, whole: Option<usize>, has_recovery: bool| {
        let initial_controls = missing_controls(&items);
        if has_recovery || status_item.is_some() || output_loss_item.is_some() {
            // The final admission notice is attached after rendering. Charge
            // status, loss and command controls before fitting discretionary
            // text into the remaining space; never cut an owned handle.
            fit_code_mode_controls(items, status_item.as_ref(), output_loss_item.as_ref(),
                limit.min(hard), initial_controls, truncate, missing_controls)
        } else if command_states.is_empty() {
            (truncate(items, limit, hard, whole), Vec::new())
        } else if initial_controls.is_empty() {
            let candidate = truncate(items.clone(), limit, hard, whole);
            let missing = missing_controls(&candidate.0);
            if missing.is_empty() {
                (candidate, missing)
            } else {
                fit_code_mode_controls(items, status_item.as_ref(), output_loss_item.as_ref(),
                    limit, missing, truncate, missing_controls)
            }
        } else {
            fit_code_mode_controls(items, status_item.as_ref(), output_loss_item.as_ref(),
                limit, initial_controls, truncate, missing_controls)
        }
    };
    let fit_with_recovery = |items| {
        const CELL_RECOVERY_NOTICE_RESERVE_TOKENS: usize = 192;
        let limit = packet_token_limit.saturating_sub(CELL_RECOVERY_NOTICE_RESERVE_TOKENS);
        fit(items, limit, limit, Some(limit), true)
    };
    let fits_by_bytes = command_states.is_empty()
        && status_item.is_none() && output_loss_item.is_none()
        && packet_token_limit > 0
        && content_items.iter().try_fold(0usize, |size, item| {
            let bytes = match item {
                FunctionCallOutputContentItem::InputText { text } => text.len().saturating_add(1),
                _ => 0,
            };
            let size = size.saturating_add(bytes);
            (size <= packet_token_limit).then_some(size)
        }).is_some();
    let ((mut content_items, visible_output_truncated, omitted_lines), command_controls) =
        if helper_recovery_selector.is_some() {
            fit_with_recovery(content_items)
        } else if fits_by_bytes {
            ((content_items, false, Vec::new()), Vec::new())
        } else {
            // Preserve the existing whole-fit allowance before reserving
            // space for a notice that is needed only on the clipped path.
            let candidate = fit(content_items.clone(), requested_tokens, hard_limit, whole_limit, false);
            if (candidate.0).1 { fit_with_recovery(content_items) } else { candidate }
        };
    // Check the final delivered items, not the pre-truncation script output.
    // A cut or modified print cannot prove that the entire projection arrived.
    for (projection, diagnostic) in printed_read_duplicates {
        if content_items.iter().any(|item| matches!(item,
            FunctionCallOutputContentItem::InputText { text } if text.as_str() == projection.as_str()))
            && let Some(index) = content_items.iter().position(|item| matches!(item,
                FunctionCallOutputContentItem::InputText { text } if text.as_str() == diagnostic.as_str()))
        {
            content_items.remove(index);
        }
    }
    let semantic_evidence = serde_json::json!({
        "status": &script_status,
        "content_items": &content_items,
        "output_loss": &output_loss,
    });
    if let Some(metadata) = output_loss_item {
        content_items.insert(0, metadata.clone());
        canonical_content_items.insert(0, metadata);
    }
    let elapsed = started_at.elapsed();
    if let Some(status) = status_item {
        content_items.insert(0, status);
    }
    content_items.extend(command_controls);
    prepend_script_status(&mut canonical_content_items, &script_status, elapsed);
    let typed_outcome = match (yielded, outcome) {
        (true, _) => codex_tools::ToolOutputOutcome::Yielded,
        (false, OutputOutcome::Success) => codex_tools::ToolOutputOutcome::Success,
        (false, OutputOutcome::Failure) => codex_tools::ToolOutputOutcome::Failure,
        (false, OutputOutcome::TimedOut) => codex_tools::ToolOutputOutcome::TimedOut,
        (false, OutputOutcome::Skipped) => codex_tools::ToolOutputOutcome::Skipped,
    };
    let mut sampling_request_signal = if success {
        crate::tools::context::semantic_evidence_sampling_signal(semantic_evidence)
    } else {
        crate::tools::context::semantic_failure_sampling_signal(semantic_evidence)
    };
    if yielded {
        // As for a polled process: output delivered by a still-running cell
        // is a new observation, not an unproductive poll.
        sampling_request_signal["process_observation_progress"] =
            JsonValue::Bool(script_output_delivered);
    }
    let mut output = FunctionToolOutput::from_content(content_items, Some(success))
        .with_canonical_body(canonical_content_items)
        .with_outcome(typed_outcome)
        .with_sampling_request_signal(sampling_request_signal)
        .with_deterministic_continuation_owner_key(continuation_owner_key);
    if let Some(recovery) = cell_failure_recovery {
        output.essential_inline.insert("cell_failure_recovery".into(), recovery);
    }
    if let Some(receipt) = store_commit_failure {
        output
            .essential_inline
            .insert("store_commit".to_string(), receipt);
    }
    if execution_unknown {
        output.essential_inline.insert("cell_execution_state".into(), "unknown".into());
        output.essential_inline.insert("retry_safe".into(), false.into());
    }
    if visible_output_truncated || helper_recovery_selector.is_some() {
        output.essential_inline.insert(
            "cell_output_packet_token_limit".into(),
            packet_token_limit.into(),
        );
        output.essential_inline.insert(
            VISIBLE_OUTPUT_TRUNCATED_KEY.to_string(),
            JsonValue::Bool(true),
        );
        let mut omitted_lines = omitted_lines;
        let recovery_selector = match (omitted_lines.is_empty(), helper_recovery_selector) {
            // Ordinary line coordinates address joined text only. The root
            // selector works for mixed output without treating byte ranges as
            // lines or retrieving the wrong text item.
            (_, _) if visible_output_truncated && !canonical_text_only =>
                Some(serde_json::json!({"kind":"json_pointer", "pointer":""})),
            (false, Some(helper)) if helper["kind"] == "lines" => {
                if let (Some(start), Some(end)) = (helper["start"].as_u64(), helper["end"].as_u64()) {
                    omitted_lines.push((start as usize, end as usize));
                }
                omitted_line_selector(omitted_lines)
            }
            (false, Some(_)) => Some(serde_json::json!({"kind":"json_pointer", "pointer":""})),
            (true, helper) => helper,
            (false, None) => omitted_line_selector(omitted_lines),
        };
        if let Some(selector) = recovery_selector {
            output.essential_inline.insert(
                "cell_output_recovery_selector".into(),
                selector,
            );
        }
    }
    match required_terminal {
        Some(terminal) => fold_nested_required_terminal(output, terminal),
        None => output,
    }
}

fn format_script_status(response: &RuntimeResponse, execution_unknown: bool) -> String {
    if execution_unknown {
        return format!("Cell execution state unknown after host observation failure (cell ID {})", runtime_response_cell_id(response));
    }
    match response {
        RuntimeResponse::Yielded { cell_id, .. } => {
            format!("Script running with cell ID {cell_id}")
        }
        RuntimeResponse::ExplicitYield { cell_id, .. } => {
            format!("Script running with cell ID {cell_id} after explicit yield")
        }
        RuntimeResponse::Terminated { cell_id, .. } => {
            format!("Script terminated with cell ID {cell_id}")
        }
        RuntimeResponse::Result {
            cell_id,
            error_text,
            ..
        } => {
            if error_text.is_none() {
                format!("Script completed with cell ID {cell_id}")
            } else {
                format!("Script failed with cell ID {cell_id}")
            }
        }
    }
}

fn prepend_script_status(
    content_items: &mut Vec<FunctionCallOutputContentItem>,
    status: &str,
    wall_time: Duration,
) {
    let wall_time_seconds = ((wall_time.as_secs_f32()) * 10.0).round() / 10.0;
    let header = format!("{status}\nWall time {wall_time_seconds:.1} seconds\nOutput:\n");
    content_items.insert(0, FunctionCallOutputContentItem::InputText { text: header });
}

pub(super) fn code_mode_text_content(items: &[FunctionCallOutputContentItem]) -> String {
    code_mode_text_content_iter(items.iter())
}

fn code_mode_text_content_iter<'a>(
    items: impl Iterator<Item = &'a FunctionCallOutputContentItem>,
) -> String {
    items
        .filter_map(|item| match item {
            FunctionCallOutputContentItem::InputText { text } => Some(text.as_str()),
            FunctionCallOutputContentItem::InputImage { .. }
            | FunctionCallOutputContentItem::EncryptedContent { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
