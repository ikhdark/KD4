use super::THREAD_PAGE_MAX_LIMIT;
use super::ThreadRequestProcessor;
use super::projection::apply_live_subagent_model;
use super::projection::is_spawned_subagent;
use super::projection::thread_from_stored_thread;
use super::request_phase_observation;
use super::thread_page_size;
use super::unsupported_thread_store_operation;
use crate::request_processors::AbsolutePathBuf;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::PathBuf;
use crate::request_processors::Result;
use crate::request_processors::SortDirection;
use crate::request_processors::StoreClearableField;
use crate::request_processors::StoreListThreadsParams;
use crate::request_processors::StoreSearchThreadsParams;
use crate::request_processors::StoreSortDirection;
use crate::request_processors::StoreThreadRelationFilter;
use crate::request_processors::StoreThreadSortKey;
use crate::request_processors::StoredThread;
use crate::request_processors::Thread;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadListCwdFilter;
use crate::request_processors::ThreadListParams;
use crate::request_processors::ThreadListResponse;
use crate::request_processors::ThreadLoadedListParams;
use crate::request_processors::ThreadLoadedListResponse;
use crate::request_processors::ThreadSearchParams;
use crate::request_processors::ThreadSearchResponse;
use crate::request_processors::ThreadSearchResult;
use crate::request_processors::ThreadSortKey;
use crate::request_processors::ThreadSourceKind;
use crate::request_processors::ThreadStore;
use crate::request_processors::ThreadStoreError;
use crate::request_processors::compute_source_filters;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_params;
use crate::request_processors::invalid_request;
use crate::request_processors::source_kind_matches;
use crate::request_processors::with_thread_spawn_agent_metadata;

const MAX_STORAGE_PAGES_PER_LIST_RPC: usize = 16;

fn thread_store_sort_key(sort_key: Option<ThreadSortKey>) -> StoreThreadSortKey {
    match sort_key.unwrap_or(ThreadSortKey::CreatedAt) {
        ThreadSortKey::CreatedAt => StoreThreadSortKey::CreatedAt,
        ThreadSortKey::UpdatedAt => StoreThreadSortKey::UpdatedAt,
        ThreadSortKey::RecencyAt => StoreThreadSortKey::RecencyAt,
    }
}

fn thread_store_sort_direction(sort_direction: SortDirection) -> StoreSortDirection {
    match sort_direction {
        SortDirection::Asc => StoreSortDirection::Asc,
        SortDirection::Desc => StoreSortDirection::Desc,
    }
}

struct ThreadListFilters {
    project_id: StoreClearableField<String>,
    source_kinds: Option<Vec<ThreadSourceKind>>,
    archived: bool,
    cwd_filters: Option<Vec<PathBuf>>,
    search_term: Option<String>,
    relation_filter: Option<StoreThreadRelationFilter>,
}

fn normalize_thread_list_cwd_filters(
    cwd: Option<ThreadListCwdFilter>,
) -> Result<Option<Vec<PathBuf>>, JSONRPCErrorError> {
    let Some(cwd) = cwd else {
        return Ok(None);
    };

    let cwds = match cwd {
        ThreadListCwdFilter::One(cwd) => vec![cwd],
        ThreadListCwdFilter::Many(cwds) => cwds,
    };
    let mut normalized_cwds = Vec::with_capacity(cwds.len());
    for cwd in cwds {
        let cwd = AbsolutePathBuf::relative_to_current_dir(cwd.as_str())
            .map(AbsolutePathBuf::into_path_buf)
            .map_err(|err| {
                invalid_params(format!("invalid thread/list cwd filter `{cwd}`: {err}"))
            })?;
        normalized_cwds.push(cwd);
    }

    Ok(Some(normalized_cwds))
}

