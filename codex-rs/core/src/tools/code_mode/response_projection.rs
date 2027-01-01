//! Budgeted model-facing rendering of runtime packets and their controls.

use std::time::Duration;

use codex_code_mode::RuntimeResponse;
use codex_code_mode::SCRIPT_RUNNING;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_tools::ToolOutputOutcome;
use codex_tools::sanitize_original_image_detail as sanitize_image_detail_items;
use codex_utils_output_truncation::OutputOutcome;
use serde_json::Value as JsonValue;

use crate::session::turn_execution::SamplingToolOutcomeKind;
use crate::tools::context::FunctionToolOutput;
use crate::tools::parallel::required_terminal::RequiredToolTerminalCause;

use super::CodeModeNestedTerminal;
use super::response_adapter::into_function_call_output_content_items;
use super::runtime_response::retained_results::RetainedResults;

use crate::turn_timing::BudgetDecision;

mod budget;
mod failure_guidance;
mod helper_failure;
mod repeated_results;
mod store_commit;
mod truncation_marker;

use budget::FittedPacket;
use budget::PacketFrame;
use budget::PacketLimits;
use budget::fit_packet;
pub(super) use helper_failure::helper_failure_receipt;
pub(super) use helper_failure::matches_helper_evidence;
pub(super) use store_commit::script_failure;
use failure_guidance::FailedCell;
use failure_guidance::append_failure_guidance;
use failure_guidance::next_step_after_failure;
use helper_failure::address_helper_evidence;
use helper_failure::extract_helper_evidence;
use repeated_results::append_nested_results;
use store_commit::store_commit_receipt;
use truncation_marker::mark_truncation;

