use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_rpc::error_code::internal_error;
use codex_app_server_rpc::error_code::invalid_request;

pub const COMMAND_EMPTY: &str = "command must not be empty";

/// Validate command argv at an app-server request boundary.
///
/// Execution managers only accept requests produced by those boundaries and
/// may rely on the first argv entry being present.
pub(crate) fn validate_command_argv(command: &[String]) -> Result<(), JSONRPCErrorError> {
    if command.is_empty() {
        return Err(invalid_request(COMMAND_EMPTY));
    }
    Ok(())
}


/// Apply the same workload policy as the model command tools. Request shape,
/// privileges and lifecycle admission remain owned by their existing paths.
pub(crate) async fn enforce_command_admission(
    command: &[String],
    cwd: &std::path::Path,
) -> Result<(), JSONRPCErrorError> {
    if let Some(reason) = codex_core::full_dot_five_argv_refusal(command, Some(cwd))
        .await
        .map_err(|error| internal_error(format!("command policy worker failed: {error}")))?
    {
        return Err(invalid_request(reason));
    }
    Ok(())
}