impl ThreadRequestProcessor {
    async fn refresh_loaded_thread_statuses(&self, threads: &mut [Thread]) {
        let thread_ids = threads.iter().map(|thread| thread.id.clone()).collect();
        let statuses = self
            .thread_watch_manager
            .loaded_statuses_for_threads(thread_ids)
            .await;
        for thread in threads {
            if let Some(status) = statuses.get(&thread.id) {
                thread.status = status.clone();
            }
            // A legacy worker's stored session can be its own thread ID.
            // Core recovers the actual session from ancestry when loading it.
            if is_spawned_subagent(thread)
                && let Ok(id) = ThreadId::from_string(&thread.id)
                && let Ok(loaded) = self.thread_manager.get_thread(id).await
            {
                thread.session_id = loaded.session_configured().session_id.to_string();
                apply_live_subagent_model(thread, &loaded.config_snapshot().await);
            }
        }
    }

    pub(crate) async fn thread_list(
        &self,
        params: ThreadListParams,
        diagnostic_operation: Option<&str>,
    ) -> Result<ThreadListResponse, JSONRPCErrorError> {
        let ThreadListParams {
            cursor,
            limit,
            sort_key,
            sort_direction,
            source_kinds,
            archived,
            project_id,
            cwd,
            search_term,
            parent_thread_id,
            ancestor_thread_id,
        } = params;
        if project_id.is_some() && !self.thread_store.supports_projects() {
            return Err(unsupported_thread_store_operation("projects"));
        }
        if let Some(Some(id)) = project_id.as_ref() {
            if id.is_empty() {
                return Err(crate::error_code::invalid_params(
                    "projectId must not be empty",
                ));
            }
            match self.thread_store.read_project(id.clone()).await {
                Ok(Some(_)) => {}
                Ok(None) => {
                    return Err(crate::error_code::invalid_params(format!(
                        "project not found: {id}"
                    )));
                }
                Err(err) => return Err(internal_error(format!("failed to read project: {err}"))),
            }
        }
        let cwd_filters = normalize_thread_list_cwd_filters(cwd)?;
        let relation_filter = match (parent_thread_id, ancestor_thread_id) {
            (Some(_), Some(_)) => {
                return Err(invalid_request(
                    "parentThreadId and ancestorThreadId are mutually exclusive",
                ));
            }
            (Some(parent_thread_id), None) => Some(StoreThreadRelationFilter::DirectChildrenOf(
                ThreadId::from_string(&parent_thread_id)
                    .map_err(|err| invalid_request(format!("invalid parent thread id: {err}")))?,
            )),
            (None, Some(ancestor_thread_id)) => Some(StoreThreadRelationFilter::DescendantsOf(
                ThreadId::from_string(&ancestor_thread_id)
                    .map_err(|err| invalid_request(format!("invalid ancestor thread id: {err}")))?,
            )),
            (None, None) => None,
        };

        let requested_page_size = thread_page_size(limit);
        let store_sort_key = thread_store_sort_key(sort_key);
        let sort_direction = sort_direction.unwrap_or(SortDirection::Desc);
        let (stored_threads, next_cursor, backwards_cursor) = self
            .list_threads_common(
                requested_page_size,
                cursor,
                store_sort_key,
                sort_direction,
                ThreadListFilters {
                    project_id,
                    source_kinds,
                    archived: archived.unwrap_or(false),
                    cwd_filters,
                    search_term,
                    relation_filter,
                },
                diagnostic_operation,
            )
            .await?;
        let mut threads = Vec::with_capacity(stored_threads.len());

        for stored_thread in stored_threads {
            let (mut thread, _) = thread_from_stored_thread(
                stored_thread,
                &self.config.cwd,
            );
            bound_thread_page_preview(&mut thread);
            threads.push(thread);
        }
        let status_observation = request_phase_observation(diagnostic_operation, "thread_list_status_hydration");
        self.refresh_loaded_thread_statuses(&mut threads).await;
        if let Some(observation) = status_observation {
            observation.finish("completed", serde_json::Value::Null);
        }
        Ok(ThreadListResponse {
            data: threads,
            next_cursor,
            backwards_cursor,
        })
    }

