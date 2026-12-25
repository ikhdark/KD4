//! Owns the receipt of a launch whose process the manager observed.

use crate::tools::context::ExecCommandToolOutput;
use crate::tools::context::ToolOutput;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::unified_exec::observation_window::NESTED_SEARCH_EXEC_YIELD_TIME_MS;
use crate::tools::handlers::unified_exec::repair_notice::append_notice;
use crate::tools::handlers::unified_exec::repair_notice::prepend_notice;
use crate::tools::handlers::unified_exec::search_diagnostics::attach_search_advisories;
use crate::tools::source_path_repair::completion::Probe;
use crate::unified_exec::UnifiedExecContext;
use crate::validation_task::ExecValidationOwner;

use super::diagnostics::attach_command_failure_advisory;
use super::launch_result::LaunchedCommand;
use super::launch_result::TrackedExecution;

fn search_collection_incomplete(process_id: impl std::fmt::Display) -> String {
    format!(
        "Search collection incomplete ({} s observation window): the process may be running or have unread output after exit. This is not a no-match result. Poll with manage_process/interact using session_id {process_id} and incarnation from this result's session_capabilities. To stop the search and narrow the scope, use the same two fields with terminate: true.",
        NESTED_SEARCH_EXEC_YIELD_TIME_MS / 1000,
    )
}

pub(super) async fn observed_receipt(
    launched: LaunchedCommand<'_>,
    mut response: ExecCommandToolOutput,
    tracked_execution: &TrackedExecution<'_>,
    validation_owner: ExecValidationOwner,
    layout_probe: Option<Probe>,
) -> Box<dyn ToolOutput> {
    let UnifiedExecContext { session, turn, call_id, .. } = launched.context;
    response.quiet_on_success = launched.quiet_on_success;
    prepend_notice(&mut response.repair_notice, launched.repair_notice);
    let finalized_artifact = response
        .raw_output_artifact
        .clone()
        .unwrap_or_else(|| launched.raw_output_artifact.clone());
    // A script that prints only `output` must not mistake the
    // partial listing of a search that is still scanning for its
    // complete answer or for a no-match result.
    if launched.nested_search_window && let Some(process_id) = response.process_id {
        let notice = search_collection_incomplete(process_id);
        append_notice(&mut response.repair_notice, "\n", notice);
    }
    if let Some(process_id) = response.process_id {
        if let Some(capabilities) = &response.session_capabilities {
            session
                .services
                .command_execution
                .update_running_artifact(process_id, capabilities.incarnation, finalized_artifact)
                .await;
        }
    } else if let Some(exit_code) = response.exit_code {
        tracked_execution.finish(exit_code).await;
    }
    attach_command_failure_advisory(&mut response, &launched.command_invocation);
    attach_search_advisories(
        &mut response,
        launched.site.native_cwd.as_path(),
        turn,
        Some(&session.services.git_workspace),
    )
    .await;
    response
        .prepare_recovery_artifact(
            turn.config.codex_home.as_path(),
            &session.thread_id.to_string(),
        )
        .await;
    if let ExecValidationOwner::Direct(targets) = validation_owner {
        crate::validation_task::retain_exec_compilation(
            session, turn, call_id, &mut response, &launched.site.turn_environment, targets,
        ).await;
    }
    if let Some(probe) = layout_probe {
        probe.settle(turn, &response);
    }
    boxed_tool_output(response)
}
