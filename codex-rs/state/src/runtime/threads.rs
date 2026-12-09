use super::*;
use crate::SortDirection;
use codex_protocol::SessionId;
use codex_protocol::protocol::SessionSource;
use sqlx::Connection as _;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;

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

/// Format version for an exact serialized logical rollout line, including LF.
pub const THREAD_GIT_COMPATIBILITY_RECORD_VERSION: i64 = 1;

/// The compatibility writer's exact record and canonical rollout provenance.
/// The writer supplies the logical rollout path and session identity from its
/// preflight, and serializes the bytes from the committed row's Git projection.
#[derive(Debug)]
pub struct ThreadGitCompatibilityRecord {
    pub rollout_path: PathBuf,
    pub session_id: SessionId,
    pub bytes: Vec<u8>,
}

/// A durable Git compatibility append. Sequence is both identity and order;
/// neither a path change nor acknowledgement can reuse it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ThreadGitCompatibilityIntent {
    pub sequence: i64,
    pub thread_id: ThreadId,
    pub rollout_path: PathBuf,
    pub session_id: SessionId,
    pub record_version: i64,
    pub record: Vec<u8>,
    /// Opaque exact physical publication plan, bound before any append.
    pub publication_checkpoint: Option<Vec<u8>>,
}

/// SQLite committed. Inferred lineage runs afterward and may fail independently.
#[derive(Debug)]
pub struct ThreadMetadataPatchCommit {
    pub metadata: crate::ThreadMetadata,
    /// Last required publication, whether this patch enqueued it or found it pending.
    pub git_compatibility_sequence: Option<i64>,
    pub lineage_result: anyhow::Result<()>,
}

/// Result of comparing and recording an exact publication checkpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThreadGitCompatibilityPrepare {
    Prepared,
    AlreadyPrepared,
    Conflict,
    NotPendingHead,
}

const THREAD_GIT_COMPATIBILITY_SELECT: &str =
    "SELECT sequence, thread_id, rollout_path, session_id, record_version, record, publication_checkpoint \
     FROM thread_git_compatibility_outbox";

// Restore the checked-out connection's original mode for normal pool use.
// If any await is cancelled while dirty, or restoration cannot be proved,
// dispose of that connection without returning it to another borrower.
pub(super) struct ExtraDurabilityConnection {
    pub(super) connection: sqlx::pool::PoolConnection<Sqlite>,
    restore_sql: Option<&'static str>,
}

impl ExtraDurabilityConnection {
    pub(super) async fn restore(mut self) {
        if let Some(sql) = self.restore_sql {
            match sqlx::query(sql)
                .persistent(false)
                .execute(&mut *self.connection)
                .await
            {
                Ok(_) => self.restore_sql = None,
                Err(error) => warn!(%error, "failed to restore state connection durability"),
            }
        }
    }
}

impl Drop for ExtraDurabilityConnection {
    fn drop(&mut self) {
        if self.restore_sql.is_some() {
            self.connection.close_on_drop();
        }
    }
}

type GitCompatibilityRecordBuilder = fn(
    &crate::ThreadMetadata,
    &crate::ThreadMetadata,
) -> anyhow::Result<ThreadGitCompatibilityRecord>;

impl ThreadGitCompatibilityIntent {
    fn try_from_row(row: sqlx::sqlite::SqliteRow) -> anyhow::Result<Self> {
        Ok(Self {
            sequence: row.try_get("sequence")?,
            thread_id: ThreadId::try_from(row.try_get::<String, _>("thread_id")?)?,
            rollout_path: PathBuf::from(row.try_get::<String, _>("rollout_path")?),
            session_id: SessionId::try_from(row.try_get::<String, _>("session_id")?)?,
            record_version: row.try_get("record_version")?,
            record: row.try_get("record")?,
            publication_checkpoint: row.try_get("publication_checkpoint")?,
        })
    }
}

/// Failure while inserting or replacing a persisted thread-spawn edge.
#[derive(Debug)]
pub enum ThreadSpawnEdgeWriteError {
    /// The requested edge would violate the persisted topology contract.
    InvalidRequest { message: String },
    /// SQLite failed while validating or writing the edge.
    Storage {
        operation: &'static str,
        source: sqlx::Error,
    },
}

impl std::fmt::Display for ThreadSpawnEdgeWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRequest { message } => f.write_str(message),
            Self::Storage { operation, source } => write!(f, "{operation}: {source}"),
        }
    }
}

impl std::error::Error for ThreadSpawnEdgeWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidRequest { .. } => None,
            Self::Storage { source, .. } => Some(source),
        }
    }
}