    pub(crate) async fn thread_search(
        &self,
        params: ThreadSearchParams,
    ) -> Result<ThreadSearchResponse, JSONRPCErrorError> {
        // Content-free, opt-in observation of the actual public search owner.
        // The disabled path does not read the clock or format query/thread data.
        let observed_at = tracing::enabled!(target: "codex_storage_search", tracing::Level::TRACE)
            .then(std::time::Instant::now);
        let ThreadSearchParams {
            cursor,
            limit,
            sort_key,
            sort_direction,
            source_kinds,
            archived,
            search_term,
        } = params;
        let search_term = search_term.trim().to_string();
        let search_term = (!search_term.is_empty())
            .then_some(search_term)
            .ok_or_else(|| invalid_request("thread/search requires a non-empty searchTerm"))?;
        let requested_page_size = thread_page_size(limit);
        let store_sort_key = thread_store_sort_key(sort_key);
        let store_sort_direction = sort_direction.unwrap_or(SortDirection::Desc);
        let (allowed_sources, source_kind_filter) = compute_source_filters(source_kinds);
        let mut cursor_obj = cursor;
        let mut remaining = requested_page_size;
        let mut search_results = Vec::with_capacity(requested_page_size);
        let mut next_cursor = None;
        let mut store_search_calls = 0_u64;

        // A selective post-filter can discard every row in a storage page.
        // Return its exact continuation instead of walking the entire catalog.
        for _ in 0..MAX_STORAGE_PAGES_PER_LIST_RPC {
            store_search_calls += 1;
            let page = self
                .thread_store
                .search_threads(StoreSearchThreadsParams {
                    page_size: remaining.min(THREAD_PAGE_MAX_LIMIT),
                    cursor: cursor_obj.clone(),
                    sort_key: store_sort_key,
                    sort_direction: thread_store_sort_direction(store_sort_direction),
                    allowed_sources: allowed_sources.clone(),
                    archived: archived.unwrap_or(false),
                    search_term: search_term.clone(),
                })
                .await
                .map_err(thread_store_list_error)
                .and_then(|page| {
                    ensure_thread_page_cursor_advances(
                        cursor_obj.as_deref(),
                        page.next_cursor.as_deref(),
                    )?;
                    Ok(page)
                })
                .inspect_err(|_| {
                    if let Some(started) = observed_at {
                        tracing::trace!(target: "codex_storage_search", stage = "thread_search",
                            success = false, store_search_calls, returned_rows = 0_u64,
                            elapsed_us = started.elapsed().as_micros() as u64);
                    }
                })?;

            for result in page.items {
                let source = with_thread_spawn_agent_metadata(
                    result.thread.source.clone(),
                    result.thread.agent_nickname.clone(),
                    result.thread.agent_role.clone(),
                );
                if source_kind_filter
                    .as_ref()
                    .is_none_or(|filter| source_kind_matches(&source, filter))
                {
                    search_results.push(result);
                    if search_results.len() >= requested_page_size {
                        break;
                    }
                }
            }

            remaining = requested_page_size.saturating_sub(search_results.len());
            next_cursor = page.next_cursor;
            if remaining == 0 || page.stop_refill_at_window_boundary {
                break;
            }

            let Some(cursor_val) = next_cursor.clone() else {
                break;
            };
            cursor_obj = Some(cursor_val);
        }

        let backwards_cursor = search_results.first()
            .and_then(|result| result.backwards_cursor.clone());
        let mut threads = Vec::with_capacity(search_results.len());
        let mut snippets = Vec::with_capacity(search_results.len());
        for result in search_results {
            let (mut thread, _) = thread_from_stored_thread(
                result.thread,
                &self.config.cwd,
            );
            bound_thread_page_preview(&mut thread);
            threads.push(thread);
            snippets.push(result.snippet);
        }
        self.refresh_loaded_thread_statuses(&mut threads).await;
        let data: Vec<_> = threads
            .into_iter()
            .zip(snippets)
            .map(|(thread, snippet)| ThreadSearchResult { thread, snippet })
            .collect();

        if let Some(started) = observed_at {
            tracing::trace!(target: "codex_storage_search", stage = "thread_search",
                success = true, store_search_calls, returned_rows = data.len() as u64,
                elapsed_us = started.elapsed().as_micros() as u64);
        }
        Ok(ThreadSearchResponse {
            data,
            next_cursor,
            backwards_cursor,
        })
    }

