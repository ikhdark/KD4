use std::collections::HashSet;

use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookOutputEntry;
use codex_protocol::protocol::HookOutputEntryKind;
use codex_protocol::protocol::HookRunStatus;
use codex_protocol::protocol::HookRunSummary;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_output_truncation::formatted_truncate_text;

use crate::engine::ClaimedHandler;
use crate::engine::ConfiguredHandler;
use crate::engine::ScopedRunGate;
use crate::engine::command_runner::CommandRunResult;
use crate::engine::dispatcher;
use crate::engine::output_parser::BlockDecision;
use crate::engine::output_parser::OutputParseError;

/// Hook stdin `cwd` for tool events: the local command's execution cwd when the
/// tool supplied one, otherwise the host cwd used to launch the hook process.
pub(crate) fn command_input_cwd(
    cwd: &std::path::Path,
    tool_cwd: Option<&codex_utils_absolute_path::AbsolutePathBuf>,
) -> String {
    tool_cwd.map_or_else(
        || cwd.display().to_string(),
        |tool_cwd| tool_cwd.display().to_string(),
    )
}

/// Identifies a thread-spawned subagent when a normal hook runs inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentHookContext {
    pub agent_id: String,
    pub agent_type: String,
}

#[derive(Debug, Default)]
pub struct ContextInjectingHookOutcome {
    pub hook_events: Vec<HookCompletedEvent>,
    pub should_stop: bool,
    pub stop_reason: Option<String>,
    pub additional_contexts: Vec<String>,
}

pub(super) struct ContextInjectingHandlerData {
    pub should_stop: bool,
    pub stop_reason: Option<String>,
    pub additional_contexts_for_model: Vec<String>,
}

impl ContextInjectingHookOutcome {
    pub(super) fn from_results(
        results: Vec<dispatcher::ParsedHandler<ContextInjectingHandlerData>>,
    ) -> Self {
        let should_stop = results.iter().any(|result| result.data.should_stop);
        let stop_reason = results
            .iter()
            .find_map(|result| result.data.stop_reason.clone());

        let mut additional_contexts = Vec::new();
        Self {
            hook_events: results
                .into_iter()
                .map(|result| {
                    additional_contexts.extend(result.data.additional_contexts_for_model);
                    result.completed
                })
                .collect(),
            should_stop,
            stop_reason,
            additional_contexts,
        }
    }

    pub(crate) fn from_serialization_failure(hook_events: Vec<HookCompletedEvent>) -> Self {
        Self {
            hook_events,
            ..Default::default()
        }
    }
}

#[derive(Debug)]
pub struct StatelessHookOutcome {
    pub hook_events: Vec<HookCompletedEvent>,
    pub should_stop: bool,
    pub stop_reason: Option<String>,
}

pub(crate) fn join_text_chunks(chunks: Vec<String>) -> Option<String> {
    if chunks.is_empty() {
        None
    } else {
        Some(chunks.join("\n\n"))
    }
}

pub(crate) fn join_distinct_text_chunks<'a>(
    chunks: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let mut seen = HashSet::new();
    let chunks: Vec<_> = chunks
        .into_iter()
        .map(str::trim)
        .filter(|chunk| seen.insert(*chunk))
        .collect();
    (!chunks.is_empty()).then(|| chunks.join("\n\n"))
}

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
pub(super) fn command_output(result: &CommandRunResult) -> Result<&str, String> {
    match (result.error.as_deref(), result.exit_code) {
        (Some(error), _) => Err(command_failure_message(error, &result.stderr)),
        (None, Some(0)) => Ok(&result.stdout),
        (None, code) => Err(exit_error_message(code, &result.stderr)),
    }
}

