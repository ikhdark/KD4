//! Owns turning the process owner's launch result into the exec_command receipt.

use codex_command_analysis::command_shape::CommandInvocation;
use codex_protocol::protocol::ToolExecutionId;

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::tools::command_execution::CommandExecutionId;
use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::context::ExecCommandToolOutput;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolOutput;
use crate::tools::handlers::unified_exec::failure_output::nested_failure_return_bound;
use crate::tools::handlers::unified_exec::failure_output::preserve_durability_failure_output;
use crate::tools::source_path_repair::completion::Probe;
use crate::unified_exec::UnifiedExecContext;
use crate::unified_exec::UnifiedExecError;
use crate::validation::CommandValidation;
use crate::validation_task::ExecValidationOwner;

use super::launch_failure::exec_command_error_output;
use super::nested_failure;
use super::observed_receipt::observed_receipt;
use super::request::LaunchSite;
use super::sandbox_denial::finalize_sandbox_denial_artifact;
use super::sandbox_denial::sandbox_denial_receipt;

/// What every receipt of one launch is built from.
pub(super) struct LaunchedCommand<'a> {
    pub(super) context: &'a UnifiedExecContext,
    pub(super) site: &'a LaunchSite,
    pub(super) tracker: &'a SharedTurnDiffTracker,
    pub(super) command_invocation: CommandInvocation,
    pub(super) hook_command: String,
    pub(super) validation: Option<CommandValidation>,
    pub(super) process_id: u32,
    pub(super) raw_output_artifact: RawOutputArtifact,
    pub(super) repair_notice: Option<String>,
    pub(super) quiet_on_success: bool,
    pub(super) max_output_tokens: Option<usize>,
    pub(super) nested_search_window: bool,
}

/// The ledger entry of a launch that became a tracked process.
pub(super) struct TrackedExecution<'a> {
    session: &'a Session,
    process_id: u32,
    identity: Option<(CommandExecutionId, ToolExecutionId)>,
}

impl TrackedExecution<'_> {
    pub(super) async fn finish(&self, exit_code: i32) {
        if let Some((execution_id, parent_tool_execution_id)) = self.identity.as_ref() {
            self.session
                .services
                .command_execution
                .finish_running_process_with_execution_id(
                    self.process_id,
                    *execution_id,
                    parent_tool_execution_id,
                    Some(exit_code),
                )
                .await;
        }
    }
}

pub(super) async fn settle_launch(
    launched: LaunchedCommand<'_>,
    exec_result: Result<ExecCommandToolOutput, UnifiedExecError>,
    validation_owner: ExecValidationOwner,
    layout_probe: Option<Probe>,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let UnifiedExecContext { session, turn, call_id, source, .. } = launched.context;
    let process_id = launched.process_id;
    let exec_result = match (nested_failure_return_bound(source.nested_deadline()), exec_result) {
        (Some(bound), Err(UnifiedExecError::ProcessFailedWithOutput { output, .. })) => {
            return Ok(nested_failure::failed_process_receipt(launched, output, bound).await);
        }
        (Some(bound), Err(UnifiedExecError::ToolHistoryPersistence { message, output, .. })) => {
            return Err(nested_failure::unpersisted_result(launched, message, output, bound).await);
        }
        (_, result) => result,
    };
    let observed_mutation_revision = launched.tracker.lock().await.current_mutation_revision();
    session
        .services
        .command_execution
        .observe_repository_revision(&turn.sub_id, observed_mutation_revision)
        .await;
    let tracked_execution = TrackedExecution {
        session,
        process_id,
        identity: session
            .services
            .command_execution
            .process_execution_identity(process_id)
            .await,
    };
    let mut background_process_expected = false;
    let exec_result = match exec_result {
        Err(UnifiedExecError::ProcessFailedWithOutput { output, .. }) => Ok(*output),
        other => other,
    };
    let result = match exec_result {
        Ok(response) => {
            background_process_expected = response.process_id.is_some();
            Ok(observed_receipt(launched, response, &tracked_execution, validation_owner, layout_probe).await)
        }
        Err(UnifiedExecError::SandboxDenied {
            output,
            raw_output_artifact: preserved_artifact,
            ..
        }) => {
            let output_text = output.aggregated_output.text;
            let finalized_artifact = finalize_sandbox_denial_artifact(
                &launched.raw_output_artifact,
                preserved_artifact,
                output_text.as_bytes(),
            )
            .await;
            tracked_execution.finish(output.exit_code).await;
            Ok(sandbox_denial_receipt(launched, output_text, output.exit_code, output.duration, finalized_artifact).await)
        }
        Err(UnifiedExecError::ToolHistoryPersistence {
            message,
            exit_code,
            output,
            ..
        }) => {
            // The process completed; retain its actual outcome in command
            // accounting while ending this model turn on failed durability.
            tracked_execution.finish(exit_code).await;
            Err(FunctionCallError::Fatal(
                preserve_durability_failure_output(
                    message,
                    output,
                    session,
                    turn,
                    None,
                )
                .await,
            ))
        }
        Err(err) => {
            if tracked_execution.identity.is_none() {
                crate::tools::reruns::not_started(session, call_id).await;
            }
            let repair = launched.repair_notice
                .as_deref()
                .map_or(String::new(), |notice| format!("\n{notice}"));
            exec_command_error_output(
                &launched.hook_command,
                &err,
                &repair,
                tracked_execution.identity.is_none(),
            )
        }
    };
    let running_process_after_cleanup = session
        .services
        .command_execution
        .running_process(process_id)
        .await
        .is_some();
    crate::tools::tool_dispatch_trace::record_exec_cleanup_state(
        background_process_expected,
        running_process_after_cleanup,
    );
    result
}
