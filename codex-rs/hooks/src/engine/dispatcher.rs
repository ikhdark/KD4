use std::path::Path;

use futures::StreamExt;
use futures::stream::FuturesUnordered;

use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookExecutionMode;
use codex_protocol::protocol::HookHandlerType;
use codex_protocol::protocol::HookRunStatus;
use codex_protocol::protocol::HookRunSummary;
use codex_protocol::protocol::HookScope;

use super::ClaimedHandler;
use super::CommandShell;
use super::ConfiguredHandler;
use super::ScopedRunGate;
use super::command_runner::CommandRunResult;
use super::command_runner::run_command;

#[derive(Debug)]
pub(crate) struct ParsedHandler<T> {
    pub completed: HookCompletedEvent,
    pub data: T,
}

pub(crate) fn preview_handlers(
    handlers: &[ConfiguredHandler],
    gate: &ScopedRunGate<'_>,
    event_name: HookEventName,
    matcher_inputs: &[&str],
) -> Vec<HookRunSummary> {
    let matched = matching_handlers_for_matcher_inputs(handlers, event_name, matcher_inputs);
    preview_selected(matched, gate).collect()
}

/// Apply the same admission rules to live matches and a plan's pinned selection.
/// Preview never reserves a once-per run; execution must still claim it.
pub(crate) fn preview_selected<'a>(
    matched: impl Iterator<Item = &'a ConfiguredHandler>,
    gate: &ScopedRunGate<'_>,
) -> impl Iterator<Item = HookRunSummary> {
    matched
        .filter(move |handler| gate.admits(handler))
        .map(running_summary)
}

pub(crate) fn claim_handlers<'a>(
    handlers: &'a [ConfiguredHandler],
    gate: &'a ScopedRunGate<'_>,
    event_name: HookEventName,
    matcher_inputs: &[&str],
) -> Vec<ClaimedHandler<'a>> {
    let matched = matching_handlers_for_matcher_inputs(handlers, event_name, matcher_inputs);
    claim_selected(matched, gate)
}

pub(crate) fn claim_selected<'a>(
    matched: impl Iterator<Item = &'a ConfiguredHandler>,
    gate: &'a ScopedRunGate<'_>,
) -> Vec<ClaimedHandler<'a>> {
    matched
        .filter_map(|handler| gate.claim(handler))
        .collect()
}

/// Check each configured handler once even when multiple compatibility names
/// match it. The caller can preview or claim without copying the handler.
pub(crate) fn matching_handlers_for_matcher_inputs<'h, 'm>(
    handlers: &'h [ConfiguredHandler],
    event_name: HookEventName,
    matcher_inputs: &'m [&'m str],
) -> impl Iterator<Item = &'h ConfiguredHandler> + use<'h, 'm> {
    handlers
        .iter()
        .filter(move |handler| matches_handler(handler, event_name, matcher_inputs))
}

pub(crate) fn matches_handler(
    handler: &ConfiguredHandler,
    event_name: HookEventName,
    matcher_inputs: &[&str],
) -> bool {
    handler.event_name == event_name && handler.admitted()
        && (!crate::hook_event_supports_matcher(event_name)
            || handler.matcher.as_ref().is_none_or(|matcher| {
                if matcher_inputs.is_empty() {
                    matcher.matches(None)
                } else {
                    matcher_inputs.iter().any(|input| matcher.matches(Some(input)))
                }
            }))
}

pub(crate) fn running_summary(handler: &ConfiguredHandler) -> HookRunSummary {
    run_summary(handler, chrono::Utc::now().timestamp())
}

fn run_summary(handler: &ConfiguredHandler, started_at: i64) -> HookRunSummary {
    HookRunSummary {
        id: handler.run_id(),
        client_user_message_id: None,
        event_name: handler.event_name,
        handler_type: if handler.mcp_tool.is_some() { HookHandlerType::McpTool } else { HookHandlerType::Command },
        execution_mode: HookExecutionMode::Sync,
        scope: scope_for_event(handler.event_name),
        source_path: handler.source_path.clone(),
        source: handler.source,
        display_order: handler.display_order,
        status: HookRunStatus::Running,
        status_message: handler.status_message.clone(),
        started_at,
        completed_at: None,
        duration_ms: None,
        entries: Vec::new(),
    }
}

pub(crate) async fn execute_handlers<T>(
    shell: &CommandShell,
    handlers: Vec<ClaimedHandler<'_>>,
    input_json: String,
    cwd: &Path,
    turn_id: Option<String>,
    parse: fn(&ConfiguredHandler, CommandRunResult, Option<String>) -> ParsedHandler<T>,
) -> Vec<ParsedHandler<T>> {
    let mcp_event = crate::mcp::SharedMcpEvent::new(&input_json);
    let mut pending = FuturesUnordered::new();
    for (configured_order, claimed) in handlers.into_iter().enumerate() {
        let input_json = input_json.as_str();
        let mcp_event = &mcp_event;
        let turn_id = turn_id.clone();
        pending.push(async move {
            let handler = claimed.handler;
            let execution = &claimed.execution;
            let result = if let Some(target) = &handler.mcp_tool {
                crate::mcp::run_mcp_tool(
                    shell.mcp_executor.as_deref(),
                    handler,
                    target,
                    mcp_event,
                    execution,
                )
                .await
            } else {
                run_command(shell, handler, configured_order, input_json, cwd, execution).await
            };
            drop(claimed);
            (configured_order, parse(handler, result, turn_id))
        });
    }

    let mut completed = Vec::new();
    while let Some(result) = pending.next().await {
        completed.push(result);
    }
    completed.sort_by_key(|(configured_order, _)| *configured_order);
    completed.into_iter().map(|(_, parsed)| parsed).collect()
}

pub(crate) fn completed_event(
    handler: &ConfiguredHandler,
    run_result: &CommandRunResult,
    turn_id: Option<String>,
    status: HookRunStatus,
    entries: Vec<codex_protocol::protocol::HookOutputEntry>,
) -> HookCompletedEvent {
    HookCompletedEvent {
        turn_id,
        run: HookRunSummary {
            status,
            completed_at: Some(run_result.completed_at),
            duration_ms: Some(run_result.duration_ms),
            entries,
            ..run_summary(handler, run_result.started_at)
        },
    }
}

pub(crate) fn scope_for_event(event_name: HookEventName) -> HookScope {
    match event_name {
        HookEventName::SessionStart | HookEventName::SubagentStart => HookScope::Thread,
        HookEventName::PreToolUse
        | HookEventName::PermissionRequest
        | HookEventName::PostToolUse
        | HookEventName::PreCompact
        | HookEventName::PostCompact
        | HookEventName::UserPromptSubmit
        | HookEventName::SubagentStop
        | HookEventName::Stop
        | HookEventName::Interrupt => HookScope::Turn,
    }
}

pub(crate) fn hook_execution_mode_label(mode: HookExecutionMode) -> &'static str {
    match mode {
        HookExecutionMode::Sync => "sync",
        HookExecutionMode::Async => "async",
    }
}

pub(crate) fn hook_handler_type_label(handler_type: HookHandlerType) -> &'static str {
    match handler_type {
        HookHandlerType::Command => "command",
        HookHandlerType::Prompt => "prompt",
        HookHandlerType::Agent => "agent",
        HookHandlerType::McpTool => "mcp_tool",
    }
}

pub(crate) fn hook_scope_label(scope: HookScope) -> &'static str {
    match scope {
        HookScope::Thread => "thread",
        HookScope::Turn => "turn",
    }
}
