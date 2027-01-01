//! Owns presenting retained process evidence without implying End publication.

use codex_utils_output_truncation::OutputDiagnosticClass;
use codex_utils_output_truncation::OutputOutcome;
use codex_utils_output_truncation::formatted_truncate_text_with_line_markers;
use codex_utils_output_truncation::resolve_projected_output_limits;
use serde_json::Value;
use serde_json::json;

use crate::session::session::Session;
use crate::tools::command_output_artifact::command_log_recovery_recipe;
use crate::tools::command_output_artifact::recovery_recipe;
use crate::tools::handlers::unified_exec::failure_output::bounded_failure_read;
use crate::session::turn_execution::SamplingToolOutcomeKind;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::unified_exec::write_stdin::WriteStdinArgs;

const INDEXED_STREAM_RECOVERY: &str = concat!(
    "No exact inline streams; try read_tool_output with :stdout or :stderr appended to raw_output_artifact_id. ",
    "Legacy, PTY or unindexed logs may provide only mixed output.",
);
const SEPARATE_STREAMS_NOT_RETAINED: &str =
    "exact separate streams were not retained or have expired; the mixed log is not a substitute";

const FINISHED_EARLIER: &str =
    "This command had already finished and was not run again; output is what it printed.";
const FINISHED_EARLIER_PART: &str =
    "This command had already finished and was not run again; output is a part of what it printed, recovery reads more.";
const FINISHED_EARLIER_UNREADABLE: &str =
    "This command had already finished and was not run again. What it printed is not available here: the empty output does not mean that it printed nothing.";

/// All or the beginning of what a finished command printed.
struct SavedOutput {
    text: String,
    capture_complete: bool,
    continues: bool,
}

async fn saved_output(session: &Session, result: &Value) -> Option<SavedOutput> {
    if result["retained_output_complete"] == true
        && let Some(text) = result["retained_output"].as_str()
    {
        return Some(SavedOutput { text: text.to_owned(), capture_complete: true, continues: false });
    }
    let reference = &result["output_reference"];
    if reference["capture_complete"] == true && reference["retained_bytes"] == 0 {
        return Some(SavedOutput { text: String::new(), capture_complete: true, continues: false });
    }
    let artifact_id = result["raw_output_artifact_id"].as_str()?;
    let home = session.codex_home().await;
    let thread_id = session.thread_id.to_string();
    match codex_tool_artifacts::read_retained_command_output_page(
        home.as_path(), &thread_id, artifact_id, /*offset*/ 0, /*expected_sha256*/ None,
    ).await {
        codex_tool_artifacts::RetainedCommandOutputPage::Available { bytes, next_offset, capture_complete, .. } => {
            Some(SavedOutput {
                text: String::from_utf8_lossy(&bytes).replace("\r\n", "\n"),
                capture_complete,
                continues: next_offset.is_some(),
            })
        }
        codex_tool_artifacts::RetainedCommandOutputPage::Incomplete
        | codex_tool_artifacts::RetainedCommandOutputPage::Unavailable => None,
    }
}

/// A poll that only learns of the end must not look like a command that printed nothing.
fn show_saved_output(result: &mut Value, saved: SavedOutput, args: &WriteStdinArgs) {
    let limits = resolve_projected_output_limits(
        args.max_output_tokens,
        OutputOutcome::Success,
        OutputDiagnosticClass::Normal,
        codex_code_mode::MAX_NESTED_COMMAND_OUTPUT_TOKENS,
    );
    let shown = formatted_truncate_text_with_line_markers(&saved.text, limits);
    let whole = !shown.output.was_truncated && !saved.continues;
    let complete = whole && saved.capture_complete;
    result["notice"] = if complete { FINISHED_EARLIER } else { FINISHED_EARLIER_PART }.into();
    let Some(fields) = result.as_object_mut() else { return };
    if complete {
        fields.shift_remove("recovery");
        fields.shift_remove("recovery_selector");
        if fields.get("output_drained") == Some(&Value::Bool(true)) {
            fields.insert("retained_output".into(), saved.text.into());
            fields.insert("retained_output_complete".into(), true.into());
        }
    } else if args.recover_streams && fields.get("retained_output_complete") == Some(&Value::Bool(true)) {
        // The caller asked for everything, and the transcript holds it once.
        return;
    } else {
        fields.shift_remove("retained_output");
        fields.shift_remove("retained_output_complete");
        fields.shift_remove("recovery_selector");
        if let Some(artifact_id) = fields.get("raw_output_artifact_id").and_then(Value::as_str) {
            let omitted = shown.omitted_lines.iter()
                .map(|(start, end)| json!({"kind": "lines", "start": start, "end": end}))
                .collect::<Vec<_>>();
            // Line numbers of a first page say nothing about the rest of the log.
            let recovery = if saved.continues || omitted.is_empty() {
                command_log_recovery_recipe(artifact_id)
            } else {
                recovery_recipe(artifact_id, omitted)
            };
            fields.insert("recovery".into(), recovery);
        }
    }
    fields.insert("output".into(), shown.output.text.into());
    fields.insert("output_complete".into(), complete.into());
    fields.insert("output_reduced".into(), (!complete).into());
}

