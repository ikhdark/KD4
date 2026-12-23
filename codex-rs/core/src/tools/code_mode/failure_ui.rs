//! Conversation diagnostics for failures that have no terminal cell or
//! nested-operation item. Never turn an observation failure into a cell end.

use std::sync::Arc;

use codex_code_mode::command_outcome::{CommandResult, ExecutionState};
use codex_protocol::artifact::PathStatus;
use codex_protocol::artifact::ReadMode;
use codex_protocol::items::DynamicToolCallItem;
use codex_protocol::items::DynamicToolCallStatus;
use codex_protocol::items::TurnItem;
use serde_json::Value;

use super::ExecContext;
use super::runtime_response::bounded_failed_cell_error;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

/// The same wire call ID can recur across attempts. A new diagnostic must
/// neither replace a previous failure nor complete the operation it describes.
pub(in crate::tools) fn report(
    session: &Arc<Session>,
    turn: &Arc<TurnContext>,
    tool: &str,
    call_id: &str,
    cell: Option<&str>,
    message: &str,
) {
    let item = DynamicToolCallItem {
        id: format!("code-mode-failure:{}", uuid::Uuid::now_v7()),
        namespace: Some("codex.internal".into()),
        tool: "code_mode_failure".into(),
        arguments: serde_json::json!({"tool_name": tool, "call_id": call_id, "cell_id": cell}),
        status: DynamicToolCallStatus::Failed,
        success: Some(false),
        error: Some(bounded_failed_cell_error(message)),
        content_items: Some(Vec::new()),
        duration: None,
    };
    // Synchronous admission and cancellation paths cannot wait on UI I/O.
    // Use the same session-owned publication lifetime as the cell.
    let owner = Arc::clone(session);
    let turn = Arc::clone(turn);
    session.terminal_tasks.spawn(async move {
        owner.emit_turn_item_completed(&turn, TurnItem::DynamicToolCall(item)).await;
    });
}

impl ExecContext {
    pub(super) fn report_failure(&self, tool: &str, call: &str, cell: &str, message: &str) {
        report(&self.session, &self.turn, tool, call, Some(cell), message);
    }

    pub(super) fn report_observation_failure(&self, call: &str, outcome: &codex_code_mode::WaitOutcome) {
        use codex_code_mode::RuntimeResponse;
        use codex_code_mode::WaitOutcome;
        let (WaitOutcome::LiveCell(response) | WaitOutcome::MissingCell(response)) = outcome;
        if let RuntimeResponse::Result { cell_id, error_text: Some(error), .. } = response {
            self.report_failure("cell observation", call, cell_id.as_str(), error);
        }
    }
}

// Preserve the full receipt, but don't let a warning preamble consume
// the failure item's entire display budget.
pub(in crate::tools) fn bounded_stderr(stderr: &str) -> String {
    let mut preview = bounded_failed_cell_error(stderr);
    if preview.len() < stderr.len() {
        let mut offset = 0;
        for line in stderr.split_inclusive('\n') {
            if codex_command_analysis::shell_output_summary::is_critical_output_line(line) {
                if offset > 0 {
                    preview = bounded_failed_cell_error(&stderr[offset..]);
                    preview.insert_str(0, "…\n");
                }
                break;
            }
            offset += line.len();
        }
    }
    preview
}

