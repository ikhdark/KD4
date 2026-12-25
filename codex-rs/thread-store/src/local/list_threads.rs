//! Returns one page of indexed threads.

mod page_cursor;

use std::collections::HashMap;

use codex_rollout::Cursor;

use super::LocalThreadStore;
use super::thread_index::require_thread_index;
use super::thread_index::stored_thread_from_index;
use crate::ListThreadsParams;
use crate::ThreadPage;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
pub(super) use page_cursor::backwards_cursor_position;
pub(super) use page_cursor::bind_cursor;
pub(super) use page_cursor::encode_rollout_cursor;
pub(super) use page_cursor::parse_bound_cursor;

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
