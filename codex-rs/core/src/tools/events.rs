use crate::FunctionCallError;
use crate::session::BackgroundCommandAppendReceipt;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolCallSource;
use crate::tools::sandboxing::ToolError;
use crate::tools::tool_dispatch_trace::active_tool_dispatch_timing;
use codex_apply_patch::AppliedPatchDelta;
use codex_command_analysis::command_mutation::CommandMutation;
use codex_command_analysis::command_mutation::command_mutation;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::error::SandboxErr;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::items::CommandExecutionItem;
use codex_protocol::items::CommandExecutionStatus;
use codex_protocol::items::FileChangeItem;
use codex_protocol::items::TurnItem;
use codex_protocol::parse_command::ParsedCommand;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandSource;
use codex_protocol::protocol::ExecCommandStatus;
use codex_protocol::protocol::FileChange;
use codex_protocol::protocol::PatchApplyStatus;
use codex_protocol::protocol::TurnDiffEvent;
use codex_shell_command::parse_command::parse_command;
use codex_shell_command::parse_command::parse_command_with_path_rebase;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use codex_utils_string::truncate_middle_with_token_budget;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use super::format_exec_output_str;

const REJECTION_OUTPUT_MAX_TOKENS: usize = 900;

#[derive(Clone, Copy)]
pub(crate) struct ToolEventCtx<'a> {
    patch_environment: Option<&'a crate::session::turn_context::TurnEnvironment>,
    pub session: &'a Session,
    pub turn: &'a TurnContext,
    pub call_id: &'a str,
    pub turn_diff_tracker: Option<&'a SharedTurnDiffTracker>,
    pub parent_call_id: Option<&'a str>,
    pub parent_cell_id: Option<&'a str>,
    pub runtime_tool_call_id: Option<&'a str>,
    pub execution_id: Option<&'a str>,
    pub observed_exit_code: Option<Option<i32>>,
    legacy_shell_search_no_match: bool,
    pub output_metadata: Option<&'a codex_protocol::items::CommandExecutionOutputMetadata>,
    pub record_background_append: Option<&'a (dyn Fn(BackgroundCommandAppendReceipt) + Sync)>,
}

impl<'a> ToolEventCtx<'a> {
    pub fn new(
        session: &'a Session,
        turn: &'a TurnContext,
        call_id: &'a str,
        turn_diff_tracker: Option<&'a SharedTurnDiffTracker>,
    ) -> Self {
        Self {
            session,
            turn,
            call_id,
            turn_diff_tracker,
            patch_environment: None,
            parent_call_id: None,
            parent_cell_id: None,
            runtime_tool_call_id: None,
            execution_id: None,
            observed_exit_code: None,
            legacy_shell_search_no_match: false,
            output_metadata: None,
            record_background_append: None,
        }
    }

    pub(super) fn with_legacy_shell_search_no_match(mut self, search_no_match: bool) -> Self {
        self.legacy_shell_search_no_match = search_no_match;
        self
    }

    pub fn with_call_source(mut self, source: &'a ToolCallSource) -> Self {
        if let ToolCallSource::CodeMode {
            cell_id,
            parent_call_id,
            runtime_tool_call_id,
            ..
        } = source
        {
            self.parent_call_id = parent_call_id.as_deref();
            self.parent_cell_id = Some(cell_id);
            self.runtime_tool_call_id = Some(runtime_tool_call_id);
        }
        self
    }
}

pub(crate) enum ToolEventStage<'a> {
    Begin,
    Success {
        output: ExecToolCallOutput,
        applied_patch_delta: Option<&'a AppliedPatchDelta>,
        formatted_output: Option<String>,
    },
    Failure(ToolEventFailure<'a>),
}

pub(crate) enum ToolEventFailure<'a> {
    Output {
        output: ExecToolCallOutput,
        formatted_output: Option<String>,
    },
    Message(String),
    PatchExecution {
        message: String,
        delta: Option<&'a AppliedPatchDelta>,
        output: Option<ExecToolCallOutput>,
    },
    Refused {
        message: String,
        permission_denied: bool,
        before_execution: bool,
        applied_patch_delta: Option<&'a AppliedPatchDelta>,
    },
}

enum TurnDiffTrackerUpdate<'a> {
    Track {
        environment_id: Option<String>,
        delta: &'a AppliedPatchDelta,
    },
    Invalidate,
    None,
}

fn tracker_update_for_known_delta<'a>(
    environment_id: Option<&str>,
    delta: &'a AppliedPatchDelta,
) -> TurnDiffTrackerUpdate<'a> {
    if delta.is_exact() && delta.is_empty() {
        TurnDiffTrackerUpdate::None
    } else {
        TurnDiffTrackerUpdate::Track {
            environment_id: environment_id.map(str::to_string),
            delta,
        }
    }
}

