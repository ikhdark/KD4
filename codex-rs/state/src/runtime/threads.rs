use super::*;
use crate::SortDirection;
use crate::SortKey;
use crate::ThreadMetadata;
use crate::ThreadsPage;
use crate::model::ThreadRow;
use crate::model::anchor_from_item;
use crate::model::datetime_to_epoch_millis;

mod lifecycle;
mod patch;
mod rollout;
mod spawn;
mod write;

pub use patch::THREAD_GIT_COMPATIBILITY_RECORD_VERSION;
pub use patch::ThreadGitCompatibilityIntent;
pub use patch::ThreadGitCompatibilityPrepare;
pub use patch::ThreadGitCompatibilityRecord;
pub use patch::ThreadMetadataPatchCommit;
pub use spawn::ThreadSpawnEdgeWriteError;

async fn file_modified_time_utc(path: &Path) -> Option<DateTime<Utc>> {
    let modified = tokio::fs::metadata(path).await.ok()?.modified().ok()?;
    let updated_at: DateTime<Utc> = modified.into();
    Some(updated_at)
}

/// Fields supplied by an explicit Git patch. A supplied NULL is a clear;
/// an omitted field does not establish or release explicit-clear authority.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ExplicitThreadGitFields {
    pub sha: bool,
    pub branch: bool,
    pub origin_url: bool,
}

impl ExplicitThreadGitFields {
    // Keep the bit meanings in sync with the writer's SQL and the migration.
    fn mask(self) -> i64 {
        i64::from(self.sha) | (i64::from(self.branch) << 1) | (i64::from(self.origin_url) << 2)
    }

    fn clear_mask(self, metadata: &crate::ThreadMetadata) -> i64 {
        self.mask()
            & Self {
                sha: metadata.git_sha.is_none(),
                branch: metadata.git_branch.is_none(),
                origin_url: metadata.git_origin_url.is_none(),
            }
            .mask()
    }
}

impl StateRuntime {
    pub async fn get_thread(&self, id: ThreadId) -> anyhow::Result<Option<crate::ThreadMetadata>> {
        let mut connection = self.pool.acquire().await?;
        Self::get_thread_on_connection(&mut connection, id).await
    }

    /// Decode metadata as strictly as individual reads before deletion staging.
    /// The caller bounds the batch and may fall back to individual reads if
    /// the batch cannot establish a result in the original staging order.
    pub async fn get_threads_for_staged_deletion(
        &self,
        ids: &[ThreadId],
    ) -> anyhow::Result<std::collections::HashSet<ThreadId>> {
        if ids.is_empty() {
            return Ok(std::collections::HashSet::new());
        }
        let mut query = QueryBuilder::<Sqlite>::new("");
        push_thread_select_columns(&mut query);
        query.push(", threads.git_explicit_clear_mask FROM threads WHERE threads.id IN (SELECT value FROM json_each(");
        query.push_bind(serde_json::to_string(ids)?);
        query.push("))");
        query
            .build()
            .fetch_all(self.pool.as_ref())
            .await?
            .iter()
            .map(|row| {
                let _: i64 = row.try_get("git_explicit_clear_mask")?;
                let metadata = ThreadRow::try_from_row(row).and_then(ThreadMetadata::try_from)?;
                Ok(metadata.id)
            })
            .collect()
    }

    async fn get_thread_on_connection(
        connection: &mut sqlx::SqliteConnection,
        id: ThreadId,
    ) -> anyhow::Result<Option<crate::ThreadMetadata>> {
        Ok(Self::get_thread_with_clear_mask_on_connection(connection, id)
            .await?
            .map(|(metadata, _)| metadata))
    }

