//! Owns the translation of a rollout listing request into an index query.

use std::path::Path;
use std::path::PathBuf;

use chrono::Utc;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionSource;
use codex_utils_absolute_path::normalize_for_path_comparison;
use tracing::warn;

use crate::list::Cursor;
use crate::list::SortDirection;
use crate::list::ThreadSortKey;

fn cursor_to_anchor(cursor: Option<&Cursor>) -> Option<codex_state::Anchor> {
    let cursor = cursor?;
    let millis = cursor.timestamp().unix_timestamp_nanos() / 1_000_000;
    let millis = i64::try_from(millis).ok()?;
    let ts = chrono::DateTime::<Utc>::from_timestamp_millis(millis)?;
    Some(codex_state::Anchor {
        ts,
        id: cursor.thread_id(),
    })
}

fn cwd_filter_spellings(cwd: &Path) -> impl Iterator<Item = PathBuf> {
    use codex_utils_absolute_path::normalize_for_native_workdir;

    let canonical = normalize_for_path_comparison(cwd);
    let alternate = if canonical.is_err() {
        // A missing directory can still have an indexed canonical spelling.
        // Only expand prefixes that round-trip through the API's safe simplifier.
        let native = normalize_for_native_workdir(cwd);
        if native != cwd {
            Some(native)
        } else {
            cwd.to_str().and_then(|raw| {
                let verbatim = if let Some(tail) = raw.strip_prefix(r"\\") {
                    PathBuf::from(format!(r"\\?\UNC\{tail}"))
                } else {
                    PathBuf::from(format!(r"\\?\{raw}"))
                };
                (normalize_for_native_workdir(&verbatim) == cwd).then_some(verbatim)
            })
        }
    } else {
        None
    };
    std::iter::once(canonical.unwrap_or_else(|_| cwd.to_path_buf())).chain(alternate)
}

/// List thread metadata from SQLite without rollout directory traversal.
#[allow(clippy::too_many_arguments)]
pub async fn list_threads_db(
    context: &codex_state::StateRuntime,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    sort_direction: SortDirection,
    allowed_sources: &[SessionSource],
    cwd_filters: Option<&[PathBuf]>,
    relation_filter: Option<codex_state::ThreadRelationFilter>,
    archived: bool,
    project_id: Option<Option<&str>>,
    search_term: Option<&str>,
) -> anyhow::Result<codex_state::ThreadsPage> {
    list_threads_db_matching(
        context, page_size, cursor, sort_key, sort_direction, allowed_sources,
        cwd_filters, relation_filter, archived, project_id, search_term, None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn list_search_threads_db(
    context: &codex_state::StateRuntime,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    sort_direction: SortDirection,
    allowed_sources: &[SessionSource],
    archived: bool,
    candidate_ids: &[ThreadId],
) -> anyhow::Result<codex_state::ThreadsPage> {
    list_threads_db_matching(
        context, page_size, cursor, sort_key, sort_direction, allowed_sources,
        None, None, archived, None, None, Some(candidate_ids),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn list_threads_db_matching(
    context: &codex_state::StateRuntime,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    sort_direction: SortDirection,
    allowed_sources: &[SessionSource],
    cwd_filters: Option<&[PathBuf]>,
    relation_filter: Option<codex_state::ThreadRelationFilter>,
    archived: bool,
    project_id: Option<Option<&str>>,
    search_term: Option<&str>,
    candidate_ids: Option<&[ThreadId]>,
) -> anyhow::Result<codex_state::ThreadsPage> {
    let anchor = cursor_to_anchor(cursor);
    let allowed_sources: Vec<String> = allowed_sources
        .iter()
        .flat_map(codex_state::thread_metadata_codec::source_filter_values)
        .collect();
    let normalized_cwd_filters = cwd_filters.map(|filters| {
        filters
            .iter()
            .flat_map(|cwd| cwd_filter_spellings(cwd))
            .collect::<Vec<_>>()
    });
    let filters = codex_state::ThreadFilterOptions {
        project_id,
        archived_only: archived,
        allowed_sources: allowed_sources.as_slice(),
        cwd_filters: normalized_cwd_filters.as_deref(),
        anchor: anchor.as_ref(),
        sort_key,
        sort_direction,
        search_term,
    };
    context
        .list_threads(page_size, filters, relation_filter, candidate_ids)
        .await
}

/// Look up the rollout path for a thread id using SQLite.
pub async fn find_rollout_path_by_id(
    context: Option<&codex_state::StateRuntime>,
    thread_id: ThreadId,
    archived_only: Option<bool>,
    stage: &str,
) -> Option<PathBuf> {
    let ctx = context?;
    ctx.find_rollout_path_by_id(thread_id, archived_only)
        .await
        .unwrap_or_else(|err| {
            warn!(target: super::LOG_TARGET, "state db find_rollout_path_by_id failed during {stage}: {err}");
            None
        })
}
