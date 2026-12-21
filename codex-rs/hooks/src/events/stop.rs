use std::path::PathBuf;

use codex_protocol::ThreadId;
use codex_protocol::items::HookPromptFragment;
use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookOutputEntry;
use codex_protocol::protocol::HookOutputEntryKind;
use codex_protocol::protocol::HookRunStatus;
use codex_protocol::protocol::HookRunSummary;
use codex_utils_absolute_path::AbsolutePathBuf;

use super::common;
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
use crate::schema::StopCommandInput;
use crate::schema::SubagentStopCommandInput;

#[derive(Debug, Clone)]
pub struct StopRequest {
    pub session_id: ThreadId,
    pub turn_id: String,
    pub cwd: AbsolutePathBuf,
    pub transcript_path: Option<PathBuf>,
    pub model: String,
    pub permission_mode: String,
    pub stop_hook_active: bool,
    pub last_assistant_message: Option<String>,
    pub target: StopHookTarget,
}

#[derive(Debug, Clone)]
pub enum StopHookTarget {
    Stop,
    SubagentStop {
        agent_id: String,
        agent_type: String,
        agent_transcript_path: Option<PathBuf>,
    },
}

impl StopHookTarget {
    fn event_name(&self) -> HookEventName {
        match self {
            Self::Stop => HookEventName::Stop,
            Self::SubagentStop { .. } => HookEventName::SubagentStop,
        }
    }

    fn matcher_input(&self) -> Option<&str> {
        match self {
            Self::Stop => None,
            Self::SubagentStop { agent_type, .. } => Some(agent_type.as_str()),
        }
    }
}

