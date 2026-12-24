//! Authoritative estimated credit and dollar usage for bounded batches of Codex threads.

use super::RequestError;
use anyhow::anyhow;
use serde::Deserialize;
use serde::Serialize;

pub(super) const THREAD_USAGE_ROUTE: &str = "usage/thread_usage/query";

/// Backend usage grouped by model, reasoning effort, and response speed.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ThreadUsageBreakdownGroup {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub speed: Option<String>,
    pub estimated_usage_credits_micros: i64,
    pub net_new_input_tokens: Option<i64>,
    pub cached_input_tokens: Option<i64>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
}

/// Backend-estimated usage totals expressed in integer millionths.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ThreadUsage {
    pub thread_id: String,
    pub estimated_usage_credits_micros: Option<i64>,
    pub estimated_usage_usd_micros: Option<i64>,
    /// `None` means the breakdown is unavailable; an empty list was explicitly returned.
    pub groups: Option<Vec<ThreadUsageBreakdownGroup>>,
}

#[derive(Serialize)]
pub(super) struct ThreadUsageQueryRequest<'a> {
    pub(super) thread_ids: &'a [&'a str],
}

#[derive(Deserialize)]
struct ThreadUsageQueryResponse {
    threads: Vec<ThreadUsage>,
}

pub(super) fn decode_thread_usage(
    body: &str,
    requested: &std::collections::HashSet<&str>,
) -> Result<Vec<ThreadUsage>, RequestError> {
    let response: ThreadUsageQueryResponse = serde_json::from_str(body)
        .map_err(|_| RequestError::Other(anyhow!("Invalid thread usage response.")))?;
    let mut seen = std::collections::HashSet::new();
    if response
        .threads
        .iter()
        .any(|row| !requested.contains(row.thread_id.as_str()) || !seen.insert(&row.thread_id))
    {
        return Err(RequestError::from(anyhow!(
            "thread usage returned unexpected threads"
        )));
    }
    Ok(response.threads)
}

