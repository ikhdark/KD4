//! Owns the token ceiling of a directly delivered tool result.

use codex_utils_output_truncation::TruncationPolicy;

use super::ToolInvocation;

/// Ceiling of one delivered result.
pub(crate) const RESULT_TOKEN_CEILING: usize = 8_000;

/// Ceiling of one delivered command result or file read.
pub(crate) const COMMAND_RESULT_TOKEN_CEILING: usize = 10_000;

/// Limit visible text before the registry or history can cut it again.
/// A partial final group of four bytes cannot hold a full estimated token.
pub(crate) async fn direct_projection_limit(invocation: &ToolInvocation) -> usize {
    let policy: TruncationPolicy = invocation.step_context.turn.model_info.truncation_policy.into();
    let hard = if matches!(invocation.tool_name.name.as_str(), "exec_command" | "write_stdin" | "read_file") {
        COMMAND_RESULT_TOKEN_CEILING
    } else {
        RESULT_TOKEN_CEILING
    };
    let history = match policy {
        TruncationPolicy::Bytes(bytes) => bytes / codex_utils_string::approx_bytes_for_tokens(1),
        TruncationPolicy::Tokens(tokens) => tokens,
    };
    invocation.step_context.model_output_token_limit(&invocation.session, hard.min(history)).await
}
