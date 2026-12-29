//! Owns proving that a working directory is accessible.

use crate::FunctionCallError;

const WORKSPACE_NOT_A_DIRECTORY: &str = "workspace preflight requires an accessible directory";
const WORKSPACE_PREFLIGHT_CANCELLED: &str = "workspace preflight cancelled";

/// A preflight for worker starts and worker turns. The filesystem operation
/// itself enforces permissions; this check never grants any.
pub(crate) async fn require_accessible_workspace(
    environment: &crate::session::turn_context::TurnEnvironment,
    cwd: &codex_utils_path_uri::PathUri,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<(), FunctionCallError> {
    let work = async {
        let metadata = environment.environment.get_filesystem()
            .get_metadata(cwd).await
            .map_err(|error| FunctionCallError::RespondToModel(format!("workspace preflight failed: {error}")))?;
        if !metadata.is_directory {
            return Err(FunctionCallError::RespondToModel(WORKSPACE_NOT_A_DIRECTORY.into()));
        }
        Ok(())
    };
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(FunctionCallError::RespondToModel(WORKSPACE_PREFLIGHT_CANCELLED.into())),
        result = work => result,
    }
}
