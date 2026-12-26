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

const SEARCH_COLLECTION_INCOMPLETE: &str = concat!(
    "The process may be running or have unread output after exit. ",
    "This is not a no-match result.",
);
const SEARCH_COLLECTION_RECOVERY: &str = concat!(
    "Pass continuation.arguments unchanged to manage_process to collect the terminal result and drain unread output. ",
    "Only if the acquisition is obsolete or superseded and session_capabilities.cancellation is true, ",
    "add terminate: true inside continuation.arguments.arguments to cancel. ",
    "If replacing the search with bounded searches, carry forward the original unread scope; cancellation does not establish coverage.",
);

fn search_collection_incomplete(has_continuation: bool) -> String {
    let mut notice = format!(
        "Search collection incomplete ({} s observation window): {SEARCH_COLLECTION_INCOMPLETE}",
        NESTED_SEARCH_EXEC_YIELD_TIME_MS / 1000,
    );
    if has_continuation {
        notice.push(' ');
        notice.push_str(SEARCH_COLLECTION_RECOVERY);
    }
    notice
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
    if launched.nested_search_window && response.process_id.is_some() {
        let notice = search_collection_incomplete(response.collection_handle().is_some());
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
        tracked_execution.finish(Some(exit_code)).await;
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
