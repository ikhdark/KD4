//! Owns the filtered listing query over thread rows.

use crate::SortDirection;
use crate::SortKey;
use crate::ThreadMetadata;
use crate::ThreadsPage;
use crate::model::ThreadRow;
use crate::model::datetime_to_epoch_millis;
use super::push_thread_select_columns;
use super::push_thread_select_columns_with_parent;
use super::super::*;

const LEGACY_NAME_ELIGIBLE: &str = "NOT threads.title_is_explicit AND
    (trim(threads.title) = '' OR trim(threads.title) = trim(threads.first_user_message))";

impl StateRuntime {
    /// Find threads whose user-facing title exactly matches `title`, newest first.
    ///
    /// There is no cwd filter: metadata writers store a canonicalized cwd, which need not match
    /// a caller's configured cwd textually, so callers compare cwd after path normalization.
    pub async fn find_threads_by_exact_title(
        &self,
        title: &str,
        allowed_sources: &[String],
        archived_only: bool,
    ) -> anyhow::Result<Vec<crate::ThreadMetadata>> {
        let mut builder = QueryBuilder::<Sqlite>::new("");
        push_thread_select_columns(&mut builder);
        builder.push(" FROM threads");
        push_thread_filters(
            &mut builder,
            ThreadFilterOptions {
                project_id: None,
                archived_only,
                allowed_sources,
                cwd_filters: None,
                anchor: None,
                sort_key: crate::SortKey::UpdatedAt,
                sort_direction: SortDirection::Desc,
                search_term: None,
            },
            /*include_empty_preview*/ false,
            /*include_thread_id_tiebreaker*/ false,
        );
        builder.push(" AND (threads.title = ");
        builder.push_bind(title);
        builder.push(" OR (");
        builder.push(LEGACY_NAME_ELIGIBLE);
        builder.push(" AND threads.legacy_name = ");
        builder.push_bind(title);
        builder.push(")) ORDER BY threads.updated_at_ms DESC, threads.id DESC");

        let mut tx = self.pool.begin().await?;
        Self::ensure_thread_index_coverage_on_reader(&mut tx).await?;
        let rows = builder.build().fetch_all(&mut *tx).await?;
        tx.commit().await?;
        rows.iter()
            .map(|row| ThreadRow::try_from_row(row).and_then(crate::ThreadMetadata::try_from))
            .collect()
    }

    /// List an authoritative page from a single certified snapshot.
    pub async fn list_threads(
        &self,
        page_size: usize,
        filters: ThreadFilterOptions<'_>,
        relation_filter: Option<crate::ThreadRelationFilter>,
        candidate_ids: Option<&[ThreadId]>,
    ) -> anyhow::Result<crate::ThreadsPage> {
        let limit = i64::try_from(page_size).ok()
            .and_then(|size| size.checked_add(1))
            .ok_or_else(|| anyhow::anyhow!("thread page size leaves no room for the SQLite lookahead row"))?;

        let mut builder = QueryBuilder::<Sqlite>::new("");
        let candidate_ids = candidate_ids.map(serde_json::to_string).transpose()?;
        push_list_threads_query(&mut builder, filters, relation_filter, candidate_ids, limit);

        let mut tx = self.pool.begin().await?;
        Self::ensure_thread_index_coverage_on_reader(&mut tx).await?;
        let rows = builder.build().fetch_all(&mut *tx).await?;
        tx.commit().await?;
        let mut items = Vec::with_capacity(rows.len());
        let mut parent_thread_ids = std::collections::HashMap::new();
        for row in rows {
            let item = ThreadRow::try_from_row(&row).and_then(ThreadMetadata::try_from)?;
            if let Some(parent_thread_id) = item.current_parent_thread_id {
                parent_thread_ids.insert(item.id, parent_thread_id);
            }
            items.push(item);
        }
        let num_scanned_rows = items.len();
        let next_anchor = if items.len() > page_size {
            if let Some(overflow_item) = items.pop() {
                parent_thread_ids.remove(&overflow_item.id);
            }
            items.last().map(|item| item.sort_anchor(filters.sort_key))
        } else {
            None
        };
        Ok(ThreadsPage {
            items,
            parent_thread_ids,
            next_anchor,
            num_scanned_rows,
        })
    }
}

