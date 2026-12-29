//! Runs the inspect_git/diff comparison and delivers its bounded observation.

mod capture_limits;
mod read_access;
mod spec;

use codex_git_utils::DiffRequest;
use codex_tools::JsonToolOutput;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::function_arguments_required;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
pub(super) use read_access::prepare_git_read;

const GIT_DIFF: &str = "inspect_git/diff";
const CANCELLED: &str = "inspect_git/diff was cancelled; it writes nothing";

pub(crate) struct GitInspectionHandler;

impl ToolExecutor<ToolInvocation> for GitInspectionHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("git_diff")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        spec::create_git_inspection_tool()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let inspected = async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(function_arguments_required(GIT_DIFF)));
            };
            let request: DiffRequest = parse_arguments(arguments)?;
            let patch_limit = request.patch_limit();
            let cwd = prepare_git_read(&invocation, GIT_DIFF).await?;
            let diff = tokio::select! {
                _ = invocation.cancellation_token.cancelled() => return Err(FunctionCallError::RespondToModel(CANCELLED.into())),
                result = codex_git_utils::inspect_diff(cwd, request) => result.map_err(FunctionCallError::RespondToModel)?,
            };
            let guidance = capture_limits::guidance(&diff, patch_limit);
            let mut output = serde_json::to_value(diff)
                .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
            output["environment_id"] = json!(codex_protocol::items::LOCAL_ENVIRONMENT_ID);
            if !guidance.is_empty() {
                output["capture_limit_guidance"] = json!(guidance);
            }
            crate::tools::context::deliver_exact_or_retain(JsonToolOutput::new(output), &invocation).await
        };
        Box::pin(async move {
            inspected
                .await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

impl CoreToolRuntime for GitInspectionHandler {
    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}