pub(in crate::tools::handlers::unified_exec::write_stdin) async fn completed_process_output(
    session: &Session,
    mut result: Value,
    args: &WriteStdinArgs,
    bound: Option<tokio::time::Instant>,
) -> Box<dyn crate::tools::context::ToolOutput> {
    let success = result["success"].as_bool();
    let facts = codex_code_mode::command_outcome::CommandOutcome::from_receipt(&result);
    if facts.exited {
        match bounded_failure_read(bound, saved_output(session, &result)).await {
            Ok(Some(saved)) => show_saved_output(&mut result, saved, args),
            Ok(None) | Err(_) => result["notice"] = FINISHED_EARLIER_UNREADABLE.into(),
        }
    }
    // Exact stream recovery requires a stream-indexed owner receipt. A
    // historical result may contain only a mixed log or checkpoint metadata.
    if args.recover_streams && result["streams_complete"] != true {
        result["streams_complete"] = false.into();
        let status = if result["raw_output_artifact_id"].is_string() {
            INDEXED_STREAM_RECOVERY
        } else {
            SEPARATE_STREAMS_NOT_RETAINED
        };
        result["stream_recovery_status"] = status.into();
    }
    let cancelled = facts.cancelled() && !facts.failure;
    let mut retained_signal = result.as_object_mut()
        .and_then(|result| result.remove("_sampling_request_signal"))
        .or_else(|| (success == Some(false)).then(|| serde_json::json!({
            "outcome": SamplingToolOutcomeKind::Failure.as_str(),
            "failure": {"fingerprint": "unified_exec.completed_process_recovery"}
        })));
    if let Some(signal) = retained_signal.as_mut() {
        crate::tools::context::detach_checks(signal);
    }
    if let Some(passed) = facts.validation_passed()
        && (success.is_some() || cancelled)
    {
        let signal = retained_signal.get_or_insert_with(|| serde_json::json!({}));
        // Even a zero root exit cannot turn a confirmed shutdown into a pass.
        if cancelled || !signal["collected_command_passed"].is_boolean() {
            signal["collected_command_passed"] = serde_json::json!(passed);
        }
        if result["output_drained"] == false {
            signal["command_log_capture_incomplete"] = serde_json::json!(true);
        }
    }
    let output = if cancelled {
        codex_tools::JsonToolOutput::with_success(result, Some(true))
    } else if success.is_none() {
        // Checkpoint-only recovery proves exit, not success or failure.
        codex_tools::JsonToolOutput::skipped(result)
    } else {
        codex_tools::JsonToolOutput::with_success(result, success)
    }.with_code_mode_failure_as_data();
    match retained_signal {
        Some(signal) => boxed_tool_output(output.with_sampling_request_signal(signal)),
        None => boxed_tool_output(output),
    }
}

/// Unreadable durable terminal evidence is a different fact from an absent
/// receipt; failures that fall back to "unknown/stale" carry this note so the
/// caller can tell them apart.
pub(in crate::tools::handlers::unified_exec::write_stdin) fn durable_evidence_note(cause: &str) -> String {
    format!("durable terminal evidence could not be read: {cause}")
}
