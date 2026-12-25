//! ToolEmitter: which event each stage of a tool produces.

mod command;
mod command_effects;
mod patch;
mod turn_diff;

use crate::FunctionCallError;
use crate::session::BackgroundCommandAppendReceipt;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolCallSource;
use crate::tools::sandboxing::ToolError;
use codex_apply_patch::AppliedPatchDelta;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::error::SandboxErr;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::items::FileChangeItem;
use codex_protocol::items::TurnItem;
use codex_protocol::parse_command::ParsedCommand;
use codex_protocol::protocol::ExecCommandSource;
use codex_protocol::protocol::FileChange;
use codex_protocol::protocol::PatchApplyStatus;
use codex_utils_path_uri::PathUri;
use codex_utils_string::truncate_middle_with_token_budget;
use std::collections::HashMap;
use std::path::PathBuf;

use command::emit_exec_stage;
use command::exec_command_begin_item;
use command::ExecCommandInput;
pub(crate) use command::parse_command_for_path_uri;
use patch::TurnDiffTrackerUpdate;
use patch::emit_patch_end;
use patch::tracker_update_for_known_delta;

const REJECTION_OUTPUT_MAX_TOKENS: usize = 900;

#[derive(Clone, Copy)]
pub(crate) struct ToolEventCtx<'a> {
    patch_environment: Option<&'a crate::session::turn_context::TurnEnvironment>,
    pub(super) workspace_bridges: &'a [crate::tools::handlers::workspace::Bridge],
    pub session: &'a Session,
    pub turn: &'a TurnContext,
    pub call_id: &'a str,
    pub turn_diff_tracker: Option<&'a SharedTurnDiffTracker>,
    pub parent_call_id: Option<&'a str>,
    pub parent_cell_id: Option<&'a str>,
    pub runtime_tool_call_id: Option<&'a str>,
    pub execution_id: Option<&'a str>,
    pub observed_exit_code: Option<Option<i32>>,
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
            workspace_bridges: &[],
            parent_call_id: None,
            parent_cell_id: None,
            runtime_tool_call_id: None,
            execution_id: None,
            observed_exit_code: None,
            output_metadata: None,
            record_background_append: None,
        }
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

// Concrete, allocation-free emitter: avoid trait objects and boxed futures.
pub(crate) enum ToolEmitter {
    ApplyPatch {
        changes: HashMap<PathBuf, FileChange>,
        auto_approved: bool,
        environment_id: Option<String>,
        captured_environment: Option<crate::session::turn_context::TurnEnvironment>,
    },
    UnifiedExec {
        captured_environment: Option<crate::session::turn_context::TurnEnvironment>,
        command: Vec<String>,
        cwd: PathUri,
        source: ExecCommandSource,
        parsed_cmd: Vec<ParsedCommand>,
        process_id: Option<String>,
    },
}

impl ToolEmitter {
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
            cwd,
            source,
            parsed_cmd,
            process_id,
        }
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
        | Self::UnifiedExec {
            captured_environment,
            ..
        }) = self;
        ctx.patch_environment = captured_environment.as_ref();
        match (self, stage) {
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
        TurnItem::CommandExecution(exec_command_begin_item(
            ctx,
            command,
            cwd,
            parsed_cmd,
            *source,
            None,
            process_id.as_deref(),
        ))
    }

    fn format_exec_output_for_model(
        &self,
        output: &ExecToolCallOutput,
        ctx: ToolEventCtx<'_>,
    ) -> String {
        let truncation_policy = ctx.turn.model_info.truncation_policy.into();
        match self {
            Self::UnifiedExec { command, .. } => {
                let command_text = command.join(" ");
                let projected = super::project_exec_output_for_model_with_budget(
                    output,
                    truncation_policy,
                    /*requested_limit*/ None,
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
        let refusal = |mut failure: Box<codex_protocol::tool_failure::ToolFailure>| {
            let denied = failure.code == codex_protocol::tool_failure::ToolFailureCode::PermissionDenied;
            let display = match (failure.message.as_str(), self) {
                ("rejected by user", Self::UnifiedExec { .. }) =>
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
                let result = if exit_code == 0 {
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
            Err(ToolError::ApprovalRefused(failure)) => refusal(failure),
            // Execution-path denials have unknown effects, unlike a refusal
            // certified by the approval owner before the attempt.
            Err(ToolError::Denied(message)) => refusal(Box::new(
                codex_protocol::tool_failure::ToolFailure::new(
                    codex_protocol::tool_failure::ToolFailureCode::PermissionDenied,
                    message,
                ),
            )),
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