    pub(crate) async fn thread_loaded_list(
        &self,
        params: ThreadLoadedListParams,
    ) -> Result<ThreadLoadedListResponse, JSONRPCErrorError> {
        let ThreadLoadedListParams { cursor, limit } = params;
        let cursor = cursor
            .map(|cursor| {
                ThreadId::from_string(&cursor)
                    .map(|id| id.to_string())
                    .map_err(|_| invalid_request(format!("invalid cursor: {cursor}")))
            })
            .transpose()?;
        let mut data: Vec<String> = self
            .thread_manager
            .list_thread_ids()
            .await
            .into_iter()
            .map(|thread_id| thread_id.to_string())
            .collect();

        if data.is_empty() {
            return Ok(ThreadLoadedListResponse {
                data,
                next_cursor: None,
            });
        }

        data.sort();
        let total = data.len();
        let start = match cursor {
            Some(cursor) => match data.binary_search(&cursor) {
                Ok(idx) => idx + 1,
                Err(idx) => idx,
            },
            None => 0,
        };

        let effective_limit = limit.map_or(total, |limit| limit.max(1) as usize);
        let end = start.saturating_add(effective_limit).min(total);
        let page = if start == 0 && end == total {
            data
        } else {
            let mut page = Vec::with_capacity(end - start);
            page.extend(data.into_iter().skip(start).take(end - start));
            page
        };
        let next_cursor = page.last().filter(|_| end < total).cloned();

        Ok(ThreadLoadedListResponse {
            data: page,
            next_cursor,
        })
    }

    async fn list_threads_common(
        &self,
        requested_page_size: usize,
        cursor: Option<String>,
        sort_key: StoreThreadSortKey,
        sort_direction: SortDirection,
        filters: ThreadListFilters,
        diagnostic_operation: Option<&str>,
    ) -> Result<(Vec<StoredThread>, Option<String>, Option<String>), JSONRPCErrorError> {
        let ThreadListFilters {
            project_id,
            source_kinds,
            archived,
            cwd_filters,
            search_term,
            relation_filter,
        } = filters;
        let mut cursor_obj = cursor;
        let mut remaining = requested_page_size;
        let mut items = Vec::with_capacity(requested_page_size);
        let mut next_cursor: Option<String> = None;
        let mut backwards_cursor: Option<String> = None;

        let (allowed_sources_vec, source_kind_filter) =
            if relation_filter.is_some() && source_kinds.is_none() {
                (Vec::new(), None)
            } else {
                compute_source_filters(source_kinds)
            };
        let allowed_sources = allowed_sources_vec.as_slice();
        let store_sort_direction = thread_store_sort_direction(sort_direction);

        // Selective filters can discard every storage row. Preserve the exact
        // cursor rather than scanning the whole catalog to fill one RPC page.
        for _ in 0..MAX_STORAGE_PAGES_PER_LIST_RPC {
            let page_size = remaining.min(THREAD_PAGE_MAX_LIMIT);
            if let Some(operation) = diagnostic_operation {
                let _ = codex_protocol::timing::observations::record(
                    "thread_list_storage_selection", "", "", operation,
                    serde_json::json!({"page_size":page_size, "has_cursor":cursor_obj.is_some(),
                        "storage_mode":"state_db_only"}),
                );
            }
            let observation = request_phase_observation(diagnostic_operation, "thread_list_store_page");
            let page = self
                .thread_store
                .list_threads(StoreListThreadsParams {
                    project_id: project_id.clone(),
                    page_size,
                    cursor: cursor_obj.clone(),
                    sort_key,
                    sort_direction: store_sort_direction,
                    allowed_sources: allowed_sources.to_vec(),
                    cwd_filters: cwd_filters.clone(),
                    archived,
                    search_term: search_term.clone(),
                    relation_filter,
                })
                .await
                .map_err(thread_store_list_error)
                .and_then(|page| {
                    ensure_thread_page_cursor_advances(
                        cursor_obj.as_deref(),
                        page.next_cursor.as_deref(),
                    )?;
                    Ok(page)
                });
            if let Some(observation) = observation {
                observation.finish(if page.is_ok() { "completed" } else { "error" }, serde_json::Value::Null);
            }
            let page = page?;

            let mut filtered = Vec::with_capacity(page.items.len());
            for it in page.items {
                let source = with_thread_spawn_agent_metadata(
                    it.source.clone(),
                    it.agent_nickname.clone(),
                    it.agent_role.clone(),
                );
                if source_kind_filter
                    .as_ref()
                    .is_none_or(|filter| source_kind_matches(&source, filter))
                {
                    if items.is_empty() && filtered.is_empty() {
                        backwards_cursor = page
                            .item_backwards_cursors
                            .get(&it.thread_id)
                            .cloned();
                    }
                    filtered.push(it);
                    if filtered.len() >= remaining {
                        break;
                    }
                }
            }
            items.extend(filtered);
            remaining = requested_page_size.saturating_sub(items.len());

            next_cursor = page.next_cursor;
            if remaining == 0 {
                break;
            }

            let Some(cursor_val) = next_cursor.clone() else {
                break;
            };
            cursor_obj = Some(cursor_val);
        }

        Ok((items, next_cursor, backwards_cursor))
    }
}

