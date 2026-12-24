use std::path::PathBuf;

use codex_protocol::ThreadId;
use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookOutputEntry;
use codex_protocol::protocol::HookOutputEntryKind;
use codex_protocol::protocol::HookRunStatus;
use codex_protocol::protocol::HookRunSummary;
use codex_utils_absolute_path::AbsolutePathBuf;

use super::common;
use super::common::StatelessHookOutcome;
use crate::engine::CommandShell;
use crate::engine::ConfiguredHandler;
use crate::engine::ScopedRunGate;
use crate::engine::command_runner::CommandRunResult;
use crate::engine::dispatcher;
use crate::engine::output_parser;
use crate::engine::output_parser::OutputParseError;
use crate::schema::PostCompactCommandInput;
use crate::schema::PreCompactCommandInput;
use crate::schema::SubagentCommandInputFields;

#[derive(Debug, Clone)]
pub struct PreCompactRequest {
    pub session_id: ThreadId,
    pub turn_id: String,
    pub subagent: Option<common::SubagentHookContext>,
    pub cwd: AbsolutePathBuf,
    pub transcript_path: Option<PathBuf>,
    pub model: String,
    pub trigger: String,
}

#[derive(Debug, Clone)]
pub struct PostCompactRequest {
    pub session_id: ThreadId,
    pub turn_id: String,
    pub subagent: Option<common::SubagentHookContext>,
    pub cwd: AbsolutePathBuf,
    pub transcript_path: Option<PathBuf>,
    pub model: String,
    pub trigger: String,
}

pub(crate) enum CompactRequest<'a> {
    Pre(&'a PreCompactRequest),
    Post(&'a PostCompactRequest),
}

impl CompactRequest<'_> {
    fn selector(&self) -> (HookEventName, [&str; 1]) {
        match self {
            Self::Pre(request) => (HookEventName::PreCompact, [request.trigger.as_str()]),
            Self::Post(request) => (HookEventName::PostCompact, [request.trigger.as_str()]),
        }
    }

    pub(crate) fn preview(
        &self,
        handlers: &[ConfiguredHandler],
        gate: &ScopedRunGate<'_>,
    ) -> Vec<HookRunSummary> {
        let (event, triggers) = self.selector();
        dispatcher::preview_handlers(handlers, gate, event, &triggers)
    }

    pub(crate) async fn run(
        self,
        handlers: &[ConfiguredHandler],
        shell: &CommandShell,
        gate: &ScopedRunGate<'_>,
    ) -> StatelessHookOutcome {
        let (event, triggers) = self.selector();
        let matched = dispatcher::claim_handlers(handlers, gate, event, &triggers);
        if matched.is_empty() {
            return no_stop(Vec::new());
        }
        let (phase, cwd, turn_id, input) = match self {
            Self::Pre(r) => ("pre", &r.cwd, &r.turn_id, pre_command_input_json(r)),
            Self::Post(r) => ("post", &r.cwd, &r.turn_id, post_command_input_json(r)),
        };
        let input_json = match input {
            Ok(json) => json,
            Err(error) => {
                return no_stop(common::serialization_failure_hook_events(
                    matched,
                    Some(turn_id.clone()),
                    format!("failed to serialize {phase} compact hook input: {error}"),
                ));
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
        aggregate_results(results)
    }
}

fn pre_command_input_json(request: &PreCompactRequest) -> Result<String, serde_json::Error> {
    let subagent = SubagentCommandInputFields::from(request.subagent.as_ref());
    serde_json::to_string(&PreCompactCommandInput {
        session_id: request.session_id.to_string(),
        turn_id: request.turn_id.clone(),
        agent_id: subagent.agent_id,
        agent_type: subagent.agent_type,
        transcript_path: crate::schema::NullableString::from_path(request.transcript_path.clone()),
        cwd: request.cwd.display().to_string(),
        hook_event_name: HookEventName::PreCompact.into(),
        model: request.model.clone(),
        trigger: request.trigger.clone(),
    })
}

fn post_command_input_json(request: &PostCompactRequest) -> Result<String, serde_json::Error> {
    let subagent = SubagentCommandInputFields::from(request.subagent.as_ref());
    serde_json::to_string(&PostCompactCommandInput {
        session_id: request.session_id.to_string(),
        turn_id: request.turn_id.clone(),
        agent_id: subagent.agent_id,
        agent_type: subagent.agent_type,
        transcript_path: crate::schema::NullableString::from_path(request.transcript_path.clone()),
        cwd: request.cwd.display().to_string(),
        hook_event_name: HookEventName::PostCompact.into(),
        model: request.model.clone(),
        trigger: request.trigger.clone(),
    })
}

fn no_stop(hook_events: Vec<HookCompletedEvent>) -> StatelessHookOutcome {
    StatelessHookOutcome {
        hook_events,
        should_stop: false,
        stop_reason: None,
    }
}

fn aggregate_results(
    results: Vec<dispatcher::ParsedHandler<CompactHandlerData>>,
) -> StatelessHookOutcome {
    let should_stop = results.iter().any(|result| result.data.should_stop);
    let stop_reason = results
        .iter()
        .find_map(|result| result.data.stop_reason.clone());
    StatelessHookOutcome {
        hook_events: results.into_iter().map(|result| result.completed).collect(),
        should_stop,
        stop_reason,
    }
}

#[derive(Default)]
struct CompactHandlerData {
    should_stop: bool,
    stop_reason: Option<String>,
}

fn parse_completed(
    handler: &ConfiguredHandler,
    run_result: CommandRunResult,
    turn_id: Option<String>,
) -> dispatcher::ParsedHandler<CompactHandlerData> {
    let parse_output: fn(&str) -> _ = match handler.event_name {
        HookEventName::PreCompact => output_parser::parse_pre_compact,
        HookEventName::PostCompact => output_parser::parse_post_compact,
        event => panic!("expected compact hook event, got {event:?}"),
    };
    let event_label = handler.event_name.as_pascal_case_label();
    let mut entries = Vec::new();
    let mut status = HookRunStatus::Completed;
    let mut should_stop = false;
    let mut stop_reason = None;

    match common::command_output(&run_result) {
        Err(error) => status = common::record_failure(&mut entries, error),
        Ok(stdout) => match parse_output(stdout) {
            Ok(parsed) => {
                common::append_system_message(&mut entries, parsed.system_message);
                if !parsed.continue_processing {
                    status = HookRunStatus::Stopped;
                    should_stop = true;
                    stop_reason = parsed.stop_reason.clone();
                    entries.push(HookOutputEntry {
                        kind: HookOutputEntryKind::Stop,
                        text: parsed
                            .stop_reason
                            .unwrap_or_else(|| format!("{event_label} hook stopped execution")),
                    });
                }
            }
            Err(OutputParseError::Empty | OutputParseError::NonJson) => {}
            Err(error) => {
                status = common::record_parse_failure(&mut entries, handler.event_name, &error);
            }
        },
    }

    dispatcher::ParsedHandler {
        completed: dispatcher::completed_event(handler, &run_result, turn_id, status, entries),
        data: CompactHandlerData {
            should_stop,
            stop_reason,
        },
    }
}
