//! Permission-request hook execution.
//!
//! This event runs in the approval path, before user approval UI is
//! shown. Unlike `pre_tool_use`, handlers do not rewrite tool input or block by
//! stopping execution outright; instead they can return a concrete allow/deny
//! decision, or decline to decide and let the normal approval flow continue.
//!
//! Preview pending handlers for the UI, then run claimed handlers concurrently.
//! Report each result in configured order. Any denial wins; without denials,
//! an allow wins over no verdict.
use std::path::PathBuf;

use super::common;
use super::common::DecisionOutput;
use crate::engine::CommandShell;
use crate::engine::ConfiguredHandler;
use crate::engine::ScopedRunGate;
use crate::engine::command_runner::CommandRunResult;
use crate::engine::dispatcher;
use crate::engine::output_parser;
use crate::engine::output_parser::OutputParseError;
use crate::schema::PermissionRequestCommandInput;
use crate::schema::SubagentCommandInputFields;
use codex_protocol::ThreadId;
use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookOutputEntry;
use codex_protocol::protocol::HookOutputEntryKind;
use codex_protocol::protocol::HookRunStatus;
use codex_protocol::protocol::HookRunSummary;
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct PermissionRequestRequest {
    pub session_id: ThreadId,
    pub turn_id: String,
    pub subagent: Option<common::SubagentHookContext>,
    pub cwd: PathBuf,
    /// Local approval action cwd reported in hook stdin. `None` retains `cwd`.
    /// The hook process still runs in `cwd`.
    pub tool_cwd: Option<codex_utils_absolute_path::AbsolutePathBuf>,
    pub transcript_path: Option<PathBuf>,
    pub model: String,
    pub permission_mode: String,
    pub tool_name: String,
    pub matcher_aliases: Vec<String>,
    pub mcp_server_name: Option<String>,
    pub mcp_tool_name: Option<String>,
    pub run_id_suffix: String,
    pub tool_input: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionRequestDecision {
    Allow,
    Deny { message: String },
}

#[derive(Debug)]
pub struct PermissionRequestOutcome {
    pub hook_events: Vec<HookCompletedEvent>,
    pub decision: Option<PermissionRequestDecision>,
}

pub(crate) fn preview(
    handlers: &[ConfiguredHandler],
    request: &PermissionRequestRequest,
    gate: &ScopedRunGate<'_>,
) -> Vec<HookRunSummary> {
    let matcher_inputs = common::matcher_inputs(&request.tool_name, &request.matcher_aliases);
    let matched = dispatcher::matching_handlers_for_matcher_inputs(
        handlers,
        HookEventName::PermissionRequest,
        &matcher_inputs,
    );
    common::preview_tool_handlers(matched, gate, &request.run_id_suffix)
}

pub(crate) async fn run(
    handlers: &[ConfiguredHandler],
    shell: &CommandShell,
    request: PermissionRequestRequest,
    gate: &ScopedRunGate<'_>,
) -> PermissionRequestOutcome {
    let matcher_inputs = common::matcher_inputs(&request.tool_name, &request.matcher_aliases);
    let matched = dispatcher::claim_handlers(
        handlers,
        gate,
        HookEventName::PermissionRequest,
        &matcher_inputs,
    );
    if matched.is_empty() {
        return PermissionRequestOutcome {
            hook_events: Vec::new(),
            decision: None,
        };
    }

    let cwd = request.cwd.clone();
    let turn_id = request.turn_id.clone();
    let run_id_suffix = request.run_id_suffix.clone();
    let input_json = match serde_json::to_string(&build_command_input(request)) {
        Ok(input_json) => input_json,
        Err(error) => {
            let hook_events = common::serialization_failure_hook_events_for_tool_use(
                matched,
                Some(turn_id.clone()),
                format!("failed to serialize permission request hook input: {error}"),
                &run_id_suffix,
            );
            return PermissionRequestOutcome {
                hook_events,
                decision: None,
            };
        }
    };

    let results = dispatcher::execute_handlers(
        shell,
        matched,
        input_json,
        cwd.as_path(),
        Some(turn_id.clone()),
        parse_completed,
    )
    .await;

    let decision = resolve_permission_request_decision(
        results.iter().filter_map(|result| result.data.as_ref()),
    );

    PermissionRequestOutcome {
        hook_events: results
            .into_iter()
            .map(|result| common::hook_completed_for_tool_use(result.completed, &run_id_suffix))
            .collect(),
        decision,
    }
}

/// A denial wins over any allow. Keep all distinct denial messages in the
/// configured order supplied by the dispatcher, not command completion order.
fn resolve_permission_request_decision<'a>(
    decisions: impl IntoIterator<Item = &'a PermissionRequestDecision>,
) -> Option<PermissionRequestDecision> {
    let mut saw_allow = false;
    let deny_message = common::join_distinct_text_chunks(decisions.into_iter().filter_map(
        |decision| match decision {
            PermissionRequestDecision::Allow => {
                saw_allow = true;
                None
            }
            PermissionRequestDecision::Deny { message } => Some(message.as_str()),
        },
    ));
    deny_message
        .map(|message| PermissionRequestDecision::Deny { message })
        .or(saw_allow.then_some(PermissionRequestDecision::Allow))
}

