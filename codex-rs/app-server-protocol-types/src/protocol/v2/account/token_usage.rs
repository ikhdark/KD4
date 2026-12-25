//! Owns the account token statistics payloads.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct GetAccountTokenUsageResponse {
    /// Aggregate account statistics, not request-level input, cached input, or output usage.
    pub summary: AccountTokenUsageSummary,
    pub daily_usage_buckets: Option<Vec<AccountTokenUsageDailyBucket>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct AccountTokenUsageSummary {
    #[schemars(range(min = 0))]
    pub lifetime_tokens: Option<i64>,
    #[schemars(range(min = 0))]
    pub peak_daily_tokens: Option<i64>,
    /// Historical maximum, not a typical latency or a timing breakdown.
    #[schemars(range(min = 0))]
    pub longest_running_turn_sec: Option<i64>,
    #[schemars(range(min = 0))]
    pub current_streak_days: Option<i64>,
    #[schemars(range(min = 0))]
    pub longest_streak_days: Option<i64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct AccountTokenUsageDailyBucket {
    pub start_date: String,
    #[schemars(range(min = 0))]
    pub tokens: i64,
}
