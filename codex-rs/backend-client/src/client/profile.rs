//! Read-only token statistics of the account profile. Optional fields retain absence.

use super::Client;
use http::Method;
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct TokenUsageProfile {
    pub metadata: Option<ProfileMetadata>,
    pub stats: TokenUsageProfileStats,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct TokenUsageProfileStats {
    pub lifetime_tokens: Option<i64>,
    pub peak_daily_tokens: Option<i64>,
    pub longest_running_turn_sec: Option<i64>,
    pub current_streak_days: Option<i64>,
    pub longest_streak_days: Option<i64>,
    pub daily_usage_buckets: Option<Vec<TokenUsageProfileDailyBucket>>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct TokenUsageProfileDailyBucket {
    pub start_date: String,
    pub tokens: i64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ProfileMetadata {
    pub stats_error: Option<String>,
}

impl ProfileMetadata {
    pub fn has_stats_error(&self) -> bool {
        self.stats_error.as_deref().is_some_and(|error| !error.trim().is_empty())
    }
}

impl Client {
    pub async fn get_token_usage_profile(&self) -> anyhow::Result<TokenUsageProfile> {
        let url = self.route_url("profiles/me")?;
        let url = url.as_str();
        let req = self.request(Method::GET, url).headers(self.headers()?);
        let (body, ct) = self.exec_request(req, "GET", url).await?;
        self.decode_json(url, &ct, &body)
    }
}

