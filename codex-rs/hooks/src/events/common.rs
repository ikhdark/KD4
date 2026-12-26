//! The inputs and empty outcomes every event shares: command cwd, subagent context and serialization failure.

use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookOutputEntry;
use codex_protocol::protocol::HookOutputEntryKind;
use codex_protocol::protocol::HookRunStatus;

use crate::engine::ClaimedHandler;
use crate::engine::dispatcher;
pub(crate) use crate::events::added_context::append_additional_context;
pub(crate) use crate::events::added_context::join_distinct_text_chunks;
pub(crate) use crate::events::added_context::join_text_chunks;
pub(crate) use crate::events::run_entries::output_parse_error_message;
pub(crate) use crate::events::run_entries::trimmed_non_empty;
pub(crate) use crate::events::tool_use_runs::hook_completed_for_tool_use;
pub(crate) use crate::events::tool_use_runs::matcher_inputs;
pub(crate) use crate::events::tool_use_runs::serialization_failure_hook_events_for_tool_use;
pub(super) use crate::events::run_entries::append_feedback;
pub(super) use crate::events::run_entries::append_stop;
pub(super) use crate::events::run_entries::append_system_message;
pub(super) use crate::events::run_entries::command_output;
pub(super) use crate::events::run_entries::decision_output;
pub(super) use crate::events::run_entries::record_block_decision;
pub(super) use crate::events::run_entries::record_exit_block;
pub(super) use crate::events::run_entries::record_failure;
pub(super) use crate::events::run_entries::record_parse_failure;
pub(super) use crate::events::run_entries::record_stop_block_diagnostic;
pub(super) use crate::events::tool_use_runs::preview_tool_handlers;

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

#[derive(Debug)]
pub struct StatelessHookOutcome {
    pub hook_events: Vec<HookCompletedEvent>,
    pub should_stop: bool,
    pub stop_reason: Option<String>,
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
