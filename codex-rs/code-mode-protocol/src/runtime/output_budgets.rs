//! Owns the model-visible token budgets of a cell.

/// Default coherent evidence-packet budget when no per-call limit is requested.
pub const DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL: usize = 10_000;

/// Maximum coherent evidence-packet budget accepted from an explicit request.
/// Above the default so one round trip can carry known-bulk evidence instead
/// of paging it across model turns; a configured `tool_output_token_limit`
/// still lowers the effective ceiling.
pub const MAX_OUTPUT_TOKENS_PER_EXEC_CALL: usize = 40_000;

/// Fallback nested display budget when no owning cell budget is available.
/// Runtime dispatch scales this reserve with the owning cell's budget, not its buffered bytes.
pub const MAX_NESTED_COMMAND_OUTPUT_TOKENS: usize =
    nested_result_budget(DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL);

/// The share of a cell's budget that one nested result may use.
pub const fn nested_result_budget(cell_tokens: usize) -> usize {
    cell_tokens * 4 / 5
}
