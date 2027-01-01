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

use super::diagnostics::attach_command_failure_advisory;
use super::diagnostics::attach_line_history;
use super::launch_result::LaunchedCommand;
use super::launch_result::TrackedExecution;

const SEARCH_COLLECTION_INCOMPLETE: &str =
    "This is not a no-match result; the rest arrives by itself with a later tool result.";

fn search_collection_incomplete() -> String {
    format!(
        "Search still running after {} s. {SEARCH_COLLECTION_INCOMPLETE}",
        NESTED_SEARCH_EXEC_YIELD_TIME_MS / 1000,
    )
}

/// So that the call ID alone finds the log later.
pub(in crate::tools::handlers::unified_exec) fn note_command_log(
    session: &crate::session::session::Session,
    response: &crate::tools::context::ExecCommandToolOutput,
) {
    if let Some(id) = response.raw_output_artifact.as_ref().and_then(|artifact| artifact.model_projection().0) {
        session.note_command_log(&response.event_call_id, id.to_string());
    }
}

pub(super) async fn observed_receipt(
    launched: LaunchedCommand<'_>,
    mut response: ExecCommandToolOutput,
    tracked_execution: &TrackedExecution<'_>,
    layout_probe: Option<Probe>,
) -> Box<dyn ToolOutput> {
    let UnifiedExecContext { session, turn, .. } = launched.context;
    prepend_notice(&mut response.repair_notice, launched.repair_notice);
    let finalized_artifact = response
        .raw_output_artifact
        .clone()
        .unwrap_or_else(|| launched.raw_output_artifact.clone());
    // A script that prints only `output` must not mistake the
    // partial listing of a search that is still scanning for its
    // complete answer or for a no-match result.
    if launched.nested_search_window && response.process_id.is_some() {
        append_notice(&mut response.repair_notice, "\n", search_collection_incomplete());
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
    attach_line_history(&mut response, &launched.command_invocation, launched.site.native_cwd.as_path()).await;
    attach_search_advisories(
        &mut response,
        launched.site.native_cwd.as_path(),
        Some(&session.services.git_workspace),
    )
    .await;
    response
        .prepare_recovery_artifact(
            turn.config.codex_home.as_path(),
            &session.thread_id.to_string(),
        )
        .await;
    note_command_log(session, &response);
    if let Some(probe) = layout_probe {
        probe.settle(turn, &response);
    }
    boxed_tool_output(response)
}