pub(super) enum DecisionOutput<'a> {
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
pub(super) fn decision_output(result: &CommandRunResult) -> Result<DecisionOutput<'_>, String> {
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
pub(super) fn record_exit_block(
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

pub(super) fn append_feedback(entries: &mut Vec<HookOutputEntry>, reason: &str) {
    entries.push(HookOutputEntry {
        kind: HookOutputEntryKind::Feedback,
        text: reason.to_owned(),
    });
}

/// A missing decision preserves any earlier validation failure. An independent
/// block still wins, without discarding diagnostics recorded by the event.
pub(super) fn record_block_decision(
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

pub(super) fn record_failure(entries: &mut Vec<HookOutputEntry>, text: String) -> HookRunStatus {
    entries.push(HookOutputEntry {
        kind: HookOutputEntryKind::Error,
        text,
    });
    HookRunStatus::Failed
}

pub(super) fn record_parse_failure(
    entries: &mut Vec<HookOutputEntry>,
    event: HookEventName,
    error: &OutputParseError,
) -> HookRunStatus {
    record_failure(entries, output_parse_error_message(event, error))
}

pub(super) fn append_system_message(entries: &mut Vec<HookOutputEntry>, message: Option<String>) {
    if let Some(text) = message {
        entries.push(HookOutputEntry {
            kind: HookOutputEntryKind::Warning,
            text,
        });
    }
}

pub(super) fn append_stop(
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

pub(crate) fn append_additional_context(
    entries: &mut Vec<HookOutputEntry>,
    additional_contexts_for_model: &mut Vec<String>,
    additional_context: String,
) {
    entries.push(HookOutputEntry {
        kind: HookOutputEntryKind::Context,
        text: additional_context.clone(),
    });
    additional_contexts_for_model.push(additional_context);
}

pub(crate) fn serialization_failure_hook_events(
    handlers: Vec<ClaimedHandler<'_>>,
    turn_id: Option<String>,
    error_message: String,
) -> Vec<HookCompletedEvent> {
    handlers
        .into_iter()
        .map(|handler| {
            let mut run = dispatcher::running_summary(handler.handler);
            run.status = HookRunStatus::Failed;
            run.completed_at = Some(run.started_at);
            // No handler was started, so its elapsed time was not measured.
            run.entries = vec![HookOutputEntry {
                kind: HookOutputEntryKind::Error,
                text: error_message.clone(),
            }];
            HookCompletedEvent {
                turn_id: turn_id.clone(),
                run,
            }
        })
        .collect()
}

pub(crate) fn serialization_failure_hook_events_for_tool_use(
    handlers: Vec<ClaimedHandler<'_>>,
    turn_id: Option<String>,
    error_message: String,
    tool_use_id: &str,
) -> Vec<HookCompletedEvent> {
    serialization_failure_hook_events(handlers, turn_id, error_message)
        .into_iter()
        .map(|event| hook_completed_for_tool_use(event, tool_use_id))
        .collect()
}

pub(crate) fn hook_completed_for_tool_use(
    mut event: HookCompletedEvent,
    tool_use_id: &str,
) -> HookCompletedEvent {
    event.run = hook_run_for_tool_use(event.run, tool_use_id);
    event
}

pub(super) fn preview_tool_handlers<'a>(
    matched: impl Iterator<Item = &'a ConfiguredHandler>,
    gate: &ScopedRunGate<'_>,
    run_id_suffix: &str,
) -> Vec<HookRunSummary> {
    dispatcher::preview_selected(matched, gate)
        .map(|run| hook_run_for_tool_use(run, run_id_suffix))
        .collect()
}

fn hook_run_for_tool_use(mut run: HookRunSummary, tool_use_id: &str) -> HookRunSummary {
    run.id = format!("{}:{tool_use_id}", run.id);
    run
}

pub(crate) fn matcher_inputs<'a>(
    tool_name: &'a str,
    matcher_aliases: &'a [String],
) -> Vec<&'a str> {
    // Keep the canonical name first so matcher previews and execution preserve
    // the same primary identity that hook stdin will serialize.
    std::iter::once(tool_name)
        .chain(matcher_aliases.iter().map(String::as_str))
        .collect()
}