    async fn get_thread_with_clear_mask_on_connection(
        connection: &mut sqlx::SqliteConnection,
        id: ThreadId,
    ) -> anyhow::Result<Option<(crate::ThreadMetadata, i64)>> {
        let row = sqlx::query(
            r#"
SELECT
    threads.id,
    threads.session_id,
    threads.forked_from_id,
    threads.rollout_parent_thread_id,
    threads.legacy_name,
    (SELECT parent_thread_id FROM thread_spawn_edges WHERE child_thread_id = threads.id) AS current_parent_thread_id,
    threads.rollout_path,
    threads.created_at_ms AS created_at,
    threads.updated_at_ms AS updated_at,
    threads.recency_at_ms AS recency_at,
    threads.source,
    threads.thread_source,
    threads.agent_nickname,
    threads.agent_role,
    threads.agent_path,
    threads.model_provider,
    threads.model,
    threads.reasoning_effort,
    threads.cwd,
    threads.cli_version,
    threads.title,
    threads.title_is_explicit,
    threads.preview,
    threads.sandbox_policy,
    threads.approval_mode,
    threads.tokens_used,
    threads.first_user_message,
    threads.archived_at,
    threads.project_id,
    threads.git_sha,
    threads.git_branch,
    threads.git_origin_url,
    threads.git_explicit_clear_mask
FROM threads
WHERE threads.id = ?
            "#,
        )
        .bind(id.to_string())
        .fetch_optional(connection)
        .await?;
        row.map(|row| {
            let mask = row.try_get("git_explicit_clear_mask")?;
            let metadata = ThreadRow::try_from_row(&row).and_then(ThreadMetadata::try_from)?;
            Ok((metadata, mask))
        })
        .transpose()
    }

    /// Find a rollout path by thread id using the underlying database.
    pub async fn find_rollout_path_by_id(
        &self,
        id: ThreadId,
        archived_only: Option<bool>,
    ) -> anyhow::Result<Option<PathBuf>> {
        let mut builder =
            QueryBuilder::<Sqlite>::new("SELECT rollout_path FROM threads WHERE id = ");
        builder.push_bind(id.to_string());
        match archived_only {
            Some(true) => {
                builder.push(" AND archived = 1");
            }
            Some(false) => {
                builder.push(" AND archived = 0");
            }
            None => {}
        }
        let row = builder.build().fetch_optional(self.pool.as_ref()).await?;
        Ok(row
            .map(|r| r.try_get::<String, _>("rollout_path"))
            .transpose()?
            .map(PathBuf::from))
    }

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
        builder.push(" OR (NOT threads.title_is_explicit AND
            (trim(threads.title) = '' OR trim(threads.title) = trim(threads.first_user_message))
            AND threads.legacy_name = ");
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

    /// Read one thread without separating the absence decision from certification.
    pub async fn get_thread_certified(
        &self,
        id: ThreadId,
    ) -> anyhow::Result<Option<crate::ThreadMetadata>> {
        let mut tx = self.pool.begin().await?;
        Self::ensure_thread_index_coverage_on_reader(&mut tx).await?;
        let metadata = Self::get_thread_on_connection(&mut tx, id).await?;
        tx.commit().await?;
        Ok(metadata)
    }

    /// Read one thread's row under the certificate scoped to that thread, in one
    /// snapshot. `None` establishes nothing, least of all absence: the caller
    /// must then decide through [`Self::get_thread_certified`]. The caller must
    /// first have withdrawn this thread's ownerless publications.
    pub async fn get_thread_certified_alone(
        &self,
        id: ThreadId,
    ) -> anyhow::Result<Option<crate::ThreadMetadata>> {
        let mut tx = self.pool.begin().await?;
        let metadata = if Self::thread_index_covers_thread_on_reader(&mut tx, id).await? {
            Self::get_thread_on_connection(&mut tx, id).await?
        } else {
            None
        };
        tx.commit().await?;
        Ok(metadata)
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
            items
                .last()
                .and_then(|item| anchor_from_item(item, filters.sort_key))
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

    /// A request-local no-op observation; callers still use writer-fenced repair
    /// if the path differs. Missing rows are not recreated by this lookup.
    pub async fn thread_rollout_path_matches(&self, id: ThreadId, path: &Path) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar::<_, bool>("SELECT rollout_path = ? FROM threads WHERE id = ?")
            .bind(path.display().to_string()).bind(id.to_string())
            .fetch_optional(self.pool.as_ref()).await?.unwrap_or(false))
    }

