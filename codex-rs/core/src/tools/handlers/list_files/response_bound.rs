//! Owns keeping a listing response within its byte limit.

use codex_file_system::WalkStopReason;
use serde_json::json;

use crate::FunctionCallError;
use super::MAX_ENTRIES;

/// Rendering URI paths into native names and adding tool guidance can change
/// the size. Bound the actual canonical tool JSON, including legacy peers.
pub(super) fn bounded_listing_json(value: &mut serde_json::Value) -> Result<String, FunctionCallError> {
    let limit = codex_exec_server::MAX_WALK_RESPONSE_BYTES;
    let serialized = value.to_string();
    if serialized.len() <= limit {
        return Ok(serialized);
    }
    drop(serialized);

    let entries = std::mem::take(&mut value["entries"]);
    let errors = std::mem::take(&mut value["errors"]);
    let frontier = std::mem::take(&mut value["unexplored"]);
    let frontier = match frontier {
        serde_json::Value::Array(items) => items,
        _ => Vec::new(),
    };
    // A synthetic root marker is not itself a displaced walk stop.
    let actual_stop = |row: &serde_json::Value| row["reason"] != WalkStopReason::FrontierLimit.as_str();
    let known = frontier.iter().filter(|row| actual_stop(row)).count();
    let frontier_count = value.get("unexplored_omitted")
        .map_or(Some(0), serde_json::Value::as_u64)
        .map(|prior| prior.saturating_add(known as u64));
    value["unexplored_omitted"] = json!(frontier_count);
    value["entries"] = json!([]);
    value["errors"] = json!([]);
    value["complete"] = json!(false);
    value["truncated"] = json!(true);
    if let Some(summary) = value.get_mut("summary") {
        summary["totals_complete"] = json!(false);
    }
    let root = value["path"].clone();
    value["unexplored"] = json!([{
        "path": root,
        "reason": WalkStopReason::ResponseBytes.as_str(),
        "effectiveLimit": limit,
        "partiallyExamined": true,
        "recovery": walk_recovery(Some(WalkStopReason::ResponseBytes), limit, true),
    }]);
    value["recovery_guidance"] = json!("The rendered listing reached its byte limit. Re-list smaller subtrees or narrow the output; cutoffs do not provide a stable cursor.");

    let base_bytes = value.to_string().len();
    let Some(mut remaining) = limit.checked_sub(base_bytes) else {
        return Err(FunctionCallError::RespondToModel(
            "inspect_files/list response envelope exceeds its byte limit".into(),
        ));
    };
    // Alternate between recovery frontiers and errors before packing the
    // ordinary entry prefix. Later small diagnostics can fit when one doesn't.
    let errors = match errors {
        serde_json::Value::Array(items) => items,
        _ => Vec::new(),
    };
    let mut frontier = frontier.into_iter();
    let mut errors = errors.into_iter();
    let mut kept_frontier = 0;
    loop {
        let next_frontier = frontier.next();
        let next_error = errors.next();
        if next_frontier.is_none() && next_error.is_none() {
            break;
        }
        for (key, item) in [("unexplored", next_frontier), ("errors", next_error)] {
            if let Some(item) = item {
                let count_stop = key == "unexplored" && actual_stop(&item);
                if append_listing_row(&mut value[key], item, &mut remaining) && count_stop {
                    kept_frontier += 1_u64;
                }
            }
        }
    }
    value["unexplored_omitted"] = json!(frontier_count.map(|count| count.saturating_sub(kept_frontier)));
    if let serde_json::Value::Array(items) = entries {
        for item in items {
            if !append_listing_row(&mut value["entries"], item, &mut remaining) {
                break;
            }
        }
    }
    Ok(value.to_string())
}

fn append_listing_row(
    array: &mut serde_json::Value,
    item: serde_json::Value,
    remaining: &mut usize,
) -> bool {
    let Some(rows) = array.as_array_mut() else {
        return false;
    };
    let bytes = item.to_string().len() + usize::from(!rows.is_empty());
    let Some(after) = remaining.checked_sub(bytes) else {
        return false;
    };
    *remaining = after;
    rows.push(item);
    true
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum WalkRecovery {
    PartitionScope,
    RetryAfterResolvingGitignoreError,
    StartAtSubtree,
    RetryWithHigherMaxEntries,
    ReduceOutputOrUseAlternateEnumerator,
    UseAlternateEnumerator,
}

pub(super) fn walk_recovery(
    reason: Option<WalkStopReason>,
    limit: usize,
    partially_examined: bool,
) -> WalkRecovery {
    match (reason, partially_examined) {
        (Some(WalkStopReason::FrontierLimit), _) => WalkRecovery::PartitionScope,
        (Some(WalkStopReason::GitignoreUnavailable), _) => WalkRecovery::RetryAfterResolvingGitignoreError,
        (_, false) => WalkRecovery::StartAtSubtree,
        (Some(WalkStopReason::EntryLimit), true) if limit < MAX_ENTRIES => WalkRecovery::RetryWithHigherMaxEntries,
        (Some(WalkStopReason::ResponseBytes), true) => WalkRecovery::ReduceOutputOrUseAlternateEnumerator,
        _ => WalkRecovery::UseAlternateEnumerator,
    }
}
