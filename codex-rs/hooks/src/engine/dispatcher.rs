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
use super::command_runner::CommandRunResult;
use super::command_runner::run_command;

#[derive(Debug)]
pub(crate) struct ParsedHandler<T> {
    pub completed: HookCompletedEvent,
    pub data: T,
    pub completion_order: usize,
}

pub(crate) fn matching_handlers<'h, 'm>(
    handlers: &'h [ConfiguredHandler],
    event_name: HookEventName,
    matcher_input: Option<&'m str>,
) -> impl Iterator<Item = &'h ConfiguredHandler> + use<'h, 'm> {
    handlers
        .iter()
        .filter(move |handler| matches_handler(handler, event_name, matcher_input.as_slice()))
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
    handler.event_name == event_name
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
    HookRunSummary {
        id: handler.run_id(),
        event_name: handler.event_name,
        handler_type: if handler.mcp_tool.is_some() { HookHandlerType::McpTool } else { HookHandlerType::Command },
        execution_mode: HookExecutionMode::Sync,
        scope: scope_for_event(handler.event_name),
        source_path: handler.source_path.clone(),
        source: handler.source,
        display_order: handler.display_order,
        status: HookRunStatus::Running,
        status_message: handler.status_message.clone(),
        started_at: chrono::Utc::now().timestamp(),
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
    let mut completion_order = 0;
    while let Some((configured_order, mut parsed)) = pending.next().await {
        parsed.completion_order = completion_order;
        completion_order += 1;
        completed.push((configured_order, parsed));
    }
    completed.sort_by_key(|(configured_order, _)| *configured_order);
    completed.into_iter().map(|(_, parsed)| parsed).collect()
}

pub(crate) fn completed_summary(
    handler: &ConfiguredHandler,
    run_result: &CommandRunResult,
    status: HookRunStatus,
    entries: Vec<codex_protocol::protocol::HookOutputEntry>,
) -> HookRunSummary {
    HookRunSummary {
        id: handler.run_id(),
        event_name: handler.event_name,
        handler_type: if handler.mcp_tool.is_some() { HookHandlerType::McpTool } else { HookHandlerType::Command },
        execution_mode: HookExecutionMode::Sync,
        scope: scope_for_event(handler.event_name),
        source_path: handler.source_path.clone(),
        source: handler.source,
        display_order: handler.display_order,
        status,
        status_message: handler.status_message.clone(),
        started_at: run_result.started_at,
        completed_at: Some(run_result.completed_at),
        duration_ms: Some(run_result.duration_ms),
        entries,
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
