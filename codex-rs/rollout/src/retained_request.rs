//! Finds the request a rollout last retained for the conversation itself.

use std::collections::VecDeque;
use std::io;
use std::path::Path;

use serde_json::Value;

use crate::compression::open_rollout_line_reader;
use crate::payload_artifact::HydratedRecord;
use crate::payload_artifact::hydrate_record;
use crate::payload_artifact::is_context_replay_reference;

/// A checkpoint request beside or after the conversation's request is retained
/// too. More than a few in a row would be another problem.
const CANDIDATES: usize = 4;

pub struct RetainedRequest {
    pub sampling_request_id: String,
    pub physical_attempt_id: String,
    /// The complete request before it was reduced to a continuation.
    pub logical_request: Value,
    /// The history was replaced after this request, so the next one had to differ.
    pub history_replaced_since: bool,
}

/// The newest conversation request in the rollout before `current_attempt`.
/// Every body is several megabytes, so only the candidates are opened.
pub async fn last_retained_request(
    path: &Path,
    current_attempt: &str,
) -> io::Result<Option<RetainedRequest>> {
    let mut reader = open_rollout_line_reader(path).await?;
    reader.read_source_only();
    let mut candidates = VecDeque::<(String, bool)>::new();
    while let Some(line) = reader.next_line().await? {
        // The turn may already be recording its next requests.
        if line.contains(current_attempt) {
            break;
        }
        if is_context_replay_reference(&line) {
            if candidates.len() == CANDIDATES {
                candidates.pop_front();
            }
            candidates.push_back((line, false));
        } else if is_history_replacement(&line) {
            for (_, replaced) in &mut candidates {
                *replaced = true;
            }
        }
    }
    let path = path.to_path_buf();
    let current_attempt = current_attempt.to_owned();
    tokio::task::spawn_blocking(move || {
        for (line, history_replaced_since) in candidates.into_iter().rev() {
            let mut record: Value = match hydrate_record(&path, line, false, true, None, &mut None)? {
                HydratedRecord::Parsed(record) => record,
                HydratedRecord::Text(text) => serde_json::from_str(&text)?,
            };
            let payload = &mut record["payload"];
            if payload["capture"]["has_sampling_boundary"] != true
                || payload["physical_attempt_id"] == current_attempt.as_str()
            {
                continue;
            }
            let text = |value: &Value| value.as_str().map(str::to_owned);
            let (Some(sampling_request_id), Some(physical_attempt_id), Some(logical_request)) = (
                text(&payload["sampling_request_id"]),
                text(&payload["physical_attempt_id"]),
                payload["capture"]["logical_request_json"].as_str(),
            ) else {
                continue;
            };
            return Ok(Some(RetainedRequest {
                sampling_request_id,
                physical_attempt_id,
                logical_request: serde_json::from_str(logical_request)?,
                history_replaced_since,
            }));
        }
        Ok(None)
    })
    .await
    .map_err(io::Error::other)?
}

/// A checkpoint line can be large. Its type stands in the first bytes.
fn is_history_replacement(line: &str) -> bool {
    let head = &line[..line.floor_char_boundary(256)];
    head.contains(r#""type":"compacted""#) || head.contains(r#""item_type":"compacted""#)
}