    /// Resolve either physical spelling using one full metadata observation.
    pub async fn thread_metadata_for_rollout_path(
        &self,
        path: &Path,
    ) -> anyhow::Result<Option<crate::ThreadMetadata>> {
        let observed = tracing::enabled!(target: "codex_storage_runtime", tracing::Level::TRACE)
            .then(std::time::Instant::now);
        let mut query = QueryBuilder::<Sqlite>::new("");
        push_thread_select_columns(&mut query);
        query.push(" FROM threads WHERE rollout_path IN (");
        let alternate = if path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|name| name.ends_with(".jsonl.zst"))
        {
            path.with_extension("")
        } else {
            path.with_extension("jsonl.zst")
        };
        query.push_bind(path.display().to_string());
        query.push(", ");
        query.push_bind(alternate.display().to_string());
        query.push(") LIMIT 1");
        let row = query.build().fetch_optional(self.pool.as_ref()).await?;
        if let Some(started) = observed {
            tracing::trace!(target: "codex_storage_runtime", stage = "rollout_lookup",
                elapsed_us = started.elapsed().as_micros() as u64, matched = row.is_some());
        }
        row.map(|row| ThreadRow::try_from_row(&row).and_then(ThreadMetadata::try_from))
            .transpose()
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

pub(super) fn push_thread_select_columns(builder: &mut QueryBuilder<Sqlite>) {
    push_thread_select_columns_with_parent(
        builder,
        "(SELECT parent_thread_id FROM thread_spawn_edges WHERE child_thread_id = threads.id)",
    );
}

fn push_thread_select_columns_with_parent(builder: &mut QueryBuilder<Sqlite>, parent: &'static str) {
    builder.push(
        r#"
SELECT
    threads.id,
    threads.session_id,
    threads.forked_from_id,
    threads.rollout_parent_thread_id,
    threads.legacy_name,
    "#,
    );
    builder.push(parent);
    builder.push(
        r#" AS current_parent_thread_id,
    threads.rollout_path,
    threads.created_at_ms AS created_at,
    threads.updated_at_ms AS updated_at,
    threads.recency_at_ms AS recency_at,
    threads.source,
    threads.thread_source,
    threads.agent_nickname,
    threads.agent_role,
    threads.agent_path,
    threads.model_provider,
    threads.model,
    threads.reasoning_effort,
    threads.cwd,
    threads.cli_version,
    threads.title,
    threads.title_is_explicit,
    threads.preview,
    threads.sandbox_policy,
    threads.approval_mode,
    threads.tokens_used,
    threads.first_user_message,
    threads.archived_at,
    threads.project_id,
    threads.git_sha,
    threads.git_branch,
    threads.git_origin_url
"#,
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

pub(super) fn push_thread_filters<'a>(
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
    if !allowed_sources.is_empty() {
        builder.push(" AND threads.source IN (");
        let mut separated = builder.separated(", ");
        for source in allowed_sources {
            separated.push_bind(source);
        }
        separated.push_unseparated(")");
    }
    match cwd_filters {
        Some([]) => {
            builder.push(" AND 1 = 0");
        }
        Some(cwd_filters) => {
            builder.push(" AND threads.cwd IN (");
            let mut separated = builder.separated(", ");
            for cwd in cwd_filters {
                separated.push_bind(cwd.display().to_string());
            }
            separated.push_unseparated(")");
        }
        None => {}
    }
    if let Some(search_term) = search_term {
        builder.push(" AND (instr(threads.title, ");
        builder.push_bind(search_term);
        builder.push(") > 0 OR instr(threads.preview, ");
        builder.push_bind(search_term);
        builder.push(") > 0 OR (NOT threads.title_is_explicit AND
            (trim(threads.title) = '' OR trim(threads.title) = trim(threads.first_user_message))
            AND instr(threads.legacy_name, ");
        builder.push_bind(search_term);
        builder.push(") > 0))");
    }
    if let Some(anchor) = anchor {
        let anchor_ts = datetime_to_epoch_millis(anchor.ts);
        let column = match sort_key {
            SortKey::CreatedAt => "threads.created_at_ms",
            SortKey::UpdatedAt => "threads.updated_at_ms",
            SortKey::RecencyAt => "threads.recency_at_ms",
        };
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

/// Controls whether SQLite may use the ordered column to satisfy `ORDER BY` from an index.
///
/// Disabling it adds a unary `+` to the ordered column. This preserves the sort semantics while
/// preventing a timestamp-only index from winning over a more selective filtering index.
#[derive(Clone, Copy)]
pub(super) enum OrderByIndex {
    Enabled,
    Disabled,
}

pub(super) fn push_thread_order_and_limit(
    builder: &mut QueryBuilder<Sqlite>,
    sort_key: SortKey,
    sort_direction: SortDirection,
    order_by_index: OrderByIndex,
    include_thread_id_tiebreaker: bool,
    limit: i64,
) {
    let order_column = match sort_key {
        SortKey::CreatedAt => "threads.created_at_ms",
        SortKey::UpdatedAt => "threads.updated_at_ms",
        SortKey::RecencyAt => "threads.recency_at_ms",
    };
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

fn metadata_preview(metadata: &crate::ThreadMetadata) -> &str {
    metadata
        .preview
        .as_deref()
        .or(metadata.first_user_message.as_deref())
        .unwrap_or_default()
}

