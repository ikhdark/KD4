//! Owns handing back a nested launch whose process failed before its deadline.
//! The registered watcher owns that process, so nothing here settles it.

use tokio::time::Instant;

use crate::FunctionCallError;
use crate::tools::context::ExecCommandToolOutput;
use crate::tools::context::ToolOutput;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::unified_exec::failure_output::bounded_failure_read;
use crate::tools::handlers::unified_exec::failure_output::preserve_durability_failure_output;
use crate::tools::handlers::unified_exec::failure_output::retain_nested_failure_output;
use crate::tools::handlers::unified_exec::repair_notice::prepend_notice;
use crate::tools::handlers::unified_exec::search_diagnostics::attach_search_advisories;
use crate::unified_exec::UnifiedExecContext;

use super::diagnostics::attach_command_failure_advisory;
use super::launch_result::LaunchedCommand;

pub(super) async fn failed_process_receipt(
    launched: LaunchedCommand<'_>,
    mut output: Box<ExecCommandToolOutput>,
    bound: Instant,
) -> Box<dyn ToolOutput> {
    let UnifiedExecContext { session, turn, call_id, .. } = launched.context;
    // Finite nested launches always register a watcher. In the
    // failure path that watcher owns completion, the final process
    // artifact and repository observation. Re-entering those owners
    // here can strand bytes the manager has already acknowledged.
    output.quiet_on_success = launched.quiet_on_success;
    prepend_notice(&mut output.repair_notice, launched.repair_notice);
    output.raw_output_artifact.get_or_insert(launched.raw_output_artifact);
    attach_command_failure_advisory(&mut output, &launched.command_invocation);
    let _ = bounded_failure_read(
        Some(bound),
        attach_search_advisories(&mut output, launched.site.native_cwd.as_path(), turn, /*workspace*/ None),
    )
    .await;
    retain_nested_failure_output(&mut output, session, turn, call_id, false);
    record_nested_failure_cleanup_state(session, launched.process_id, output.process_id.is_some(), bound).await;
    boxed_tool_output(*output)
}

pub(super) async fn unpersisted_result(
    launched: LaunchedCommand<'_>,
    message: String,
    output: Option<Box<ExecCommandToolOutput>>,
    bound: Instant,
) -> FunctionCallError {
    let UnifiedExecContext { session, turn, call_id, .. } = launched.context;
    // The registered watcher already recorded the real exit. Do
    // not substitute an attempt-key update or treat failure to
    // publish it durably as an execution success.
    record_nested_failure_cleanup_state(session, launched.process_id, false, bound).await;
    FunctionCallError::Fatal(
        preserve_durability_failure_output(message, output, session, turn, Some(call_id))
            .await,
    )
}

async fn record_nested_failure_cleanup_state(
    session: &crate::session::Session,
    process_id: u32,
    background_process_expected: bool,
    bound: Instant,
) {
    if let Ok(running) = bounded_failure_read(
        Some(bound),
        session.services.command_execution.running_process(process_id),
    )
    .await
    {
        crate::tools::tool_dispatch_trace::record_exec_cleanup_state(
            background_process_expected,
            running.is_some(),
        );
    }
}
