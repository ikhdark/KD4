//! Replay the durable thread-deletion queue independently of log retention.

use super::StateRuntime;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

const DELETED_LOG_CLEANUP_THREAD_BATCH: i64 = 32;
const DELETED_LOG_CLEANUP_ROW_BATCH: i64 = 1000;
const DELETED_LOG_CLEANUP_RETRY: Duration = Duration::from_secs(2);
const DELETED_LOG_CLEANUP_RETRIES: usize = 3;

#[derive(Default)]
pub(super) struct DeletedThreadLogCleanup {
    requested: std::sync::atomic::AtomicBool,
    owner: Arc<tokio::sync::Mutex<()>>,
}

impl StateRuntime {
    /// Coalesce deletion and startup wakes into one bounded-batch owner. The
    /// durable queue remains after cancellation, shutdown or repeated failure.
    pub(super) fn schedule_deleted_thread_log_cleanup(&self) {
        use std::sync::atomic::Ordering;

        let cleanup = &self.deleted_thread_log_cleanup;
        cleanup.requested.store(true, Ordering::SeqCst);
        let Ok(owner) = Arc::clone(&cleanup.owner).try_lock_owned() else {
            return;
        };
        let runtime = self.clone();
        tokio::spawn(async move {
            let cleanup = &runtime.deleted_thread_log_cleanup;
            let mut failures = 0;
            while !runtime.is_closed() {
                cleanup.requested.store(false, Ordering::SeqCst);
                match runtime.drain_deleted_thread_logs(None).await {
                    Ok(false) => break,
                    Ok(true) => {
                        failures = 0;
                        tokio::task::yield_now().await;
                    }
                    Err(error) => {
                        failures += 1;
                        if failures >= DELETED_LOG_CLEANUP_RETRIES {
                            warn!(target: "codex_state::runtime::logs", %error, "deleted thread log cleanup deferred until the next runtime wake");
                            break;
                        }
                        tokio::time::sleep(DELETED_LOG_CLEANUP_RETRY).await;
                    }
                }
            }
            drop(owner);
            // A commit could arrive after the last empty read while this owner
            // was still held. Re-admit that wake after releasing custody.
            if !runtime.is_closed() && cleanup.requested.load(Ordering::SeqCst) {
                runtime.schedule_deleted_thread_log_cleanup();
            }
        });
    }

    /// Drain one bounded quantum. Select and verify the state fence only after
    /// reserving the log writer, matching insertion's lock order.
    pub(super) async fn drain_deleted_thread_logs(
        &self,
        only_thread_ids_json: Option<&str>,
    ) -> anyhow::Result<bool> {
        let pending: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pending_deleted_thread_log_cleanup
              WHERE ?1 IS NULL OR thread_id IN (SELECT value FROM json_each(?1)))",
        )
        .bind(only_thread_ids_json)
        .fetch_one(self.pool.as_ref())
        .await?;
        if !pending {
            return Ok(false);
        }

        let mut logs = self.logs_pool().await?.acquire().await?;
        let mut state = self.pool.acquire().await?;
        let mut tx = sqlx::Connection::begin_with(&mut *logs, "BEGIN IMMEDIATE").await?;
        let candidates: Vec<(String, String, bool)> = sqlx::query_as(
            "SELECT pending.thread_id, pending.deletion_token, deleted.thread_id IS NOT NULL
             FROM pending_deleted_thread_log_cleanup AS pending
             LEFT JOIN deleted_thread_owners AS deleted USING (thread_id)
             WHERE ?1 IS NULL OR pending.thread_id IN (SELECT value FROM json_each(?1))
             ORDER BY pending.thread_id LIMIT ?2",
        )
        .bind(only_thread_ids_json)
        .bind(DELETED_LOG_CLEANUP_THREAD_BATCH)
        .fetch_all(&mut *state)
        .await?;
        drop(state);
        if candidates.is_empty() {
            tx.rollback().await?;
            return Ok(false);
        }
        let fenced: Vec<_> = candidates.iter().filter_map(|(id, _, fenced)| fenced.then_some(id)).collect();
        let fenced = serde_json::to_string(&fenced)?;
        sqlx::query(
            "DELETE FROM logs WHERE id IN (
                 SELECT id FROM logs WHERE thread_id IN (SELECT value FROM json_each(?)) LIMIT ?
             )",
        )
        .bind(&fenced)
        .bind(DELETED_LOG_CLEANUP_ROW_BATCH)
        .execute(&mut *tx)
        .await?;
        let remaining: BTreeSet<String> = sqlx::query_scalar::<_, String>(
            "SELECT value FROM json_each(?) AS selected
             WHERE EXISTS (SELECT 1 FROM logs WHERE thread_id = selected.value)",
        )
        .bind(&fenced)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
        tx.commit().await?;
        drop(logs);

        let acknowledged: Vec<_> = candidates
            .into_iter()
            .filter_map(|(id, token, _)| (!remaining.contains(&id)).then_some((id, token)))
            .collect();
        if !acknowledged.is_empty() {
            // A crash before this ACK just replays an idempotent purge. Never
            // consume another deletion's token after a restore and re-delete.
            sqlx::query(
                "DELETE FROM pending_deleted_thread_log_cleanup
                 WHERE (thread_id, deletion_token) IN (
                     SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]')
                     FROM json_each(?)
                 )",
            )
            .bind(serde_json::to_string(&acknowledged)?)
            .execute(self.pool.as_ref())
            .await?;
        }
        Ok(true)
    }
}