impl StateRuntime {
    /// Traverse current durable parents and live-only lineage in one read.
    pub async fn list_reconciled_thread_spawn_edges(
        &self,
        root: ThreadId,
        live_edges: &[(ThreadId, ThreadId)],
    ) -> anyhow::Result<Vec<(ThreadId, ThreadId)>> {
        let live_edges = live_edges
            .iter()
            .map(|(parent, child)| (child.to_string(), parent.to_string()))
            .collect::<std::collections::BTreeMap<_, _>>();
        let rows = sqlx::query(
            r#"
WITH RECURSIVE live(parent, child) AS (
    SELECT value, key FROM json_each(?)
), reachable(id) AS (
    SELECT ?
    UNION
    SELECT edge.child_thread_id FROM thread_spawn_edges AS edge
    JOIN reachable ON edge.parent_thread_id = reachable.id
    UNION
    SELECT live.child FROM live JOIN reachable ON live.parent = reachable.id
    WHERE NOT EXISTS (SELECT 1 FROM thread_spawn_edges WHERE child_thread_id = live.child)
)
SELECT parent_thread_id AS parent, child_thread_id AS child
FROM thread_spawn_edges WHERE parent_thread_id IN (SELECT id FROM reachable)
UNION ALL
SELECT parent, child FROM live WHERE parent IN (SELECT id FROM reachable)
AND NOT EXISTS (SELECT 1 FROM thread_spawn_edges WHERE child_thread_id = live.child)
ORDER BY parent, child
            "#,
        )
        .bind(serde_json::to_string(&live_edges)?)
        .bind(root.to_string())
        .fetch_all(self.pool.as_ref())
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    ThreadId::try_from(row.try_get::<String, _>("parent")?)?,
                    ThreadId::try_from(row.try_get::<String, _>("child")?)?,
                ))
            })
            .collect()
    }

    /// Walk durable subtree segments, expanding the in-memory overlay only for
    /// parents already reached. A single read transaction keeps durable parent
    /// authority consistent across bounded-by-branch batched lookups.
    pub async fn list_indexed_reconciled_thread_spawn_edges(
        &self,
        root: ThreadId,
        overlay_children: impl Fn(ThreadId) -> Vec<ThreadId>,
    ) -> anyhow::Result<Vec<(ThreadId, ThreadId)>> {
        let mut tx = self.pool.begin().await?;
        let mut roots = vec![root];
        let mut seen = std::collections::HashSet::from([root]);
        let mut edges = Vec::new();
        while !roots.is_empty() {
            let mut reached = std::mem::take(&mut roots);
            let rows: Vec<(String, String)> = sqlx::query_as(
                r#"
WITH RECURSIVE reachable(id) AS (
    SELECT value FROM json_each(?)
    UNION
    SELECT edge.child_thread_id FROM thread_spawn_edges AS edge
    JOIN reachable ON edge.parent_thread_id = reachable.id
)
SELECT parent_thread_id, child_thread_id FROM thread_spawn_edges
WHERE parent_thread_id IN (SELECT id FROM reachable)
                "#,
            )
            .bind(serde_json::to_string(&reached)?)
            .fetch_all(&mut *tx)
            .await?;
            for (parent, child) in rows {
                let parent = ThreadId::try_from(parent)?;
                let child = ThreadId::try_from(child)?;
                edges.push((parent, child));
                if seen.insert(child) {
                    reached.push(child);
                }
            }

            let candidates = reached.into_iter().flat_map(|parent| {
                overlay_children(parent).into_iter().map(move |child| (child, parent))
            }).collect::<std::collections::HashMap<_, _>>();
            if candidates.is_empty() {
                continue;
            }
            // An incoming durable edge shadows the overlay even if the
            // durable parent is outside the requested branch.
            let unshadowed: Vec<String> = sqlx::query_scalar(
                r#"
SELECT value FROM json_each(?) AS candidate
WHERE NOT EXISTS (
    SELECT 1 FROM thread_spawn_edges WHERE child_thread_id = candidate.value
)
                "#,
            )
            .bind(serde_json::to_string(&candidates.keys().collect::<Vec<_>>())?)
            .fetch_all(&mut *tx)
            .await?;
            for child in unshadowed {
                let child = ThreadId::try_from(child)?;
                if let Some(&parent) = candidates.get(&child) {
                    edges.push((parent, child));
                    if seen.insert(child) {
                        roots.push(child);
                    }
                }
            }
        }
        tx.commit().await?;
        edges.sort_unstable_by_key(|(parent, child)| (parent.to_string(), child.to_string()));
        Ok(edges)
    }

    /// Fetches `(id, title, first_user_message, title_is_explicit)` for requested threads.
    /// A JSON array keeps this to one query without SQLite's bind-variable limit.
    pub async fn get_thread_titles(
        &self,
        ids: &[ThreadId],
    ) -> anyhow::Result<Vec<(ThreadId, String, Option<String>, bool)>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows: Vec<(String, String, Option<String>, bool)> = sqlx::query_as(
            "SELECT id, title, first_user_message, title_is_explicit FROM threads \
             WHERE id IN (SELECT value FROM json_each(?))",
        )
        .bind(serde_json::to_string(ids)?)
        .fetch_all(self.pool.as_ref())
        .await?;
        rows.into_iter()
            .map(|(id, title, first_user_message, title_is_explicit)| {
                Ok((ThreadId::try_from(id)?, title, first_user_message, title_is_explicit))
            })
            .collect()
    }

    pub async fn get_thread(&self, id: ThreadId) -> anyhow::Result<Option<crate::ThreadMetadata>> {
        let mut connection = self.pool.acquire().await?;
        Self::get_thread_on_connection(&mut connection, id).await
    }

    /// Best-effort metadata hydration for a scan listing. Missing or undecodable
    /// rows are omitted independently, just as individual optional lookups are.
    pub async fn get_threads_for_listing(
        &self,
        ids: &[ThreadId],
    ) -> anyhow::Result<Vec<crate::ThreadMetadata>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = QueryBuilder::<Sqlite>::new("");
        push_thread_select_columns(&mut query);
        query.push(" FROM threads WHERE threads.id IN (SELECT value FROM json_each(");
        query.push_bind(serde_json::to_string(ids)?);
        query.push("))");
        let rows = query.build().fetch_all(self.pool.as_ref()).await?;
        Ok(rows.iter().filter_map(|row| {
            ThreadRow::try_from_row(row).and_then(ThreadMetadata::try_from).ok()
        }).collect())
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
    (SELECT parent_thread_id FROM thread_spawn_edges WHERE child_thread_id = threads.id) AS current_parent_thread_id,
    threads.rollout_path,
    threads.created_at_ms AS created_at,
    threads.updated_at_ms AS updated_at,
    threads.recency_at_ms AS recency_at,
    threads.source,
    threads.history_mode,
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

    pub async fn set_thread_preview_if_empty(
        &self,
        thread_id: ThreadId,
        preview: &str,
    ) -> anyhow::Result<bool> {
        let preview = preview.trim();
        if preview.is_empty() {
            return Ok(false);
        }
        let result = sqlx::query(
            r#"
UPDATE threads
SET preview = ?
WHERE id = ? AND preview = ''
            "#,
        )
        .bind(preview)
        .bind(thread_id.to_string())
        .execute(self.pool.as_ref())
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Persist or replace the directional parent-child edge for a spawned thread.
    pub async fn upsert_thread_spawn_edge(
        &self,
        parent_thread_id: ThreadId,
        child_thread_id: ThreadId,
        status: crate::DirectionalThreadSpawnEdgeStatus,
    ) -> Result<(), ThreadSpawnEdgeWriteError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|source| ThreadSpawnEdgeWriteError::Storage {
                operation: "begin thread-spawn edge write",
                source,
            })?;
        validate_thread_spawn_edge(&mut tx, parent_thread_id, child_thread_id).await?;
        sqlx::query(
            r#"
INSERT INTO thread_spawn_edges (
    parent_thread_id,
    child_thread_id,
    status
) VALUES (?, ?, ?)
ON CONFLICT(child_thread_id) DO UPDATE SET
    parent_turn_id = CASE WHEN thread_spawn_edges.parent_thread_id = excluded.parent_thread_id
        THEN thread_spawn_edges.parent_turn_id ELSE NULL END,
    parent_thread_id = excluded.parent_thread_id,
    status = excluded.status
            "#,
        )
        .bind(parent_thread_id.to_string())
        .bind(child_thread_id.to_string())
        .bind(status.as_ref())
        .execute(&mut *tx)
        .await
        .map_err(|source| ThreadSpawnEdgeWriteError::Storage {
            operation: "upsert thread-spawn edge",
            source,
        })?;
        tx.commit()
            .await
            .map_err(|source| ThreadSpawnEdgeWriteError::Storage {
                operation: "commit thread-spawn edge write",
                source,
            })?;
        Ok(())
    }

    /// Attach creation-turn ownership only while the same parent still owns the edge.
    pub async fn set_thread_spawn_turn_owner(
        &self,
        parent: ThreadId,
        child: ThreadId,
        turn_id: &str,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query(
            "UPDATE thread_spawn_edges SET parent_turn_id = ? WHERE parent_thread_id = ? AND child_thread_id = ? AND (parent_turn_id IS NULL OR parent_turn_id = ?)",
        )
        .bind(turn_id)
        .bind(parent.to_string())
        .bind(child.to_string())
        .bind(turn_id)
        .execute(self.pool.as_ref())
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn list_turn_owned_thread_spawn_descendants(
        &self,
        parent: ThreadId,
        turn_id: &str,
        live_turn_owners: &std::collections::HashMap<ThreadId, (ThreadId, String)>,
    ) -> anyhow::Result<Vec<ThreadId>> {
        let live_turn_owners = live_turn_owners.iter()
            .map(|(child, (owner, turn))| (child.to_string(), (owner.to_string(), turn)))
            .collect::<std::collections::BTreeMap<_, _>>();
        let rows = sqlx::query(
            r#"
WITH RECURSIVE live_owner(child, parent, turn) AS (
    SELECT key, json_extract(value, '$[0]'), json_extract(value, '$[1]') FROM json_each(?)
), owned(child_thread_id) AS (
    SELECT edge.child_thread_id FROM thread_spawn_edges AS edge
    LEFT JOIN live_owner ON live_owner.child = edge.child_thread_id
        AND live_owner.parent = edge.parent_thread_id
    WHERE edge.parent_thread_id = ? AND COALESCE(live_owner.turn, edge.parent_turn_id) = ?
        AND edge.status = 'open'
    UNION
    SELECT edge.child_thread_id FROM thread_spawn_edges AS edge
    JOIN owned ON edge.parent_thread_id = owned.child_thread_id
    WHERE edge.status = 'open' AND edge.child_thread_id != ?
)
SELECT child_thread_id FROM owned WHERE child_thread_id != ? ORDER BY child_thread_id
            "#,
        )
        .bind(serde_json::to_string(&live_turn_owners)?)
        .bind(parent.to_string())
        .bind(turn_id)
        .bind(parent.to_string())
        .bind(parent.to_string())
        .fetch_all(self.pool.as_ref())
        .await?;
        rows.into_iter().map(|row| {
            ThreadId::try_from(row.try_get::<String, _>("child_thread_id")?).map_err(Into::into)
        }).collect()
    }

    pub async fn retain_thread_spawn_instruction_snapshot(
        &self,
        parent: ThreadId,
        child: ThreadId,
        snapshot: &str,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query(
            "UPDATE thread_spawn_edges SET inherited_user_instructions = ? WHERE parent_thread_id = ? AND child_thread_id = ? AND inherited_user_instructions IS NULL",
        )
        .bind(snapshot)
        .bind(parent.to_string())
        .bind(child.to_string())
        .execute(self.pool.as_ref())
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn thread_spawn_instruction_snapshot(&self, child: ThreadId) -> anyhow::Result<Option<String>> {
        Ok(sqlx::query_scalar::<_, Option<String>>(
            "SELECT inherited_user_instructions FROM thread_spawn_edges WHERE child_thread_id = ?",
        ).bind(child.to_string()).fetch_optional(self.pool.as_ref()).await?.flatten())
    }

    /// Update the persisted lifecycle status of a spawned thread's incoming edge.
    pub async fn set_thread_spawn_edge_status(
        &self,
        child_thread_id: ThreadId,
        status: crate::DirectionalThreadSpawnEdgeStatus,
    ) -> anyhow::Result<()> {
        sqlx::query("UPDATE thread_spawn_edges SET status = ? WHERE child_thread_id = ?")
            .bind(status.as_ref())
            .bind(child_thread_id.to_string())
            .execute(self.pool.as_ref())
            .await?;
        Ok(())
    }

    /// Check the child's current parent and lifecycle status using its unique incoming edge.
    pub async fn has_thread_spawn_child(
        &self,
        parent_thread_id: ThreadId,
        child_thread_id: ThreadId,
        status: crate::DirectionalThreadSpawnEdgeStatus,
    ) -> anyhow::Result<bool> {
        let exists: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM thread_spawn_edges WHERE child_thread_id = ? AND parent_thread_id = ? AND status = ?)",
        )
        .bind(child_thread_id.to_string())
        .bind(parent_thread_id.to_string())
        .bind(status.as_ref())
        .fetch_one(self.pool.as_ref())
        .await?;
        Ok(exists != 0)
    }

    /// List direct spawned children of `parent_thread_id` whose edge matches `status`.
    pub async fn list_thread_spawn_children_with_status(
        &self,
        parent_thread_id: ThreadId,
        status: crate::DirectionalThreadSpawnEdgeStatus,
    ) -> anyhow::Result<Vec<ThreadId>> {
        self.list_thread_spawn_children_matching(parent_thread_id, Some(status))
            .await
    }

    /// List all direct spawned children of `parent_thread_id`.
    pub async fn list_thread_spawn_children(
        &self,
        parent_thread_id: ThreadId,
    ) -> anyhow::Result<Vec<ThreadId>> {
        self.list_thread_spawn_children_matching(parent_thread_id, /*status*/ None)
            .await
    }

    /// List spawned descendants of `root_thread_id` whose edges match `status`.
    ///
    /// Descendants are returned breadth-first by depth, then by thread id for stable ordering.
    pub async fn list_thread_spawn_descendants_with_status(
        &self,
        root_thread_id: ThreadId,
        status: crate::DirectionalThreadSpawnEdgeStatus,
    ) -> anyhow::Result<Vec<ThreadId>> {
        self.list_thread_spawn_descendants_matching(root_thread_id, Some(status))
            .await
    }

    /// List all spawned descendants of `root_thread_id`.
    ///
    /// Descendants are returned breadth-first by depth, then by thread id for stable ordering.
    pub async fn list_thread_spawn_descendants(
        &self,
        root_thread_id: ThreadId,
    ) -> anyhow::Result<Vec<ThreadId>> {
        self.list_thread_spawn_descendants_matching(root_thread_id, /*status*/ None)
            .await
    }

    async fn list_thread_spawn_children_matching(
        &self,
        parent_thread_id: ThreadId,
        status: Option<crate::DirectionalThreadSpawnEdgeStatus>,
    ) -> anyhow::Result<Vec<ThreadId>> {
        let mut builder = QueryBuilder::<Sqlite>::new(
            "SELECT child_thread_id FROM thread_spawn_edges WHERE parent_thread_id = ",
        );
        builder.push_bind(parent_thread_id.to_string());
        if let Some(status) = status {
            builder.push(" AND status = ").push_bind(status.to_string());
        }
        builder.push(" ORDER BY child_thread_id");

        let rows = builder.build().fetch_all(self.pool.as_ref()).await?;
        rows.into_iter()
            .map(|row| {
                ThreadId::try_from(row.try_get::<String, _>("child_thread_id")?).map_err(Into::into)
            })
            .collect()
    }

    async fn list_thread_spawn_descendants_matching(
        &self,
        root_thread_id: ThreadId,
        status: Option<crate::DirectionalThreadSpawnEdgeStatus>,
    ) -> anyhow::Result<Vec<ThreadId>> {
        // The unique incoming-child key means a reachable cycle must include the root.
        // Excluding it terminates legacy cycles without quadratic ancestor-string work.
        let root_thread_id = root_thread_id.to_string();
        let mut builder = QueryBuilder::<Sqlite>::new(
            r#"
WITH RECURSIVE subtree(child_thread_id, depth) AS (
    SELECT child_thread_id, 1
    FROM thread_spawn_edges
    WHERE parent_thread_id =
            "#,
        );
        builder.push_bind(root_thread_id.clone());
        builder.push(" AND child_thread_id != ");
        builder.push_bind(root_thread_id.clone());
        if let Some(status) = status {
            let status = status.to_string();
            builder.push(" AND status = ").push_bind(status.clone());
            builder.push(
                r#"
    UNION ALL
    SELECT edge.child_thread_id, subtree.depth + 1
    FROM thread_spawn_edges AS edge
    JOIN subtree ON edge.parent_thread_id = subtree.child_thread_id
    WHERE edge.child_thread_id !=
                "#,
            );
            builder.push_bind(root_thread_id);
            builder.push(" AND edge.status = ");
            builder.push_bind(status);
        } else {
            builder.push(
                r#"
    UNION ALL
    SELECT edge.child_thread_id, subtree.depth + 1
    FROM thread_spawn_edges AS edge
    JOIN subtree ON edge.parent_thread_id = subtree.child_thread_id
    WHERE edge.child_thread_id !=
                "#,
            );
            builder.push_bind(root_thread_id);
        }
        builder.push(
            r#"
)
SELECT child_thread_id
FROM subtree
ORDER BY depth ASC, child_thread_id ASC
            "#,
        );

        let rows = builder.build().fetch_all(self.pool.as_ref()).await?;
        rows.into_iter()
            .map(|row| {
                ThreadId::try_from(row.try_get::<String, _>("child_thread_id")?).map_err(Into::into)
            })
            .collect()
    }

    /// Persist an open parent-child edge unless the child already has an incoming edge.
    pub async fn insert_thread_spawn_edge_if_absent(
        &self,
        parent_thread_id: ThreadId,
        child_thread_id: ThreadId,
    ) -> Result<(), ThreadSpawnEdgeWriteError> {
        // Rollout updates repeatedly infer the same edge. A no-op must not
        // reserve SQLite's sole writer; WAL readers can check it concurrently.
        // A miss is only a hint: recheck under BEGIN IMMEDIATE below before
        // validating topology or inserting, since another writer may win.
        if Self::thread_spawn_edge_exists(self.pool.as_ref(), child_thread_id).await? {
            return Ok(());
        }
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|source| ThreadSpawnEdgeWriteError::Storage {
                operation: "begin inferred thread-spawn edge write",
                source,
            })?;
        let inserted = Self::insert_thread_spawn_edge_if_absent_on_writer(
            &mut tx,
            parent_thread_id,
            child_thread_id,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|source| ThreadSpawnEdgeWriteError::Storage {
                operation: if inserted {
                    "commit inferred thread-spawn edge write"
                } else {
                    "commit inferred thread-spawn edge check"
                },
                source,
            })?;
        Ok(())
    }

    async fn thread_spawn_edge_exists<'e>(
        executor: impl sqlx::Executor<'e, Database = Sqlite>,
        child_thread_id: ThreadId,
    ) -> Result<bool, ThreadSpawnEdgeWriteError> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM thread_spawn_edges WHERE child_thread_id = ?)",
        )
        .bind(child_thread_id.to_string())
        .fetch_one(executor)
        .await
        .map_err(|source| ThreadSpawnEdgeWriteError::Storage {
            operation: "check inferred thread-spawn edge",
            source,
        })
    }

    async fn insert_thread_spawn_edge_if_absent_on_writer(
        connection: &mut SqliteConnection,
        parent_thread_id: ThreadId,
        child_thread_id: ThreadId,
    ) -> Result<bool, ThreadSpawnEdgeWriteError> {
        if Self::thread_spawn_edge_exists(&mut *connection, child_thread_id).await? {
            return Ok(false);
        }
        validate_thread_spawn_edge(connection, parent_thread_id, child_thread_id).await?;
        sqlx::query(
            r#"
INSERT INTO thread_spawn_edges (
    parent_thread_id,
    child_thread_id,
    status
) VALUES (?, ?, ?)
ON CONFLICT(child_thread_id) DO NOTHING
            "#,
        )
        .bind(parent_thread_id.to_string())
        .bind(child_thread_id.to_string())
        .bind(crate::DirectionalThreadSpawnEdgeStatus::Open.as_ref())
        .execute(connection)
        .await
        .map_err(|source| ThreadSpawnEdgeWriteError::Storage {
            operation: "insert inferred thread-spawn edge",
            source,
        })?;
        Ok(true)
    }

    async fn insert_thread_spawn_edge_from_source_if_absent(
        &self,
        child_thread_id: ThreadId,
        source: &str,
    ) -> anyhow::Result<()> {
        let Some(parent_thread_id) = thread_spawn_parent_thread_id_from_source_str(source) else {
            return Ok(());
        };
        self.infer_thread_spawn_edge_if_absent(parent_thread_id, child_thread_id)
            .await
    }

    /// Persist lineage inferred from history, typically after a metadata write.
    ///
    /// An explicitly deleted endpoint means the edge is intentionally absent: the
    /// deletion trigger still rejects the insert, but that settles inference instead
    /// of failing a surviving thread's already-committed metadata. Explicit edge
    /// writes keep the rejection through [`Self::insert_thread_spawn_edge_if_absent`].
    pub async fn infer_thread_spawn_edge_if_absent(
        &self,
        parent_thread_id: ThreadId,
        child_thread_id: ThreadId,
    ) -> anyhow::Result<()> {
        self.resolve_inferred_thread_spawn_edge(parent_thread_id, child_thread_id)
            .await
            .map(|_| ())
    }

    /// True when lineage already has an edge or one was inserted; false when suppressed.
    async fn resolve_inferred_thread_spawn_edge(
        &self,
        parent_thread_id: ThreadId,
        child_thread_id: ThreadId,
    ) -> anyhow::Result<bool> {
        let Err(err) = self
            .insert_thread_spawn_edge_if_absent(parent_thread_id, child_thread_id)
            .await
        else {
            return Ok(true);
        };
        if Self::has_deleted_thread_spawn_owner(
            self.pool.as_ref(),
            parent_thread_id,
            child_thread_id,
        )
        .await?
        {
            return Ok(false);
        }
        Err(err.into())
    }

    async fn has_deleted_thread_spawn_owner<'e>(
        executor: impl sqlx::Executor<'e, Database = Sqlite>,
        parent_thread_id: ThreadId,
        child_thread_id: ThreadId,
    ) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM deleted_thread_owners WHERE thread_id IN (?, ?))",
        )
        .bind(parent_thread_id.to_string())
        .bind(child_thread_id.to_string())
        .fetch_one(executor)
        .await
    }

    /// Check the committed SQLite deletion witness for this exact owner.
    /// Missing metadata rows alone do not prove that a delete committed.
    pub async fn is_thread_owner_deleted(&self, id: ThreadId) -> anyhow::Result<bool> {
        let deleted = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM deleted_thread_owners WHERE thread_id = ?)",
        )
        .bind(id.to_string())
        .fetch_one(self.pool.as_ref())
        .await?;
        Ok(deleted)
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
        model_providers: Option<&[String]>,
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
                model_providers,
                cwd_filters: None,
                anchor: None,
                sort_key: crate::SortKey::UpdatedAt,
                sort_direction: SortDirection::Desc,
                search_term: None,
            },
            /*include_empty_preview*/ false,
            /*include_thread_id_tiebreaker*/ false,
        );
        builder.push(" AND threads.title = ");
        builder.push_bind(title);
        builder.push(" ORDER BY threads.updated_at_ms DESC, threads.id DESC");

        let rows = builder.build().fetch_all(self.pool.as_ref()).await?;
        rows.iter()
            .map(|row| ThreadRow::try_from_row(row).and_then(crate::ThreadMetadata::try_from))
            .collect()
    }

    /// List threads using the underlying database.
    pub async fn list_threads(
        &self,
        page_size: usize,
        filters: ThreadFilterOptions<'_>,
    ) -> anyhow::Result<crate::ThreadsPage> {
        self.list_threads_matching(page_size, filters, /*relation_filter*/ None, /*candidate_ids*/ None)
            .await
    }

    /// List threads matching a persisted spawn-graph relationship.
    pub async fn list_threads_by_relation(
        &self,
        page_size: usize,
        relation_filter: crate::ThreadRelationFilter,
        filters: ThreadFilterOptions<'_>,
    ) -> anyhow::Result<crate::ThreadsPage> {
        self.list_threads_matching(page_size, filters, Some(relation_filter), /*candidate_ids*/ None)
            .await
    }

    /// List only verified search candidate identities, using the normal catalog order.
    pub async fn list_threads_for_search(
        &self,
        page_size: usize,
        filters: ThreadFilterOptions<'_>,
        candidate_ids: &[ThreadId],
    ) -> anyhow::Result<crate::ThreadsPage> {
        self.list_threads_matching(page_size, filters, /*relation_filter*/ None, Some(candidate_ids))
            .await
    }

    async fn list_threads_matching(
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

        let rows = builder.build().fetch_all(self.pool.as_ref()).await?;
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

    /// List thread ids using the underlying database (no rollout scanning).
    pub async fn list_thread_ids(
        &self,
        limit: usize,
        anchor: Option<&crate::Anchor>,
        sort_key: crate::SortKey,
        allowed_sources: &[String],
        model_providers: Option<&[String]>,
        archived_only: bool,
    ) -> anyhow::Result<Vec<ThreadId>> {
        let limit = i64::try_from(limit)
            .map_err(|_| anyhow::anyhow!("thread ID query limit exceeds the SQLite integer range"))?;
        let mut builder = QueryBuilder::<Sqlite>::new("SELECT threads.id FROM threads");
        push_thread_filters(
            &mut builder,
            ThreadFilterOptions {
                project_id: None,
                archived_only,
                allowed_sources,
                model_providers,
                cwd_filters: None,
                anchor,
                sort_key,
                sort_direction: SortDirection::Desc,
                search_term: None,
            },
            /*include_empty_preview*/ false,
            /*include_thread_id_tiebreaker*/ true,
        );
        push_thread_order_and_limit(
            &mut builder,
            sort_key,
            SortDirection::Desc,
            OrderByIndex::Enabled,
            /*include_thread_id_tiebreaker*/ true,
            limit,
        );

        let rows = builder.build().fetch_all(self.pool.as_ref()).await?;
        rows.into_iter()
            .map(|row| {
                let id: String = row.try_get("id")?;
                Ok(ThreadId::try_from(id)?)
            })
            .collect()
    }

    /// Insert or replace thread metadata directly.
    pub async fn upsert_thread(&self, metadata: &crate::ThreadMetadata) -> anyhow::Result<()> {
        self.upsert_thread_with_timestamps(metadata, /*allocate_timestamps*/ true)
            .await
    }


    /// Advance requested recency in the metadata writer's existing transaction,
    /// returning the same authoritative projection instead of rereading later.
    pub async fn patch_thread_metadata_with_recency(
        &self,
        fallback: &crate::ThreadMetadata,
        advance_recency_at: Option<DateTime<Utc>>,
        patch: impl FnOnce(&mut crate::ThreadMetadata) -> Result<(), String> + Send,
    ) -> anyhow::Result<crate::ThreadMetadata> {
        let commit = self
            .patch_thread_metadata_transaction(
                fallback.id,
                Some(fallback),
                advance_recency_at,
                patch,
                None::<(ExplicitThreadGitFields, GitCompatibilityRecordBuilder)>,
                /*import_content_sha256*/ None,
            )
            .await?;
        commit.lineage_result?;
        Ok(commit.metadata)
    }

    /// Durably commit an external import's metadata and exact content receipt together.
    /// A receipt already present for the reserved ID rejects the patch without replay.
    /// Like a normal metadata patch, this can report a lineage error after commit;
    /// the receipt proves only the metadata transaction, not lineage.
    pub async fn patch_imported_thread_metadata(
        &self,
        fallback: &crate::ThreadMetadata,
        content_sha256: &str,
        patch: impl FnOnce(&mut crate::ThreadMetadata) -> Result<(), String> + Send,
    ) -> anyhow::Result<crate::ThreadMetadata> {
        let commit = self
            .patch_thread_metadata_transaction(
                fallback.id,
                Some(fallback),
                /*advance_recency_at*/ None,
                patch,
                None::<(ExplicitThreadGitFields, GitCompatibilityRecordBuilder)>,
                Some(content_sha256),
            )
            .await?;
        commit.lineage_result?;
        Ok(commit.metadata)
    }

    /// Check the receipt for this exact reserved ID and content fingerprint.
    /// Missing or different receipts return false; database failures return errors.
    pub async fn has_imported_thread_metadata_receipt(
        &self,
        id: ThreadId,
        content_sha256: &str,
    ) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM external_session_import_metadata_receipts \
             WHERE thread_id = ? AND content_sha256 = ?)",
        )
        .bind(id.to_string())
        .bind(content_sha256)
        .fetch_one(self.pool.as_ref())
        .await?)
    }

    /// Atomically commit a patch to an existing thread and enqueue its changed
    /// explicit Git tuple when the caller requires rollout compatibility.
    /// The callback runs synchronously against the exact before/after rows under
    /// the SQLite writer reservation; it must not perform I/O. Its error rolls
    /// back both writes. An unchanged explicit value or established clear does
    /// not call it unless another explicit field changed.
    ///
    /// A successful outer result means the SQLite transaction committed. Check
    /// `lineage_result` separately, even if there was no new intent.
    pub async fn patch_thread_metadata_with_git_compatibility(
        &self,
        id: ThreadId,
        advance_recency_at: Option<DateTime<Utc>>,
        explicit_git_fields: ExplicitThreadGitFields,
        patch: impl FnOnce(&mut crate::ThreadMetadata) -> Result<(), String> + Send,
        build_record: impl FnOnce(
            &crate::ThreadMetadata,
            &crate::ThreadMetadata,
        ) -> anyhow::Result<ThreadGitCompatibilityRecord>
        + Send,
    ) -> anyhow::Result<ThreadMetadataPatchCommit> {
        self.patch_thread_metadata_transaction(
            id,
            None,
            advance_recency_at,
            patch,
            Some((explicit_git_fields, build_record)),
            /*import_content_sha256*/ None,
        )
        .await
    }

    async fn patch_thread_metadata_transaction(
        &self,
        id: ThreadId,
        fallback: Option<&crate::ThreadMetadata>,
        advance_recency_at: Option<DateTime<Utc>>,
        patch: impl FnOnce(&mut crate::ThreadMetadata) -> Result<(), String> + Send,
        git: Option<(
            ExplicitThreadGitFields,
            impl FnOnce(
                &crate::ThreadMetadata,
                &crate::ThreadMetadata,
            ) -> anyhow::Result<ThreadGitCompatibilityRecord>
            + Send,
        )>,
        import_content_sha256: Option<&str>,
    ) -> anyhow::Result<ThreadMetadataPatchCommit> {
        let mut durable_connection = if git.is_some() || import_content_sha256.is_some() {
            Some(self.acquire_extra_durability_connection().await?)
        } else {
            None
        };
        let mut tx = if let Some(connection) = durable_connection.as_mut() {
            connection.connection.begin_with("BEGIN IMMEDIATE").await?
        } else {
            self.pool.begin_with("BEGIN IMMEDIATE").await?
        };
        if import_content_sha256.is_some() {
            let occupied: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM external_session_import_metadata_receipts \
                 WHERE thread_id = ?)",
            )
            .bind(id.to_string())
            .fetch_one(&mut *tx)
            .await?;
            anyhow::ensure!(!occupied, "external import metadata receipt already exists: {id}");
        }
        let current = Self::get_thread_with_clear_mask_on_connection(&mut tx, id).await?;
        let before = current.as_ref().map(|(metadata, _)| metadata);
        let mut metadata = before
            .or(fallback)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("thread metadata unavailable before git update: {id}"))?;
        patch(&mut metadata).map_err(anyhow::Error::msg)?;
        if import_content_sha256.is_some() {
            anyhow::ensure!(metadata.id == id, "external import patch changed the thread ID");
        }
        let fields = git.as_ref().map(|(fields, _)| *fields).unwrap_or_default();
        let is_git_patch = git.is_some();
        if is_git_patch {
            anyhow::ensure!(metadata.id == id, "Git patch changed the thread ID");
        }
        let updates_current = before.is_some_and(|before| metadata.id == before.id);
        let mut explicit_git_changed = false;
        let mut row_changed = true;
        if let Some((before, previous_clear_mask)) = current.as_ref()
            && metadata.id == before.id
        {
            let new_clear_mask = (previous_clear_mask & !fields.mask()) | fields.clear_mask(&metadata);
            explicit_git_changed = (fields.sha && metadata.git_sha != before.git_sha)
                || (fields.branch && metadata.git_branch != before.git_branch)
                || (fields.origin_url && metadata.git_origin_url != before.git_origin_url)
                || new_clear_mask != *previous_clear_mask;

            // Compare the effective patch, not values that existing ownership
            // rules would discard. A named recency touch still makes a write.
            metadata.session_id = before.session_id.or(metadata.session_id);
            metadata.current_parent_thread_id = before.current_parent_thread_id;
            metadata.recency_at = before.recency_at;
            if new_clear_mask & 1 != 0 {
                metadata.git_sha = None;
            }
            if new_clear_mask & 2 != 0 {
                metadata.git_branch = None;
            }
            if new_clear_mask & 4 != 0 {
                metadata.git_origin_url = None;
            }
            if metadata != *before {
                let preview = metadata_preview(&metadata);
                metadata.preview = if preview.is_empty() {
                    before.preview.clone()
                } else {
                    Some(preview.to_owned())
                };
                if metadata.first_user_message.as_deref() == Some("") {
                    metadata.first_user_message = None;
                }
            }
            row_changed = metadata != *before || new_clear_mask != *previous_clear_mask;
        }
        if let Some(id) = metadata.project_id.as_deref() {
            let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projects WHERE id = ?")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
            anyhow::ensure!(exists != 0, "project not found: {id}");
        }
        if row_changed || advance_recency_at.is_some() {
            // Reuse the locked lookup unless this generic patch retargeted a
            // different ID; the original row says nothing about that target.
            let insert = if metadata.id == id {
                before.is_none()
            } else {
                !Self::thread_exists_on_writer(&mut tx, metadata.id).await?
            };
            self.write_thread_on_connection(
                &mut tx,
                &metadata,
                /*allocate_timestamps*/ true,
                /*allocate_insert_recency*/ insert,
                Some((fields, advance_recency_at.filter(|_| updates_current))),
            )
            .await?;
            // A missing fallback row must seed legacy insert timestamps before an
            // explicit recency touch, including the epoch-zero insert trigger.
            if !updates_current && let Some(recency) = advance_recency_at {
                let recency = self.allocate_thread_recency_at(recency)?;
                Self::touch_thread_recency_at_on_connection(&mut tx, metadata.id, recency).await?;
            }
            metadata = Self::get_thread_on_connection(&mut tx, metadata.id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("thread metadata disappeared during patch"))?;
        }
        let git_compatibility_sequence = if let (Some(before), Some((_, build_record))) = (before, git)
            && explicit_git_changed
        {
            let record = build_record(before, &metadata)?;
            Some(Self::enqueue_thread_git_compatibility_intent(&mut tx, &metadata, record).await?.sequence)
        } else if is_git_patch {
            // An unchanged resend must settle the earlier committed update instead
            // of claiming compatibility success merely because it added no intent.
            sqlx::query_scalar(
                "SELECT sequence FROM thread_git_compatibility_outbox WHERE thread_id = ? ORDER BY sequence DESC LIMIT 1",
            )
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await?
        } else {
            None
        };
        if let Some(content_sha256) = import_content_sha256 {
            sqlx::query(
                "INSERT INTO external_session_import_metadata_receipts (thread_id, content_sha256) \
                 VALUES (?, ?)",
            )
            .bind(id.to_string())
            .bind(content_sha256)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        // The pool may only have one slot. Return the connection before lineage.
        if let Some(connection) = durable_connection {
            connection.restore().await;
        }
        // Check the durable parent when inference can change the response. The
        // source parent may lose to an existing edge or a deleted endpoint.
        let lineage_result = async {
            let Some(parent) = thread_spawn_parent_thread_id_from_source_str(&metadata.source) else {
                return Ok(());
            };
            if self.resolve_inferred_thread_spawn_edge(parent, metadata.id).await?
                && metadata.current_parent_thread_id.is_none()
            {
                let parent = sqlx::query_scalar::<_, String>(
                    "SELECT parent_thread_id FROM thread_spawn_edges WHERE child_thread_id = ?",
                )
                .bind(metadata.id.to_string())
                .fetch_optional(self.pool.as_ref())
                .await?;
                metadata.current_parent_thread_id = parent.map(ThreadId::try_from).transpose()?;
            }
            Ok(())
        }
        .await;
        Ok(ThreadMetadataPatchCommit {
            metadata,
            git_compatibility_sequence,
            lineage_result,
        })
    }

    async fn enqueue_thread_git_compatibility_intent(
        connection: &mut SqliteConnection,
        metadata: &crate::ThreadMetadata,
        record: ThreadGitCompatibilityRecord,
    ) -> anyhow::Result<ThreadGitCompatibilityIntent> {
        anyhow::ensure!(
            metadata.session_id.is_none_or(|id| id == record.session_id),
            "Git compatibility record session does not match thread {}",
            metadata.id
        );
        let path = record
            .rollout_path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("Git compatibility rollout path is not UTF-8"))?;
        anyhow::ensure!(!path.is_empty(), "Git compatibility rollout path is empty");
        anyhow::ensure!(
            record
                .bytes
                .strip_suffix(b"\n")
                .is_some_and(|line| !line.is_empty() && !line.contains(&b'\n')),
            "Git compatibility record must be a nonempty LF-terminated line"
        );
        let sequence = sqlx::query_scalar(
            r#"
INSERT INTO thread_git_compatibility_outbox (thread_id, rollout_path, session_id, record_version, record)
VALUES (?, ?, ?, ?, ?)
RETURNING sequence
            "#,
        )
        .bind(metadata.id.to_string())
        .bind(path)
        .bind(record.session_id.to_string())
        .bind(THREAD_GIT_COMPATIBILITY_RECORD_VERSION)
        .bind(record.bytes.as_slice())
        .fetch_one(connection)
        .await?;
        Ok(ThreadGitCompatibilityIntent {
            sequence,
            thread_id: metadata.id,
            rollout_path: record.rollout_path,
            session_id: record.session_id,
            record_version: THREAD_GIT_COMPATIBILITY_RECORD_VERSION,
            record: record.bytes,
            publication_checkpoint: None,
        })
    }

    /// Read the oldest pending intent for this thread. This does not reserve the
    /// rollout; callers must coordinate with the existing publication owner.
    pub async fn next_thread_git_compatibility_intent(
        &self,
        thread_id: ThreadId,
    ) -> anyhow::Result<Option<ThreadGitCompatibilityIntent>> {
        let mut query = QueryBuilder::<Sqlite>::new(THREAD_GIT_COMPATIBILITY_SELECT);
        query.push(" WHERE thread_id = ").push_bind(thread_id.to_string());
        query.push(" ORDER BY sequence LIMIT 1");
        query
            .build()
            .fetch_optional(self.pool.as_ref())
            .await?
            .map(ThreadGitCompatibilityIntent::try_from_row)
            .transpose()
    }

    /// Page pending `(sequence, thread_id)` pairs by the primary-key sequence
    /// (exclusive cursor; start at zero). Pages are capped and omit record and
    /// checkpoint blobs; drainers fetch and recheck each thread's current head.
    pub async fn list_pending_thread_git_compatibility_intent_ids(
        &self,
        after_sequence: i64,
        limit: usize,
    ) -> anyhow::Result<Vec<(i64, ThreadId)>> {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT sequence, thread_id FROM thread_git_compatibility_outbox \
             WHERE sequence > ? ORDER BY sequence LIMIT ?",
        )
        .bind(after_sequence)
        .bind(limit.min(128) as i64)
        .fetch_all(self.pool.as_ref())
        .await?;
        rows.into_iter()
            .map(|(sequence, id)| Ok((sequence, ThreadId::try_from(id)?)))
            .collect()
    }

    /// Select distinct pending heads before applying the recovery budget.
    /// Keep oldest-head order without fetching record or checkpoint blobs.
    /// The drainer must reread the head under its own writer lease.
    pub async fn list_pending_thread_git_compatibility_threads(
        &self,
        limit: usize,
    ) -> anyhow::Result<Vec<ThreadId>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT thread_id FROM thread_git_compatibility_outbox \
             GROUP BY thread_id ORDER BY MIN(sequence) LIMIT ?",
        )
        .bind(limit.min(128) as i64)
        .fetch_all(self.pool.as_ref())
        .await?;
        rows.into_iter().map(|id| Ok(ThreadId::try_from(id)?)).collect()
    }

    /// Use this for commits that must survive power loss across a separate
    /// filesystem operation. EXTRA is FULL in WAL and also syncs the directory
    /// in rollback-journal DELETE mode.
    pub(super) async fn acquire_extra_durability_connection(
        &self,
    ) -> anyhow::Result<ExtraDurabilityConnection> {
        let mut connection = self.pool.acquire().await?;
        // PRAGMAs must be prepared afresh: SQLite can resolve them at prepare time.
        let previous: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .persistent(false)
            .fetch_one(&mut *connection)
            .await?;
        let restore_sql = match previous {
            0 => Some("PRAGMA synchronous = OFF"),
            1 => Some("PRAGMA synchronous = NORMAL"),
            2 => Some("PRAGMA synchronous = FULL"),
            3 => None,
            _ => anyhow::bail!("unknown SQLite synchronous mode {previous}"),
        };
        let mut owned = ExtraDurabilityConnection {
            connection,
            restore_sql,
        };
        if restore_sql.is_some() {
            sqlx::query("PRAGMA synchronous = EXTRA")
                .persistent(false)
                .execute(&mut *owned.connection)
                .await?;
        }
        Ok(owned)
    }

    /// Record the exact physical append plan once, or compare it byte-for-byte.
    /// The caller must own rollout publication and only write after this commit.
    /// A conflict never replaces the existing plan.
    pub async fn prepare_thread_git_compatibility_intent(
        &self,
        thread_id: ThreadId,
        sequence: i64,
        checkpoint: &[u8],
    ) -> anyhow::Result<ThreadGitCompatibilityPrepare> {
        anyhow::ensure!(!checkpoint.is_empty(), "empty Git publication checkpoint");
        let thread_id = thread_id.to_string();
        const SELECT_HEAD: &str =
            "SELECT sequence, publication_checkpoint FROM thread_git_compatibility_outbox \
             WHERE thread_id = ? ORDER BY sequence LIMIT 1";
        let settled = |pending: Option<(i64, Option<Vec<u8>>)>| match pending {
            Some((head, None)) if head == sequence => None,
            Some((head, Some(existing))) if head == sequence => {
                Some(if existing.as_slice() == checkpoint {
                    ThreadGitCompatibilityPrepare::AlreadyPrepared
                } else {
                    ThreadGitCompatibilityPrepare::Conflict
                })
            }
            _ => Some(ThreadGitCompatibilityPrepare::NotPendingHead),
        };
        // Publication custody prevents a competing append or move. A checkpoint
        // is immutable, and a completed or deleted head never reuses its sequence.
        if let Some(result) = settled(
            sqlx::query_as(SELECT_HEAD)
                .bind(&thread_id)
                .fetch_optional(self.pool.as_ref())
                .await?,
        ) {
            return Ok(result);
        }
        let mut connection = self.acquire_extra_durability_connection().await?;
        let mut tx = connection.connection.begin_with("BEGIN IMMEDIATE").await?;
        let result = match settled(
            sqlx::query_as(SELECT_HEAD)
                .bind(&thread_id)
                .fetch_optional(&mut *tx)
                .await?,
        ) {
            Some(result) => result,
            None => {
                sqlx::query(
                    "UPDATE thread_git_compatibility_outbox SET publication_checkpoint = ? \
                     WHERE thread_id = ? AND sequence = ?",
                )
                .bind(checkpoint)
                .bind(&thread_id)
                .bind(sequence)
                .execute(&mut *tx)
                .await?;
                ThreadGitCompatibilityPrepare::Prepared
            }
        };
        tx.commit().await?;
        connection.restore().await;
        Ok(result)
    }

    /// Remove only the exact prepared head after the caller has confirmed and
    /// synced publication. False is a no-op, not evidence of publication.
    /// Losing this acknowledgement cannot authorize a new append: the
    /// durable checkpoint still requires exact replay.
    pub async fn acknowledge_thread_git_compatibility_intent(
        &self,
        thread_id: ThreadId,
        sequence: i64,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query(
            r#"
DELETE FROM thread_git_compatibility_outbox
WHERE thread_id = ?1 AND sequence = ?2 AND publication_checkpoint IS NOT NULL
  AND sequence = (
      SELECT sequence FROM thread_git_compatibility_outbox
      WHERE thread_id = ?1 ORDER BY sequence LIMIT 1
  )
            "#,
        )
        .bind(thread_id.to_string())
        .bind(sequence)
        .execute(self.pool.as_ref())
        .await?;
        Ok(result.rows_affected() == 1)
    }


    /// Read repair owns only its named fields. Do not recreate a concurrently
    /// deleted row or allocate artificial recency for an otherwise read-only operation.
    pub async fn patch_existing_thread_metadata(
        &self,
        id: ThreadId,
        patch: impl FnOnce(&mut crate::ThreadMetadata) + Send,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let Some(mut current) = Self::get_thread_on_connection(&mut tx, id).await? else {
            return Ok(false);
        };
        let previous = current.clone();
        patch(&mut current);
        if current != previous {
            self.upsert_thread_on_connection(&mut tx, &current, false)
                .await?;
        }
        tx.commit().await?;
        Ok(true)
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

    /// The source owner supplies a bounded, nonblocking fence. It is taken
    /// only after SQLite admits the write, and the returned guard stays held
    /// until the committed observation settles.
    pub async fn reconcile_thread_metadata<G: Send + 'static>(
        &self,
        extracted: &crate::ThreadMetadata,
        expected: Option<&crate::ThreadMetadata>,
        source_fence: impl FnOnce() -> anyhow::Result<G> + Send + 'static,
    ) -> anyhow::Result<()> {
        self.reconcile_thread_metadata_inner(extracted, expected, source_fence, None, None)
            .await
    }

    /// Only the older-source branch of reconciliation is eligible for a
    /// read-only observation. A newer or rewritable source still needs the
    /// normal fenced path, even if its exposed metadata looks identical.
    /// The caller must revalidate the physical source and the expected row.
    pub fn can_observe_current_search_candidate(
        &self,
        extracted: &crate::ThreadMetadata,
        expected: &crate::ThreadMetadata,
        physical_path: &Path,
        archived: bool,
    ) -> bool {
        extracted.id == expected.id
            && extracted.updated_at < expected.updated_at
            && (expected.session_id.is_some() || extracted.session_id.is_none())
            && expected.rollout_path.as_os_str() == physical_path.as_os_str()
            && expected.archived_at.is_some() == archived
    }

    /// Publish a backfill candidate only under its current lease. Keep the row
    /// and edge commits separate so retryable inference failures don't discard
    /// indexed metadata. A handoff between commits prevents the old worker from
    /// writing the edge; the successor resumes from the durable checkpoint.
    pub async fn reconcile_backfill_thread_metadata<G: Send + 'static>(
        &self,
        claim: &crate::BackfillClaim,
        extracted: &crate::ThreadMetadata,
        expected: Option<&crate::ThreadMetadata>,
        source_fence: impl FnOnce() -> anyhow::Result<G> + Send + 'static,
        parent_thread_id: Option<ThreadId>,
    ) -> anyhow::Result<()> {
        self.reconcile_thread_metadata_inner(
            extracted, expected, source_fence, Some(claim), parent_thread_id,
        )
        .await
    }

    async fn reconcile_thread_metadata_inner<G: Send + 'static>(
        &self,
        extracted: &crate::ThreadMetadata,
        expected: Option<&crate::ThreadMetadata>,
        source_fence: impl FnOnce() -> anyhow::Result<G> + Send + 'static,
        claim: Option<&crate::BackfillClaim>,
        parent_thread_id: Option<ThreadId>,
    ) -> anyhow::Result<()> {
        let runtime = self.clone();
        let extracted = extracted.clone();
        let expected = expected.cloned();
        let claim = claim.cloned();
        // Dropping the request must not release file custody while SQLx can
        // still settle an already-dispatched commit on its worker.
        tokio::spawn(async move {
            runtime.reconcile_thread_metadata_on_writer(
                &extracted, expected.as_ref(), source_fence, claim.as_ref(),
            )
            .await?;
            if let (Some(claim), Some(parent_thread_id)) = (claim.as_ref(), parent_thread_id)
                && !Self::thread_spawn_edge_exists(runtime.pool.as_ref(), extracted.id).await?
            {
                let mut tx = runtime.pool.begin_with("BEGIN IMMEDIATE").await?;
                Self::ensure_backfill_claim_on_writer(&mut tx, claim).await?;
                if let Err(err) = Self::insert_thread_spawn_edge_if_absent_on_writer(
                    &mut tx,
                    parent_thread_id,
                    extracted.id,
                )
                .await
                    && !Self::has_deleted_thread_spawn_owner(&mut *tx, parent_thread_id, extracted.id)
                        .await?
                {
                    return Err(err.into());
                }
                tx.commit().await?;
            }
            Ok(())
        })
        .await?
    }

    async fn reconcile_thread_metadata_on_writer<G: Send + 'static>(
        &self,
        extracted: &crate::ThreadMetadata,
        expected: Option<&crate::ThreadMetadata>,
        source_fence: impl FnOnce() -> anyhow::Result<G> + Send + 'static,
        claim: Option<&crate::BackfillClaim>,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(claim) = claim {
            Self::ensure_backfill_claim_on_writer(&mut tx, claim).await?;
        }
        let current = Self::get_thread_on_connection(&mut tx, extracted.id).await?;
        let _source_guard = tokio::task::spawn_blocking(source_fence).await??;
        if expected.is_none()
            && let Some(mut current) = current.clone()
            && current.rollout_path != extracted.rollout_path
        {
            // A completed move can leave the index under its previous path.
            // Repair only location now, then retry extraction from this base.
            current.rollout_path = extracted.rollout_path.clone();
            current.archived_at = extracted.archived_at;
            self.upsert_thread_on_connection(&mut tx, &current, false)
                .await?;
            tx.commit().await?;
            anyhow::bail!("rollout location repaired; retry metadata reconciliation");
        }
        anyhow::ensure!(
            current.as_ref() == expected,
            "thread metadata changed during extraction; stale snapshot rejected"
        );
        let mut merged = extracted.clone();
        if let Some(current) = current {
            if extracted.updated_at < current.updated_at {
                // Identity is immutable and can be recovered independently of newer
                // mutable settings. Do not leave legacy rows permanently unknown.
                if current.session_id.is_none()
                    && let Some(session_id) = extracted.session_id
                {
                    sqlx::query(
                        "UPDATE threads SET session_id = ? WHERE id = ? AND session_id IS NULL",
                    )
                    .bind(session_id.to_string())
                    .bind(current.id.to_string())
                    .execute(&mut *tx)
                    .await?;
                }
                // Path/archive repair is a separate, narrow operation. The
                // source does not authorize reverting any current row fields.
                tx.commit().await?;
                return Ok(());
            }
            merged.prefer_existing_git_info(&current);
            merged.prefer_existing_explicit_title(&current);
            // A legacy rollout with no model observation cannot clear the last
            // observed model. A known canonical model still takes precedence.
            merged.model = merged.model.or(current.model);
        }
        self.upsert_thread_on_connection(&mut tx, &merged, false)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn update_thread_title(
        &self,
        thread_id: ThreadId,
        title: &str,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query("UPDATE threads SET title = ?, title_is_explicit = 1 WHERE id = ?")
            .bind(title)
            .bind(thread_id.to_string())
            .execute(self.pool.as_ref())
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn touch_thread_updated_at(
        &self,
        thread_id: ThreadId,
        updated_at: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let updated_at = self.allocate_thread_updated_at(updated_at)?;
        let result =
            sqlx::query("UPDATE threads SET updated_at = (MAX(?1, updated_at_ms + 1) / 1000 - (MAX(?1, updated_at_ms + 1) % 1000 < 0)), updated_at_ms = MAX(?, updated_at_ms + 1) WHERE id = ?")
                .bind(datetime_to_epoch_millis(updated_at))
                .bind(datetime_to_epoch_millis(updated_at))
                .bind(thread_id.to_string())
                .execute(self.pool.as_ref())
                .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn touch_thread_recency_at(
        &self,
        thread_id: ThreadId,
        recency_at: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let recency_at = self.allocate_thread_recency_at(recency_at)?;
        let mut connection = self.pool.acquire().await?;
        Self::touch_thread_recency_at_on_connection(&mut connection, thread_id, recency_at).await
    }

    async fn touch_thread_recency_at_on_connection(
        connection: &mut sqlx::SqliteConnection,
        thread_id: ThreadId,
        recency_at: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let recency_at_millis = datetime_to_epoch_millis(recency_at);
        let result = sqlx::query(
            r#"
UPDATE threads
SET
    recency_at = MAX(?1, recency_at_ms + 1) / 1000 - (MAX(?1, recency_at_ms + 1) % 1000 < 0),
    recency_at_ms = MAX(?1, recency_at_ms + 1)
WHERE id = ?2
            "#,
        )
        .bind(recency_at_millis)
        .bind(thread_id.to_string())
        .execute(connection)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Allocate a persisted `updated_at` value for thread-list cursor ordering.
    ///
    /// Live writes get unique monotonic milliseconds. Backfill/repair callers
    /// explicitly use the timestamp-preserving APIs instead of a distance heuristic.
    fn allocate_thread_updated_at(
        &self,
        updated_at: DateTime<Utc>,
    ) -> anyhow::Result<DateTime<Utc>> {
        allocate_thread_timestamp(self.thread_updated_at_millis.as_ref(), updated_at)
    }

    fn allocate_thread_recency_at(
        &self,
        recency_at: DateTime<Utc>,
    ) -> anyhow::Result<DateTime<Utc>> {
        allocate_thread_timestamp(self.thread_recency_at_millis.as_ref(), recency_at)
    }
}

fn allocate_thread_timestamp(
    high_water_mark: &AtomicI64,
    timestamp: DateTime<Utc>,
) -> anyhow::Result<DateTime<Utc>> {
    let candidate = datetime_to_epoch_millis(timestamp);
    let allocated = loop {
        let current = high_water_mark.load(Ordering::Relaxed);

        // New wall-clock time: advance the process-local high-water mark and use it as-is.
        if candidate > current {
            if high_water_mark
                .compare_exchange(current, candidate, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                break candidate;
            }
            continue;
        }

        let bumped = current.checked_add(1).ok_or_else(|| anyhow::anyhow!("thread timestamp overflow"))?;
        if high_water_mark
            .compare_exchange(current, bumped, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            break bumped;
        }
    };
    epoch_millis_to_datetime(allocated)
}

impl StateRuntime {
    async fn upsert_thread_with_timestamps(
        &self,
        metadata: &crate::ThreadMetadata,
        allocate_timestamps: bool,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let insert = allocate_timestamps
            && !Self::thread_exists_on_writer(&mut tx, metadata.id).await?;
        self.write_thread_on_connection(
            &mut tx,
            metadata,
            allocate_timestamps,
            /*allocate_insert_recency*/ insert,
            None,
        )
        .await?;
        tx.commit().await?;
        self.insert_thread_spawn_edge_from_source_if_absent(metadata.id, metadata.source.as_str())
            .await?;
        Ok(())
    }

    async fn thread_exists_on_writer(
        connection: &mut SqliteConnection,
        id: ThreadId,
    ) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM threads WHERE id = ?)")
            .bind(id.to_string())
            .fetch_one(connection)
            .await?)
    }

    async fn upsert_thread_on_connection(
        &self,
        connection: &mut sqlx::SqliteConnection,
        metadata: &crate::ThreadMetadata,
        allocate_timestamps: bool,
    ) -> anyhow::Result<()> {
        self.write_thread_on_connection(
            connection,
            metadata,
            allocate_timestamps,
            /*allocate_insert_recency*/ allocate_timestamps,
            None,
        )
            .await
    }

    async fn write_thread_on_connection(
        &self,
        connection: &mut sqlx::SqliteConnection,
        metadata: &crate::ThreadMetadata,
        allocate_timestamps: bool,
        allocate_insert_recency: bool,
        patch: Option<(ExplicitThreadGitFields, Option<DateTime<Utc>>)>,
    ) -> anyhow::Result<()> {
        let updated_at = if allocate_timestamps {
            self.allocate_thread_updated_at(metadata.updated_at)?
        } else {
            metadata.updated_at
        };
        let insert_recency_at = if allocate_insert_recency {
            self.allocate_thread_recency_at(metadata.recency_at)?
        } else {
            metadata.recency_at
        };
        let authoritative_patch = patch.is_some();
        let (git_fields, advance_recency_at) = patch.unwrap_or_default();
        let advance_recency_at = advance_recency_at
            .map(|recency| self.allocate_thread_recency_at(recency))
            .transpose()?;
        let preview = metadata_preview(metadata);
        // Observations cannot replace explicit names or clears. A patch owns
        // title/project, and only its named Git fields can release a clear.
        // Keep the row and any requested recency in one authoritative statement.
        sqlx::query(
            r#"
INSERT INTO threads (
    id,
    session_id,
    rollout_path,
    created_at,
    updated_at,
    recency_at,
    created_at_ms,
    updated_at_ms,
    recency_at_ms,
    source,
    history_mode,
    thread_source,
    agent_nickname,
    agent_role,
    agent_path,
    model_provider,
    model,
    reasoning_effort,
    cwd,
    cli_version,
    title,
    title_is_explicit,
    preview,
    sandbox_policy,
    approval_mode,
    tokens_used,
    first_user_message,
    archived,
    archived_at,
    git_sha,
    git_branch,
    git_origin_url,
    project_id,
    git_explicit_clear_mask
) VALUES (
    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
    ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33, ?34
)
ON CONFLICT(id) DO UPDATE SET
    session_id = COALESCE(threads.session_id, excluded.session_id),
    rollout_path = excluded.rollout_path,
    created_at = excluded.created_at,
    updated_at = CASE WHEN ?38 THEN (MAX(excluded.updated_at_ms, threads.updated_at_ms + 1) / 1000 - (MAX(excluded.updated_at_ms, threads.updated_at_ms + 1) % 1000 < 0)) ELSE excluded.updated_at END,
    recency_at = CASE WHEN ?37 IS NULL THEN threads.recency_at
        ELSE MAX(?37, threads.recency_at_ms + 1) / 1000
            - (MAX(?37, threads.recency_at_ms + 1) % 1000 < 0) END,
    created_at_ms = excluded.created_at_ms,
    updated_at_ms = CASE WHEN ?38 THEN MAX(excluded.updated_at_ms, threads.updated_at_ms + 1) ELSE excluded.updated_at_ms END,
    recency_at_ms = CASE WHEN ?37 IS NULL THEN threads.recency_at_ms
        ELSE MAX(?37, threads.recency_at_ms + 1) END,
    source = excluded.source,
    history_mode = excluded.history_mode,
    thread_source = excluded.thread_source,
    agent_nickname = excluded.agent_nickname,
    agent_role = excluded.agent_role,
    agent_path = excluded.agent_path,
    model_provider = excluded.model_provider,
    model = excluded.model,
    reasoning_effort = excluded.reasoning_effort,
    cwd = excluded.cwd,
    cli_version = excluded.cli_version,
    title = CASE WHEN NOT ?36 AND threads.title_is_explicit THEN threads.title ELSE excluded.title END,
    title_is_explicit = CASE WHEN NOT ?36 AND threads.title_is_explicit THEN threads.title_is_explicit ELSE excluded.title_is_explicit END,
    preview = COALESCE(NULLIF(excluded.preview, ''), threads.preview),
    sandbox_policy = excluded.sandbox_policy,
    approval_mode = excluded.approval_mode,
    tokens_used = excluded.tokens_used,
    first_user_message = excluded.first_user_message,
    archived = excluded.archived,
    archived_at = excluded.archived_at,
    git_sha = CASE WHEN (threads.git_explicit_clear_mask & 1) != 0 AND (?35 & 1) = 0 THEN NULL
        WHEN ?36 THEN excluded.git_sha ELSE COALESCE(threads.git_sha, excluded.git_sha) END,
    git_branch = CASE WHEN (threads.git_explicit_clear_mask & 2) != 0 AND (?35 & 2) = 0 THEN NULL
        WHEN ?36 THEN excluded.git_branch ELSE COALESCE(threads.git_branch, excluded.git_branch) END,
    git_origin_url = CASE WHEN (threads.git_explicit_clear_mask & 4) != 0 AND (?35 & 4) = 0 THEN NULL
        WHEN ?36 THEN excluded.git_origin_url ELSE COALESCE(threads.git_origin_url, excluded.git_origin_url) END,
    project_id = CASE WHEN ?36 THEN excluded.project_id ELSE threads.project_id END,
    git_explicit_clear_mask = (threads.git_explicit_clear_mask & ~?35) | excluded.git_explicit_clear_mask
            "#,
        )
        .bind(metadata.id.to_string())
        .bind(metadata.session_id.map(|id| id.to_string()))
        .bind(metadata.rollout_path.display().to_string())
        .bind(datetime_to_epoch_seconds(metadata.created_at))
        .bind(datetime_to_epoch_seconds(updated_at))
        .bind(datetime_to_epoch_seconds(insert_recency_at))
        .bind(datetime_to_epoch_millis(metadata.created_at))
        .bind(datetime_to_epoch_millis(updated_at))
        .bind(datetime_to_epoch_millis(insert_recency_at))
        .bind(metadata.source.as_str())
        .bind(metadata.history_mode.as_str())
        .bind(
            metadata
                .thread_source
                .as_ref()
                .map(codex_protocol::protocol::ThreadSource::as_str),
        )
        .bind(metadata.agent_nickname.as_deref())
        .bind(metadata.agent_role.as_deref())
        .bind(metadata.agent_path.as_deref())
        .bind(metadata.model_provider.as_str())
        .bind(metadata.model.as_deref())
        .bind(
            metadata
                .reasoning_effort
                .as_ref()
                .map(crate::extract::enum_to_string),
        )
        .bind(metadata.cwd.display().to_string())
        .bind(metadata.cli_version.as_str())
        .bind(metadata.title.as_str())
        .bind(metadata.title_is_explicit)
        .bind(preview)
        .bind(metadata.sandbox_policy.as_str())
        .bind(metadata.approval_mode.as_str())
        .bind(metadata.tokens_used)
        .bind(metadata.first_user_message.as_deref().unwrap_or_default())
        .bind(metadata.archived_at.is_some())
        .bind(metadata.archived_at.map(datetime_to_epoch_seconds))
        .bind(metadata.git_sha.as_deref())
        .bind(metadata.git_branch.as_deref())
        .bind(metadata.git_origin_url.as_deref())
        .bind(metadata.project_id.as_deref())
        .bind(git_fields.clear_mask(metadata))
        .bind(git_fields.mask())
        .bind(authoritative_patch)
        .bind(advance_recency_at.map(datetime_to_epoch_millis))
        .bind(allocate_timestamps)
        .execute(connection)
        .await?;
        Ok(())
    }

    /// Apply rollout items incrementally using the underlying database.
    pub async fn apply_rollout_items(
        &self,
        builder: &ThreadMetadataBuilder,
        items: &[RolloutItem],
        updated_at_override: Option<DateTime<Utc>>,
    ) -> anyhow::Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        // Resolve filesystem data before taking the SQLite write reservation.
        let updated_at = match updated_at_override {
            Some(updated_at) => Some(updated_at),
            None => file_modified_time_utc(builder.rollout_path.as_path()).await,
        };
        // Reserve the writer before reading: a deferred transaction could read a
        // stale snapshot and then fail to upgrade after another writer commits.
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let existing_metadata =
            Self::get_thread_on_connection(&mut transaction, builder.id).await?;
        let mut metadata = existing_metadata
            .clone()
            .unwrap_or_else(|| builder.build(&self.default_provider));
        metadata.session_id = metadata.session_id.or(builder.session_id);
        metadata.rollout_path = builder.rollout_path.clone();
        crate::extract::apply_rollout_items(&mut metadata, items, &self.default_provider);
        if let Some(existing_metadata) = existing_metadata.as_ref() {
            metadata.prefer_existing_git_info(existing_metadata);
        }
        if let Some(updated_at) = updated_at {
            metadata.updated_at = updated_at;
        }
        self.write_thread_on_connection(
            &mut transaction,
            &metadata,
            /*allocate_timestamps*/ true,
            /*allocate_insert_recency*/ existing_metadata.is_none(),
            None,
        )
        .await?;
        transaction.commit().await?;
        let source_parent = thread_spawn_parent_thread_id_from_source_str(&metadata.source);
        if let Some(parent) = source_parent
            && self.resolve_inferred_thread_spawn_edge(parent, metadata.id).await?
        {
            return Ok(());
        }
        // A distinct builder parent can still be usable when the source parent
        // was explicitly deleted. Do not repeat the same rejected inference.
        if let Some(parent) = builder.parent_thread_id
            && Some(parent) != source_parent
        {
            self.infer_thread_spawn_edge_if_absent(parent, builder.id).await?;
        }
        Ok(())
    }

    /// Mark a thread as archived using the underlying database.
    pub async fn mark_archived(
        &self,
        thread_id: ThreadId,
        rollout_path: &Path,
        archived_at: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        self.update_thread_archive_state(thread_id, rollout_path, Some(archived_at))
            .await
    }

    /// Mark a thread as unarchived using the underlying database.
    pub async fn mark_unarchived(
        &self,
        thread_id: ThreadId,
        rollout_path: &Path,
    ) -> anyhow::Result<()> {
        self.update_thread_archive_state(thread_id, rollout_path, None)
            .await
    }

    async fn update_thread_archive_state(
        &self,
        thread_id: ThreadId,
        rollout_path: &Path,
        archived_at: Option<DateTime<Utc>>,
    ) -> anyhow::Result<()> {
        let updated_at = file_modified_time_utc(rollout_path)
            .await
            .map(|time| self.allocate_thread_updated_at(time))
            .transpose()?;
        // Archive state does not own titles, usage, models, or other metadata.
        sqlx::query("UPDATE threads SET rollout_path = ?, archived = ?, archived_at = ?, updated_at = CASE WHEN ?4 IS NULL THEN updated_at ELSE (MAX(?4, updated_at_ms + 1) / 1000 - (MAX(?4, updated_at_ms + 1) % 1000 < 0)) END, updated_at_ms = CASE WHEN ?4 IS NULL THEN updated_at_ms ELSE MAX(?4, updated_at_ms + 1) END WHERE id = ?5")
            .bind(rollout_path.display().to_string())
            .bind(archived_at.is_some())
            .bind(archived_at.map(datetime_to_epoch_seconds))
            .bind(updated_at.map(datetime_to_epoch_millis))
            .bind(thread_id.to_string())
            .execute(self.pool.as_ref()).await?;
        Ok(())
    }

    /// Delete a thread and all associated state by id.
    pub async fn delete_thread(&self, thread_id: ThreadId) -> anyhow::Result<u64> {
        self.delete_threads_strict(&[thread_id]).await
    }

    /// Delete a set of threads and all associated state.
    ///
    /// The primary state transaction is the commit point. Auxiliary databases are cleaned only
    /// after that transaction commits, so a primary failure leaves the complete retry graph and
    /// auxiliary records intact. Auxiliary cleanup is best-effort after the logical delete.
    pub async fn delete_threads_strict(&self, thread_ids: &[ThreadId]) -> anyhow::Result<u64> {
        self.delete_threads_with_boundary(thread_ids, None, None).await
    }

    /// Validate the selected subtree under the same writer reservation as deletion.
    /// A crossing edge requires replanning while staged files can still roll back.
    pub async fn delete_thread_subtree_strict(
        &self,
        root: ThreadId,
        thread_ids: &[ThreadId],
    ) -> anyhow::Result<u64> {
        self.delete_threads_with_boundary(thread_ids, Some(root), None).await
    }

    /// Explicit restore/import authorization only; ordinary metadata inference
    /// must never clear deletion evidence. Receipts otherwise have no expiry.
    /// Replace any ThreadManager that retired these UUIDs before reloading them;
    /// its in-process retirement fence deliberately lasts for that manager's lifetime.
    pub async fn restore_deleted_thread_owners(
        &self,
        thread_ids: &[ThreadId],
    ) -> anyhow::Result<()> {
        let ids: Vec<_> = thread_ids.iter().map(ToString::to_string).collect();
        let ids = serde_json::to_string(&ids)?;
        loop {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            let pending: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pending_deleted_thread_log_cleanup
                 WHERE thread_id IN (SELECT value FROM json_each(?)))",
            )
            .bind(&ids)
            .fetch_one(&mut *tx)
            .await?;
            if !pending {
                sqlx::query(
                    "DELETE FROM deleted_thread_owners WHERE thread_id IN (SELECT value FROM json_each(?))",
                )
                .bind(&ids)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                return Ok(());
            }
            // Do not expose old logs or let a stale purge touch restored
            // logs. Release the state writer before acquiring the log writer.
            tx.rollback().await?;
            self.drain_deleted_thread_logs(Some(&ids)).await?;
        }
    }

    /// Candidates only: archive state and age are rechecked under the deletion transaction.
    pub async fn expired_archive_ids(&self, cutoff: i64) -> anyhow::Result<Vec<ThreadId>> {
        let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM threads WHERE archived=1 AND archive_observed_at<=? AND archived_at<=? ORDER BY archive_observed_at,id")
            .bind(cutoff).bind(cutoff).fetch_all(self.pool.as_ref()).await?;
        ids.into_iter().map(|id| Ok(ThreadId::try_from(id)?)).collect()
    }

    pub async fn delete_expired_archive(&self, id: ThreadId, cutoff: i64, indexed_path: &Path) -> anyhow::Result<u64> {
        self.delete_threads_with_boundary(&[id], Some(id), Some((cutoff, indexed_path))).await
    }

    async fn delete_threads_with_boundary(
        &self,
        thread_ids: &[ThreadId],
        root: Option<ThreadId>,
        archive_cutoff: Option<(i64, &Path)>,
    ) -> anyhow::Result<u64> {
        if thread_ids.is_empty() {
            return Ok(0);
        }

        let thread_id_strings = thread_ids
            .iter()
            .map(ThreadId::to_string)
            .collect::<Vec<_>>();
        let thread_ids_json = serde_json::to_string(&thread_id_strings)?;
        let now = Utc::now().timestamp();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if let Some((cutoff, indexed_path)) = archive_cutoff {
            let eligible: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM threads WHERE id=? AND archived=1 AND archive_observed_at<=? AND archived_at<=? AND rollout_path=?)")
                .bind(thread_ids[0].to_string()).bind(cutoff).bind(cutoff).bind(indexed_path.to_string_lossy().as_ref()).fetch_one(&mut *tx).await?;
            anyhow::ensure!(eligible, "archive retention eligibility changed");
        }
        if let Some(root) = root {
            anyhow::ensure!(
                thread_ids.contains(&root),
                "subtree deletion must include its root"
            );
            let crossing: i64 = sqlx::query_scalar(
                r#"
WITH selected(id) AS (SELECT value FROM json_each(?))
SELECT EXISTS (
    SELECT 1 FROM thread_spawn_edges
    WHERE (parent_thread_id IN selected AND child_thread_id NOT IN selected)
       OR (child_thread_id IN selected AND child_thread_id != ? AND parent_thread_id NOT IN selected)
)
                "#,
            ).bind(&thread_ids_json).bind(root.to_string()).fetch_one(&mut *tx).await?;
            anyhow::ensure!(
                crossing == 0,
                "subtree topology changed during deletion; retry the operation"
            );
        }

        // If both the job runner and worker are being deleted, requeueing the worker item would
        // leave a running job with no loop to consume it.
        let cancelled_jobs = sqlx::query(
            r#"
UPDATE agent_jobs
SET status = ?, updated_at = ?, completed_at = ?, last_error = ?
WHERE status IN (?, ?)
  AND id IN (
    SELECT item.job_id
    FROM agent_job_items AS item
    JOIN thread_spawn_edges AS edge ON edge.child_thread_id = item.assigned_thread_id
    WHERE item.status = ?
      AND item.assigned_thread_id IN (SELECT value FROM json_each(?))
      AND edge.parent_thread_id IN (SELECT value FROM json_each(?))
  )
            "#,
        )
        .bind(AgentJobStatus::Cancelled.as_str())
        .bind(now)
        .bind(now)
        .bind("agent job runner thread was deleted")
        .bind(AgentJobStatus::Pending.as_str())
        .bind(AgentJobStatus::Running.as_str())
        .bind(AgentJobItemStatus::Running.as_str())
        .bind(&thread_ids_json)
        .bind(&thread_ids_json)
        .execute(&mut *tx)
        .await?
        .rows_affected();

        sqlx::query(
            "DELETE FROM thread_dynamic_tools WHERE thread_id IN (SELECT value FROM json_each(?))",
        )
        .bind(&thread_ids_json)
        .execute(&mut *tx)
        .await?;

        let repaired_assignments = agent_jobs::repair_agent_job_assignments_for_deleted_threads(
            &mut tx,
            &thread_ids_json,
            now,
        )
        .await?;

        sqlx::query(
            r#"
DELETE FROM thread_spawn_edges
WHERE parent_thread_id IN (SELECT value FROM json_each(?))
   OR child_thread_id IN (SELECT value FROM json_each(?))
            "#,
        )
        .bind(&thread_ids_json)
        .bind(&thread_ids_json)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "DELETE FROM mailbox_history_ids WHERE thread_id IN (SELECT value FROM json_each(?))",
        )
        .bind(&thread_ids_json)
        .execute(&mut *tx)
        .await?;

        let rows_affected =
            sqlx::query("DELETE FROM threads WHERE id IN (SELECT value FROM json_each(?))")
                .bind(&thread_ids_json)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        sqlx::query("INSERT OR IGNORE INTO deleted_thread_owners (thread_id) SELECT value FROM json_each(?)")
            .bind(&thread_ids_json).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT OR IGNORE INTO pending_deleted_thread_log_cleanup (thread_id, deletion_token)
             SELECT value, ? FROM json_each(?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(&thread_ids_json)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if cancelled_jobs != 0 || repaired_assignments {
            self.notify_agent_job_change();
        }
        self.schedule_deleted_thread_log_cleanup();

        Ok(rows_affected)
    }
}

