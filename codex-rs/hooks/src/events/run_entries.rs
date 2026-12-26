//! Owns how a hook command's result becomes the status and entries of its run.

use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookOutputEntry;
use codex_protocol::protocol::HookOutputEntryKind;
use codex_protocol::protocol::HookRunStatus;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_output_truncation::formatted_truncate_text;

use crate::engine::command_runner::CommandRunResult;
use crate::engine::output_parser::BlockDecision;
use crate::engine::output_parser::OutputParseError;

/// What a hook that blocks with exit code 2 must write to stderr.
pub(in crate::events) const BLOCKING_REASON: &str = "a blocking reason";

pub(crate) fn trimmed_non_empty(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Only a successful command may supply protocol stdout. Ordinary hooks
/// report exit 2 like any other nonzero exit.
pub(in crate::events) fn command_output(result: &CommandRunResult) -> Result<&str, String> {
    match (result.error.as_deref(), result.exit_code) {
        (Some(error), _) => Err(command_failure_message(error, &result.stderr)),
        (None, Some(0)) => Ok(&result.stdout),
        (None, code) => Err(exit_error_message(code, &result.stderr)),
    }
}

pub(in crate::events) enum DecisionOutput<'a> {
    Stdout(&'a str),
    Block(Option<String>),
    Unusable {
        message: &'static str,
        entry: HookOutputEntry,
    },
}

/// Tool and permission hooks fail closed on unusable output, even with a
/// simultaneous command error. A Stop hook blocks only on an actual decision.
/// An ordinary command error takes precedence over exit 2.
pub(in crate::events) fn decision_output(result: &CommandRunResult) -> Result<DecisionOutput<'_>, String> {
    match (result.output_failure, result.error.as_deref(), result.exit_code) {
        (Some(failure), _, _) => {
            let message = failure.message();
            Ok(DecisionOutput::Unusable {
                message,
                entry: HookOutputEntry {
                    kind: HookOutputEntryKind::Error,
                    text: command_failure_message(message, &result.stderr),
                },
            })
        }
        (None, None, Some(2)) => Ok(DecisionOutput::Block(trimmed_non_empty(&result.stderr))),
        _ => command_output(result).map(DecisionOutput::Stdout),
    }
}

/// Exit 2 blocks even without feedback. Missing feedback is diagnostic only:
/// it cannot supply a continuation prompt or substitute for a denial reason.
pub(in crate::events) fn record_exit_block(
    entries: &mut Vec<HookOutputEntry>,
    event: HookEventName,
    reason: Option<String>,
    expected: &str,
    fallback: Option<&str>,
) -> String {
    if let Some(reason) = reason {
        append_feedback(entries, &reason);
        return reason;
    }
    let event = event.as_pascal_case_label();
    let diagnostic = format!("{event} hook exited with code 2 but did not write {expected} to stderr");
    let reason = fallback.map_or_else(|| diagnostic.clone(), str::to_owned);
    entries.push(HookOutputEntry {
        kind: HookOutputEntryKind::Error,
        text: diagnostic,
    });
    reason
}

pub(in crate::events) fn append_feedback(entries: &mut Vec<HookOutputEntry>, reason: &str) {
    entries.push(HookOutputEntry {
        kind: HookOutputEntryKind::Feedback,
        text: reason.to_owned(),
    });
}

/// A missing decision preserves any earlier validation failure. An independent
/// block still wins, without discarding diagnostics recorded by the event.
pub(in crate::events) fn record_block_decision(
    entries: &mut Vec<HookOutputEntry>,
    status: &mut HookRunStatus,
    decision: BlockDecision,
) -> Option<String> {
    match decision {
        BlockDecision::NoDecision(_) => None,
        BlockDecision::Invalid(reason) => {
            *status = record_failure(entries, reason);
            None
        }
        BlockDecision::Block(reason) => {
            *status = HookRunStatus::Blocked;
            append_feedback(entries, &reason);
            Some(reason)
        }
    }
}

fn exit_error_message(exit_code: Option<i32>, stderr: &str) -> String {
    let message = match exit_code {
        Some(exit_code) => format!("hook exited with code {exit_code}"),
        None => "hook exited without a status code".to_string(),
    };
    command_failure_message(&message, stderr)
}

fn command_failure_message(message: &str, stderr: &str) -> String {
    let stderr = stderr.trim();
    if stderr.is_empty() {
        bounded_error_message(message)
    } else {
        bounded_error_message(&format!("{message}: {stderr}"))
    }
}

pub(crate) fn output_parse_error_message(event: HookEventName, error: &OutputParseError) -> String {
    let event_name = event.as_pascal_case_label();
    bounded_error_message(&format!("hook returned invalid {event_name} JSON output: {error}"))
}

fn bounded_error_message(message: &str) -> String {
    formatted_truncate_text(message, TruncationPolicy::Tokens(1_024))
}

pub(in crate::events) fn record_failure(entries: &mut Vec<HookOutputEntry>, text: String) -> HookRunStatus {
    append_error(entries, text);
    HookRunStatus::Failed
}

/// A valid universal stop takes precedence over the block decision without
/// hiding an invalid decision from the completed hook event.
pub(in crate::events) fn record_stop_block_diagnostic(
    entries: &mut Vec<HookOutputEntry>,
    decision: &BlockDecision,
) {
    if let BlockDecision::Invalid(reason) = decision {
        append_error(entries, reason.clone());
    }
}

fn append_error(entries: &mut Vec<HookOutputEntry>, text: String) {
    entries.push(HookOutputEntry {
        kind: HookOutputEntryKind::Error,
        text,
    });
}

pub(in crate::events) fn record_parse_failure(
    entries: &mut Vec<HookOutputEntry>,
    event: HookEventName,
    error: &OutputParseError,
) -> HookRunStatus {
    record_failure(entries, output_parse_error_message(event, error))
}

pub(in crate::events) fn append_system_message(entries: &mut Vec<HookOutputEntry>, message: Option<String>) {
    if let Some(text) = message {
        entries.push(HookOutputEntry {
            kind: HookOutputEntryKind::Warning,
            text,
        });
    }
}

pub(in crate::events) fn append_stop(
    entries: &mut Vec<HookOutputEntry>,
    reason: Option<String>,
) -> Option<String> {
    if let Some(text) = &reason {
        entries.push(HookOutputEntry {
            kind: HookOutputEntryKind::Stop,
            text: text.clone(),
        });
    }
    reason
}
