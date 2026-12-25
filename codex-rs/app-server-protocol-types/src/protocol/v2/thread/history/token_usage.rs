//! Owns the thread token usage payloads.

use codex_protocol::protocol::TokenUsage as CoreTokenUsage;
use codex_protocol::protocol::TokenUsageInfo as CoreTokenUsageInfo;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
/// A thread snapshot scoped to a turn's publication, not a per-request receipt.
/// For request attribution, use terminal turn timing or recorded sampling
/// receipts keyed by logical request and physical attempt, when available.
pub struct ThreadTokenUsageUpdatedNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub token_usage: ThreadTokenUsage,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadTokenUsage {
    /// Cumulative known thread consumption, including compaction; not a turn total.
    pub total: TokenUsageBreakdown,
    /// Latest published provider usage (which may be compaction). This value may
    /// be repeated across updates or replayed on attach; do not sum it per event.
    pub last: TokenUsageBreakdown,
    /// Local active-context estimate, not observed provider consumption.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub estimated_context_tokens: Option<i64>,
    // TODO(aibrahim): make this not optional
    #[ts(type = "number | null")]
    pub model_context_window: Option<i64>,
}

impl From<CoreTokenUsageInfo> for ThreadTokenUsage {
    fn from(value: CoreTokenUsageInfo) -> Self {
        Self {
            total: value.total_token_usage.into(),
            last: value.last_token_usage.into(),
            estimated_context_tokens: value.estimated_context_tokens,
            model_context_window: value.model_context_window,
        }
    }
}

impl From<ThreadTokenUsage> for CoreTokenUsageInfo {
    fn from(value: ThreadTokenUsage) -> Self {
        Self {
            total_token_usage: value.total.into(),
            last_token_usage: value.last.into(),
            estimated_context_tokens: value.estimated_context_tokens,
            model_context_window: value.model_context_window,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TokenUsageBreakdown {
    /// Absent or null means coverage is unknown, not complete. Partial sums
    /// (including zero) do not establish total consumption.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub coverage: Option<codex_protocol::protocol::TokenUsageCoverage>,
    /// Cumulative delta bookkeeping; does not qualify mixed lifetime totals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub interval_coverage: Option<Box<codex_protocol::protocol::TokenUsageIntervalCoverage>>,
    #[schemars(range(min = 0))]
    #[ts(type = "number")]
    pub total_tokens: i64,
    #[schemars(range(min = 0))]
    #[ts(type = "number")]
    pub input_tokens: i64,
    /// Cached subset of input for compatible receipts. Derive uncached input
    /// only with complete coverage for both classes, no invalid receipts or
    /// saturation, and a cached count no larger than the input count.
    #[schemars(range(min = 0))]
    #[ts(type = "number")]
    pub cached_input_tokens: i64,
    #[schemars(range(min = 0))]
    #[ts(type = "number")]
    pub output_tokens: i64,
    #[schemars(range(min = 0))]
    #[ts(type = "number")]
    pub reasoning_output_tokens: i64,
}

impl From<CoreTokenUsage> for TokenUsageBreakdown {
    fn from(mut value: CoreTokenUsage) -> Self {
        value.discard_negative_counts();
        Self {
            coverage: value.coverage,
            interval_coverage: value.interval_coverage,
            total_tokens: value.total_tokens,
            input_tokens: value.input_tokens,
            cached_input_tokens: value.cached_input_tokens,
            output_tokens: value.output_tokens,
            reasoning_output_tokens: value.reasoning_output_tokens,
        }
    }
}

impl From<TokenUsageBreakdown> for CoreTokenUsage {
    fn from(value: TokenUsageBreakdown) -> Self {
        Self {
            coverage: value.coverage,
            interval_coverage: value.interval_coverage,
            total_tokens: value.total_tokens,
            input_tokens: value.input_tokens,
            cached_input_tokens: value.cached_input_tokens,
            output_tokens: value.output_tokens,
            reasoning_output_tokens: value.reasoning_output_tokens,
        }
    }
}
