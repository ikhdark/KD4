use crate::runtime::StateRuntime;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionSource;
use serde_json::Value;
use sqlx::QueryBuilder;
use sqlx::Row;
use sqlx::Sqlite;
use sqlx::SqliteConnection;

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

    pub(super) async fn thread_spawn_edge_exists<'e>(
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

    pub(super) async fn insert_thread_spawn_edge_if_absent_on_writer(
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

    pub(super) async fn insert_thread_spawn_edge_from_source_if_absent(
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
    pub(super) async fn resolve_inferred_thread_spawn_edge(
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

    pub(super) async fn has_deleted_thread_spawn_owner<'e>(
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

pub(super) fn thread_spawn_parent_thread_id_from_source_str(source: &str) -> Option<ThreadId> {
    let parsed_source = serde_json::from_str(source)
        .or_else(|_| serde_json::from_value::<SessionSource>(Value::String(source.to_string())));
    parsed_source.ok()?.parent_thread_id()
}
