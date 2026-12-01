//! Queries SiWC per-turn estimates using the client's Codex or WHAM route and auth.
//! Always request settled response IDs and retain thread/turn association and missing amounts.

use super::Client;
use super::PathStyle;
use super::RequestError;
use http::Method;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;

/// Workspace-visible estimated cost and settled responses for a ChatGPT turn.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ChatgptTurnCost {
    pub turn_id: String,
    pub model: Option<String>,
    pub estimated_usage_usd_micros: Option<i64>,
    pub settled_response_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ChatgptThreadTurnCosts {
    pub thread_id: String,
    pub turns: Vec<ChatgptTurnCost>,
}

#[derive(Serialize)]
struct ThreadTurnIds<'a> {
    thread_id: &'a str,
    turn_ids: Vec<&'a str>,
}

#[derive(Serialize)]
struct TurnCostsRequest<'a> {
    threads: Vec<ThreadTurnIds<'a>>,
    include_settled_response_ids: bool,
}

#[derive(Deserialize)]
struct TurnCostsResponse {
    threads: Vec<ChatgptThreadTurnCosts>,
}

impl Client {
    /// Queries per-turn estimates using the signed-in user's workspace permissions.
    /// Threads with no requested turns are not sent; an all-empty batch returns locally.
    pub async fn query_chatgpt_turn_costs(
        &self,
        threads: &BTreeMap<String, Vec<String>>,
    ) -> Result<Vec<ChatgptThreadTurnCosts>, RequestError> {
        let mut query_threads = Vec::new();
        let mut requested = HashMap::new();
        for (thread_id, turn_ids) in threads {
            if turn_ids.is_empty() {
                continue;
            }
            let mut requested_turns = HashSet::new();
            let turn_ids = turn_ids
                .iter()
                .map(String::as_str)
                .filter(|id| requested_turns.insert(*id))
                .collect();
            requested.insert(thread_id.as_str(), requested_turns);
            query_threads.push(ThreadTurnIds {
                thread_id,
                turn_ids,
            });
        }
        if query_threads.is_empty() {
            return Ok(Vec::new());
        }
        let url = match self.path_style {
            PathStyle::CodexApi => {
                format!("{}/api/codex/usage/thread-estimates/query", self.base_url)
            }
            PathStyle::ChatGptApi => {
                format!("{}/wham/usage/thread-estimates/query", self.base_url)
            }
        };
        let request = self
            .request(Method::POST, &url)
            .headers(self.headers()?)
            .json(&TurnCostsRequest {
                threads: query_threads,
                include_settled_response_ids: true,
            });
        let (body, content_type) = self.exec_request_detailed(request, "POST", &url).await?;
        let response: TurnCostsResponse = self
            .decode_json(&url, &content_type, &body)
            .map_err(RequestError::Other)?;
        for thread in &response.threads {
            let Some(turn_ids) = requested.get_mut(thread.thread_id.as_str()) else {
                return Err(RequestError::Other(anyhow::anyhow!(
                    "ChatGPT turn cost response contained an unrequested thread"
                )));
            };
            for turn in &thread.turns {
                // Consume each requested pair exactly once, even across response groups.
                if !turn_ids.remove(turn.turn_id.as_str()) {
                    return Err(RequestError::Other(anyhow::anyhow!(
                        "ChatGPT turn cost response contained an unexpected or duplicate thread/turn pair"
                    )));
                }
                if turn.settled_response_ids.as_ref().is_some_and(|ids| {
                    let mut seen = HashSet::new();
                    ids.iter().any(|id| !seen.insert(id))
                }) {
                    return Err(RequestError::Other(anyhow::anyhow!(
                        "ChatGPT turn cost response contained a duplicate settled response ID for a turn"
                    )));
                }
            }
        }
        Ok(response.threads)
    }
}

