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
use crate::engine::CommandShell;
use crate::engine::ConfiguredHandler;
use crate::engine::ScopedRunGate;
use crate::engine::command_runner::CommandRunResult;
use crate::engine::dispatcher;
use crate::engine::output_parser;
use crate::engine::output_parser::OutputParseError;
use crate::schema::InterruptCommandInput;
use crate::schema::NullableString;

#[derive(Debug, Clone)]
pub struct InterruptRequest {
    pub session_id: ThreadId,
    pub turn_id: String,
    pub cwd: AbsolutePathBuf,
    pub transcript_path: Option<PathBuf>,
    pub model: String,
    pub permission_mode: String,
}

#[derive(Debug, Default)]
pub struct InterruptOutcome {
    pub hook_events: Vec<HookCompletedEvent>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct InterruptHandlerData;

pub(crate) fn preview(
    handlers: &[ConfiguredHandler],
    gate: &ScopedRunGate<'_>,
) -> Vec<HookRunSummary> {
    dispatcher::matching_handlers(
        handlers,
        HookEventName::Interrupt,
        /*matcher_input*/ None,
    )
    .filter(|handler| gate.admits(handler))
    .map(dispatcher::running_summary)
    .collect()
}

pub(crate) async fn run(
    handlers: &[ConfiguredHandler],
    shell: &CommandShell,
    request: InterruptRequest,
    gate: &ScopedRunGate<'_>,
) -> InterruptOutcome {
    let matched: Vec<_> = dispatcher::matching_handlers(
        handlers,
        HookEventName::Interrupt,
        /*matcher_input*/ None,
    )
    .filter_map(|handler| gate.claim(handler))
    .collect();
    if matched.is_empty() {
        return InterruptOutcome::default();
    }

    let InterruptRequest {
        session_id,
        turn_id,
        cwd,
        transcript_path,
        model,
        permission_mode,
    } = request;
    let input_json = match serde_json::to_string(&InterruptCommandInput {
        session_id: session_id.to_string(),
        turn_id: turn_id.clone(),
        transcript_path: NullableString::from_path(transcript_path),
        cwd: cwd.display().to_string(),
        hook_event_name: "Interrupt".to_string(),
        model,
        permission_mode,
    }) {
        Ok(input_json) => input_json,
        Err(error) => {
            return InterruptOutcome {
                hook_events: common::serialization_failure_hook_events(
                    matched,
                    Some(turn_id),
                    format!("failed to serialize interrupt hook input: {error}"),
                ),
            };
        }
    };

    let results = dispatcher::execute_handlers(
        shell,
        matched,
        input_json,
        cwd.as_path(),
        Some(turn_id),
        parse_completed,
    )
    .await;

    InterruptOutcome {
        hook_events: results.into_iter().map(|result| result.completed).collect(),
    }
}

fn parse_completed(
    handler: &ConfiguredHandler,
    run_result: CommandRunResult,
    turn_id: Option<String>,
) -> dispatcher::ParsedHandler<InterruptHandlerData> {
    let mut entries = Vec::new();
    let mut status = HookRunStatus::Completed;

    match run_result.error.as_deref() {
        Some(error) => {
            status = HookRunStatus::Failed;
            entries.push(HookOutputEntry {
                kind: HookOutputEntryKind::Error,
                text: common::command_failure_message(error, &run_result.stderr),
            });
        }
        None => match run_result.exit_code {
            Some(0) => match output_parser::parse_interrupt(&run_result.stdout) {
                Ok(parsed) => {
                    if let Some(system_message) = parsed.system_message {
                        entries.push(HookOutputEntry {
                            kind: HookOutputEntryKind::Warning,
                            text: system_message,
                        });
                    }
                }
                Err(OutputParseError::Empty) => {}
                Err(OutputParseError::NonJson) => {
                    status = HookRunStatus::Failed;
                    entries.push(HookOutputEntry {
                        kind: HookOutputEntryKind::Error,
                        text: "Interrupt hook returned non-JSON stdout".to_string(),
                    });
                }
                Err(error) => {
                    status = HookRunStatus::Failed;
                    entries.push(HookOutputEntry {
                        kind: HookOutputEntryKind::Error,
                        text: common::output_parse_error_message("Interrupt", &error),
                    });
                }
            },
            Some(exit_code) => {
                status = HookRunStatus::Failed;
                entries.push(HookOutputEntry {
                    kind: HookOutputEntryKind::Error,
                    text: common::exit_error_message(Some(exit_code), &run_result.stderr),
                });
            }
            None => {
                status = HookRunStatus::Failed;
                entries.push(HookOutputEntry {
                    kind: HookOutputEntryKind::Error,
                    text: common::exit_error_message(None, &run_result.stderr),
                });
            }
        },
    }

    let completed = HookCompletedEvent {
        turn_id,
        run: dispatcher::completed_summary(handler, &run_result, status, entries),
    };

    dispatcher::ParsedHandler {
        completed,
        data: InterruptHandlerData,
        completion_order: 0,
    }
}
