//! Owns the durable witness that a rollout may run ahead of its index row.

use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use sqlx::Connection as _;

use super::super::*;

impl StateRuntime {
    /// Commit, on stable storage and before any rollout byte can be published, that
    /// this thread's rollout may run ahead of its indexed row. The returned
    /// generation binds the witness to this publication epoch: only settlement of
    /// exactly this epoch removes it, so an older settlement never clears a newer
    /// prefix. Callers must own the stable thread writer lease.
    pub async fn begin_rollout_publication(
        &self,
        id: ThreadId,
        rollout_path: &Path,
    ) -> anyhow::Result<i64> {
        let mut connection = self.acquire_extra_durability_connection().await?;
        let mut tx = connection.connection.begin_with("BEGIN IMMEDIATE").await?;
        let generation = sqlx::query_scalar::<_, i64>(
            "INSERT INTO pending_rollout_publications (thread_id, rollout_path)
             VALUES (?1, ?2)
             RETURNING generation",
        )
        .bind(id.to_string())
        .bind(rollout_path.to_str().context("rollout publication path is not UTF-8")?)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        connection.restore().await;
        Ok(generation)
    }

    /// Remove the epoch that the owner, or recovery under the free writer lease,
    /// settled. A newer epoch and a witness already removed with its thread stay
    /// untouched. Only withdrawn coverage needs waiters to look again.
    pub async fn finish_rollout_publication(&self, id: ThreadId, generation: i64) -> anyhow::Result<()> {
        let abandoned = sqlx::query_scalar::<_, bool>(
            "DELETE FROM pending_rollout_publications
             WHERE thread_id = ? AND generation = ? RETURNING abandoned",
        )
        .bind(id.to_string())
        .bind(generation)
        .fetch_optional(self.pool.as_ref())
        .await?;
        if abandoned == Some(true) {
            self.backfill_worker.notify_coverage_changed();
        }
        Ok(())
    }

    /// A free writer lease proved that nobody can still settle this epoch.
    /// Withdraw coverage until the maintenance owner reconciles the rollout.
    pub async fn mark_rollout_publication_abandoned(
        &self,
        id: ThreadId,
        generation: i64,
    ) -> anyhow::Result<()> {
        let result = sqlx::query(
            "UPDATE pending_rollout_publications SET abandoned = 1
             WHERE thread_id = ? AND generation = ? AND abandoned = 0",
        )
        .bind(id.to_string())
        .bind(generation)
        .execute(self.pool.as_ref())
        .await?;
        if result.rows_affected() != 0 {
            self.backfill_worker.notify_coverage_changed();
        }
        Ok(())
    }

    /// Every unsettled publication witness as `(thread, epoch, abandoned)`.
    pub async fn rollout_publication_witnesses(&self) -> anyhow::Result<Vec<(ThreadId, i64, bool)>> {
        let rows = sqlx::query_as::<_, (String, i64, bool)>(
            "SELECT thread_id, generation, abandoned FROM pending_rollout_publications
             ORDER BY thread_id, generation",
        )
        .fetch_all(self.pool.as_ref())
        .await?;
        rows.into_iter()
            .map(|(id, generation, abandoned)| Ok((ThreadId::from_string(&id)?, generation, abandoned)))
            .collect()
    }

    /// Re-read one thread's witnesses, oldest epoch first, after acquiring its
    /// writer lease: an earlier listing can race a settled epoch. Settling only
    /// the epochs returned here leaves any later epoch untouched.
    pub async fn rollout_publications(&self, id: ThreadId) -> anyhow::Result<Vec<(PathBuf, i64)>> {
        let rows = sqlx::query_as::<_, (String, i64)>(
            "SELECT rollout_path, generation FROM pending_rollout_publications
             WHERE thread_id = ? ORDER BY generation",
        )
        .bind(id.to_string())
        .fetch_all(self.pool.as_ref())
        .await?;
        Ok(rows.into_iter().map(|(path, generation)| (path.into(), generation)).collect())
    }

    /// Whether any epoch of this thread is still unsettled.
    pub async fn has_rollout_publication(&self, id: ThreadId) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM pending_rollout_publications WHERE thread_id = ?)",
        )
        .bind(id.to_string())
        .fetch_one(self.pool.as_ref())
        .await?)
    }
}