#[derive(Debug, Default)]
pub struct StopOutcome {
    pub hook_events: Vec<HookCompletedEvent>,
    pub should_stop: bool,
    pub stop_reason: Option<String>,
    pub should_block: bool,
    pub block_reason: Option<String>,
    pub continuation_fragments: Vec<HookPromptFragment>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct StopHandlerData {
    should_stop: bool,
    stop_reason: Option<String>,
    should_block: bool,
    block_reason: Option<String>,
    continuation_fragments: Vec<HookPromptFragment>,
}

pub(crate) fn preview(
    handlers: &[ConfiguredHandler],
    request: &StopRequest,
    gate: &ScopedRunGate<'_>,
) -> Vec<HookRunSummary> {
    dispatcher::preview_handlers(
        handlers,
        gate,
        request.target.event_name(),
        request.target.matcher_input().as_slice(),
    )
}

pub(crate) async fn run(
    handlers: &[ConfiguredHandler],
    shell: &CommandShell,
    request: StopRequest,
    gate: &ScopedRunGate<'_>,
) -> StopOutcome {
    let matched = dispatcher::claim_handlers(
        handlers,
        gate,
        request.target.event_name(),
        request.target.matcher_input().as_slice(),
    );
    if matched.is_empty() {
        return StopOutcome::default();
    }

    let input_json = match request.target {
        StopHookTarget::Stop => {
            let input = StopCommandInput {
                session_id: request.session_id.to_string(),
                turn_id: request.turn_id.clone(),
                transcript_path: NullableString::from_path(request.transcript_path.clone()),
                cwd: request.cwd.display().to_string(),
                hook_event_name: "Stop".to_string(),
                model: request.model.clone(),
                permission_mode: request.permission_mode.clone(),
                stop_hook_active: request.stop_hook_active,
                last_assistant_message: NullableString::from_string(
                    request.last_assistant_message,
                ),
            };
            match serde_json::to_string(&input) {
                Ok(input_json) => input_json,
                Err(error) => {
                    return serialization_failure_outcome(
                        common::serialization_failure_hook_events(
                            matched,
                            Some(request.turn_id),
                            format!("failed to serialize stop hook input: {error}"),
                        ),
                    );
                }
            }
        }
        StopHookTarget::SubagentStop {
            agent_id,
            agent_type,
            agent_transcript_path,
        } => {
            let input = SubagentStopCommandInput {
                session_id: request.session_id.to_string(),
                turn_id: request.turn_id.clone(),
                transcript_path: NullableString::from_path(request.transcript_path.clone()),
                agent_transcript_path: NullableString::from_path(agent_transcript_path),
                cwd: request.cwd.display().to_string(),
                hook_event_name: "SubagentStop".to_string(),
                model: request.model.clone(),
                permission_mode: request.permission_mode.clone(),
                stop_hook_active: request.stop_hook_active,
                agent_id,
                agent_type,
                last_assistant_message: NullableString::from_string(
                    request.last_assistant_message,
                ),
            };
            match serde_json::to_string(&input) {
                Ok(input_json) => input_json,
                Err(error) => {
                    return serialization_failure_outcome(
                        common::serialization_failure_hook_events(
                            matched,
                            Some(request.turn_id),
                            format!("failed to serialize subagent stop hook input: {error}"),
                        ),
                    );
                }
            }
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

    let mut hook_events = Vec::with_capacity(results.len());
    let aggregate = aggregate_results(results.into_iter().map(|result| {
        hook_events.push(result.completed);
        result.data
    }));

    StopOutcome {
        hook_events,
        should_stop: aggregate.should_stop,
        stop_reason: aggregate.stop_reason,
        should_block: aggregate.should_block,
        block_reason: aggregate.block_reason,
        continuation_fragments: aggregate.continuation_fragments,
    }
}

fn parse_completed(
    handler: &ConfiguredHandler,
    run_result: CommandRunResult,
    turn_id: Option<String>,
) -> dispatcher::ParsedHandler<StopHandlerData> {
    let mut entries = Vec::new();
    let mut status = HookRunStatus::Completed;
    let mut should_stop = false;
    let mut stop_reason = None;
    let mut should_block = false;
    let mut block_reason = None;
    let mut continuation_prompt = None;
    let hook_event_name = match handler.event_name {
        HookEventName::Stop | HookEventName::SubagentStop => handler.event_name,
        event_name => {
            panic!("expected stop hook event, got {event_name:?}");
        }
    };

    match common::decision_output(&run_result) {
        Err(error) => status = common::record_failure(&mut entries, error),
        Ok(DecisionOutput::Unusable { message, entry }) => {
            // Unusable output cannot release a possible block. The diagnostic
            // is not an instruction and must not become a continuation fragment.
            status = HookRunStatus::Blocked;
            should_block = true;
            block_reason = Some(format!(
                "{hook_event_name:?} hook blocked completion because its output could not be used: {message}"
            ));
            entries.push(entry);
        }
        Ok(DecisionOutput::Stdout(stdout)) => {
            let parse: fn(&str) -> _ = match hook_event_name {
                HookEventName::Stop => output_parser::parse_stop,
                HookEventName::SubagentStop => output_parser::parse_subagent_stop,
                _ => unreachable!("validated stop hook event"),
            };
            match parse(stdout) {
                Ok(parsed) => {
                    common::append_system_message(&mut entries, parsed.universal.system_message);
                    if !parsed.universal.continue_processing {
                        status = HookRunStatus::Stopped;
                        should_stop = true;
                        stop_reason =
                            common::append_stop(&mut entries, parsed.universal.stop_reason);
                    } else {
                        match parsed.decision {
                            BlockDecision::NoDecision(_) => {}
                            BlockDecision::Invalid(reason) => {
                                status = common::record_failure(&mut entries, reason);
                            }
                            BlockDecision::Block(reason) => {
                                let reason = reason.trim().to_string();
                                status = HookRunStatus::Blocked;
                                should_block = true;
                                block_reason = Some(reason.clone());
                                continuation_prompt = Some(reason.clone());
                                entries.push(HookOutputEntry {
                                    kind: HookOutputEntryKind::Feedback,
                                    text: reason,
                                });
                            }
                        }
                    }
                }
                Err(OutputParseError::Empty) => {}
                Err(error) => {
                    status = common::record_parse_failure(&mut entries, handler.event_name, &error);
                }
            }
        }
        Ok(DecisionOutput::Block(reason)) => {
            status = HookRunStatus::Blocked;
            should_block = true;
            if let Some(reason) = reason {
                block_reason = Some(reason.clone());
                continuation_prompt = Some(reason.clone());
                entries.push(HookOutputEntry {
                    kind: HookOutputEntryKind::Feedback,
                    text: reason,
                });
            } else {
                let reason = format!(
                    "{hook_event_name:?} hook exited with code 2 but did not write a continuation prompt to stderr"
                );
                block_reason = Some(reason.clone());
                entries.push(HookOutputEntry {
                    kind: HookOutputEntryKind::Error,
                    text: reason,
                });
            }
        }
    }

    let completed = dispatcher::completed_event(handler, &run_result, turn_id, status, entries);
    let continuation_fragments = continuation_prompt
        .map(|prompt| {
            vec![HookPromptFragment::from_single_hook(
                prompt,
                completed.run.id.clone(),
            )]
        })
        .unwrap_or_default();

    dispatcher::ParsedHandler {
        completed,
        data: StopHandlerData {
            should_stop,
            stop_reason,
            should_block,
            block_reason,
            continuation_fragments,
        },
    }
}

fn aggregate_results(results: impl IntoIterator<Item = StopHandlerData>) -> StopHandlerData {
    let mut aggregate = StopHandlerData::default();
    let mut reasons = Vec::new();
    for result in results {
        aggregate.should_stop |= result.should_stop;
        if aggregate.stop_reason.is_none() {
            aggregate.stop_reason = result.stop_reason;
        }
        aggregate.should_block |= result.should_block;
        if let Some(reason) = result.block_reason {
            reasons.push(reason);
        }
        if result.should_block {
            aggregate.continuation_fragments.extend(result.continuation_fragments);
        }
    }
    if aggregate.should_stop || !aggregate.should_block {
        aggregate.should_block = false;
        aggregate.continuation_fragments = Vec::new();
    } else {
        aggregate.block_reason = if reasons.len() == 1 {
            reasons.pop()
        } else {
            common::join_text_chunks(reasons)
        };
    }
    aggregate
}

fn serialization_failure_outcome(hook_events: Vec<HookCompletedEvent>) -> StopOutcome {
    StopOutcome {
        hook_events,
        ..Default::default()
    }
}
