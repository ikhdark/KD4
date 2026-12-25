use crate::tools::tool_dispatch_trace::active_tool_dispatch_timing;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::CommandExecutionItem;
use codex_protocol::items::CommandExecutionStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::parse_command::ParsedCommand;
use codex_protocol::protocol::ExecCommandSource;
use codex_protocol::protocol::ExecCommandStatus;
use codex_utils_path_uri::PathUri;
use std::time::Duration;

use super::super::format_exec_output_str;
use super::ToolEventCtx;
use super::ToolEventFailure;
use super::ToolEventStage;
use codex_shell_command::parse_command::parse_command;
use codex_shell_command::parse_command::parse_command_with_path_rebase;
use codex_utils_path_uri::PathConvention;
use crate::tools::events::command_effects::account_command_effects;

pub(super) fn exec_command_begin_item(
    ctx: ToolEventCtx<'_>,
    command: &[String],
    cwd: &PathUri,
    parsed_cmd: &[ParsedCommand],
    source: ExecCommandSource,
    interaction_input: Option<String>,
    process_id: Option<&str>,
) -> CommandExecutionItem {
    CommandExecutionItem {
        environment: ctx
            .patch_environment
            .map(super::super::super::session::turn_context::TurnEnvironment::provenance),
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
    }
}

pub(super) struct ExecCommandInput<'a> {
    pub(super) command: &'a [String],
    pub(super) cwd: &'a PathUri,
    parsed_cmd: &'a [ParsedCommand],
    source: ExecCommandSource,
    interaction_input: Option<&'a str>,
    process_id: Option<&'a str>,
}

impl<'a> ExecCommandInput<'a> {
    pub(super) fn new(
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

pub(super) async fn emit_exec_stage(
    ctx: ToolEventCtx<'_>,
    exec_input: ExecCommandInput<'_>,
    stage: ToolEventStage<'_>,
) -> CodexResult<()> {
    let failed = matches!(&stage, ToolEventStage::Failure(_))
        || ctx
            .output_metadata
            .is_some_and(|metadata| {
                // A shutdown acknowledgment settles control, not the command,
                // even if the root exited zero before descendants stopped.
                metadata.shutdown.is_some()
                    || metadata.failure_cause.is_some()
                    || metadata.sandbox_denied == Some(true)
            });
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
                status: if !failed && !output.timed_out
                    && codex_code_mode::command_outcome::CommandExit::classify(
                        exit_code.map(i64::from),
                        ctx.output_metadata.is_some_and(|metadata| metadata.search_no_match),
                        ctx.output_metadata.and_then(|metadata| metadata.outcome.as_deref())
                            .and_then(codex_code_mode::command_outcome::CommandResult::from_wire),
                    ).success() == Some(true)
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
    account_command_effects(ctx, &exec_input, execution_possible).await;
    let item = TurnItem::CommandExecution(CommandExecutionItem {
        output_metadata: ctx.output_metadata.cloned(),
        status: exec_result.status.into(),
        stdout: Some(exec_result.stdout),
        stderr: Some(exec_result.stderr),
        aggregated_output: Some(exec_result.aggregated_output),
        exit_code: exec_result.exit_code,
        duration: Some(exec_result.duration),
        formatted_output: Some(exec_result.formatted_output),
        ..exec_command_begin_item(
            ctx,
            exec_input.command,
            exec_input.cwd,
            exec_input.parsed_cmd,
            exec_input.source,
            exec_input.interaction_input.map(str::to_owned),
            exec_input.process_id,
        )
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

pub(crate) async fn emit_exec_command_begin(
    ctx: ToolEventCtx<'_>,
    command: &[String],
    cwd: &PathUri,
    parsed_cmd: &[ParsedCommand],
    source: ExecCommandSource,
    interaction_input: Option<String>,
    process_id: Option<&str>,
) {
    let item = TurnItem::CommandExecution(exec_command_begin_item(
        ctx, command, cwd, parsed_cmd, source, interaction_input, process_id,
    ));
    ctx.session.emit_turn_item_started(ctx.turn, &item).await;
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
