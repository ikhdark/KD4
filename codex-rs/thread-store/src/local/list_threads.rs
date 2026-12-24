use std::collections::HashMap;

use chrono::Duration as ChronoDuration;
use chrono::SecondsFormat;
use codex_rollout::Cursor;
use codex_rollout::parse_cursor;

use super::LocalThreadStore;
use super::thread_index::require_thread_index;
use super::thread_index::stored_thread_from_index;
use crate::ListThreadsParams;
use crate::SortDirection;
use crate::ThreadPage;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

const THREAD_LIST_CURSOR_PREFIX: &str = "thread-list-v2:";

pub(super) async fn list_threads(
    store: &LocalThreadStore,
    params: ListThreadsParams,
) -> ThreadStoreResult<ThreadPage> {
    let cursor = params
        .cursor
        .as_deref()
        .map(parse_bound_cursor)
        .transpose()?;
    let db = require_thread_index(store).await?;
    let page = codex_rollout::state_integration::list_threads_db(
        &db,
        params.page_size,
        cursor.as_ref(),
        params.sort_key,
        params.sort_direction,
        &params.allowed_sources,
        params.cwd_filters.as_deref(),
        params.relation_filter,
        params.archived,
        params.project_id.as_ref().map(Option::as_deref),
        params.search_term.as_deref(),
    )
    .await
    .map_err(|error| ThreadStoreError::Internal {
        message: format!("failed to query thread index: {error}"),
    })?;

    let next_cursor = page
        .next_anchor
        .map(Cursor::try_from)
        .transpose()
        .map_err(|error| ThreadStoreError::Internal {
            message: format!("failed to construct thread-list cursor: {error}"),
        })?
        .as_ref()
        .map(encode_rollout_cursor)
        .transpose()?;
    let item_backwards_cursors = page
        .items
        .iter()
        .filter_map(|row| {
            let timestamp = row.sort_anchor(params.sort_key).ts;
            let position = backwards_cursor_position(timestamp, params.sort_direction)?;
            Some((row.id, bind_cursor(&position)))
        })
        .collect::<HashMap<_, _>>();

    let items = page
        .items
        .into_iter()
        .map(|metadata| {
            let id = metadata.id;
            let mut thread = stored_thread_from_index(metadata);
            if params.relation_filter.is_some() {
                thread.parent_thread_id = page.parent_thread_ids.get(&id).copied();
            }
            thread
        })
        .collect::<Vec<_>>();
    let backwards_cursor = items
        .first()
        .and_then(|thread| item_backwards_cursors.get(&thread.thread_id).cloned());

    Ok(ThreadPage {
        items,
        next_cursor,
        backwards_cursor,
        item_backwards_cursors,
    })
}

pub(super) fn parse_bound_cursor(token: &str) -> ThreadStoreResult<Cursor> {
    token
        .strip_prefix(THREAD_LIST_CURSOR_PREFIX)
        .and_then(parse_cursor)
        .ok_or_else(|| ThreadStoreError::InvalidRequest {
            message: format!("invalid cursor: {token}"),
        })
}

pub(super) fn encode_rollout_cursor(cursor: &Cursor) -> ThreadStoreResult<String> {
    let position = serde_json::to_value(cursor)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or_else(|| ThreadStoreError::Internal {
            message: "failed to serialize thread-list cursor".to_string(),
        })?;
    Ok(bind_cursor(&position))
}

pub(super) fn bind_cursor(position: &str) -> String {
    format!("{THREAD_LIST_CURSOR_PREFIX}{position}")
}

pub(super) fn backwards_cursor_position(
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