/// Opens the status line of a finished cell. The model sees that line only when
/// a tool call the script required failed.
pub(crate) const SCRIPT_COMPLETED: &str = "Script completed with cell ID";
const SCRIPT_INTERRUPTED: &str = "Script interrupted by new input with cell ID";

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
            output.with_blocked_required_operation(),
            SamplingToolOutcomeKind::Blocked.as_str(),
        ),
        RequiredToolTerminalCause::Failure => {
            (output.with_outcome(ToolOutputOutcome::Failure), SamplingToolOutcomeKind::Failure.as_str())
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
    retained: RetainedResults,
    reported_failure: Option<usize>,
    required_terminal: Option<CodeModeNestedTerminal>,
    recovery_whole_limit: Option<usize>,
    command_states: &[JsonValue],
    process_handles: &std::collections::BTreeSet<(u32, uuid::Uuid)>,
    completed_cleanly: bool,
    no_nested_calls: bool,
    all_nested_calls_without_effects: bool,
) -> (FunctionToolOutput, BudgetDecision) {
    let RetainedResults {
        nested_results,
        nested_presentations,
        nested_recovery_preview,
        covered_commands,
        preserve_emitted_prefix_offsets,
        finished_before_check,
        operations,
        effects_found,
        ..
    } = retained;
    let continuation_owner_key = response.cell_id().to_string();
    let observed_terminal_result = !execution_unknown && matches!(&response, RuntimeResponse::Result { .. });
    let script_status = format_script_status(&response, execution_unknown);
    let output_loss = match &response {
        RuntimeResponse::Result { output_loss, .. } => output_loss.clone(),
        _ => None,
    };
    let yielded = !response.is_terminal();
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
    // A helper's diagnostic is script-controlled, not a store transaction.
    let store_commit_failure = store_commit_receipt(script_error.as_deref(), &nested_results);
    let (helper_failure, helper_evidence) =
        extract_helper_evidence(&mut content_items, &mut attribution, &mut script_error);
    if helper_failure.is_some() && let Some(store) = &store_commit_failure {
        // The attachment was addressed separately. Keep the actual storage
        // error and recovery instructions around the compact diagnostic.
        let mut display = store.clone();
        display["script_error"] = serde_json::json!(script_error);
        script_error = Some(display.to_string());
    }
    let (helper_failure, helper_evidence) = helper_failure::show_fitting_evidence(
        &mut content_items, &mut attribution, helper_failure, helper_evidence, script_error.as_deref(), requested_tokens.min(hard_limit),
    );
    let canonical_nested = nested_results
        .iter()
        .map(|result| FunctionCallOutputContentItem::InputText {
            text: serde_json::to_string(result).unwrap_or_default(),
        })
        .collect::<Vec<_>>();
    let repeated = append_nested_results(
        &mut content_items, nested_results, &nested_presentations, reported_failure,
        script_error.as_deref(), &covered_commands,
    );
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
    let cell_failure_recovery = (!success).then(|| next_step_after_failure(
        FailedCell {
            execution_unknown,
            observed_terminal_result,
            script_failed: script_error.is_some(),
            store_commit: store_commit_failure.as_ref().map(store_commit::status),
            operations,
            effects_found,
            no_nested_calls,
            all_nested_calls_without_effects,
            finished_before_check,
        },
        &continuation_owner_key,
        command_states,
        process_handles,
    ));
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
    if let Some((recovery, guidance)) = &cell_failure_recovery {
        append_failure_guidance(&mut diagnostic, recovery, guidance);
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
    let helper_recovery_selector = address_helper_evidence(
        &output_loss,
        &mut content_items,
        helper_failure,
        helper_evidence,
        diagnostic_index,
        &mut canonical_content_items,
        line_offset,
    );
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
    let limits = PacketLimits {
        requested_tokens,
        hard_limit,
        whole_limit: recovery_whole_limit.filter(|_| success && !yielded),
    };
    let FittedPacket {
        mut content_items,
        visible_output_truncated,
        omitted_lines,
        command_controls,
        mut budget,
    } = fit_packet(
        content_items,
        PacketFrame {
            canonical_content_items: &canonical_content_items,
            attribution: &attribution,
            diagnostic_index,
            source_lines: canonical_text_only.then_some((line_offset, total_lines)),
            status_item: status_item.as_ref(),
            output_loss_item: output_loss_item.as_ref(),
            command_states,
            completed_cleanly,
        },
        &limits,
        outcome,
        repeated,
        helper_recovery_selector.is_some(),
    );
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
    if let Some((recovery, _)) = cell_failure_recovery {
        output.essential_inline.insert("cell_failure_recovery".into(), recovery);
    }
    if let Some(receipt) = store_commit_failure {
        output
            .essential_inline
            .insert("store_commit".to_string(), receipt);
    }
    if execution_unknown {
        output.essential_inline.insert(
            "cell_execution_state".into(),
            serde_json::json!(codex_protocol::tool_failure::ToolExecutionState::Unknown),
        );
        output.essential_inline.insert("retry_safe".into(), false.into());
    }
    mark_truncation(
        helper_recovery_selector,
        canonical_text_only,
        limits.packet_token_limit(),
        visible_output_truncated,
        omitted_lines,
        &mut output,
    );
    // A selector is an offer, not evidence of persistence or a later read.
    budget.recovery = Some(output.essential_inline.contains_key("cell_output_recovery_selector"));
    let output = match required_terminal {
        Some(terminal) => fold_nested_required_terminal(output, terminal),
        None => output,
    };
    (output, budget)
}

fn format_script_status(response: &RuntimeResponse, execution_unknown: bool) -> String {
    if execution_unknown {
        return format!("Cell execution state unknown after host observation failure (cell ID {})", response.cell_id());
    }
    match response {
        RuntimeResponse::Yielded { cell_id, .. } => {
            format!("{SCRIPT_RUNNING} {cell_id}")
        }
        RuntimeResponse::ExplicitYield { cell_id, .. } => {
            format!("{SCRIPT_RUNNING} {cell_id} after explicit yield")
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
                format!("{SCRIPT_COMPLETED} {cell_id}")
            } else if super::runtime_response::observed_cell_state(response) == codex_code_mode::CellState::Interrupted {
                format!("{SCRIPT_INTERRUPTED} {cell_id}")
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
    FunctionCallOutputContentItem::joined_text(items).unwrap_or_default().into_owned()
}
