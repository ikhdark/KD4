//! Owns the start and end item of a unified exec command.

use codex_code_mode::command_outcome::CommandExit;
use codex_code_mode::command_outcome::CommandResult as CommandVerdict;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::items::CommandExecutionItem;
use codex_protocol::items::CommandExecutionOutputMetadata;
use codex_protocol::items::CommandExecutionStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::parse_command::ParsedCommand;
use codex_protocol::protocol::ExecCommandSource;
use codex_shell_command::parse_command::parse_command;
use codex_shell_command::parse_command::parse_command_with_path_rebase;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;

use super::ToolEventCtx;
use super::command_effects::account_command_effects;
use crate::session::BackgroundCommandAppendReceipt;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::context::ToolCallSource;
use crate::tools::tool_dispatch_trace::active_tool_dispatch_timing;

pub(crate) struct CommandEvents<'a> {
    pub ctx: ToolEventCtx<'a>,
    pub source: &'a ToolCallSource,
    /// Without one, the active dispatch identifies the command.
    pub execution_id: Option<&'a str>,
    pub environment: Option<&'a TurnEnvironment>,
    pub command: &'a [String],
    pub cwd: &'a PathUri,
    pub process_id: u32,
}

pub(crate) struct CommandResult<'a> {
    pub output: ExecToolCallOutput,
    /// The exit that was observed. `output` cannot say that there was none.
    pub exit_code: Option<i32>,
    pub formatted_output: String,
    pub metadata: &'a CommandExecutionOutputMetadata,
}

impl CommandResult<'_> {
    fn status(&self) -> CommandExecutionStatus {
        let metadata = self.metadata;
        // A shutdown acknowledgment settles control, not the command,
        // even if the root exited zero before descendants stopped.
        let settled = metadata.shutdown.is_none() && metadata.failure_cause.is_none();
        let exit = CommandExit::classify(
            self.exit_code.map(i64::from),
            metadata.search_no_match,
            metadata.outcome.as_deref().and_then(CommandVerdict::from_wire),
        );
        if settled && exit.success() == Some(true) {
            CommandExecutionStatus::Completed
        } else {
            CommandExecutionStatus::Failed
        }
    }
}

impl CommandEvents<'_> {
    pub fn started_item(&self) -> TurnItem {
        TurnItem::CommandExecution(self.item())
    }

    fn item(&self) -> CommandExecutionItem {
        let (parent_call_id, parent_cell_id, runtime_tool_call_id) = match self.source {
            ToolCallSource::Direct => (None, None, None),
            ToolCallSource::CodeMode { cell_id, parent_call_id, runtime_tool_call_id, .. } => (
                parent_call_id.clone(),
                Some(cell_id.clone()),
                Some(runtime_tool_call_id.clone()),
            ),
        };
        CommandExecutionItem {
            environment: self.environment.map(TurnEnvironment::provenance),
            output_metadata: None,
            id: self.ctx.call_id.to_string(),
            process_id: Some(self.process_id.to_string()),
            parent_call_id,
            parent_cell_id,
            runtime_tool_call_id,
            execution_id: self.execution_id.map(str::to_owned).or_else(|| {
                active_tool_dispatch_timing().map(|timing| timing.execution_id().0.clone())
            }),
            command: self.command.to_vec(),
            cwd: self.cwd.clone(),
            parsed_cmd: parse_command_for_path_uri(self.command, self.cwd),
            source: ExecCommandSource::UnifiedExecStartup,
            interaction_input: None,
            status: CommandExecutionStatus::InProgress,
            stdout: None,
            stderr: None,
            aggregated_output: None,
            exit_code: None,
            duration: None,
            formatted_output: None,
        }
    }

    /// Reports how the append of the end went through `record_append`.
    pub async fn ended(
        &self,
        result: CommandResult<'_>,
        record_append: &(dyn Fn(BackgroundCommandAppendReceipt) + Sync),
    ) {
        // Command outputs are not a file-change inventory. Keep caches conservative
        // independently of the argv classification used only for request reporting.
        account_command_effects(self).await;
        let status = result.status();
        let output = result.output;
        let item = TurnItem::CommandExecution(CommandExecutionItem {
            output_metadata: Some(result.metadata.clone()),
            status,
            stdout: Some(output.stdout.text),
            stderr: Some(output.stderr.text),
            aggregated_output: Some(output.aggregated_output.text),
            exit_code: result.exit_code,
            duration: Some(output.duration),
            formatted_output: Some(result.formatted_output),
            ..self.item()
        });
        self.ctx.session
            .emit_background_command_completed(self.ctx.turn, item, record_append)
            .await;
    }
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