async fn validate_thread_spawn_edge(
    connection: &mut SqliteConnection,
    parent_thread_id: ThreadId,
    child_thread_id: ThreadId,
) -> Result<(), ThreadSpawnEdgeWriteError> {
    if parent_thread_id == child_thread_id {
        return Err(ThreadSpawnEdgeWriteError::InvalidRequest {
            message: format!("thread {child_thread_id} cannot be its own parent"),
        });
    }

    // A leaf has no descendants. Otherwise follow the unique incoming edge
    // from the proposed parent; UNION also terminates on an existing cycle.
    let parent_is_descendant = sqlx::query_scalar::<_, i64>(
        r#"
WITH RECURSIVE ancestors(thread_id) AS (
    SELECT parent_thread_id FROM thread_spawn_edges WHERE child_thread_id = ?2
    UNION
    SELECT edge.parent_thread_id
    FROM thread_spawn_edges AS edge
    JOIN ancestors ON edge.child_thread_id = ancestors.thread_id
)
SELECT CASE WHEN EXISTS(SELECT 1 FROM thread_spawn_edges WHERE parent_thread_id = ?1)
    THEN EXISTS(SELECT 1 FROM ancestors WHERE thread_id = ?1)
    ELSE 0
END
        "#,
    )
    .bind(child_thread_id.to_string())
    .bind(parent_thread_id.to_string())
    .fetch_one(connection)
    .await
    .map_err(|source| ThreadSpawnEdgeWriteError::Storage {
        operation: "validate thread-spawn edge topology",
        source,
    })? != 0;
    if parent_is_descendant {
        return Err(ThreadSpawnEdgeWriteError::InvalidRequest {
            message: format!(
                "cannot make thread {parent_thread_id} the parent of its ancestor {child_thread_id}; this would create a cycle"
            ),
        });
    }

    Ok(())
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
    threads.history_mode,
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

fn thread_spawn_parent_thread_id_from_source_str(source: &str) -> Option<ThreadId> {
    let parsed_source = serde_json::from_str(source)
        .or_else(|_| serde_json::from_value::<SessionSource>(Value::String(source.to_string())));
    parsed_source.ok()?.parent_thread_id()
}

#[derive(Clone, Copy)]
pub struct ThreadFilterOptions<'a> {
    pub project_id: Option<Option<&'a str>>,
    pub archived_only: bool,
    pub allowed_sources: &'a [String],
    pub model_providers: Option<&'a [String]>,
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
        model_providers,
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
    if let Some(model_providers) = model_providers
        && !model_providers.is_empty()
    {
        builder.push(" AND threads.model_provider IN (");
        let mut separated = builder.separated(", ");
        for provider in model_providers {
            separated.push_bind(provider);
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
        builder.push(") > 0)");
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

