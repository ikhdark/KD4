//! Owns the typed failures that state a handler caused no effects.

use crate::FunctionCallError;

/// For `exec_command` returns made before the handler
/// reserves a process or starts anything: the failure then
/// says nothing ran instead of the legacy unknown certainty, which blocks an
/// unchanged retry. Some of these returns hold a validation-policy permit; it
/// is released on drop.
/// A refusal of arguments the decoder accepted.
pub(crate) fn command_argument_refusal(message: String) -> FunctionCallError {
    argument_refusal(message, "command_arguments")
}

/// Only for correctable input errors known to precede the requested operation.
/// Preserve the handler's own reason instead of a schema re-explanation.
pub(crate) fn argument_refusal(message: impl Into<String>, kind: &str) -> FunctionCallError {
    FunctionCallError::structured(codex_protocol::tool_failure::ToolFailure::handler_refusal(
        codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
        message,
        kind,
    ))
}

/// As above, for an environment, shell-discovery or analysis failure and for
/// a suppressed repeat. No argument error is established, so it stays `failed`
/// and makes no retry claim.
pub(crate) fn command_not_started(message: String) -> FunctionCallError {
    FunctionCallError::structured(codex_protocol::tool_failure::ToolFailure::no_effects(
        codex_protocol::tool_failure::ToolFailureCode::Failed,
        message,
    ))
}

/// As above, for a request the active approval policy does not allow.
pub(crate) fn command_permission_refusal(message: String) -> FunctionCallError {
    FunctionCallError::permission_denied_before_execution(
        message,
        "approval_policy",
        "command_sandbox_override",
    )
}

/// Settles a shared helper's legacy text error at such a return; typed errors
/// pass through unchanged.
pub(crate) fn before_launch(
    settle: fn(String) -> FunctionCallError,
) -> impl Fn(FunctionCallError) -> FunctionCallError {
    move |error| match error {
        FunctionCallError::RespondToModel(message) => settle(message),
        other => other,
    }
}

// This handler only observes retained bytes. Settled legacy read failures do
// not leave user mutations to reconcile; preserve any explicit owner contract.
pub(in crate::tools::handlers) fn settled_recovery_failure(error: FunctionCallError) -> FunctionCallError {
    match error {
        FunctionCallError::RespondToModel(message) => FunctionCallError::structured(
            codex_protocol::tool_failure::ToolFailure::no_effects(
                codex_protocol::tool_failure::ToolFailureCode::Failed, message,
            ).with_completed_execution(),
        ),
        other => other,
    }
}