pub(crate) async fn emit_exec_command_begin(
    ctx: ToolEventCtx<'_>,
    command: &[String],
    cwd: &PathUri,
    parsed_cmd: &[ParsedCommand],
    source: ExecCommandSource,
    interaction_input: Option<String>,
    process_id: Option<&str>,
) {
    let item = exec_command_begin_item(
        ctx, command, cwd, parsed_cmd, source, interaction_input, process_id,
    );
    ctx.session.emit_turn_item_started(ctx.turn, &item).await;
}

fn exec_command_begin_item(
    ctx: ToolEventCtx<'_>,
    command: &[String],
    cwd: &PathUri,
    parsed_cmd: &[ParsedCommand],
    source: ExecCommandSource,
    interaction_input: Option<String>,
    process_id: Option<&str>,
) -> TurnItem {
    TurnItem::CommandExecution(CommandExecutionItem {
        environment: ctx
            .patch_environment
            .map(super::super::session::turn_context::TurnEnvironment::provenance),
        output_metadata: None,
        id: ctx.call_id.to_string(),
        process_id: process_id.map(str::to_owned),
        parent_call_id: ctx.parent_call_id.map(str::to_owned),
        parent_cell_id: ctx.parent_cell_id.map(str::to_owned),
        runtime_tool_call_id: ctx.runtime_tool_call_id.map(str::to_owned),
        execution_id: ctx.execution_id.map(str::to_owned).or_else(|| {
            active_tool_dispatch_timing().map(|timing| timing.execution_id().0.clone())
        }),
        command: command.to_vec(),
        cwd: cwd.clone(),
        parsed_cmd: parsed_cmd.to_vec(),
        source,
        interaction_input,
        status: CommandExecutionStatus::InProgress,
        stdout: None,
        stderr: None,
        aggregated_output: None,
        exit_code: None,
        duration: None,
        formatted_output: None,
    })
}
// Concrete, allocation-free emitter: avoid trait objects and boxed futures.
pub(crate) enum ToolEmitter {
    Shell {
        captured_environment: Option<crate::session::turn_context::TurnEnvironment>,
        command: Vec<String>,
        max_output_tokens: Option<usize>,
        model_command_text: Option<String>,
        cwd: PathUri,
        source: ExecCommandSource,
        parsed_cmd: Vec<ParsedCommand>,
    },
    ApplyPatch {
        changes: HashMap<PathBuf, FileChange>,
        auto_approved: bool,
        environment_id: Option<String>,
        captured_environment: Option<crate::session::turn_context::TurnEnvironment>,
    },
    UnifiedExec {
        captured_environment: Option<crate::session::turn_context::TurnEnvironment>,
        command: Vec<String>,
        model_command_text: Option<String>,
        cwd: PathUri,
        source: ExecCommandSource,
        parsed_cmd: Vec<ParsedCommand>,
        process_id: Option<String>,
    },
}

pub(crate) fn parse_command_for_path_uri(command: &[String], cwd: &PathUri) -> Vec<ParsedCommand> {
    if cwd.infer_path_convention() == Some(PathConvention::native()) {
        return parse_command(command);
    }
    // `PathBuf::join` would insert host separators into the executor's path.
    // Keep this display-only rebase in the executor's convention at each `cd`.
    parse_command_with_path_rebase(command, &|base, operand| {
        let base = cwd.join(base.to_str()?).ok()?;
        let path = base.join(operand.to_str()?).ok()?;
        Some(path.to_path_buf())
    })
}

impl ToolEmitter {
    pub fn shell(command: Vec<String>, cwd: AbsolutePathBuf, source: ExecCommandSource) -> Self {
        let parsed_cmd = parse_command(&command);
        Self::Shell {
            captured_environment: None,
            command,
            max_output_tokens: None,
            model_command_text: None,
            cwd: PathUri::from_abs_path(&cwd),
            source,
            parsed_cmd,
        }
    }

    pub fn apply_patch_for_environment(
        changes: HashMap<PathBuf, FileChange>,
        auto_approved: bool,
        environment_id: String,
    ) -> Self {
        Self::ApplyPatch {
            changes,
            auto_approved,
            environment_id: Some(environment_id),
            captured_environment: None,
        }
    }

    pub fn with_captured_environment(
        mut self,
        environment: &crate::session::turn_context::TurnEnvironment,
    ) -> Self {
        let (Self::ApplyPatch {
            captured_environment,
            ..
        }
        | Self::Shell {
            captured_environment,
            ..
        }
        | Self::UnifiedExec {
            captured_environment,
            ..
        }) = &mut self;
        *captured_environment = Some(environment.clone());
        self
    }

