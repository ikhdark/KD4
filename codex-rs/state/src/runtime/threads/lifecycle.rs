use crate::model::datetime_to_epoch_millis;
use crate::model::datetime_to_epoch_seconds;
use crate::runtime::StateRuntime;
use chrono::DateTime;
use chrono::Utc;
use codex_protocol::ThreadId;
use sqlx::Connection as _;
use std::path::Path;
use tracing::warn;
use uuid::Uuid;

enum ArchiveRequirement<'a> {
    Any,
    ArchivedOnly,
    Expired { cutoff: i64, indexed_path: &'a Path },
}

impl StateRuntime {
    /// Check the committed SQLite deletion witness for this exact owner.
    /// Missing metadata rows alone do not prove that a delete committed.
    pub async fn is_thread_owner_deleted(&self, id: ThreadId) -> anyhow::Result<bool> {
        // A cancelled caller may have handed COMMIT to a SQLite worker that
        // still owns the writer reservation. A WAL reader could otherwise see
        // a premature negative witness and restore already-deleted history.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let deleted = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM deleted_thread_owners WHERE thread_id = ?)",
        )
        .bind(id.to_string())
        .fetch_one(&mut *tx)
        .await?;
        tx.rollback().await?;
        Ok(deleted)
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
        let settlement = async {
            let updated_at = file_modified_time_utc(rollout_path)
                .await
                .map(|time| self.allocate_thread_updated_at(time))
                .transpose()?;
            // Archive state does not own titles, usage, models, or other metadata.
            let written = sqlx::query("UPDATE threads SET rollout_path = ?, archived = ?, archived_at = ?, updated_at = CASE WHEN ?4 IS NULL THEN updated_at ELSE (MAX(?4, updated_at_ms + 1) / 1000 - (MAX(?4, updated_at_ms + 1) % 1000 < 0)) END, updated_at_ms = CASE WHEN ?4 IS NULL THEN updated_at_ms ELSE MAX(?4, updated_at_ms + 1) END WHERE id = ?5")
                .bind(rollout_path.display().to_string())
                .bind(archived_at.is_some())
                .bind(archived_at.map(datetime_to_epoch_seconds))
                .bind(updated_at.map(datetime_to_epoch_millis))
                .bind(thread_id.to_string())
                .execute(self.pool.as_ref()).await?;
            anyhow::ensure!(written.rows_affected() == 1, "moved rollout has no indexed thread row");
            Ok(())
        }.await;
        if settlement.is_err() && let Err(error) = self.invalidate_thread_index().await {
            warn!(target: "codex_state::runtime::threads", %thread_id, %error, "failed to withdraw coverage after rollout movement");
        }
        settlement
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
        self.delete_threads_with_boundary(thread_ids, None, ArchiveRequirement::Any).await
    }

    /// Validate the selected subtree under the same writer reservation as deletion.
    /// A crossing edge requires replanning while staged files can still roll back.
    pub async fn delete_thread_subtree_strict(
        &self,
        root: ThreadId,
        thread_ids: &[ThreadId],
    ) -> anyhow::Result<u64> {
        self.delete_threads_with_boundary(thread_ids, Some(root), ArchiveRequirement::Any).await
    }

    /// Reject restored or missing members under the same writer reservation as deletion.
    pub async fn delete_archived_thread_subtree_strict(
        &self,
        root: ThreadId,
        thread_ids: &[ThreadId],
    ) -> anyhow::Result<u64> {
        self.delete_threads_with_boundary(thread_ids, Some(root), ArchiveRequirement::ArchivedOnly).await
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
        self.delete_threads_with_boundary(&[id], Some(id), ArchiveRequirement::Expired { cutoff, indexed_path }).await
    }

    async fn delete_threads_with_boundary(
        &self,
        thread_ids: &[ThreadId],
        root: Option<ThreadId>,
        archive_requirement: ArchiveRequirement<'_>,
    ) -> anyhow::Result<u64> {
        if thread_ids.is_empty() {
            return Ok(0);
        }

        let thread_id_strings = thread_ids
            .iter()
            .map(ThreadId::to_string)
            .collect::<Vec<_>>();
        let thread_ids_json = serde_json::to_string(&thread_id_strings)?;
        let mut durable = self.acquire_extra_durability_connection().await?;
        let mut tx = durable.connection.begin_with("BEGIN IMMEDIATE").await?;
        // Only the index recovery owner can settle a pending move. Deleting
        // its last endpoint would leave coverage blocked with no way to recover.
        let moving: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pending_indexed_rollout_moves
             WHERE thread_id IN (SELECT value FROM json_each(?)))",
        )
        .bind(&thread_ids_json)
        .fetch_one(&mut *tx)
        .await?;
        anyhow::ensure!(!moving, "rollout move pending; retry deletion after recovery");
        match archive_requirement {
            ArchiveRequirement::Any => {}
            ArchiveRequirement::ArchivedOnly => {
                let changed: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM json_each(?) selected
                     LEFT JOIN threads ON threads.id = selected.value
                     WHERE threads.archived IS NOT 1)",
                )
                .bind(&thread_ids_json)
                .fetch_one(&mut *tx)
                .await?;
                anyhow::ensure!(!changed, "thread subtree is no longer fully archived");
            }
            ArchiveRequirement::Expired { cutoff, indexed_path } => {
                let eligible: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM threads WHERE id=? AND archived=1 AND archive_observed_at<=? AND archived_at<=? AND rollout_path=?)")
                    .bind(thread_ids[0].to_string()).bind(cutoff).bind(cutoff).bind(indexed_path.to_string_lossy().as_ref()).fetch_one(&mut *tx).await?;
                anyhow::ensure!(eligible, "archive retention eligibility changed");
            }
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

        // The legacy archive was created with CREATE TABLE AS and so
        // does not inherit the original thread_goals cascade.
        if sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='thread_goals_legacy_archive')",
        ).fetch_one(&mut *tx).await? {
            sqlx::query(
                "DELETE FROM thread_goals_legacy_archive WHERE thread_id IN (SELECT value FROM json_each(?))",
            ).bind(&thread_ids_json).execute(&mut *tx).await?;
        }
        // A deleted thread has no rollout left to reconcile.
        sqlx::query(
            "DELETE FROM pending_rollout_publications WHERE thread_id IN (SELECT value FROM json_each(?))",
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
        self.schedule_deleted_thread_log_cleanup();
        durable.restore().await;

        Ok(rows_affected)
    }
}

pub(super) async fn file_modified_time_utc(path: &Path) -> Option<DateTime<Utc>> {
    let modified = tokio::fs::metadata(path).await.ok()?.modified().ok()?;
    let updated_at: DateTime<Utc> = modified.into();
    Some(updated_at)
}