fn build_command_input(request: PermissionRequestRequest) -> PermissionRequestCommandInput {
    let subagent = SubagentCommandInputFields::from(request.subagent.as_ref());
    PermissionRequestCommandInput {
        session_id: request.session_id.to_string(),
        turn_id: request.turn_id,
        agent_id: subagent.agent_id,
        agent_type: subagent.agent_type,
        transcript_path: crate::schema::NullableString::from_path(request.transcript_path),
        cwd: common::command_input_cwd(request.cwd.as_path(), request.tool_cwd.as_ref()),
        hook_event_name: "PermissionRequest".to_string(),
        model: request.model,
        permission_mode: request.permission_mode,
        tool_name: request.tool_name,
        mcp_server_name: request.mcp_server_name,
        mcp_tool_name: request.mcp_tool_name,
        tool_input: request.tool_input,
    }
}

fn parse_completed(
    handler: &ConfiguredHandler,
    run_result: CommandRunResult,
    turn_id: Option<String>,
) -> dispatcher::ParsedHandler<Option<PermissionRequestDecision>> {
    let mut entries = Vec::new();
    let mut status = HookRunStatus::Completed;
    let mut decision = None;

    match common::decision_output(&run_result) {
        Err(error) => status = common::record_failure(&mut entries, error),
        Ok(DecisionOutput::Unusable { message, entry }) => {
            status = HookRunStatus::Blocked;
            decision = Some(PermissionRequestDecision::Deny {
                message: format!(
                    "PermissionRequest hook denied execution because its output could not be used: {message}"
                ),
            });
            entries.push(entry);
        }
        Ok(DecisionOutput::Stdout(stdout)) => match output_parser::parse_permission_request(stdout) {
            Ok(parsed) => {
                common::append_system_message(&mut entries, parsed.universal.system_message);
                if let Some(invalid_reason) = parsed.invalid_reason {
                    status = common::record_failure(&mut entries, invalid_reason);
                }
                // Unsupported ancillary fields cannot erase an independent veto.
                decision = parsed.decision;
                if let Some(PermissionRequestDecision::Deny { message }) = &decision {
                    status = HookRunStatus::Blocked;
                    entries.push(HookOutputEntry {
                        kind: HookOutputEntryKind::Feedback,
                        text: message.clone(),
                    });
                }
            }
            Err(OutputParseError::Empty | OutputParseError::NonJson) => {}
            Err(error) => {
                status = common::record_parse_failure(&mut entries, handler.event_name, &error);
            }
        },
        Ok(DecisionOutput::Block(message)) => {
            status = HookRunStatus::Blocked;
            if let Some(message) = message {
                entries.push(HookOutputEntry {
                    kind: HookOutputEntryKind::Feedback,
                    text: message.clone(),
                });
                decision = Some(PermissionRequestDecision::Deny { message });
            } else {
                decision = Some(PermissionRequestDecision::Deny {
                    message:
                        "PermissionRequest hook denied execution without providing a reason"
                            .to_string(),
                });
                entries.push(HookOutputEntry {
                    kind: HookOutputEntryKind::Error,
                    text: common::missing_block_feedback(
                        HookEventName::PermissionRequest,
                        "a denial reason",
                    ),
                });
            }
        }
    }

    dispatcher::ParsedHandler {
        completed: dispatcher::completed_event(handler, &run_result, turn_id, status, entries),
        data: decision,
    }
}