    pub fn unified_exec(
        command: &[String],
        cwd: PathUri,
        source: ExecCommandSource,
        process_id: Option<String>,
    ) -> Self {
        let parsed_cmd = parse_command_for_path_uri(command, &cwd);
        Self::UnifiedExec {
            captured_environment: None,
            command: command.to_vec(),
            model_command_text: None,
            cwd,
            source,
            parsed_cmd,
            process_id,
        }
    }

    pub fn with_max_output_tokens(mut self, requested_limit: Option<usize>) -> Self {
        if let Self::Shell {
            max_output_tokens, ..
        } = &mut self
        {
            *max_output_tokens = requested_limit;
        }
        self
    }

    pub fn with_model_command_text(mut self, command_text: String) -> Self {
        match &mut self {
            Self::Shell {
                model_command_text, ..
            }
            | Self::UnifiedExec {
                model_command_text, ..
            } => *model_command_text = Some(command_text),
            Self::ApplyPatch { .. } => {}
        }
        self
    }

    pub async fn emit<'a>(
        &'a self,
        mut ctx: ToolEventCtx<'a>,
        stage: ToolEventStage<'_>,
    ) -> CodexResult<()> {
        let (Self::ApplyPatch {
            captured_environment,
            ..
        }
        | Self::Shell {
            captured_environment,
            ..
        }
        | Self::UnifiedExec {
            captured_environment,
            ..
        }) = self;
        ctx.patch_environment = captured_environment.as_ref();
        match (self, stage) {
            (
                Self::Shell {
                    command,
                    cwd,
                    source,
                    parsed_cmd,
                    ..
                },
                stage,
            ) => {
                emit_exec_stage(
                    ctx,
                    ExecCommandInput::new(
                        command,
                        cwd,
                        parsed_cmd,
                        *source,
                        /*interaction_input*/ None,
                        /*process_id*/ None,
                    ),
                    stage,
                )
                .await?;
            }

            (
                Self::ApplyPatch {
                    changes,
                    auto_approved,
                    ..
                },
                ToolEventStage::Begin,
            ) => {
                ctx.session
                    .emit_turn_item_started(
                        ctx.turn,
                        &TurnItem::FileChange(FileChangeItem {
                            effects: None,
                            environment: ctx.patch_environment.map(
                                super::super::session::turn_context::TurnEnvironment::provenance,
                            ),
                            id: ctx.call_id.to_string(),
                            changes: changes.clone(),
                            status: None,
                            auto_approved: Some(*auto_approved),
                            stdout: None,
                            stderr: None,
                        }),
                    )
                    .await;
            }
            (
                Self::ApplyPatch {
                    changes,
                    environment_id,
                    ..
                },
                ToolEventStage::Success {
                    output,
                    applied_patch_delta,
                    ..
                },
            ) => {
                let status = if output.exit_code == 0 {
                    PatchApplyStatus::Completed
                } else {
                    PatchApplyStatus::Failed
                };
                let tracker_update = applied_patch_delta
                    .map(|delta| tracker_update_for_known_delta(environment_id.as_deref(), delta))
                    .unwrap_or(TurnDiffTrackerUpdate::Invalidate);
                emit_patch_end(
                    ctx,
                    changes.clone(),
                    output.stdout.text.clone(),
                    output.stderr.text.clone(),
                    status,
                    tracker_update,
                )
                .await?;
            }
            (
                Self::ApplyPatch {
                    changes,
                    ..
                },
                ToolEventStage::Failure(ToolEventFailure::Output { output, .. }),
            ) => {
                emit_patch_end(
                    ctx,
                    changes.clone(),
                    output.stdout.text.clone(),
                    output.stderr.text.clone(),
                    if output.exit_code == 0 {
                        PatchApplyStatus::Completed
                    } else {
                        PatchApplyStatus::Failed
                    },
                    TurnDiffTrackerUpdate::Invalidate,
                )
                .await?;
            }
            (
                Self::ApplyPatch { changes, environment_id, .. },
                ToolEventStage::Failure(ToolEventFailure::PatchExecution { message, delta, output }),
            ) => {
                emit_patch_end(
                    ctx,
                    changes.clone(),
                    output.as_ref().map_or_else(String::new, |value| value.stdout.text.clone()),
                    output.as_ref().map_or_else(|| message.clone(), |value| value.stderr.text.clone()),
                    PatchApplyStatus::Failed,
                    delta.map(|delta| tracker_update_for_known_delta(environment_id.as_deref(), delta))
                        .unwrap_or(TurnDiffTrackerUpdate::Invalidate),
                ).await?;
            }
            (
                Self::ApplyPatch {
                    changes,
                    ..
                },
                ToolEventStage::Failure(ToolEventFailure::Message(message)),
            ) => {
                emit_patch_end(
                    ctx,
                    changes.clone(),
                    String::new(),
                    (*message).to_string(),
                    PatchApplyStatus::Failed,
                    TurnDiffTrackerUpdate::None,
                )
                .await?;
            }
            (
                Self::ApplyPatch {
                    changes,
                    environment_id,
                    ..
                },
                ToolEventStage::Failure(ToolEventFailure::Refused {
                    message,
                    permission_denied,
                    before_execution,
                    applied_patch_delta,
                }),
            ) => {
                emit_patch_end(
                    ctx,
                    changes.clone(),
                    String::new(),
                    (*message).to_string(),
                    if permission_denied && before_execution {
                        PatchApplyStatus::Declined
                    } else {
                        PatchApplyStatus::Failed
                    },
                    applied_patch_delta
                        .map(|delta| {
                            tracker_update_for_known_delta(environment_id.as_deref(), delta)
                        })
                        .unwrap_or(if before_execution {
                            TurnDiffTrackerUpdate::None
                        } else {
                            TurnDiffTrackerUpdate::Invalidate
                        }),
                )
                .await?;
            }
            (
                Self::UnifiedExec {
                    command,
                    cwd,
                    source,
                    parsed_cmd,
                    process_id,
                    ..
                },
                stage,
            ) => {
                emit_exec_stage(
                    ctx,
                    ExecCommandInput::new(
                        command,
                        cwd,
                        parsed_cmd,
                        *source,
                        /*interaction_input*/ None,
                        process_id.as_deref(),
                    ),
                    stage,
                )
                .await?;
            }
        }
        Ok(())
    }

    pub async fn begin(&self, ctx: ToolEventCtx<'_>) -> CodexResult<()> {
        self.emit(ctx, ToolEventStage::Begin).await
    }

    pub(crate) fn unified_exec_startup_item<'a>(&'a self, mut ctx: ToolEventCtx<'a>) -> TurnItem {
        let Self::UnifiedExec {
            captured_environment,
            command,
            cwd,
            source,
            parsed_cmd,
            process_id,
            ..
        } = self
        else {
            unreachable!("only unified exec startup separates append from live delivery");
        };
        ctx.patch_environment = captured_environment.as_ref();
        exec_command_begin_item(
            ctx,
            command,
            cwd,
            parsed_cmd,
            *source,
            None,
            process_id.as_deref(),
        )
    }

    fn format_exec_output_for_model(
        &self,
        output: &ExecToolCallOutput,
        ctx: ToolEventCtx<'_>,
    ) -> String {
        let truncation_policy = ctx.turn.model_info.truncation_policy.into();
        let requested_limit = match self {
            Self::Shell {
                max_output_tokens, ..
            } => *max_output_tokens,
            _ => None,
        };
        match self {
            Self::Shell {
                command,
                model_command_text,
                ..
            }
            | Self::UnifiedExec {
                command,
                model_command_text,
                ..
            } => {
                let command_text = model_command_text
                    .as_deref()
                    .map(std::borrow::Cow::Borrowed)
                    .unwrap_or_else(|| std::borrow::Cow::Owned(command.join(" ")));
                let projected = super::project_exec_output_for_model_with_budget(
                    output,
                    truncation_policy,
                    requested_limit,
                    Some(&command_text),
                );
                projected.text
            }
            Self::ApplyPatch { .. } => {
                // Preserve the producer's complete edit summary. The registry
                // retains the canonical patch result before projecting it.
                super::build_content_with_timeout(output).into_owned()
            }
        }
    }

    pub async fn finish(
        &self,
        ctx: ToolEventCtx<'_>,
        out: Result<ExecToolCallOutput, ToolError>,
        applied_patch_delta: Option<&AppliedPatchDelta>,
    ) -> Result<String, FunctionCallError> {
        let execution_summary = match &out {
            Ok(output) => format!("Command completed with exit code {}.", output.exit_code),
            Err(_) => "The tool's execution outcome follows.".to_string(),
        };
        let (event, result) = match out {
            Ok(output) => {
                let content = self.format_exec_output_for_model(&output, ctx);
                let exit_code = output.exit_code;
                let event = ToolEventStage::Success {
                    output,
                    applied_patch_delta,
                    formatted_output: Some(content.clone()),
                };
                let result = if exit_code == 0
                    || (matches!(self, Self::Shell { .. })
                        && exit_code == 1 && ctx.legacy_shell_search_no_match)
                {
                    Ok(content)
                } else {
                    Err(FunctionCallError::RespondToModel(content))
                };
                (event, result)
            }
            Err(ToolError::Codex(CodexErr::Sandbox(
                SandboxErr::Timeout { output } | SandboxErr::Denied { output, .. },
            ))) => {
                let response = self.format_exec_output_for_model(&output, ctx);
                let event = match self {
                    Self::ApplyPatch { .. } => ToolEventStage::Failure(ToolEventFailure::PatchExecution {
                        message: response.clone(),
                        delta: applied_patch_delta,
                        output: Some(*output),
                    }),
                    _ => ToolEventStage::Failure(ToolEventFailure::Output {
                        output: *output,
                        formatted_output: Some(response.clone()),
                    }),
                };
                let result = Err(FunctionCallError::RespondToModel(response));
                (event, result)
            }
            Err(ToolError::Codex(err)) => {
                let message = format!("execution error: {err}");
                let message = self.bound_error_message(message);
                let event = ToolEventStage::Failure(if matches!(self, Self::ApplyPatch { .. }) {
                    ToolEventFailure::PatchExecution {
                        message: message.clone(),
                        delta: applied_patch_delta,
                        output: None,
                    }
                } else {
                    ToolEventFailure::Message(message.clone())
                });
                let result = Err(FunctionCallError::RespondToModel(message));
                (event, result)
            }
            Err(ToolError::Rejected(msg)) => {
                let bounded = self.bound_error_message(msg);
                let event =
                    if matches!(self, Self::ApplyPatch { .. }) && applied_patch_delta.is_some() {
                        ToolEventStage::Failure(ToolEventFailure::PatchExecution {
                            message: bounded.clone(),
                            delta: applied_patch_delta,
                            output: None,
                        })
                    } else {
                        ToolEventStage::Failure(ToolEventFailure::Message(bounded.clone()))
                    };
                let result = Err(FunctionCallError::RespondToModel(bounded));
                (event, result)
            }
            Err(ToolError::ApprovalRefused(mut failure)) => {
                let denied = failure.code == codex_protocol::tool_failure::ToolFailureCode::PermissionDenied;
                let display = match (failure.message.as_str(), self) {
                    ("rejected by user", Self::Shell { .. } | Self::UnifiedExec { .. }) =>
                        "exec command rejected by user".to_string(),
                    ("rejected by user", Self::ApplyPatch { .. }) => "patch rejected by user".to_string(),
                    _ => std::mem::take(&mut failure.message),
                };
                failure.message = self.bound_error_message(display);
                let before_execution = failure.execution_state
                    == codex_protocol::tool_failure::ToolExecutionState::NotStarted
                    && failure.effects == codex_protocol::tool_failure::ToolEffectsState::None;
                let event = ToolEventStage::Failure(ToolEventFailure::Refused {
                    message: failure.message.clone(),
                    permission_denied: denied,
                    before_execution,
                    applied_patch_delta,
                });
                (event, Err(FunctionCallError::Structured(failure)))
            }
            Err(ToolError::Denied(msg)) => {
                // Normalize common denial messages for exec tools so users see
                // a clear, consistent phrase.
                let normalized = if msg == "rejected by user" {
                    match self {
                        Self::Shell { .. } | Self::UnifiedExec { .. } => {
                            "exec command rejected by user".to_string()
                        }
                        Self::ApplyPatch { .. } => "patch rejected by user".to_string(),
                    }
                } else {
                    msg
                };
                let bounded = self.bound_error_message(normalized);
                let event = ToolEventStage::Failure(ToolEventFailure::Refused {
                    message: bounded.clone(),
                    permission_denied: true,
                    before_execution: false,
                    applied_patch_delta,
                });
                let result = Err(FunctionCallError::structured(
                    codex_protocol::tool_failure::ToolFailure::new(
                        codex_protocol::tool_failure::ToolFailureCode::PermissionDenied,
                        bounded,
                    ),
                ));
                (event, result)
            }
        };
        if let Err(error) = self.emit(ctx, event).await {
            let outcome = match &result {
                Ok(content) => content.as_str(),
                Err(FunctionCallError::RespondToModel(content)) => content.as_str(),
                Err(FunctionCallError::Structured(failure)) => failure.message.as_str(),
                _ => "The tool outcome was recorded in the completion event.",
            };
            return Err(FunctionCallError::Fatal(format!(
                "{execution_summary} Do not repeat completed effects.\n{outcome}\n\nTool-history persistence failed; continuation stopped because durability is unavailable: {error}"
            )));
        }
        result
    }

    fn bound_error_message(&self, message: String) -> String {
        if matches!(self, Self::ApplyPatch { .. }) {
            message
        } else {
            truncate_middle_with_token_budget(&message, REJECTION_OUTPUT_MAX_TOKENS).0
        }
    }
}

