//! Owns the cursor text that a thread page hands to its client.

use chrono::Duration as ChronoDuration;
use chrono::SecondsFormat;
use codex_rollout::Cursor;
use codex_rollout::parse_cursor;

use crate::SortDirection;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

const THREAD_LIST_CURSOR_PREFIX: &str = "thread-list-v2:";

pub(in crate::local) fn parse_bound_cursor(token: &str) -> ThreadStoreResult<Cursor> {
    token
        .strip_prefix(THREAD_LIST_CURSOR_PREFIX)
        .and_then(parse_cursor)
        .ok_or_else(|| ThreadStoreError::InvalidRequest {
            message: format!("invalid cursor: {token}"),
        })
}

pub(in crate::local) fn encode_rollout_cursor(cursor: &Cursor) -> ThreadStoreResult<String> {
    let position = serde_json::to_value(cursor)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or_else(|| ThreadStoreError::Internal {
            message: "failed to serialize thread-list cursor".to_string(),
        })?;
    Ok(bind_cursor(&position))
}

pub(in crate::local) fn bind_cursor(position: &str) -> String {
    format!("{THREAD_LIST_CURSOR_PREFIX}{position}")
}

pub(in crate::local) fn backwards_cursor_position(
    timestamp: chrono::DateTime<chrono::Utc>,
    sort_direction: SortDirection,
) -> Option<String> {
    // Reverse seeks use a strict timestamp comparison without an ID. Include
    // the entire second visible to the client, not just the anchor millisecond.
    let second = chrono::DateTime::from_timestamp(timestamp.timestamp(), 0)?;
    let timestamp = match sort_direction {
        SortDirection::Asc => second.checked_add_signed(ChronoDuration::seconds(1))?,
        SortDirection::Desc => second.checked_sub_signed(ChronoDuration::milliseconds(1))?,
    };
    Some(timestamp.to_rfc3339_opts(SecondsFormat::Millis, true))
}
