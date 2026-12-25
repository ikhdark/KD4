//! Owns when a tool call may use the turn's execution environment.

use crate::FunctionCallError;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::session::turn_context::TurnEnvironment;

pub(super) const MISSING_ENVIRONMENT: &str = "missing environment";
const ENVIRONMENT_WAIT_CANCELLED: &str =
    "Cancelled while waiting for execution environment startup; no operation was started.";
const ENVIRONMENT_READY_AFTER_SAMPLING: &str =
    "The local execution environment became ready after this action was sampled. No operation was started. Its applicable AGENTS.md instructions were not observed for that sampling step. Reconsider the action after the next instruction refresh; do not replay it automatically.";

pub(crate) fn resolve_tool_environment(
    environments: &TurnEnvironmentSnapshot,
) -> Result<Option<&TurnEnvironment>, FunctionCallError> {
    if environments.starting().is_some() {
        return Err(FunctionCallError::RespondToModel(
            "The local execution environment is not ready.".into(),
        ));
    }
    Ok(environments.primary())
}

pub(crate) fn environment_startup_error(error: impl std::fmt::Display) -> String {
    format!("The local execution environment failed to start: {error}")
}

/// Read-only tools may wait for the captured local environment to finish startup.
pub(crate) async fn wait_for_tool_environment(
    environments: &TurnEnvironmentSnapshot,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<Option<TurnEnvironment>, FunctionCallError> {
    if let Some(ready) = environments.primary() {
        if cancellation.is_cancelled() {
            return Err(FunctionCallError::RespondToModel("environment wait cancelled".into()));
        }
        return Ok(Some(ready.clone()));
    }
    let Some(starting) = environments.starting() else {
        return Ok(None);
    };
    let ready = tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(FunctionCallError::RespondToModel(
            ENVIRONMENT_WAIT_CANCELLED.into())),
        result = starting.wait_until_ready() => result.map_err(|error|
            FunctionCallError::RespondToModel(environment_startup_error(error))),
    }?;
    Ok(Some(ready))
}

/// Startup cannot retroactively authorize an action sampled without this scope's
/// instructions. Share the existing cancellable startup wait, but never execute
/// that action; the next sampling refresh discovers the newly ready scope.
pub(crate) async fn wait_for_observed_tool_environment(
    environments: &TurnEnvironmentSnapshot,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<Option<TurnEnvironment>, FunctionCallError> {
    let ready = wait_for_tool_environment(environments, cancellation).await?;
    if ready.is_some() && environments.primary().is_none() {
        return Err(FunctionCallError::RespondToModel(ENVIRONMENT_READY_AFTER_SAMPLING.into()));
    }
    Ok(ready)
}

pub(crate) fn selected_environment_required(tool: &str) -> String {
    format!("{tool} requires a selected execution environment")
}