struct ExecCommandInput<'a> {
    command: &'a [String],
    cwd: &'a PathUri,
    parsed_cmd: &'a [ParsedCommand],
    source: ExecCommandSource,
    interaction_input: Option<&'a str>,
    process_id: Option<&'a str>,
}

impl<'a> ExecCommandInput<'a> {
    fn new(
        command: &'a [String],
        cwd: &'a PathUri,
        parsed_cmd: &'a [ParsedCommand],
        source: ExecCommandSource,
        interaction_input: Option<&'a str>,
        process_id: Option<&'a str>,
    ) -> Self {
        Self {
            command,
            cwd,
            parsed_cmd,
            source,
            interaction_input,
            process_id,
        }
    }
}

struct ExecCommandResult {
    stdout: String,
    stderr: String,
    aggregated_output: String,
    exit_code: Option<i32>,
    duration: Duration,
    formatted_output: String,
    status: ExecCommandStatus,
}



async fn emit_exec_stage(
    ctx: ToolEventCtx<'_>,
    exec_input: ExecCommandInput<'_>,
    stage: ToolEventStage<'_>,
) -> CodexResult<()> {
    let failed = matches!(&stage, ToolEventStage::Failure(_))
        || ctx
            .output_metadata
            .is_some_and(|metadata| metadata.failure_cause.is_some() || metadata.sandbox_denied == Some(true));
    match stage {
        ToolEventStage::Begin => {

            emit_exec_command_begin(
                ctx,
                exec_input.command,
                exec_input.cwd,
                exec_input.parsed_cmd,
                exec_input.source,
                exec_input.interaction_input.map(str::to_owned),
                exec_input.process_id,
            )
            .await;
        }
        ToolEventStage::Success {
            output,
            formatted_output,
            ..
        }
        | ToolEventStage::Failure(ToolEventFailure::Output {
            output,
            formatted_output,
        }) => {
            let exit_code = ctx.observed_exit_code.unwrap_or(Some(output.exit_code));
            let formatted_output = formatted_output.unwrap_or_else(|| {
                format_exec_output_str(&output, ctx.turn.model_info.truncation_policy.into())
            });
            let exec_result = ExecCommandResult {
                stdout: output.stdout.text,
                stderr: output.stderr.text,
                aggregated_output: output.aggregated_output.text,
                exit_code,
                duration: output.duration,
                formatted_output,
                status: if !failed
                    && !output.timed_out
                    && (exit_code == Some(0)
                        || (exit_code == Some(1) && ctx.legacy_shell_search_no_match)
                        || ctx
                            .output_metadata
                            .is_some_and(|metadata| metadata.search_no_match))
                {
                    ExecCommandStatus::Completed
                } else {
                    ExecCommandStatus::Failed
                },
            };
            emit_exec_end(ctx, exec_input, exec_result, true).await?;
        }
        ToolEventStage::Failure(
            ToolEventFailure::Message(message) | ToolEventFailure::PatchExecution { message, .. }
        ) => {
            let text = message.to_string();
            let exec_result = ExecCommandResult {
                stdout: String::new(),
                stderr: text.clone(),
                aggregated_output: text.clone(),
                exit_code: None,
                duration: Duration::ZERO,
                formatted_output: text,
                status: ExecCommandStatus::Failed,
            };
            emit_exec_end(ctx, exec_input, exec_result, true).await?;
        }
        ToolEventStage::Failure(ToolEventFailure::Refused { message, permission_denied, before_execution, .. }) => {
            let text = message.to_string();
            let exec_result = ExecCommandResult {
                stdout: String::new(),
                stderr: text.clone(),
                aggregated_output: text.clone(),
                exit_code: None,
                duration: Duration::ZERO,
                formatted_output: text,
                status: if permission_denied && before_execution {
                    ExecCommandStatus::Declined
                } else {
                    ExecCommandStatus::Failed
                },
            };
            emit_exec_end(ctx, exec_input, exec_result, !before_execution).await?;
        }
    }
    Ok(())
}