fn push_list_threads_query(
    builder: &mut QueryBuilder<Sqlite>,
    filters: ThreadFilterOptions<'_>,
    relation_filter: Option<crate::ThreadRelationFilter>,
    candidate_ids: Option<String>,
    limit: i64,
) {
    if let Some(crate::ThreadRelationFilter::DescendantsOf(ancestor_thread_id)) = relation_filter {
        builder.push(
            r#"
WITH RECURSIVE subtree(child_thread_id, parent_thread_id) AS (
    SELECT child_thread_id, parent_thread_id
    FROM thread_spawn_edges
    WHERE parent_thread_id =
"#,
        );
        builder.push_bind(ancestor_thread_id.to_string());
        builder.push(
            r#"
    UNION
    SELECT edge.child_thread_id, edge.parent_thread_id
    FROM thread_spawn_edges AS edge
    JOIN subtree ON edge.parent_thread_id = subtree.child_thread_id
)
"#,
        );
    }
    let (parent_column, from) = match relation_filter {
        Some(crate::ThreadRelationFilter::DirectChildrenOf(_)) => (
            "listed_edge.parent_thread_id",
            " FROM thread_spawn_edges AS listed_edge CROSS JOIN threads ON threads.id = listed_edge.child_thread_id",
        ),
        Some(crate::ThreadRelationFilter::DescendantsOf(_)) => (
            "subtree.parent_thread_id",
            " FROM subtree CROSS JOIN threads ON threads.id = subtree.child_thread_id",
        ),
        None if filters.search_term.is_some_and(|term| !term.is_empty())
            && matches!(filters.project_id, Some(Some(_)))
            && filters.cwd_filters.is_none()
            && candidate_ids.is_none() =>
        {
            // A small page or a sparse substring must not make the global
            // timestamp index scan unrelated projects before applying instr.
            // Both indexes cover the exact project scope; use the active
            // recency index where its partial predicate is guaranteed.
            let from = match (filters.sort_key, filters.archived_only) {
                (SortKey::RecencyAt, false) => " FROM threads INDEXED BY idx_threads_project_recency LEFT JOIN thread_spawn_edges AS listed_edge ON listed_edge.child_thread_id = threads.id",
                _ => " FROM threads INDEXED BY idx_threads_project_id LEFT JOIN thread_spawn_edges AS listed_edge ON listed_edge.child_thread_id = threads.id",
            };
            ("listed_edge.parent_thread_id", from)
        }
        None => (
            "listed_edge.parent_thread_id",
            " FROM threads LEFT JOIN thread_spawn_edges AS listed_edge ON listed_edge.child_thread_id = threads.id",
        ),
    };
    push_thread_select_columns_with_parent(builder, parent_column);
    // SQLite may otherwise reorder these joins and scan the global timestamp index before
    // checking the relationship. CROSS JOIN keeps the selective edge/subtree traversal first.
    builder.push(from);
    let include_thread_id_tiebreaker = true;
    push_thread_filters(
        builder,
        filters,
        relation_filter.is_some(),
        include_thread_id_tiebreaker,
    );
    match relation_filter {
        Some(crate::ThreadRelationFilter::DirectChildrenOf(parent_thread_id)) => {
            builder.push(" AND listed_edge.parent_thread_id = ");
            builder.push_bind(parent_thread_id.to_string());
        }
        Some(crate::ThreadRelationFilter::DescendantsOf(ancestor_thread_id)) => {
            builder.push(" AND subtree.child_thread_id != ");
            builder.push_bind(ancestor_thread_id.to_string());
        }
        None => {}
    }
    let restrict_candidates = candidate_ids.is_some();
    if let Some(candidate_ids) = candidate_ids {
        builder
            .push(" AND threads.id IN (SELECT value FROM json_each(")
            .push_bind(candidate_ids)
            .push("))");
    }
    let order_by_index = match (relation_filter, filters.cwd_filters) {
        (None, _) if restrict_candidates => OrderByIndex::Disabled,
        // Relationship listings are expected to be much smaller than the global thread table.
        // Prefer the spawn-edge index and sort the matching subtree instead of scanning the
        // timestamp index until enough related threads happen to be found.
        (Some(_), _) => OrderByIndex::Disabled,
        // Multi-cwd listing is supported but at the time of writing has no current use in production.
        // Preserve its query plan so the global timestamp index does not regress cwd filtering into a scan.
        (None, Some(cwd_filters)) if cwd_filters.len() > 1 => OrderByIndex::Disabled,
        (None, Some(_) | None) => OrderByIndex::Enabled,
    };
    push_thread_order_and_limit(
        builder,
        filters.sort_key,
        filters.sort_direction,
        order_by_index,
        include_thread_id_tiebreaker,
        limit,
    );
}

#[derive(Clone, Copy)]
pub struct ThreadFilterOptions<'a> {
    pub project_id: Option<Option<&'a str>>,
    pub archived_only: bool,
    pub allowed_sources: &'a [String],
    pub cwd_filters: Option<&'a [PathBuf]>,
    pub anchor: Option<&'a crate::Anchor>,
    pub sort_key: SortKey,
    pub sort_direction: SortDirection,
    pub search_term: Option<&'a str>,
}

