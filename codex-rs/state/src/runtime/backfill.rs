use super::*;
use anyhow::Context;
use sqlx::Connection as _;

const COVERAGE_POLL_INTERVAL: Duration = Duration::from_millis(250);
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
    /// Bind this database to one canonical rollout home. A separate SQLite
    /// directory is supported; using one DB as the catalog for two homes is not.
    /// Legacy rows are inspected once, at first adoption. A row written earlier
    /// by a process with another home stays exactly as recorded and is reported;
    /// refusing to bind would strand this home's own catalog. After binding,
    /// another home cannot adopt this database.
    pub async fn bind_thread_index_rollout_root(
        &self,
        canonical_root: &Path,
        supported_roots: &[PathBuf],
    ) -> anyhow::Result<()> {
        let root = canonical_root.to_str().ok_or_else(|| {
            anyhow::anyhow!("thread index rollout home is not a UTF-8 path")
        })?;
        const ROOT_QUERY: &str = "SELECT rollout_root FROM backfill_state WHERE id = 1";
        if let Some(bound) = sqlx::query_scalar::<_, Option<String>>(ROOT_QUERY)
            .fetch_one(self.pool.as_ref())
            .await?
        {
            anyhow::ensure!(bound == root, "state database is already bound to rollout home {bound}");
            return Ok(());
        }

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(bound) = sqlx::query_scalar::<_, Option<String>>(ROOT_QUERY)
            .fetch_one(&mut *tx)
            .await?
        {
            anyhow::ensure!(bound == root, "state database is already bound to rollout home {bound}");
            tx.commit().await?;
            return Ok(());
        }

        let mut foreign_rows = 0usize;
        let mut cursor = String::new();
        loop {
            let rows: Vec<(String, String)> = sqlx::query_as(
                "SELECT id, rollout_path FROM threads WHERE id > ? ORDER BY id LIMIT 256",
            )
            .bind(&cursor)
            .fetch_all(&mut *tx)
            .await?;
            if rows.is_empty() {
                break;
            }
            for (id, path) in rows {
                let inside_home = supported_roots.iter().any(|root| {
                    Path::new(&path).strip_prefix(root).is_ok_and(|relative| {
                        let mut components = relative.components().peekable();
                        components.peek().is_some()
                            && components.all(|component| matches!(component, std::path::Component::Normal(_)))
                    })
                });
                if !inside_home {
                    if foreign_rows == 0 {
                        tracing::warn!(
                            thread_id = %id,
                            rollout_path = %path,
                            "thread index predates its rollout home binding and lists a rollout outside that home"
                        );
                    }
                    foreign_rows += 1;
                }
                cursor = id;
            }
        }
        if foreign_rows > 0 {
            tracing::warn!(
                foreign_rows,
                rollout_home = root,
                "bound thread index with legacy rows outside its rollout home; they stay as recorded and this home's backfill does not cover them"
            );
        }

        sqlx::query("UPDATE backfill_state SET rollout_root = ? WHERE id = 1")
            .bind(root)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// A non-owning reader may verify the binding but never establish one.
    pub async fn verify_thread_index_rollout_root(&self, canonical_root: &Path) -> anyhow::Result<()> {
        let bound = sqlx::query_scalar::<_, Option<String>>(
            "SELECT rollout_root FROM backfill_state WHERE id = 1",
        )
        .fetch_one(self.pool.as_ref())
        .await?;
        anyhow::ensure!(
            bound.as_deref().is_some_and(|root| Some(root) == canonical_root.to_str()),
            "state database is not bound to rollout home {}",
            canonical_root.display(),
        );
        Ok(())
    }

    /// Observe local certification changes without polling SQLite.
    pub fn thread_index_coverage_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.backfill_worker.coverage_changed.subscribe()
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

    /// Record the two logical endpoints before the filesystem rename. Callers
    /// must own the stable thread writer lease until SQLite settles the move.
    pub async fn begin_indexed_rollout_move(
        &self,
        id: ThreadId,
        source: &Path,
        destination: &Path,
        archive: bool,
    ) -> anyhow::Result<()> {
        sqlx::query("INSERT INTO pending_indexed_rollout_moves
                     (thread_id, source_path, destination_path, archive) VALUES (?, ?, ?, ?)")
            .bind(id.to_string())
            .bind(source.to_str().context("rollout move source is not UTF-8")?)
            .bind(destination.to_str().context("rollout move destination is not UTF-8")?)
            .bind(archive)
            .execute(self.pool.as_ref())
            .await?;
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

    pub async fn pending_indexed_rollout_move_ids(&self) -> anyhow::Result<Vec<ThreadId>> {
        let rows = sqlx::query_scalar::<_, String>(
            "SELECT thread_id FROM pending_indexed_rollout_moves ORDER BY thread_id LIMIT 64",
        )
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

    /// Check the certificate in the same snapshot as an authoritative lookup.
    pub(super) async fn ensure_thread_index_coverage_on_reader(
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
    pub(super) async fn thread_index_covers_thread_on_reader(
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

    /// Reuse the leased backfill owner for continuing reconciliation, including
    /// files written by supported older writers and repaired damaged rollouts.
    pub async fn request_backfill_refresh(&self, minimum_age_seconds: i64) -> anyhow::Result<()> {
        sqlx::query("UPDATE backfill_state SET status = 'pending', last_watermark = NULL, updated_at = ? WHERE id = 1 AND status = 'complete' AND (last_success_at IS NULL OR updated_at <= ?)")
            .bind(Utc::now().timestamp())
            .bind(Utc::now().timestamp().saturating_sub(minimum_age_seconds))
            .execute(self.pool.as_ref()).await?;
        Ok(())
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

