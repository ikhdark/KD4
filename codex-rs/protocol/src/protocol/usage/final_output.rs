//! Formats total token usage for a person.

use std::fmt;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

use crate::num_format::format_with_separators;
use super::TokenUsage;

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct FinalOutput {
    pub token_usage: TokenUsage,
}

impl From<TokenUsage> for FinalOutput {
    fn from(token_usage: TokenUsage) -> Self {
        Self { token_usage }
    }
}

impl fmt::Display for FinalOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let token_usage = &self.token_usage;

        let optional = |value: Option<i64>| {
            value
                .map(format_with_separators)
                .unwrap_or_else(|| "unknown".to_string())
        };
        write!(
            f,
            "Token usage (thread, observed subtotal): total={} input={} cached={} uncached={} output={} reasoning={}",
            format_with_separators(token_usage.total_tokens),
            format_with_separators(token_usage.input_tokens),
            optional(token_usage.known_cached_input()),
            optional(token_usage.known_non_cached_input()),
            format_with_separators(token_usage.output_tokens),
            optional(token_usage.known_reasoning_output()),
        )?;
        match token_usage.coverage.as_ref() {
            Some(coverage) if !coverage.saturated => write!(
                f,
                "; receipts input={}/{} cached={}/{} output={}/{} total={}/{} invalid={}",
                coverage.input_tokens,
                coverage.receipts,
                coverage.cached_input_tokens,
                coverage.receipts,
                coverage.output_tokens,
                coverage.receipts,
                coverage.total_tokens,
                coverage.receipts,
                coverage.invalid_receipts,
            ),
            _ => write!(f, "; metering unknown"),
        }
    }
}
