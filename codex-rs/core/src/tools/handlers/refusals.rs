//! Owns the typed failures that state a handler caused no effects.

use crate::FunctionCallError;

/// For arguments that the decoder accepted and `exec_command` refuses before it reserves
/// a process or starts anything. The failure then says that nothing ran: unknown
/// certainty would block an unchanged retry.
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

/// For any other failure that is known to precede what the call asks for, such as
/// a hook, an environment, shell discovery, an analysis or a suppressed repeat. No
/// argument error is established, so it stays `failed` and makes no retry claim.
pub(crate) fn call_not_started(message: String) -> FunctionCallError {
    FunctionCallError::structured(codex_protocol::tool_failure::ToolFailure::no_effects(
        codex_protocol::tool_failure::ToolFailureCode::Failed,
        message,
    ))
}

/// Settles a shared helper's plain text error at such a return; typed errors
/// pass through unchanged.
pub(crate) fn before_launch(
    settle: fn(String) -> FunctionCallError,
) -> impl Fn(FunctionCallError) -> FunctionCallError {
    move |error| match error {
        FunctionCallError::RespondToModel(message) => settle(message),
        other => other,
    }
}

// This handler only observes retained bytes. Settled read failures do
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