pub(in crate::runtime) fn push_thread_filters<'a>(
    builder: &mut QueryBuilder<Sqlite>,
    options: ThreadFilterOptions<'a>,
    include_empty_preview: bool,
    include_thread_id_tiebreaker: bool,
) {
    let ThreadFilterOptions {
        project_id,
        archived_only,
        allowed_sources,
        cwd_filters,
        anchor,
        sort_key,
        sort_direction,
        search_term,
    } = options;
    builder.push(" WHERE 1 = 1");
    match project_id {
        Some(Some(id)) => {
            builder.push(" AND threads.project_id = ").push_bind(id);
        }
        Some(None) => {
            builder.push(" AND threads.project_id IS NULL");
        }
        None => {}
    }
    if archived_only {
        builder.push(" AND threads.archived = 1");
    } else {
        builder.push(" AND threads.archived = 0");
    }
    if !include_empty_preview && !archived_only {
        builder.push(" AND threads.preview <> ''");
    }
    // One SQLite variable per collection, independent of duplicate filters
    // and the number of legacy source spellings.
    if !allowed_sources.is_empty() {
        builder
            .push(" AND threads.source IN (SELECT value FROM json_each(")
            .push_bind(sqlx::types::Json(allowed_sources))
            .push("))");
    }
    match cwd_filters {
        Some([]) => {
            builder.push(" AND 1 = 0");
        }
        Some([cwd]) => {
            builder.push(" AND threads.cwd = ").push_bind(cwd.display().to_string());
        }
        Some(cwds) => {
            let paths = cwds.iter().map(|cwd| cwd.display().to_string()).collect::<Vec<_>>();
            builder
                .push(" AND threads.cwd IN (SELECT value FROM json_each(")
                .push_bind(sqlx::types::Json(paths))
                .push("))");
        }
        None => {}
    }
    if let Some(search_term) = search_term {
        builder.push(" AND (instr(threads.title, ");
        builder.push_bind(search_term);
        builder.push(") > 0 OR instr(threads.preview, ");
        builder.push_bind(search_term);
        builder.push(") > 0 OR (");
        builder.push(LEGACY_NAME_ELIGIBLE);
        builder.push(" AND instr(threads.legacy_name, ");
        builder.push_bind(search_term);
        builder.push(") > 0))");
    }
    if let Some(anchor) = anchor {
        let anchor_ts = datetime_to_epoch_millis(anchor.ts);
        let column = thread_sort_column(sort_key);
        let operator = match sort_direction {
            SortDirection::Asc => ">",
            SortDirection::Desc => "<",
        };
        if include_thread_id_tiebreaker && let Some(anchor_id) = anchor.id {
            // A row-value range lets SQLite seek into the composite ordering
            // index. An equivalent OR predicate scans earlier pages instead.
            builder.push(" AND (");
            builder.push(column);
            builder.push(", threads.id) ");
            builder.push(operator);
            builder.push(" (");
            builder.push_bind(anchor_ts);
            builder.push(", ");
            builder.push_bind(anchor_id.to_string());
            builder.push(")");
        } else {
            builder.push(" AND ");
            builder.push(column);
            builder.push(" ");
            builder.push(operator);
            builder.push(" ");
            builder.push_bind(anchor_ts);
        }
    }
}

// The cursor range and ORDER BY must use the same millisecond column.
fn thread_sort_column(sort_key: SortKey) -> &'static str {
    match sort_key {
        SortKey::CreatedAt => "threads.created_at_ms",
        SortKey::UpdatedAt => "threads.updated_at_ms",
        SortKey::RecencyAt => "threads.recency_at_ms",
    }
}

/// Controls whether SQLite may use the ordered column to satisfy `ORDER BY` from an index.
///
/// Disabling it adds a unary `+` to the ordered column. This preserves the sort semantics while
/// preventing a timestamp-only index from winning over a more selective filtering index.
#[derive(Clone, Copy)]
pub(in crate::runtime) enum OrderByIndex {
    Enabled,
    Disabled,
}

pub(in crate::runtime) fn push_thread_order_and_limit(
    builder: &mut QueryBuilder<Sqlite>,
    sort_key: SortKey,
    sort_direction: SortDirection,
    order_by_index: OrderByIndex,
    include_thread_id_tiebreaker: bool,
    limit: i64,
) {
    let order_column = thread_sort_column(sort_key);
    let order_direction = match sort_direction {
        SortDirection::Asc => "ASC",
        SortDirection::Desc => "DESC",
    };
    builder.push(" ORDER BY ");
    match order_by_index {
        OrderByIndex::Enabled => {}
        OrderByIndex::Disabled => {
            builder.push("+");
        }
    }
    builder.push(order_column);
    builder.push(" ");
    builder.push(order_direction);
    if include_thread_id_tiebreaker {
        builder.push(", threads.id ");
        builder.push(order_direction);
    }
    builder.push(" LIMIT ");
    builder.push_bind(limit);
}
