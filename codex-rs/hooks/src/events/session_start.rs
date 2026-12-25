use std::path::PathBuf;

use codex_protocol::ThreadId;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookRunStatus;
use codex_protocol::protocol::HookRunSummary;
use codex_utils_absolute_path::AbsolutePathBuf;

use super::common;
use crate::events::added_context::ContextInjectingHandlerData;
use crate::events::added_context::ContextInjectingHookOutcome;
use crate::engine::CommandShell;
use crate::engine::ConfiguredHandler;
use crate::engine::ScopedRunGate;
use crate::engine::command_runner::CommandRunResult;
use crate::engine::dispatcher;
use crate::engine::output_parser;
use crate::engine::output_parser::OutputParseError;
use crate::schema::NullableString;
use crate::schema::SessionStartCommandInput;
use crate::schema::SubagentStartCommandInput;

#[derive(Debug, Clone, Copy)]
pub enum SessionStartSource {
    Startup,
    Resume,
    Clear,
    Compact,
}

impl SessionStartSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::Resume => "resume",
            Self::Clear => "clear",
            Self::Compact => "compact",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionStartRequest {
    pub session_id: ThreadId,
    pub cwd: AbsolutePathBuf,
    pub transcript_path: Option<PathBuf>,
    pub model: String,
    pub permission_mode: String,
    pub target: StartHookTarget,
}

impl SessionStartRequest {
    /// Returns the turn that scopes `once_per` limits: a subagent start carries
    /// its own turn, while a session start uses the dispatching turn.
    pub(crate) fn scope_turn_id<'a>(&'a self, turn_id: Option<&'a str>) -> &'a str {
        match &self.target {
            StartHookTarget::SessionStart { .. } => turn_id.unwrap_or_default(),
            StartHookTarget::SubagentStart { turn_id, .. } => turn_id,
        }
    }
}

#[derive(Debug, Clone)]
pub enum StartHookTarget {
    SessionStart {
        source: SessionStartSource,
    },
    SubagentStart {
        turn_id: String,
        agent_id: String,
        agent_type: String,
    },
}

impl StartHookTarget {
    fn event_name(&self) -> HookEventName {
        match self {
            Self::SessionStart { .. } => HookEventName::SessionStart,
            Self::SubagentStart { .. } => HookEventName::SubagentStart,
        }
    }

    fn matcher_input(&self) -> &str {
        match self {
            Self::SessionStart { source } => source.as_str(),
            Self::SubagentStart { agent_type, .. } => agent_type.as_str(),
        }
    }
}

pub(crate) fn preview(
    handlers: &[ConfiguredHandler],
    request: &SessionStartRequest,
    gate: &ScopedRunGate<'_>,
) -> Vec<HookRunSummary> {
    dispatcher::preview_handlers(
        handlers,
        gate,
        request.target.event_name(),
        &[request.target.matcher_input()],
    )
}

pub(crate) async fn run(
    handlers: &[ConfiguredHandler],
    shell: &CommandShell,
    request: SessionStartRequest,
    turn_id: Option<String>,
    gate: &ScopedRunGate<'_>,
) -> ContextInjectingHookOutcome {
    let matched = dispatcher::claim_handlers(
        handlers,
        gate,
        request.target.event_name(),
        &[request.target.matcher_input()],
    );
    if matched.is_empty() {
        return ContextInjectingHookOutcome::default();
    }

    let (input_json, turn_id) = match request.target {
        StartHookTarget::SessionStart { source } => {
            let input_json = match serde_json::to_string(&SessionStartCommandInput::new(
                request.session_id.to_string(),
                request.transcript_path.clone(),
                request.cwd.display().to_string(),
                request.model.clone(),
                request.permission_mode.clone(),
                source,
            )) {
                Ok(input_json) => input_json,
                Err(error) => {
                    return ContextInjectingHookOutcome::from_serialization_failure(
                        common::serialization_failure_hook_events(
                            matched,
                            turn_id,
                            format!("failed to serialize session start hook input: {error}"),
                        ),
                    );
                }
            };
            (input_json, turn_id)
        }
        StartHookTarget::SubagentStart {
            turn_id: subagent_turn_id,
            agent_id,
            agent_type,
        } => {
            let input = SubagentStartCommandInput {
                session_id: request.session_id.to_string(),
                turn_id: subagent_turn_id.clone(),
                transcript_path: NullableString::from_path(request.transcript_path.clone()),
                cwd: request.cwd.display().to_string(),
                hook_event_name: HookEventName::SubagentStart.into(),
                model: request.model.clone(),
                permission_mode: request.permission_mode.clone(),
                agent_id,
                agent_type,
            };
            let input_json = match serde_json::to_string(&input) {
                Ok(input_json) => input_json,
                Err(error) => {
                    return ContextInjectingHookOutcome::from_serialization_failure(
                        common::serialization_failure_hook_events(
                            matched,
                            Some(subagent_turn_id),
                            format!("failed to serialize subagent start hook input: {error}"),
                        ),
                    );
                }
            };
            (input_json, Some(subagent_turn_id))
        }
    };

    let results = dispatcher::execute_handlers(
        shell,
        matched,
        input_json,
        request.cwd.as_path(),
        turn_id,
        parse_completed,
    )
    .await;

    ContextInjectingHookOutcome::from_results(results)
}

/// Interprets completed `SessionStart` and `SubagentStart` hook runs.
///
/// The two events have different input payloads but share most output
/// handling: hook JSON can emit warnings/context, invalid JSON-looking stdout
/// fails, and plain stdout becomes model context. Only `SessionStart` honors
/// `continue:false`; `SubagentStart` stays context-injection-only.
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

    match common::command_output(&run_result) {
        Err(error) => status = common::record_failure(&mut entries, error),
        Ok(stdout) => {
            let parse: fn(&str) -> _ = match handler.event_name {
                HookEventName::SessionStart => output_parser::parse_session_start,
                HookEventName::SubagentStart => output_parser::parse_subagent_start,
                event_name => panic!("expected start hook event, got {event_name:?}"),
            };
            match parse(stdout) {
                Ok(parsed) => {
                    common::append_system_message(&mut entries, parsed.universal.system_message);
                    if let Some(additional_context) = parsed.additional_context {
                        common::append_additional_context(
                            &mut entries,
                            &mut additional_contexts_for_model,
                            additional_context,
                        );
                    }
                    if handler.event_name == HookEventName::SessionStart
                        && !parsed.universal.continue_processing
                    {
                        status = HookRunStatus::Stopped;
                        should_stop = true;
                        stop_reason =
                            common::append_stop(&mut entries, parsed.universal.stop_reason);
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
