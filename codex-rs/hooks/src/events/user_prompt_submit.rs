use std::path::PathBuf;

use codex_protocol::ThreadId;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookOutputEntry;
use codex_protocol::protocol::HookOutputEntryKind;
use codex_protocol::protocol::HookRunStatus;
use codex_protocol::protocol::HookRunSummary;
use codex_utils_absolute_path::AbsolutePathBuf;

use super::common;
use super::common::ContextInjectingHandlerData;
use super::common::ContextInjectingHookOutcome;
use super::common::DecisionOutput;
use crate::engine::CommandShell;
use crate::engine::ConfiguredHandler;
use crate::engine::ScopedRunGate;
use crate::engine::command_runner::CommandRunResult;
use crate::engine::dispatcher;
use crate::engine::output_parser;
use crate::engine::output_parser::BlockDecision;
use crate::engine::output_parser::OutputParseError;
use crate::schema::NullableString;
use crate::schema::SubagentCommandInputFields;
use crate::schema::UserPromptSubmitCommandInput;

#[derive(Debug, Clone)]
pub struct UserPromptSubmitRequest {
    pub session_id: ThreadId,
    pub turn_id: String,
    pub subagent: Option<common::SubagentHookContext>,
    pub cwd: AbsolutePathBuf,
    pub transcript_path: Option<PathBuf>,
    pub model: String,
    pub permission_mode: String,
    pub prompt: String,
}

pub(crate) fn preview(
    handlers: &[ConfiguredHandler],
    gate: &ScopedRunGate<'_>,
) -> Vec<HookRunSummary> {
    dispatcher::preview_handlers(handlers, gate, HookEventName::UserPromptSubmit, &[])
}

pub(crate) async fn run(
    handlers: &[ConfiguredHandler],
    shell: &CommandShell,
    request: UserPromptSubmitRequest,
    gate: &ScopedRunGate<'_>,
) -> ContextInjectingHookOutcome {
    let matched = dispatcher::claim_handlers(handlers, gate, HookEventName::UserPromptSubmit, &[]);
    if matched.is_empty() {
        return ContextInjectingHookOutcome::default();
    }

    let subagent = SubagentCommandInputFields::from(request.subagent.as_ref());
    let input_json = match serde_json::to_string(&UserPromptSubmitCommandInput {
        session_id: request.session_id.to_string(),
        turn_id: request.turn_id.clone(),
        agent_id: subagent.agent_id,
        agent_type: subagent.agent_type,
        transcript_path: NullableString::from_path(request.transcript_path.clone()),
        cwd: request.cwd.display().to_string(),
        hook_event_name: "UserPromptSubmit".to_string(),
        model: request.model.clone(),
        permission_mode: request.permission_mode.clone(),
        prompt: request.prompt,
    }) {
        Ok(input_json) => input_json,
        Err(error) => {
            return ContextInjectingHookOutcome::from_serialization_failure(
                common::serialization_failure_hook_events(
                    matched,
                    Some(request.turn_id),
                    format!("failed to serialize user prompt submit hook input: {error}"),
                ),
            );
        }
    };

    let results = dispatcher::execute_handlers(
        shell,
        matched,
        input_json,
        request.cwd.as_path(),
        Some(request.turn_id),
        parse_completed,
    )
    .await;

    ContextInjectingHookOutcome::from_results(results)
}

fn parse_completed(
    handler: &ConfiguredHandler,
    run_result: CommandRunResult,
    turn_id: Option<String>,
) -> dispatcher::ParsedHandler<ContextInjectingHandlerData> {
    let mut entries = Vec::new();
    let mut status = HookRunStatus::Completed;
    let mut should_stop = false;
    let mut stop_reason = None;
    let mut additional_contexts_for_model = Vec::new();

    match common::decision_output(&run_result) {
        Err(error) => status = common::record_failure(&mut entries, error),
        Ok(DecisionOutput::Unusable { message, entry }) => {
            status = HookRunStatus::Blocked;
            should_stop = true;
            stop_reason = Some(format!(
                "UserPromptSubmit hook blocked the prompt because its output could not be used: {message}"
            ));
            entries.push(entry);
        }
        Ok(DecisionOutput::Stdout(stdout)) => match output_parser::parse_user_prompt_submit(stdout) {
            Ok(parsed) => {
                common::append_system_message(&mut entries, parsed.universal.system_message);
                if !matches!(parsed.decision, BlockDecision::Invalid(_))
                    && let Some(additional_context) = parsed.additional_context
                {
                    common::append_additional_context(
                        &mut entries,
                        &mut additional_contexts_for_model,
                        additional_context,
                    );
                }
                if !parsed.universal.continue_processing {
                    status = HookRunStatus::Stopped;
                    should_stop = true;
                    stop_reason = common::append_stop(&mut entries, parsed.universal.stop_reason);
                } else {
                    match parsed.decision {
                        BlockDecision::NoDecision(_) => {}
                        BlockDecision::Invalid(reason) => {
                            status = common::record_failure(&mut entries, reason);
                        }
                        BlockDecision::Block(reason) => {
                            status = HookRunStatus::Blocked;
                            should_stop = true;
                            stop_reason = Some(reason.clone());
                            entries.push(HookOutputEntry {
                                kind: HookOutputEntryKind::Feedback,
                                text: reason,
                            });
                        }
                    }
                }
            }
            Err(OutputParseError::Empty) => {}
            Err(OutputParseError::NonJson) => {
                common::append_additional_context(
                    &mut entries,
                    &mut additional_contexts_for_model,
                    stdout.trim().to_string(),
                );
            }
            Err(error) => {
                status = common::record_parse_failure(&mut entries, handler.event_name, &error);
            }
        },
        Ok(DecisionOutput::Block(reason)) => {
            status = HookRunStatus::Blocked;
            should_stop = true;
            if let Some(reason) = reason {
                stop_reason = Some(reason.clone());
                entries.push(HookOutputEntry {
                    kind: HookOutputEntryKind::Feedback,
                    text: reason,
                });
            } else {
                let reason = common::missing_block_feedback(
                    HookEventName::UserPromptSubmit,
                    "a blocking reason",
                );
                stop_reason = Some(reason.clone());
                entries.push(HookOutputEntry {
                    kind: HookOutputEntryKind::Error,
                    text: reason,
                });
            }
        }
    }

    let completed = dispatcher::completed_event(handler, &run_result, turn_id, status, entries);

    dispatcher::ParsedHandler {
        completed,
        data: ContextInjectingHandlerData {
            should_stop,
            stop_reason,
            additional_contexts_for_model,
        },
    }
}
