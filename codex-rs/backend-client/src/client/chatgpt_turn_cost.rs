//! Queries SiWC per-turn estimates using the client's Codex or WHAM route and auth.
//! Always request settled response IDs and retain thread/turn association and missing amounts.

use super::Client;
use super::RequestError;
use super::usage_capture::FailureStage;
use http::Method;
use serde::Deserialize;
use serde::Serialize;
use std::collections::HashMap;
use std::collections::HashSet;

pub(super) const THREAD_ESTIMATE_ROUTE: &str = "usage/thread-estimates/query";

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
    pub(super) fn capture_thread_estimate_request(
        &self,
        url: &str,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<codex_http_client::RouteAwareRequestBuilder, RequestError> {
        Ok(self
            .request(Method::POST, url)
            .headers(self.headers()?)
            .json(&TurnCostsRequest {
                threads: vec![ThreadTurnIds { thread_id, turn_ids: vec![turn_id] }],
                include_settled_response_ids: true,
            }))
    }
}

fn validate_thread_turn_costs(
    threads: &[ChatgptThreadTurnCosts],
    requested: &mut HashMap<&str, HashSet<&str>>,
) -> Result<(), RequestError> {
    for thread in threads {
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
    Ok(())
}

pub(super) fn decode_thread_estimate(
    body: &str,
    thread_id: &str,
    turn_id: &str,
) -> Result<Option<ChatgptThreadTurnCosts>, FailureStage> {
    let mut response: TurnCostsResponse =
        serde_json::from_str(body).map_err(|_| FailureStage::ResponseValidation)?;
    if response.threads.len() > 1 {
        return Err(FailureStage::ResponseValidation);
    }
    let mut requested = HashMap::from([(thread_id, HashSet::from([turn_id]))]);
    validate_thread_turn_costs(&response.threads, &mut requested)
        .map_err(|_| FailureStage::ResponseValidation)?;
    Ok(response.threads.pop())
}

