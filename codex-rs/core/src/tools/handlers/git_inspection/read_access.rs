//! Owns when a native Git read may start.

use std::path::PathBuf;

use codex_tools::JsonToolOutput;
use codex_tools::ToolOutput;
use serde_json::json;

use crate::FunctionCallError;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::wait_for_tool_environment;

/// How refusals of the diff tool name it.
pub(super) const GIT_INSPECTION: &str = "Git inspection";

pub(in crate::tools::handlers) fn git_read_cancelled(read: &str) -> String {
    format!("{read} cancelled; no repository writes were requested")
}

pub(in crate::tools::handlers) enum GitRead<'a> {
    Diff,
    Status,
    Conflicts,
    Blame,
    Classify(&'a str),
}

/// Authorize the selected environment and resolve the repository directory
/// before starting Git. Each operation owns its own cancellation and delivery.
pub(in crate::tools::handlers) async fn prepare_git_read(
    invocation: &ToolInvocation,
    operation: GitRead<'_>,
) -> Result<(TurnEnvironment, PathBuf), FunctionCallError> {
    const RESTRICTED: &str = "; remote/restricted reads are unsupported";
    let (label, restriction, repository) = match operation {
        GitRead::Diff => (GIT_INSPECTION, RESTRICTED, None),
        GitRead::Status => ("git_status", RESTRICTED, None),
        GitRead::Conflicts => ("git_conflicts", RESTRICTED, None),
        GitRead::Blame => ("git_blame", "; remote/restricted Git reads are not supported", None),
        GitRead::Classify(path) => ("classify_paths", "", Some(path)),
    };
    let environment = wait_for_tool_environment(
        &invocation.step_context.environments,
        &invocation.cancellation_token,
    )
    .await?
    .ok_or_else(|| {
        FunctionCallError::RespondToModel(format!(
            "{label} requires a selected local environment"
        ))
    })?;
    if !invocation
        .step_context
        .turn
        .file_system_sandbox_policy()
        .has_full_disk_read_access()
    {
        return Err(FunctionCallError::RespondToModel(format!(
            "{label} requires a local environment with full disk read access{restriction}"
        )));
    }
    tokio::select! {
        biased;
        () = invocation.cancellation_token.cancelled() => {
            return Err(FunctionCallError::RespondToModel(format!(
                "{label} cancelled while waiting for the workspace baseline; no repository writes were requested"
            )));
        }
        () = crate::tools::parallel::wait_for_workspace_baseline() => {}
    }
    let cwd = match repository {
        Some(path) => environment
            .cwd()
            .join(path)
            .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?
            .to_abs_path(),
        None => environment.cwd().to_abs_path(),
    }
    .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
    Ok((environment, cwd.to_path_buf()))
}

pub(in crate::tools::handlers) async fn git_observation_output(
    mut value: serde_json::Value,
    environment_id: &str,
    invocation: &ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    value["environment_id"] = json!(environment_id);
    crate::tools::context::deliver_exact_or_retain(JsonToolOutput::new(value), invocation).await
}