async fn emit_exec_end(
    ctx: ToolEventCtx<'_>,
    exec_input: ExecCommandInput<'_>,
    exec_result: ExecCommandResult,
    execution_possible: bool,
) -> CodexResult<()> {
    // Command outputs are not a file-change inventory. Keep caches conservative
    // independently of the argv classification used only for request reporting.
    if execution_possible {
        let mutation = command_mutation(exec_input.command, None);
        let classified_mutation = matches!(mutation, CommandMutation::KnownMutation { .. });
        let confined = crate::tools::runtimes::managed_write::covers_call(ctx.turn, ctx.call_id);
        if confined && exec_result.exit_code.is_some_and(|code| code != 0) {
            let stderr = exec_result.stderr.to_ascii_lowercase();
            if classified_mutation || stderr.contains("unauthorizedaccessexception") || stderr.contains("access is denied") {
                ctx.session.send_event(
                    ctx.turn,
                    EventMsg::Warning(codex_protocol::protocol::WarningEvent {
                        message: format!(
                            "Managed write boundary for command {}: the confined command failed. Unmediated writes to managed source are denied; use native apply_patch.",
                            ctx.call_id,
                        ),
                    }),
                ).await;
            }
        }
        if classified_mutation && !confined {
            // Shell effects are not a verified path/identity delta. Do not
            // guess destinations from argv or attribute existing drift to
            // this process. Keep stdout, exit codes and ownership unchanged.
            ctx.session.send_event(
                ctx.turn,
                EventMsg::Warning(codex_protocol::protocol::WarningEvent {
                    message: format!(
                        "Dependency reconciliation for command {}: the command may have changed operational state, but it supplied no authoritative before/after endpoints. References and dependent state are not certified.",
                        ctx.call_id,
                    ),
                }),
            ).await;
        }
        if let Some(tracker) = ctx.turn_diff_tracker {
            let (revision, may_have_mutated) = {
                let mut tracker = tracker.lock().await;
                let before = tracker.unproven_command_revision();
                tracker.record_command_execution(ctx.call_id, classified_mutation);
                (tracker.current_mutation_revision(), tracker.unproven_command_revision() != before)
            };
            if may_have_mutated {
                crate::session::turn::note_workspace_mutation(ctx.session, ctx.turn, revision).await;
                ctx.session.invalidate_tool_history_sources(None, Some(ctx.call_id)).await;
            }
            ctx.session.services.command_execution
                .invalidate_repository_revision(&ctx.turn.sub_id, revision).await;
        }
    }
    let item = TurnItem::CommandExecution(CommandExecutionItem {
        environment: ctx
            .patch_environment
            .map(super::super::session::turn_context::TurnEnvironment::provenance),
        id: ctx.call_id.to_string(),
        process_id: exec_input.process_id.map(str::to_owned),
        output_metadata: ctx.output_metadata.cloned(),
        parent_call_id: ctx.parent_call_id.map(str::to_owned),
        parent_cell_id: ctx.parent_cell_id.map(str::to_owned),
        runtime_tool_call_id: ctx.runtime_tool_call_id.map(str::to_owned),
        execution_id: ctx.execution_id.map(str::to_owned).or_else(|| {
            active_tool_dispatch_timing().map(|timing| timing.execution_id().0.clone())
        }),
        command: exec_input.command.to_vec(),
        cwd: exec_input.cwd.clone(),
        parsed_cmd: exec_input.parsed_cmd.to_vec(),
        source: exec_input.source,
        interaction_input: exec_input.interaction_input.map(str::to_owned),
        status: exec_result.status.into(),
        stdout: Some(exec_result.stdout),
        stderr: Some(exec_result.stderr),
        aggregated_output: Some(exec_result.aggregated_output),
        exit_code: exec_result.exit_code,
        duration: Some(exec_result.duration),
        formatted_output: Some(exec_result.formatted_output),
    });
    if let Some(record_append) = ctx.record_background_append {
        ctx.session
            .emit_background_command_completed(ctx.turn, item, record_append)
            .await;
    } else {
        ctx.session.emit_turn_item_completed(ctx.turn, item).await;
    }
    Ok(())
}


