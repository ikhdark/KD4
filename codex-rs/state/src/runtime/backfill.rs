//! The backfill lease: claim, renewal, checkpoint, release, completion, shutdown.

mod coverage;
mod home_binding;
mod move_witnesses;
mod publication_witnesses;

use super::*;
use chrono::Utc;
use sqlx::Sqlite;
use std::time::Duration;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const BACKFILL_SHUTDOWN_GRACE: Duration = Duration::from_millis(75);
const BACKFILL_SHUTDOWN_BUDGET: Duration = Duration::from_millis(100);

/// This runtime's side of the backfill lease.
pub(super) struct BackfillWorker {
    stop: std::sync::atomic::AtomicBool,
    claim: std::sync::Mutex<Option<crate::BackfillClaim>>,
    coverage_changed: tokio::sync::watch::Sender<u64>,
    coverage_poll: tokio::sync::Semaphore,
    unchecked_until: std::sync::Mutex<Option<(u64, tokio::time::Instant)>>,
}

impl Default for BackfillWorker {
    fn default() -> Self {
        Self {
            stop: Default::default(),
            claim: Default::default(),
            coverage_changed: tokio::sync::watch::channel(0).0,
            coverage_poll: tokio::sync::Semaphore::new(1),
            unchecked_until: Default::default(),
        }
    }
}

impl BackfillWorker {
    fn held_claim(&self) -> std::sync::MutexGuard<'_, Option<crate::BackfillClaim>> {
        self.claim
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn forget_claim(&self, claim: &crate::BackfillClaim) {
        let mut held = self.held_claim();
        if held.as_ref().is_some_and(|held| held.token == claim.token) {
            *held = None;
        }
    }

    fn notify_coverage_changed(&self) {
        self.coverage_changed.send_modify(|generation| {
            *generation = generation.wrapping_add(1);
        });
    }
}

impl StateRuntime {
    /// Reuse the leased backfill owner for continuing reconciliation, including
    /// files written by supported older writers and repaired damaged rollouts.
    pub async fn request_backfill_refresh(&self, minimum_age_seconds: i64) -> anyhow::Result<()> {
        sqlx::query("UPDATE backfill_state SET status = 'pending', last_watermark = NULL, updated_at = ? WHERE id = 1 AND status = 'complete' AND (last_success_at IS NULL OR updated_at <= ?)")
            .bind(Utc::now().timestamp())
            .bind(Utc::now().timestamp().saturating_sub(minimum_age_seconds))
            .execute(self.pool.as_ref()).await?;
        Ok(())
    }


