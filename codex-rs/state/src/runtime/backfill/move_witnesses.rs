//! Owns the durable witness of a rollout move that is not settled yet.

use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;

use super::super::*;

const MOVE_RECOVERY_BATCH: i64 = 64;

impl StateRuntime {
    /// Record the two logical endpoints before the filesystem rename. Callers
    /// must own the stable thread writer lease until SQLite settles the move.
    pub async fn begin_indexed_rollout_move(
        &self,
        id: ThreadId,
        source: &Path,
        destination: &Path,
        archive: bool,
    ) -> anyhow::Result<()> {
        // A reservation must survive power loss before the caller can rename.
        let mut durable = self.acquire_extra_durability_connection().await?;
        sqlx::query("INSERT INTO pending_indexed_rollout_moves
                     (thread_id, source_path, destination_path, archive) VALUES (?, ?, ?, ?)")
            .bind(id.to_string())
            .bind(source.to_str().context("rollout move source is not UTF-8")?)
            .bind(destination.to_str().context("rollout move destination is not UTF-8")?)
            .bind(archive)
            .execute(&mut *durable.connection)
            .await?;
        durable.restore().await;
        self.backfill_worker.notify_coverage_changed();
        Ok(())
    }

    /// Remove the witness only after the owning operation (or its recovery)
    /// settled metadata for the physical rollout under the same lease.
    pub async fn finish_indexed_rollout_move(&self, id: ThreadId) -> anyhow::Result<()> {
        let deleted = sqlx::query("DELETE FROM pending_indexed_rollout_moves WHERE thread_id = ?")
            .bind(id.to_string())
            .execute(self.pool.as_ref())
            .await?;
        anyhow::ensure!(deleted.rows_affected() == 1, "lost rollout move witness for {id}");
        self.backfill_worker.notify_coverage_changed();
        Ok(())
    }

    /// One bounded slice of pending moves. The maintenance owner advances
    /// past unresolved IDs and wraps at the end of the inventory.
    pub async fn pending_indexed_rollout_move_ids(
        &self,
        after: Option<ThreadId>,
    ) -> anyhow::Result<Vec<ThreadId>> {
        let mut query = sqlx::QueryBuilder::new("SELECT thread_id FROM pending_indexed_rollout_moves");
        if let Some(after) = after {
            query.push(" WHERE thread_id > ").push_bind(after.to_string());
        }
        let rows: Vec<String> = query
            .push(" ORDER BY thread_id LIMIT ")
            .push_bind(MOVE_RECOVERY_BATCH)
            .build_query_scalar()
            .fetch_all(self.pool.as_ref())
            .await?;
        rows.into_iter().map(|id| Ok(ThreadId::from_string(&id)?)).collect()
    }

    /// Inspect an abandoned move after acquiring its writer lease. An earlier
    /// enumeration can race a successful move followed by a separate attempt.
    pub async fn pending_indexed_rollout_move(
        &self,
        id: ThreadId,
    ) -> anyhow::Result<Option<(PathBuf, PathBuf, bool)>> {
        let row = sqlx::query_as::<_, (String, String, bool)>(
            "SELECT source_path, destination_path, archive
             FROM pending_indexed_rollout_moves WHERE thread_id = ?",
        )
        .bind(id.to_string())
        .fetch_optional(self.pool.as_ref())
        .await?;
        Ok(row.map(|(source, destination, archive)| (source.into(), destination.into(), archive)))
    }
}