fn patch_effects(update: &TurnDiffTrackerUpdate<'_>) -> codex_protocol::items::FileChangeEffects {
    use codex_apply_patch::AppliedPatchFileChange;
    use codex_protocol::items::FileChangeEffect;
    let mut changes = Vec::new();
    if let TurnDiffTrackerUpdate::Track { delta, .. } = update {
        for change in delta.changes() {
            let path = change.path_uri().clone();
            match &change.change {
                AppliedPatchFileChange::Add { content, overwritten_content } => changes.push(FileChangeEffect {
                    path, before: overwritten_content.clone(), after: Some(content.clone()),
                }),
                AppliedPatchFileChange::Delete { content } => changes.push(FileChangeEffect {
                    path, before: Some(content.clone()), after: None,
                }),
                AppliedPatchFileChange::Update { old_content, new_content, overwritten_move_content, .. } => {
                    if let Some(destination) = change.move_path_uri() {
                        changes.push(FileChangeEffect { path: destination.clone(),
                            before: overwritten_move_content.clone(), after: Some(new_content.clone()) });
                        changes.push(FileChangeEffect { path, before: Some(old_content.clone()), after: None });
                    } else {
                        changes.push(FileChangeEffect { path, before: Some(old_content.clone()), after: Some(new_content.clone()) });
                    }
                }
            }
        }
    }
    let exact = match update {
        TurnDiffTrackerUpdate::Track { delta, .. } => delta.is_exact(),
        TurnDiffTrackerUpdate::None => true,
        TurnDiffTrackerUpdate::Invalidate => false,
    };
    codex_protocol::items::FileChangeEffects { changes, exact }
}

