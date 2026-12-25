//! Owns reading a file as it was at a git revision.

use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::wait_for_tool_environment;

use super::MAX_FILE_BYTES;
use super::arguments::ReadFileArgs;
use super::read_cancelled;

/// The snapshot, and the commit and blob it came from.
pub(super) async fn read_revision(
    invocation: &ToolInvocation,
    args: &ReadFileArgs,
    revision: &str,
) -> Result<((String, String, String, String), serde_json::Value), FunctionCallError> {
    let turn = &invocation.step_context.turn;
    let environment = wait_for_tool_environment(
        &invocation.step_context.environments,
        &invocation.cancellation_token,
    ).await?.ok_or_else(|| FunctionCallError::RespondToModel(
        "historical reads require a selected local environment".into(),
    ))?;
    if !turn.file_system_sandbox_policy().has_full_disk_read_access() {
        return Err(FunctionCallError::RespondToModel(
            "historical reads require a local environment with full disk read access".into(),
        ));
    }
    crate::tools::parallel::wait_for_workspace_baseline().await;
    let cwd = environment.native_cwd();
    let source = tokio::select! {
        _ = invocation.cancellation_token.cancelled() => return Err(read_cancelled()),
        source = codex_git_utils::read_historical_file(cwd.to_path_buf(), args.path.clone(), revision.to_string(), MAX_FILE_BYTES) => source.map_err(FunctionCallError::RespondToModel)?,
    };
    let root = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(&source.repository_root)
        .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
    let uri = format!("{}?git_commit={}&git_blob={}", codex_utils_path_uri::PathUri::from_abs_path(&root), source.commit_oid, source.blob_oid);
    let locator = format!("git:{}:{}:{}", source.repository_root.display(), source.commit_oid, source.path);
    let git_source = json!({"repository_root":source.repository_root, "path":source.path,
        "commit_oid":source.commit_oid, "blob_oid":source.blob_oid});
    Ok(((source.contents, locator, environment.environment_id.clone(), uri), git_source))
}
