//! Owns recording that Code Mode stopped waiting for a managed build.

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolOutput;
use crate::tools::context::boxed_tool_output;

use super::WriteStdinArgs;
use super::argument_refusal;

/// The advertised contract omits this field; only `await_command` sends it.
pub(crate) fn is_build_wait_acknowledgement(arguments: &serde_json::Value) -> bool {
    arguments["__codex_record_build_wait_timeout"] == true
}

pub(super) async fn acknowledge_build_wait(
    session: &Session,
    turn: &TurnContext,
    source: &ToolCallSource,
    args: &WriteStdinArgs,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    if !matches!(source, ToolCallSource::CodeMode { .. }) {
        return Err(argument_refusal("build wait acknowledgement is internal to Code Mode"));
    }
    let Some(incarnation) = args.incarnation.filter(|_| {
        args.status_only && !args.has_interaction_options() && args.event_filter.is_none()
    }) else {
        return Err(argument_refusal("build wait acknowledgement requires only an owned handle"));
    };
    let recorded = session.services.unified_exec_manager
        .record_managed_build_wait_timeout(&turn.sub_id, args.session_id, incarnation)
        .await;
    let result = serde_json::json!({
        "status_only": true,
        "build_wait_timeout_recorded": recorded,
    });
    Ok(boxed_tool_output(
        codex_tools::JsonToolOutput::skipped(result).with_code_mode_failure_as_data(),
    ))
}