async fn emit_patch_end(
    ctx: ToolEventCtx<'_>,
    changes: HashMap<PathBuf, FileChange>,
    stdout: String,
    stderr: String,
    status: PatchApplyStatus,
    tracker_update: TurnDiffTrackerUpdate<'_>,
) -> CodexResult<()> {
    let effects = patch_effects(&tracker_update);
    let changed_paths = effects.changes.iter().filter(|change| change.before != change.after)
        .map(|change| change.path.to_path_buf()).collect::<std::collections::BTreeSet<_>>();
    if !effects.exact || !changed_paths.is_empty() {
        ctx.session.invalidate_tool_history_sources(
            effects.exact.then_some(changed_paths.clone()), Some(ctx.call_id),
        ).await;
    }
    if effects.exact {
        let changed_paths = changed_paths.into_iter().collect::<Vec<_>>();
        let environment = match &tracker_update {
            TurnDiffTrackerUpdate::Track { environment_id, .. } => environment_id.as_deref(),
            _ => None,
        }.or_else(|| ctx.patch_environment.map(|environment| environment.environment_id.as_str()))
            .unwrap_or(codex_exec_server::LOCAL_ENVIRONMENT_ID);
        ctx.turn.full_suite_budget.record_compilation_input_changes(environment, &changed_paths);
    }
    let local_delta = match &tracker_update {
        TurnDiffTrackerUpdate::Track { delta, .. }
            if ctx
                .patch_environment
                .is_some_and(|environment| !environment.environment.is_remote()) =>
        {
            Some(*delta)
        }
        _ => None,
    };
    // Prepare only immutable payload identities on the blocking pool. Publish
    // the journal entry at the existing completion boundary, without another
    // suspension between the completed item and the history update.
    let prepared_provenance = if let Some(delta) = local_delta.filter(|delta| !delta.is_empty()) {
        let delta = AppliedPatchDelta::clone(delta);
        Some(tokio::task::spawn_blocking(move || delta.prepare_change_provenance()).await)
    } else {
        None
    };
    ctx.session
        .emit_turn_item_completed(
            ctx.turn,
            TurnItem::FileChange(FileChangeItem {
                effects: Some(effects),
                environment: ctx
                    .patch_environment
                    .map(super::super::session::turn_context::TurnEnvironment::provenance),
                id: ctx.call_id.to_string(),
                changes,
                status: Some(status),
                auto_approved: None,
                stdout: Some(stdout),
                stderr: Some(stderr),
            }),
        )
        .await;

    match prepared_provenance {
        Some(Ok(record)) => record(Some(&ctx.session.thread_id().to_string()), Some(ctx.call_id)),
        Some(Err(error)) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Some(Err(_)) => codex_apply_patch::invalidate_change_ownership_hints(),
        None
            if matches!(&tracker_update, TurnDiffTrackerUpdate::Invalidate)
                || local_delta.is_some_and(|delta| !delta.is_exact()) =>
        {
            codex_apply_patch::invalidate_change_ownership_hints();
        }
        None => {}
    }
    if let Some(tracker) = ctx.turn_diff_tracker {
        let (unified_diff, invalidation_warning, mutation_revision) = {
            let mut guard = tracker.lock().await;
            let before = guard.current_mutation_revision();
            let unified_diff = match tracker_update {
                TurnDiffTrackerUpdate::Track {
                    environment_id,
                    delta,
                } => {
                    guard.track_delta_for_call(
                        environment_id.as_deref().unwrap_or_default(),
                        delta,
                        Some(ctx.call_id),
                        Some(&ctx.session.thread_id().to_string()),
                    );
                    guard.take_unified_diff_if_changed()
                }
                TurnDiffTrackerUpdate::Invalidate => {
                    guard.record_invalidation_cause(serde_json::json!({
                        "call_id": ctx.call_id, "tool": "apply_patch",
                        "mutation_class": "unknown_patch_mutation",
                    }));
                    guard.record_unknown_mutation();
                    guard.take_unified_diff_if_changed()
                }
                TurnDiffTrackerUpdate::None => None,
            };
            (
                unified_diff,
                guard.take_invalidation_warning(),
                (guard.current_mutation_revision() != before).then(|| guard.current_mutation_revision()),
            )
        };
        if let Some(revision) = mutation_revision {
            crate::session::turn::note_workspace_mutation(ctx.session, ctx.turn, revision).await;
        }
        if let Some(message) = invalidation_warning {
            ctx.session
                .send_event(
                    ctx.turn,
                    EventMsg::Warning(codex_protocol::protocol::WarningEvent {
                        message: message.to_string(),
                    }),
                )
                .await;
        }
        if let Some(unified_diff) = unified_diff {
            ctx.session
                .send_event(ctx.turn, EventMsg::TurnDiff(TurnDiffEvent { unified_diff }))
                .await;
        }
    }
    Ok(())
}


