//! Owns whether the thread index is certified to cover the rollouts on disk.

use std::time::Duration;

use chrono::Utc;
use sqlx::Sqlite;

use super::super::*;

const COVERAGE_POLL_INTERVAL: Duration = Duration::from_millis(250);

impl StateRuntime {
    /// Observe local certification changes without polling SQLite.
    pub fn thread_index_coverage_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.backfill_worker.coverage_changed.subscribe()
    }

    /// The rollouts that this runtime's worker settled as unreadable. Coverage is
    /// certified without them, so whoever answers for the index must name them.
    pub fn unreadable_rollouts(&self) -> tokio::sync::watch::Receiver<Vec<crate::UnreadableRollout>> {
        self.backfill_worker.unreadable_rollouts.subscribe()
    }

    /// Replace what [`Self::unreadable_rollouts`] reports, and return the new entries.
    pub fn publish_unreadable_rollouts(
        &self,
        rollouts: Vec<crate::UnreadableRollout>,
    ) -> Vec<crate::UnreadableRollout> {
        let mut added = Vec::new();
        self.backfill_worker.unreadable_rollouts.send_if_modified(|known| {
            if *known == rollouts {
                return false;
            }
            added = rollouts.iter().filter(|rollout| !known.contains(rollout)).cloned().collect();
            *known = rollouts;
            true
        });
        added
    }

    /// A committed rollout mutation could not be projected. Reopen from the
    /// beginning and fence any in-flight owner that may have passed that path.
    pub async fn invalidate_thread_index(&self) -> anyhow::Result<()> {
        let result = sqlx::query(
            "UPDATE backfill_state
             SET status = 'pending', last_watermark = NULL, last_success_at = NULL,
                 claim_token = NULL, updated_at = ?
             WHERE id = 1 AND (status != 'pending' OR last_success_at IS NOT NULL OR last_watermark IS NOT NULL)",
        )
        .bind(Utc::now().timestamp())
        .execute(self.pool.as_ref())
        .await?;
        if result.rows_affected() != 0 {
            self.backfill_worker.notify_coverage_changed();
        }
        Ok(())
    }

    /// Check the certificate in the same snapshot as an authoritative lookup.
    pub(in crate::runtime) async fn ensure_thread_index_coverage_on_reader(
        tx: &mut sqlx::Transaction<'_, Sqlite>,
    ) -> anyhow::Result<()> {
        let certified = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM backfill_state WHERE id = 1 AND last_success_at IS NOT NULL)
             AND NOT EXISTS(SELECT 1 FROM pending_indexed_rollout_moves)
             AND NOT EXISTS(SELECT 1 FROM pending_rollout_publications WHERE abandoned = 1)",
        )
        .fetch_one(&mut **tx)
        .await?;
        anyhow::ensure!(certified, "thread index coverage is not certified");
        Ok(())
    }

    /// The same certificate, scoped to one thread's row and read in the same
    /// snapshot as that row. A move or publication witness names the only thread
    /// whose rollout it lets run ahead of the index, so another thread's witness
    /// does not bear on this row. Invalidation names no thread and withholds
    /// every row. This covers a row that exists; an absence needs full coverage.
    pub(in crate::runtime) async fn thread_index_covers_thread_on_reader(
        tx: &mut sqlx::Transaction<'_, Sqlite>,
        id: ThreadId,
    ) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM backfill_state WHERE id = 1 AND last_success_at IS NOT NULL)
             AND NOT EXISTS(SELECT 1 FROM pending_indexed_rollout_moves WHERE thread_id = ?1)
             AND NOT EXISTS(SELECT 1 FROM pending_rollout_publications WHERE thread_id = ?1 AND abandoned = 1)",
        )
        .bind(id.to_string())
        .fetch_one(&mut **tx)
        .await?)
    }

    pub async fn get_backfill_state(&self) -> anyhow::Result<crate::BackfillState> {
        let query =
            "SELECT status, last_watermark,
                CASE WHEN NOT EXISTS (SELECT 1 FROM pending_indexed_rollout_moves)
                          AND NOT EXISTS (SELECT 1 FROM pending_rollout_publications WHERE abandoned = 1)
                     THEN last_success_at END AS last_success_at
             FROM backfill_state WHERE id = 1";
        let row = match sqlx::query(query)
            .fetch_optional(self.pool.as_ref())
            .await?
        {
            Some(row) => row,
            None => {
                self.ensure_backfill_state_row().await?;
                sqlx::query(query).fetch_one(self.pool.as_ref()).await?
            }
        };
        crate::BackfillState::try_from_row(&row)
    }

    /// Whether rollout coverage is certified right now. See [`Self::await_thread_index`].
    pub async fn thread_index_certified(&self) -> bool {
        matches!(self.get_backfill_state().await, Ok(state) if state.coverage_certified())
    }

    /// Waits, within a bound, for the background owner to certify rollout coverage.
    /// Authoritative callers then check coverage within their own read snapshot.
    /// Returns false when coverage is still uncertified at the bound.
    pub async fn await_thread_index(&self) -> bool {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut changes = self.backfill_worker.coverage_changed.subscribe();
        while tokio::time::Instant::now() < deadline {
            let generation = *changes.borrow_and_update();
            let poll_at = match tokio::time::timeout_at(
                deadline,
                self.poll_thread_index_coverage(generation),
            )
            .await
            {
                Ok(Ok(None)) => return tokio::time::Instant::now() < deadline,
                Ok(Ok(Some(poll_at))) => poll_at,
                Ok(Err(error)) => {
                    tracing::warn!(target: super::LOG_TARGET, %error, "failed to read thread index coverage");
                    return false;
                }
                Err(_) => return false,
            };
            // Local completion wakes every waiter; the shared poll detects a
            // commit by a different runtime or process.
            tokio::select! {
                _ = changes.changed() => {}
                _ = tokio::time::sleep_until(deadline.min(poll_at)) => {}
            }
        }
        false
    }

    /// `None` means certified by a fresh read, not by a potentially stale cache.
    /// Share only the next retry time after a negative observation.
    async fn poll_thread_index_coverage(
        &self,
        generation: u64,
    ) -> anyhow::Result<Option<tokio::time::Instant>> {
        // Serialize database polls without holding the retry state across I/O.
        let _poll = self.backfill_worker.coverage_poll.acquire().await?;
        let retry = || {
            self.backfill_worker
                .unchecked_until
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if let Some((noted_generation, poll_at)) = *retry()
            && noted_generation == generation
            && poll_at > tokio::time::Instant::now()
        {
            return Ok(Some(poll_at));
        }
        if self.get_backfill_state().await?.coverage_certified() {
            *retry() = None;
            return Ok(None);
        }
        let poll_at = tokio::time::Instant::now() + COVERAGE_POLL_INTERVAL;
        *retry() = Some((generation, poll_at));
        Ok(Some(poll_at))
    }
}
