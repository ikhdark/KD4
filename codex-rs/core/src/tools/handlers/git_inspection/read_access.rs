//! Resolve the selected local workspace and await its baseline before native Git reads.

use std::path::PathBuf;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::environment_required;
use crate::tools::handlers::wait_for_tool_environment;

pub(in crate::tools::handlers) async fn prepare_git_read(
    invocation: &ToolInvocation,
    operation: &str,
) -> Result<PathBuf, FunctionCallError> {
    let environment = wait_for_tool_environment(
        &invocation.step_context.environments,
        &invocation.cancellation_token,
    )
    .await?
    .ok_or_else(|| FunctionCallError::RespondToModel(environment_required(operation)))?;
    tokio::select! {
        biased;
        () = invocation.cancellation_token.cancelled() => {
            return Err(FunctionCallError::RespondToModel(format!(
                "{operation} was cancelled while it waited for the workspace baseline; it writes nothing"
            )));
        }
        () = crate::tools::parallel::wait_for_workspace_baseline() => {}
    }
    let cwd = environment
        .cwd()
        .to_abs_path()
        .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
    Ok(cwd.to_path_buf())
}
