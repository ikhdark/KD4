//! Owns when a settled nested call must decide the outcome of its cell.

use codex_tools::ToolOutputOutcomeContext;
use serde_json::Value as JsonValue;

use crate::tools::code_mode::operation_evidence::CallIdentity;
use crate::tools::parallel::required_terminal::RequiredToolTerminalCause;
use crate::tools::parallel::required_tool_terminal_cause;

pub(super) fn required_terminal(
    identity: CallIdentity<'_>,
    outcome_context: ToolOutputOutcomeContext,
    signal: Option<&JsonValue>,
    failure_is_error: bool,
) -> Option<(RequiredToolTerminalCause, String)> {
    let CallIdentity { exec, cell_id, call_id: nested_call_id, tool_name, .. } = identity;
    let post_context_failure = signal
        .and_then(|signal| signal.get("post_tool_context_error").or_else(|| signal.get("required_accounting_error")))
        .and_then(JsonValue::as_str)
        .map(|message| (RequiredToolTerminalCause::Failure, message.to_string()));
    if let Some((_, message)) = &post_context_failure {
        exec.report_failure(&tool_name.to_string(), nested_call_id, cell_id.as_str(), message);
    }
    post_context_failure.or_else(|| {
        required_tool_terminal_cause(outcome_context, signal)
            .filter(|cause| failure_is_error || matches!(cause, RequiredToolTerminalCause::Blocked))
            .map(|cause| {
                let label = cause.label();
                (
                    cause,
                    format!("required nested tool `{}` {label}", tool_name.name),
                )
            })
    })
}