/// Take only diagnostic fields from the producer, before retention can
/// replace the native result with an artifact reference. Never serialize
/// payloads, recovery handles, successful read bodies or operation history.
pub(super) fn nested_diagnostic(result: &Value) -> String {
    let failure = &result["tool_failure"];
    let reason = [
        &failure["message"],
        &result["error"]["message"],
        &result["error"],
        &result["failure_cause"],
        &result["message"],
        &result["terminal_stderr_preview"],
        &result["stderr"],
        &result["text"],
        result,
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .find(|s| !s.trim().is_empty())
    .or_else(|| {
        // A gate refusal is synthetic: no process produced this output.
        (result["did_run"] == false
            && result["execution_state"] == ExecutionState::NotStarted.as_str()
            && result["kind"] == crate::tools::parallel::WORKSPACE_GATE_TIMEOUT_KIND)
            .then(|| result["output"].as_str()).flatten()
    })
    .or_else(|| {
        // Structural lookups can reject one selector while delivering its
        // siblings. A partial selector's text is payload, not a diagnostic.
        let failed = || ["selector_errors", "results"].into_iter()
            .filter_map(|key| result[key].as_array())
            .flatten()
            .filter(|row| row["complete"] == false || row["status"] == PathStatus::Error.as_str());
        failed().find_map(|row| row["message"].as_str().filter(|s| !s.trim().is_empty()))
            .or_else(|| failed().find_map(|row| {
                if row.get("selector").is_some() {
                    return None;
                }
                row["error"].as_str().or_else(|| row["text"].as_str())
            }))
    });
    let mut parts = Vec::new();
    if let Some(code) = failure["code"].as_str() {
        parts.push(code.to_string());
    }
    if let Some(exit) = result["exit_code"].as_i64() {
        parts.push(format!("Exit {exit}"));
    }
    // A warning on stderr is not the cause of a formatter's diff exit.
    // Show the owner's verdict without copying source lines into the UI.
    if result["outcome"].as_str().and_then(CommandResult::from_wire)
        == Some(CommandResult::FormatDifferences)
    {
        parts.push("Formatting differences found; see the command diff".to_string());
    }
    if let Some(reason) = reason {
        parts.push(if result["stderr"].as_str() == Some(reason) {
            bounded_stderr(reason)
        } else {
            bounded_failed_cell_error(reason)
        });
        if (result["stderr"].as_str() == Some(reason) || result["terminal_stderr_preview"].as_str() == Some(reason))
            && reason.lines().any(|line| {
                line.starts_with("rg: ") && line.contains("(os error 123)")
                    && line.split_once(": ").and_then(|(_, rest)| rest.split_once(": "))
                        .is_some_and(|(path, _)| path.contains(['*', '?']))
            })
        {
            parts.push(
                "rg received a literal wildcard path. Resolve matching files or directories in the search's working directory and pass those roots explicitly. Keep existing filters and results from other stages.".into()
            );
        }
    } else if result["exit_code"].as_i64().is_some_and(|code| code != 0)
        && result["streams_complete"] == true
        && result["stderr"] == ""
        && let Some(bytes) = result["produced_stdout_bytes"].as_u64()
    {
        parts.push(format!("No stderr diagnostic; {bytes} bytes on stdout"));
        if bytes == 0 && result["exit_code"] == 1
            && result["environment_receipt"]["roots"].as_array().is_some_and(|roots| {
                matches!(roots.as_slice(), [root] if root["environment"]["shell"].is_object())
            })
        {
            parts.push(
                "This is a shell exit, not an attributed search result. Run searches separately to distinguish no matches from a failed pipeline.".into()
            );
        }
    } else if result["exit_code"].as_i64().is_some_and(|code| code != 0)
        && result["output_reference"]["capture_complete"] == true
        && result["output_reference"]["retained_bytes"].as_u64().is_some_and(|n| n > 0)
    {
        parts.push("No diagnostic in this observation; see the retained command log".into());
    } else if result["read_mode"] == ReadMode::UnsupportedText.as_str()
        && let Some(reason) = result["classification"]["reason"].as_str().filter(|s| !s.trim().is_empty())
    {
        // Withheld text has no selector rows. Show the decoder's reason,
        // not the unreadable bytes or the recovery recipe.
        parts.push("Text withheld".to_string());
        parts.push(bounded_failed_cell_error(reason));
    }
    if parts.is_empty() {
        return "The tool reported failure without a diagnostic message.".into();
    }
    bounded_failed_cell_error(&parts.join(": "))
}
