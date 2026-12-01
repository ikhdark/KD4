use super::*;

const COVERAGE_POLL_INTERVAL: Duration = Duration::from_millis(250);
const BACKFILL_SHUTDOWN_GRACE: Duration = Duration::from_millis(75);
const BACKFILL_SHUTDOWN_BUDGET: Duration = Duration::from_millis(100);

/// This runtime's side of the backfill lease.
pub(super) struct BackfillWorker {
    stop: std::sync::atomic::AtomicBool,
    claim: std::sync::Mutex<Option<crate::BackfillClaim>>,
    coverage_changed: tokio::sync::watch::Sender<u64>,
    unchecked_until: tokio::sync::Mutex<Option<(u64, tokio::time::Instant)>>,
}

impl Default for BackfillWorker {
    fn default() -> Self {
        Self {
            stop: Default::default(),
            claim: Default::default(),
            coverage_changed: tokio::sync::watch::channel(0).0,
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
        sqlx::query("UPDATE backfill_state SET status = 'pending', last_watermark = NULL, updated_at = ? WHERE id = 1 AND status = 'complete' AND updated_at <= ?")
            .bind(Utc::now().timestamp())
            .bind(Utc::now().timestamp().saturating_sub(minimum_age_seconds))
            .execute(self.pool.as_ref()).await?;
        Ok(())
    }

    pub async fn get_backfill_state(&self) -> anyhow::Result<crate::BackfillState> {
        let query =
            "SELECT status, last_watermark, last_success_at FROM backfill_state WHERE id = 1";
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

    /// Waits, within a bound, for the background owner to certify rollout coverage. Startup
    /// serves the rows indexed so far; readers for which a missing row or edge means absence
    /// call this first. Returns false when coverage is still uncertified at the bound.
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
                    tracing::warn!(%error, "failed to read thread index coverage");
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
        let mut retry = self.backfill_worker.unchecked_until.lock().await;
        if let Some((noted_generation, poll_at)) = *retry
            && noted_generation == generation
            && poll_at > tokio::time::Instant::now()
        {
            return Ok(Some(poll_at));
        }
        if self.get_backfill_state().await?.coverage_certified() {
            *retry = None;
            return Ok(None);
        }
        let poll_at = tokio::time::Instant::now() + COVERAGE_POLL_INTERVAL;
        *retry = Some((generation, poll_at));
        Ok(Some(poll_at))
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
        let result = sqlx::query("UPDATE backfill_state SET last_success_at = NULL WHERE id = 1 AND status = 'running' AND claim_token = ?")
            .bind(&claim.token).execute(self.pool.as_ref()).await?;
        anyhow::ensure!(result.rows_affected() == 1, "backfill claim ownership was lost");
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