fn thread_store_list_error(err: ThreadStoreError) -> JSONRPCErrorError {
    match err {
        ThreadStoreError::InvalidRequest { message } => invalid_request(message),
        ThreadStoreError::Unsupported { operation } => {
            unsupported_thread_store_operation(operation)
        }
        err => internal_error(format!("failed to list threads: {err}")),
    }
}

fn ensure_thread_page_cursor_advances(
    request: Option<&str>,
    continuation: Option<&str>,
) -> Result<(), JSONRPCErrorError> {
    // A repeated cursor is not exhaustion. Reject it even on a full page so
    // clients cannot mistake it for a usable continuation.
    if continuation.is_some() && request == continuation {
        return Err(internal_error("thread pagination did not advance"));
    }
    Ok(())
}

/// A thread page repeats every thread's whole first message as its preview, so
/// a page of long prompts is tens of megabytes sent only to show titles. Keep
/// the start of the message and the start of the text titles come from: whatever
/// follows the last request marker, or a delegation's input. Reading or resuming
/// one thread still returns its whole preview.
fn bound_thread_page_preview(thread: &mut Thread) {
    const PREVIEW_CHARS: usize = 4096;

    fn excerpt_end(text: &str) -> Option<usize> {
        text.char_indices().nth(PREVIEW_CHARS).map(|(end, _)| end)
    }

    if excerpt_end(&thread.preview).is_none() {
        return;
    }
    // A delegation stays a well-formed envelope around its shortened input.
    let envelope = thread.preview.trim();
    let (open, message, close) = if envelope.starts_with("<codex_delegation>")
        && envelope.ends_with("</codex_delegation>")
        && let Some(start) = envelope.find("<input>").map(|at| at + "<input>".len())
        && let Some(end) = envelope[start..].find("</input>").map(|at| start + at)
    {
        (&envelope[..start], &envelope[start..end], &envelope[end..])
    } else {
        ("", thread.preview.as_str(), "")
    };
    let request_start = ["## My request for Codex:", "## My request:"]
        .into_iter()
        .filter_map(|marker| message.rfind(marker))
        .max()
        .unwrap_or_default();
    let (context, request) = message.split_at(request_start);

    let mut preview = String::from(open);
    match excerpt_end(context) {
        Some(end) => {
            preview.push_str(&context[..end]);
            preview.push_str("…\n\n");
        }
        None => preview.push_str(context),
    }
    match excerpt_end(request) {
        Some(end) => {
            preview.push_str(&request[..end]);
            preview.push('…');
        }
        None => preview.push_str(request),
    }
    preview.push_str(close);
    thread.preview = preview;
}
