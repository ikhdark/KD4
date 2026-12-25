//! Owns how hook runs are matched to and labelled with one tool call.

use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookRunSummary;

use crate::engine::ClaimedHandler;
use crate::engine::ConfiguredHandler;
use crate::engine::ScopedRunGate;
use crate::engine::dispatcher;
use crate::events::common::serialization_failure_hook_events;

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

pub(in crate::events) fn preview_tool_handlers<'a>(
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