    /// Whether exit asked this runtime's worker to stop, including in-flight scans.
    pub fn backfill_stop_requested(&self) -> bool {
        self.backfill_worker
            .stop
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Gives the worker a short grace period to save contiguous progress, then attempts
    /// to hand the claim back. If SQLite is still busy at the deadline, lease expiry
    /// lets the next owner resume from the last durable checkpoint.
    pub async fn stop_backfill_worker(&self) {
        self.backfill_worker
            .stop
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let started = tokio::time::Instant::now();
        let grace = started + BACKFILL_SHUTDOWN_GRACE;
        while self.backfill_worker.held_claim().is_some() {
            let now = tokio::time::Instant::now();
            if now >= grace {
                break;
            }
            let next_poll = grace.min(now + Duration::from_millis(5));
            tokio::time::sleep_until(next_poll).await;
        }
        let held = self.backfill_worker.held_claim().clone();
        if let Some(claim) = held {
            match tokio::time::timeout_at(
                started + BACKFILL_SHUTDOWN_BUDGET,
                self.release_backfill_claim(&claim),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "failed to hand back the rollout index claim at exit");
                }
                Err(_) => tracing::warn!("timed out handing back the rollout index claim at exit"),
            }
        }
    }

    pub async fn claim_backfill(&self, lease_seconds: i64) -> anyhow::Result<Option<crate::BackfillClaim>> {
        if self.backfill_stop_requested() {
            return Ok(None);
        }
        self.ensure_backfill_state_row().await?;
        let now = Utc::now().timestamp();
        let lease_cutoff = now.saturating_sub(lease_seconds.max(0));
        let token = uuid::Uuid::new_v4().to_string();
        let row = sqlx::query(
            r#"
UPDATE backfill_state
SET status = ?, updated_at = ?, claim_token = ?
WHERE id = 1
  AND status != ?
  AND (status != ? OR updated_at <= ?)
RETURNING last_watermark
            "#,
        )
        .bind(crate::BackfillStatus::Running.as_str())
        .bind(now)
        .bind(&token)
        .bind(crate::BackfillStatus::Complete.as_str())
        .bind(crate::BackfillStatus::Running.as_str())
        .bind(lease_cutoff)
        .fetch_optional(self.pool.as_ref())
        .await?;
        let claim = row
            .map(|row| {
                anyhow::Ok(crate::BackfillClaim {
                    token,
                    last_watermark: sqlx::Row::try_get(&row, "last_watermark")?,
                })
            })
            .transpose()?;
        if let Some(claim) = claim.as_ref() {
            *self.backfill_worker.held_claim() = Some(claim.clone());
            // Shutdown may have checked for a claim while the SQL acquisition
            // was still pending. Do not leave that late claim behind until expiry.
            if self.backfill_stop_requested() {
                self.release_backfill_claim(claim).await?;
                return Ok(None);
            }
        }
        Ok(claim)
    }

    /// Check authority after BEGIN IMMEDIATE has reserved the SQLite writer.
    /// Claim release and takeover cannot interleave between this check and commit.
    pub(super) async fn ensure_backfill_claim_on_writer(
        tx: &mut sqlx::Transaction<'_, Sqlite>,
        claim: &crate::BackfillClaim,
    ) -> anyhow::Result<()> {
        let owns_claim = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM backfill_state WHERE id = 1 AND status = 'running' AND claim_token = ?)",
        )
        .bind(&claim.token)
        .fetch_one(&mut **tx)
        .await?;
        anyhow::ensure!(owns_claim, "backfill claim ownership was lost");
        Ok(())
    }

    /// Renew the current claim without asserting any new coverage. The token
    /// fence prevents a delayed heartbeat from reviving a released claim.
    pub async fn renew_backfill_claim(&self, claim: &crate::BackfillClaim) -> anyhow::Result<()> {
        let result = sqlx::query(
            "UPDATE backfill_state SET updated_at = MAX(updated_at, ?) WHERE id = 1 AND status = 'running' AND claim_token = ?",
        )
        .bind(Utc::now().timestamp())
        .bind(&claim.token)
        .execute(self.pool.as_ref())
        .await?;
        anyhow::ensure!(result.rows_affected() == 1, "backfill claim ownership was lost");
        Ok(())
    }

    pub async fn checkpoint_backfill_claim(&self, claim: &crate::BackfillClaim, watermark: &str) -> anyhow::Result<()> {
        let result = sqlx::query("UPDATE backfill_state SET last_watermark = ?, updated_at = ? WHERE id = 1 AND status = 'running' AND claim_token = ?")
            .bind(watermark).bind(Utc::now().timestamp()).bind(&claim.token).execute(self.pool.as_ref()).await?;
        anyhow::ensure!(result.rows_affected() == 1, "backfill claim ownership was lost");
        Ok(())
    }

    /// A metadata gap can hide lineage even after an earlier complete pass.
    /// Only the current lease owner may withdraw that coverage certificate.
    pub async fn invalidate_backfill_coverage(&self, claim: &crate::BackfillClaim) -> anyhow::Result<()> {
        self.withdraw_backfill_coverage(claim, /*reset_watermark*/ false).await
    }

    /// Failed discovery leaves the previously ordered prefix unproven.
    pub async fn invalidate_backfill_discovery(&self, claim: &crate::BackfillClaim) -> anyhow::Result<()> {
        self.withdraw_backfill_coverage(claim, /*reset_watermark*/ true).await
    }

    async fn withdraw_backfill_coverage(
        &self,
        claim: &crate::BackfillClaim,
        reset_watermark: bool,
    ) -> anyhow::Result<()> {
        let result = sqlx::query(
            "UPDATE backfill_state SET last_success_at = NULL,
                last_watermark = CASE WHEN ? THEN NULL ELSE last_watermark END
             WHERE id = 1 AND status = 'running' AND claim_token = ?",
        )
        .bind(reset_watermark)
        .bind(&claim.token)
        .execute(self.pool.as_ref()).await?;
        anyhow::ensure!(result.rows_affected() == 1, "backfill claim ownership was lost");
        self.backfill_worker.notify_coverage_changed();
        Ok(())
    }

    pub async fn release_backfill_claim(&self, claim: &crate::BackfillClaim) -> anyhow::Result<()> {
        let result = sqlx::query("UPDATE backfill_state SET status = 'pending', updated_at = ?, claim_token = NULL WHERE id = 1 AND status = 'running' AND claim_token = ?")
            .bind(Utc::now().timestamp()).bind(&claim.token).execute(self.pool.as_ref()).await?;
        self.backfill_worker.forget_claim(claim);
        anyhow::ensure!(result.rows_affected() == 1, "backfill claim ownership was lost");
        Ok(())
    }

    pub async fn complete_backfill_claim(&self, claim: &crate::BackfillClaim, watermark: Option<&str>) -> anyhow::Result<()> {
        let now = Utc::now().timestamp();
        let result = sqlx::query("UPDATE backfill_state SET status = 'complete', last_watermark = COALESCE(?, last_watermark), last_success_at = ?, updated_at = ?, claim_token = NULL WHERE id = 1 AND status = 'running' AND claim_token = ?")
            .bind(watermark).bind(now).bind(now).bind(&claim.token).execute(self.pool.as_ref()).await?;
        self.backfill_worker.forget_claim(claim);
        anyhow::ensure!(result.rows_affected() == 1, "backfill claim ownership was lost");
        self.backfill_worker.notify_coverage_changed();
        Ok(())
    }





    async fn ensure_backfill_state_row(&self) -> anyhow::Result<()> {
        ensure_backfill_state_row_in_pool(self.pool.as_ref()).await
    }
}

pub(crate) async fn ensure_backfill_state_row_in_pool(
    pool: &sqlx::SqlitePool,
) -> anyhow::Result<()> {
    // Eagerly check if the operation would have no effect to avoid blocking waiting for a SQLite
    // writer for no reason in the hot startup path.
    if sqlx::query_scalar::<_, i64>("SELECT 1 FROM backfill_state WHERE id = 1")
        .fetch_optional(pool)
        .await?
        .is_some()
    {
        return Ok(());
    }

    sqlx::query(
        r#"
INSERT INTO backfill_state (id, status, last_watermark, last_success_at, updated_at)
VALUES (?, ?, NULL, NULL, ?)
ON CONFLICT(id) DO NOTHING
            "#,
    )
    .bind(1_i64)
    .bind(crate::BackfillStatus::Pending.as_str())
    .bind(Utc::now().timestamp())
    .execute(pool)
    .await?;
    Ok(())
}
