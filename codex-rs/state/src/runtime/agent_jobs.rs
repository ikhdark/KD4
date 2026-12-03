use super::*;
use crate::model::AgentJobItemRow;
use std::collections::HashMap;
use std::fs::File;
use std::fs::OpenOptions;
use std::fs::TryLockError;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

const AGENT_JOB_RUNNER_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const AGENT_JOB_RUNNER_LEASE_TIMEOUT_SECONDS: i64 = 30;
const AGENT_JOB_RECOVERY_BATCH_SIZE: i64 = 32;
const AGENT_JOB_RUNNER_LEASE_DIR: &str = "agent-job-runner-leases";

/// A live runtime retains independent custody even if it cannot get the state
/// database writer for longer than its heartbeat interval or expiry time.
/// A process exit releases the lock; old runtimes still use the DB timeout.
struct AgentJobRunnerLease {
    file: Option<File>,
    path: PathBuf,
}

impl AgentJobRunnerLease {
    async fn acquire(home: &Path, runner_id: &str) -> anyhow::Result<Self> {
        let directory = home.join(AGENT_JOB_RUNNER_LEASE_DIR);
        let path = directory.join(runner_id);
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(directory)?;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)?;
            let lease = Self { file: Some(file), path };
            if let Some(file) = &lease.file {
                file.try_lock()?;
            }
            Ok::<_, anyhow::Error>(lease)
        })
        .await?
    }
}

impl Drop for AgentJobRunnerLease {
    fn drop(&mut self) {
        // Close first so this also works on Windows. Runner IDs are unique and
        // never reused by another runtime.
        drop(self.file.take());
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn agent_job_runner_holds_lease(home: &Path, runner_id: &str) -> anyhow::Result<bool> {
    // Runner IDs originate as UUIDs. A legacy/noncanonical row is not a path.
    let Ok(uuid) = uuid::Uuid::parse_str(runner_id) else {
        return Ok(false);
    };
    if uuid.to_string() != runner_id {
        return Ok(false);
    }
    let path = home.join(AGENT_JOB_RUNNER_LEASE_DIR).join(runner_id);
    tokio::task::spawn_blocking(move || {
        let file = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        match file.try_lock() {
            Ok(()) => {
                // A stale lease from a crashed runtime is no longer needed.
                drop(AgentJobRunnerLease { file: Some(file), path });
                Ok(false)
            }
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(error)) => Err(error),
        }
    })
    .await?
    .map_err(Into::into)
}

// Shared by ordinary settlement and restart recovery. Non-null bytes alone are
// not a report. A retained current-attempt binding may not name another worker.
macro_rules! valid_retained_report {
    () => {
        "status = 'running' AND attempt_count > 0 AND reported_at IS NOT NULL AND CASE WHEN json_valid(result_json) THEN json_type(result_json) = 'object' ELSE 0 END AND NOT EXISTS (SELECT 1 FROM agent_jobs WHERE id = agent_job_items.job_id AND status = 'cancelled') AND NOT EXISTS (SELECT 1 FROM agent_job_attempts a WHERE a.job_id = agent_job_items.job_id AND a.item_id = agent_job_items.item_id AND a.attempt_count = agent_job_items.attempt_count AND agent_job_items.assigned_thread_id IS NOT NULL AND a.thread_id <> agent_job_items.assigned_thread_id)"
    };
}

const VALID_RETAINED_REPORT: &str = valid_retained_report!();

/// Repair assignments before deleting the selected worker threads. SQLite
/// evaluates each CASE against the old running row and its report authority.
pub(super) async fn repair_agent_job_assignments_for_deleted_threads(
    conn: &mut SqliteConnection,
    thread_ids_json: &str,
    now: i64,
) -> anyhow::Result<bool> {
    let result = sqlx::query(concat!(
        r#"
WITH affected AS MATERIALIZED (
    SELECT job_id, item_id,
           ("#,
        valid_retained_report!(),
        r#") AS settle_report,
           EXISTS (SELECT 1 FROM agent_jobs
                   WHERE id = agent_job_items.job_id AND status IN ('pending', 'running')) AS can_retry
    FROM agent_job_items
    WHERE assigned_thread_id IN (SELECT value FROM json_each(?))
)
UPDATE agent_job_items
SET status = CASE WHEN affected.settle_report THEN 'completed'
                  WHEN status = 'running' THEN 'pending' ELSE status END,
    completed_at = CASE WHEN affected.settle_report THEN ?
                        WHEN status = 'running' AND affected.can_retry THEN NULL ELSE completed_at END,
    last_error = CASE WHEN affected.settle_report THEN NULL
                      WHEN status = 'running' THEN 'assigned thread was deleted' ELSE last_error END,
    result_json = CASE WHEN status = 'running' AND affected.can_retry AND NOT affected.settle_report
                       THEN NULL ELSE result_json END,
    reported_at = CASE WHEN status = 'running' AND affected.can_retry AND NOT affected.settle_report
                       THEN NULL ELSE reported_at END,
    assigned_thread_id = NULL,
    updated_at = ?
FROM affected
WHERE agent_job_items.job_id = affected.job_id AND agent_job_items.item_id = affected.item_id
        "#,
    ))
    .bind(thread_ids_json)
    .bind(now)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(result.rows_affected() != 0)
}

pub(super) async fn register_agent_job_runner_instance(
    pool: &SqlitePool,
    runner_instance_id: &str,
) -> anyhow::Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        r#"
INSERT INTO agent_job_runner_instances (runner_instance_id, heartbeat_at)
VALUES (?, unixepoch())
ON CONFLICT(runner_instance_id) DO UPDATE SET heartbeat_at = excluded.heartbeat_at
        "#,
    )
    .bind(runner_instance_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn renew_agent_job_runner_heartbeat(
    pool: &SqlitePool,
    runner_instance_id: &str,
) -> anyhow::Result<()> {
    // Take the writer before sampling the time; waits cannot age this stamp.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE agent_job_runner_instances SET heartbeat_at = unixepoch() WHERE runner_instance_id = ?")
        .bind(runner_instance_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

fn spawn_agent_job_runner_heartbeat(
    pool: Arc<SqlitePool>,
    runner_instance_id: String,
    mut shutdown_rx: watch::Receiver<bool>,
    lease: AgentJobRunnerLease,
) {
    tokio::spawn(async move {
        let _lease = lease;
        let mut interval = tokio::time::interval(AGENT_JOB_RUNNER_HEARTBEAT_INTERVAL);
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        interval.tick().await;
        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    if let Err(error) = renew_agent_job_runner_heartbeat(&pool, &runner_instance_id).await {
                        tracing::warn!(%error, %runner_instance_id, "failed to heartbeat agent job runner instance");
                    }
                }
            }
        }
    });
}

pub(super) async fn unregister_agent_job_runner_instance(
    pool: &SqlitePool,
    runner_instance_id: &str,
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM agent_job_runner_instances WHERE runner_instance_id = ?")
        .bind(runner_instance_id)
        .execute(pool)
        .await?;
    Ok(())
}

impl StateRuntime {
    pub const AGENT_JOB_RESTART_ERROR: &'static str =
        "agent job runner was interrupted by a process restart";

    pub fn agent_job_runner_instance_id(&self) -> &str {
        self.agent_job_runner_instance_id.as_str()
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "the spawned registration owns enrollment until the runner row and heartbeat are published"
    )]
    async fn ensure_agent_job_runner_registered(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.agent_job_runner_registered, "non-owning state runtime cannot own agent jobs");
        {
            let enrolled = self.agent_job_runner_enrollment.lock().await;
            anyhow::ensure!(!*self.agent_job_runner_heartbeat_shutdown.borrow(), "state runtime is closing");
            if *enrolled { return Ok(()); }
        }
        let runtime = self.clone();
        // Keep the registration mutation and heartbeat publication owned even
        // when the first job's caller stops waiting. Close waits on this guard.
        tokio::spawn(async move {
            let mut enrolled = runtime.agent_job_runner_enrollment.lock().await;
            anyhow::ensure!(!*runtime.agent_job_runner_heartbeat_shutdown.borrow(), "state runtime is closing");
            if !*enrolled {
                let lease = AgentJobRunnerLease::acquire(
                    runtime.codex_home(),
                    runtime.agent_job_runner_instance_id(),
                ).await?;
                register_agent_job_runner_instance(runtime.pool.as_ref(), runtime.agent_job_runner_instance_id()).await?;
                spawn_agent_job_runner_heartbeat(
                    Arc::clone(&runtime.pool),
                    runtime.agent_job_runner_instance_id.clone(),
                    runtime.agent_job_runner_heartbeat_shutdown.subscribe(),
                    lease,
                );
                *enrolled = true;
            }
            Ok::<(), anyhow::Error>(())
        }).await?
    }

    pub async fn agent_job_runner_instance_is_live(&self, owner: &str) -> anyhow::Result<bool> {
        let fresh = sqlx::query_scalar::<_, i64>("SELECT EXISTS(SELECT 1 FROM agent_job_runner_instances WHERE runner_instance_id = ? AND heartbeat_at >= unixepoch() - ?)")
            .bind(owner).bind(AGENT_JOB_RUNNER_LEASE_TIMEOUT_SECONDS)
            .fetch_one(self.pool.as_ref()).await? != 0;
        if fresh {
            return Ok(true);
        }
        agent_job_runner_holds_lease(self.codex_home(), owner).await
    }


    /// Import atomically, observing cancellation before admitting another batch.
    /// A cancellation racing commit may leave a complete Pending job, never a
    /// runnable partial import; the caller retains its existing cleanup owner.
    pub async fn create_agent_job_with_cancellation(
        &self,
        params: &AgentJobCreateParams,
        items: Vec<AgentJobItemCreateParams>,
        is_cancelled: impl Fn() -> bool + Send + Sync,
    ) -> anyhow::Result<AgentJob> {
        let observed = tracing::enabled!(target: "codex_csv_admission", tracing::Level::DEBUG)
            .then(std::time::Instant::now);
        tracing::debug!(target: "codex_csv_admission", phase = "import_begin",
            job_id = %params.id, rows = items.len());
        anyhow::ensure!(!is_cancelled(), "agent job cancelled during setup");
        anyhow::ensure!(self.agent_job_runner_registered, "non-owning state runtime cannot own agent jobs");
        let now = Utc::now().timestamp();
        let input_headers_json = serde_json::to_string(&params.input_headers)?;
        let output_schema_json = params
            .output_schema_json
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let max_runtime_seconds = params
            .max_runtime_seconds
            .map(i64::try_from)
            .transpose()
            .map_err(|_| anyhow::anyhow!("invalid max_runtime_seconds value"))?;
        // The CSV parser already bounds the whole admission. Consume each
        // materialized value as it is encoded, before taking the SQLite writer.
        let mut rows = Vec::with_capacity(items.len());
        for item in items {
            anyhow::ensure!(!is_cancelled(), "agent job cancelled during setup");
            let row_json = serde_json::to_string(&item.row_json)?;
            rows.push((item.item_id, item.row_index, item.source_id, row_json));
        }
        anyhow::ensure!(!is_cancelled(), "agent job cancelled during setup");
        self.ensure_agent_job_runner_registered().await?;
        anyhow::ensure!(!is_cancelled(), "agent job cancelled during setup");
        let mut tx = self.pool.begin().await?;
        if is_cancelled() {
            tx.rollback().await?;
            anyhow::bail!("agent job cancelled during setup");
        }
        sqlx::query(
            r#"
INSERT INTO agent_jobs (
    id,
    name,
    status,
    instruction,
    auto_export,
    max_runtime_seconds,
    output_schema_json,
    input_headers_json,
    input_csv_path,
    output_csv_path,
    runner_instance_id,
    created_at,
    updated_at,
    started_at,
    completed_at,
    last_error
) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL)
            "#,
        )
        .bind(params.id.as_str())
        .bind(params.name.as_str())
        .bind(AgentJobStatus::Pending.as_str())
        .bind(params.instruction.as_str())
        .bind(i64::from(params.auto_export))
        .bind(max_runtime_seconds)
        .bind(output_schema_json)
        .bind(input_headers_json)
        .bind(params.input_csv_path.as_str())
        .bind(params.output_csv_path.as_str())
        .bind(self.agent_job_runner_instance_id())
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;

        // Eight bound columns per item, below SQLite's supported variable limit.
        let mut imported_rows = 0usize;
        for chunk in rows.chunks(4_000) {
            if is_cancelled() {
                tx.rollback().await?;
                tracing::debug!(target: "codex_csv_admission", phase = "import_cancelled",
                    job_id = %params.id, imported_rows, rolled_back = true,
                    elapsed_us = observed.as_ref().map_or(0, |started| started.elapsed().as_micros() as u64));
                anyhow::bail!("agent job cancelled during setup");
            }
            let mut builder = QueryBuilder::<Sqlite>::new(
                "INSERT INTO agent_job_items (job_id, item_id, row_index, source_id, row_json, status, created_at, updated_at) ",
            );
            builder.push_values(chunk, |mut row, (item_id, row_index, source_id, row_json)| {
                row.push_bind(params.id.as_str())
                    .push_bind(item_id.as_str())
                    .push_bind(*row_index)
                    .push_bind(source_id.as_deref())
                    .push_bind(row_json)
                    .push_bind(AgentJobItemStatus::Pending.as_str())
                    .push_bind(now)
                    .push_bind(now);
            });
            builder.build().execute(&mut *tx).await?;
            imported_rows += chunk.len();
            tracing::debug!(target: "codex_csv_admission", phase = "import_batch",
                job_id = %params.id, imported_rows, total_rows = rows.len());
        }

        if is_cancelled() {
            tx.rollback().await?;
            tracing::debug!(target: "codex_csv_admission", phase = "import_cancelled",
                job_id = %params.id, imported_rows, rolled_back = true,
                elapsed_us = observed.as_ref().map_or(0, |started| started.elapsed().as_micros() as u64));
            anyhow::bail!("agent job cancelled during setup");
        }
        tx.commit().await?;
        if let Some(started) = observed {
            tracing::debug!(target: "codex_csv_admission", phase = "import_commit",
                job_id = %params.id, imported_rows,
                elapsed_us = started.elapsed().as_micros() as u64);
        }
        self.notify_agent_job_change();

        let job_id = params.id.as_str();
        self.get_agent_job(job_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("failed to load created agent job {job_id}"))
    }

    pub async fn reconcile_orphaned_agent_jobs_after_restart(
        &self,
    ) -> anyhow::Result<Vec<AgentJob>> {
        let mut cursor: Option<(i64, String)> = None;
        let mut job_ids = Vec::new();
        let mut lease_error = None;
        loop {
            // Read and probe the OS leases without holding SQLite's writer.
            // The keyset advances even when every candidate is still alive.
            let mut query = QueryBuilder::<Sqlite>::new(
                r#"
SELECT jobs.id, jobs.runner_instance_id, jobs.created_at
FROM agent_jobs AS jobs
LEFT JOIN agent_job_runner_instances AS runners USING (runner_instance_id)
WHERE (jobs.status IN ('running', 'pending') OR EXISTS (
    SELECT 1 FROM agent_job_items AS items
    WHERE items.job_id = jobs.id AND items.status = 'running'
))
AND jobs.runner_instance_id <>
                "#,
            );
            query.push_bind(self.agent_job_runner_instance_id());
            query.push(" AND (runners.runner_instance_id IS NULL OR runners.heartbeat_at < unixepoch() - ");
            query.push_bind(AGENT_JOB_RUNNER_LEASE_TIMEOUT_SECONDS);
            query.push(")");
            if let Some((created_at, job_id)) = &cursor {
                query.push(" AND (jobs.created_at, jobs.id) > (");
                query.push_bind(*created_at);
                query.push(", ");
                query.push_bind(job_id);
                query.push(")");
            }
            query.push(" ORDER BY jobs.created_at ASC, jobs.id ASC LIMIT ");
            query.push_bind(AGENT_JOB_RECOVERY_BATCH_SIZE);
            let page = query
                .build_query_as::<(String, String, i64)>()
                .fetch_all(self.pool.as_ref())
                .await?;
            let Some((last_id, _, last_created_at)) = page.last() else {
                break;
            };
            cursor = Some((*last_created_at, last_id.clone()));

            let mut live_owners = HashMap::new();
            let mut candidates = Vec::new();
            for (job_id, owner, _) in &page {
                let alive = if let Some(&alive) = live_owners.get(owner) {
                    alive
                } else {
                    let alive = match agent_job_runner_holds_lease(self.codex_home(), owner).await {
                        Ok(alive) => alive,
                        Err(error) => {
                            // Unknown is not stale. Finish independent owners
                            // before surfacing the blocked probe to the caller.
                            lease_error.get_or_insert_with(|| anyhow::anyhow!(
                                "could not inspect agent job runner lease {owner}: {error}"
                            ));
                            true
                        }
                    };
                    live_owners.insert(owner, alive);
                    alive
                };
                if !alive {
                    candidates.push((job_id, owner));
                }
            }
            if candidates.is_empty() {
                continue;
            }

            let candidates = serde_json::to_string(&candidates)?;
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            let now: i64 = sqlx::query_scalar("SELECT unixepoch()")
                .fetch_one(&mut *tx)
                .await?;
            let stale_before = now.saturating_sub(AGENT_JOB_RUNNER_LEASE_TIMEOUT_SECONDS);
            // Recheck owner, state, and DB heartbeat after reserving the writer.
            let updated_ids: Vec<String> = sqlx::query_scalar(
                r#"
UPDATE agent_jobs
SET status = CASE WHEN status IN ('pending', 'running') THEN 'failed' ELSE status END,
    updated_at = ?, completed_at = COALESCE(completed_at, ?),
    last_error = CASE WHEN status IN ('pending', 'running') THEN ? ELSE last_error END
WHERE (id, runner_instance_id) IN (
    SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]') FROM json_each(?)
)
AND (status IN ('pending', 'running') OR EXISTS (
    SELECT 1 FROM agent_job_items WHERE job_id = agent_jobs.id AND status = 'running'
))
AND NOT EXISTS (
    SELECT 1 FROM agent_job_runner_instances AS runners
    WHERE runners.runner_instance_id = agent_jobs.runner_instance_id AND runners.heartbeat_at >= ?
)
RETURNING id
                "#,
            )
            .bind(now)
            .bind(now)
            .bind(Self::AGENT_JOB_RESTART_ERROR)
            .bind(candidates)
            .bind(stale_before)
            .fetch_all(&mut *tx)
            .await?;
            if updated_ids.is_empty() {
                tx.commit().await?;
                continue;
            }

            let updated_ids_json = serde_json::to_string(&updated_ids)?;
            sqlx::query(concat!(
                r#"
UPDATE agent_job_items
SET status = CASE WHEN ("#,
                valid_retained_report!(),
                r#") THEN 'completed' ELSE 'failed' END,
    assigned_thread_id = NULL,
    updated_at = ?,
    completed_at = ?,
    last_error = CASE WHEN ("#,
                valid_retained_report!(),
                r#") THEN NULL ELSE ? END
WHERE job_id IN (SELECT value FROM json_each(?))
  AND (status = 'running' OR (status = 'pending' AND EXISTS (
    SELECT 1 FROM agent_jobs WHERE id = agent_job_items.job_id AND status = 'failed'
    AND last_error = ?
)))
                "#,
            ))
            .bind(now)
            .bind(now)
            .bind(Self::AGENT_JOB_RESTART_ERROR)
            .bind(&updated_ids_json)
            .bind(Self::AGENT_JOB_RESTART_ERROR)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO agent_job_recovery_exports (job_id) SELECT value FROM json_each(?) WHERE true ON CONFLICT(job_id) DO NOTHING",
            )
            .bind(&updated_ids_json)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            self.notify_agent_job_change();
            job_ids.push(updated_ids);
        }

        if let Some(error) = lease_error {
            return Err(error);
        }
        let mut jobs = Vec::new();
        for batch in job_ids {
            let rows = sqlx::query_as::<_, AgentJobRow>(
                "SELECT * FROM agent_jobs WHERE id IN (SELECT value FROM json_each(?)) ORDER BY created_at, id",
            )
            .bind(serde_json::to_string(&batch)?)
            .fetch_all(self.pool.as_ref())
            .await?;
            if rows.len() != batch.len() {
                anyhow::bail!("a reconciled agent job was not found");
            }
            for row in rows {
                jobs.push(AgentJob::try_from(row)?);
            }
        }
        Ok(jobs)
    }

    /// Claim a bounded batch. The token fences acknowledgment after cancellation,
    /// restart or a lease takeover; failed exports are retried by the existing timer.
    pub async fn claim_agent_job_recovery_exports(&self) -> anyhow::Result<Vec<(String, String)>> {
        let now = Utc::now().timestamp();
        let token = uuid::Uuid::now_v7().to_string();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let ids = sqlx::query_scalar::<_, String>("SELECT job_id FROM agent_job_recovery_exports AS exports WHERE retry_at <= ? AND revision > published_revision AND EXISTS (SELECT 1 FROM agent_jobs WHERE id = exports.job_id AND status IN ('completed', 'failed', 'cancelled')) ORDER BY retry_at, job_id LIMIT 32")
            .bind(now).fetch_all(&mut *tx).await?;
        for id in &ids {
            sqlx::query("UPDATE agent_job_recovery_exports SET claim_token = ?, claim_revision = revision, retry_at = ? WHERE job_id = ?")
                .bind(&token).bind(now + 300).bind(id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(ids.into_iter().map(|id| (id, token.clone())).collect())
    }

    pub async fn finish_agent_job_recovery_export(
        &self,
        job_id: &str,
        token: &str,
        succeeded: bool,
    ) -> anyhow::Result<()> {
        if succeeded {
            sqlx::query(
                "UPDATE agent_job_recovery_exports SET published_revision = MAX(published_revision, claim_revision), claim_token = NULL, claim_revision = NULL, retry_at = 0 WHERE job_id = ? AND claim_token = ?",
            )
            .bind(job_id)
            .bind(token)
            .execute(self.pool.as_ref())
            .await?;
        } else {
            sqlx::query("UPDATE agent_job_recovery_exports SET claim_token = NULL, retry_at = ? WHERE job_id = ? AND claim_token = ?")
                .bind(Utc::now().timestamp() + 30).bind(job_id).bind(token).execute(self.pool.as_ref()).await?;
        }
        Ok(())
    }

    /// Call only while holding the destination publication lock. A read
    /// transaction pairs the exact revision with the rows it describes.
    pub async fn agent_job_export_snapshot(
        &self,
        job_id: &str,
    ) -> anyhow::Result<(i64, Vec<AgentJobItem>)> {
        let mut tx = self.pool.begin().await?;
        let revision: i64 =
            sqlx::query_scalar("SELECT revision FROM agent_job_recovery_exports WHERE job_id = ?")
                .bind(job_id)
                .fetch_optional(&mut *tx)
                .await?
                .unwrap_or(0);
        let rows = sqlx::query_as::<_, AgentJobItemRow>(
            "SELECT * FROM agent_job_items WHERE job_id = ? ORDER BY row_index",
        )
        .bind(job_id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok((
            revision,
            rows.into_iter()
                .map(AgentJobItem::try_from)
                .collect::<Result<Vec<_>, _>>()?,
        ))
    }

    pub async fn acknowledge_agent_job_export(
        &self,
        job_id: &str,
        revision: i64,
    ) -> anyhow::Result<()> {
        sqlx::query("UPDATE agent_job_recovery_exports SET published_revision = MAX(published_revision, ?) WHERE job_id = ? AND revision >= ?")
            .bind(revision).bind(job_id).bind(revision).execute(self.pool.as_ref()).await?;
        Ok(())
    }

    pub async fn agent_job_export_is_published(&self, job_id: &str) -> anyhow::Result<bool> {
        let receipt: Option<(String, String)> = sqlx::query_as("SELECT p.destination, p.sha256 FROM agent_job_publications p JOIN agent_job_recovery_exports e ON e.job_id = p.job_id WHERE p.job_id = ? AND p.revision = e.revision AND e.revision = e.published_revision AND p.sha256 IS NOT NULL")
            .bind(job_id).fetch_optional(self.pool.as_ref()).await?;
        let Some((path, digest)) = receipt else { return Ok(false); };
        use sha2::Digest;
        use tokio::io::AsyncReadExt;
        let mut file = match tokio::fs::File::open(path).await {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let mut hash = sha2::Sha256::new();
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let read = file.read(&mut buffer).await?;
            if read == 0 { break; }
            hash.update(&buffer[..read]);
        }
        let actual_digest = hash
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        Ok(actual_digest == digest)
    }

    /// Call while owning the filesystem destination lock; database authority
    /// additionally prevents another job in this ledger from claiming it.
    pub async fn reserve_agent_job_destination(&self, job_id: &str, destination: &str) -> anyhow::Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("INSERT INTO agent_job_publications (destination, job_id) VALUES (?, ?) ON CONFLICT(destination) DO NOTHING")
            .bind(destination).bind(job_id).execute(&mut *tx).await?;
        let owner: String = sqlx::query_scalar("SELECT job_id FROM agent_job_publications WHERE destination = ?")
            .bind(destination).fetch_one(&mut *tx).await?;
        anyhow::ensure!(owner == job_id, "csv_destination_conflict: destination belongs to another job; choose a distinct output path");
        tx.commit().await?;
        Ok(())
    }

    pub async fn acknowledge_agent_job_artifact(&self, job_id: &str, revision: i64, destination: &str, digest: &str) -> anyhow::Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let updated = sqlx::query("UPDATE agent_job_publications SET revision = ?, sha256 = ? WHERE destination = ? AND job_id = ?")
            .bind(revision).bind(digest).bind(destination).bind(job_id).execute(&mut *tx).await?;
        anyhow::ensure!(updated.rows_affected() == 1, "csv_destination_conflict: publication owner changed");
        sqlx::query("UPDATE agent_job_recovery_exports SET published_revision = MAX(published_revision, ?) WHERE job_id = ? AND revision >= ?")
            .bind(revision).bind(job_id).bind(revision).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn agent_job_artifact_digest(&self, job_id: &str) -> anyhow::Result<Option<String>> {
        Ok(sqlx::query_scalar::<_, Option<String>>("SELECT p.sha256 FROM agent_job_publications p JOIN agent_job_recovery_exports e ON e.job_id = p.job_id WHERE p.job_id = ? AND p.revision = e.revision AND e.published_revision = e.revision")
            .bind(job_id).fetch_optional(self.pool.as_ref()).await?.flatten())
    }

    pub async fn agent_job_is_owned_running(&self, job_id: &str) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar::<_, i64>("SELECT EXISTS(SELECT 1 FROM agent_jobs WHERE id = ? AND status = 'running' AND runner_instance_id = ?)")
            .bind(job_id).bind(self.agent_job_runner_instance_id()).fetch_one(self.pool.as_ref()).await? != 0)
    }

    pub async fn agent_job_is_owned(&self, job_id: &str) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM agent_jobs WHERE id = ? AND runner_instance_id = ?)",
        )
        .bind(job_id)
        .bind(self.agent_job_runner_instance_id())
        .fetch_one(self.pool.as_ref())
        .await?
            != 0)
    }

    pub async fn agent_job_has_unfinished_items(&self, job_id: &str) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar::<_, i64>("SELECT EXISTS(SELECT 1 FROM agent_job_items WHERE job_id = ? AND status IN ('pending', 'running'))")
            .bind(job_id).fetch_one(self.pool.as_ref()).await? != 0)
    }

    /// Worker-event authority is narrower than job-wide administrative failure.
    /// `None` fences a malformed legacy row with no assigned worker.
    pub async fn settle_agent_job_item_for_thread(
        &self,
        job_id: &str,
        item_id: &str,
        thread_id: Option<&str>,
        reason: &str,
    ) -> anyhow::Result<bool> {
        let now = Utc::now().timestamp();
        let result = QueryBuilder::<Sqlite>::new(format!("UPDATE agent_job_items SET status = CASE WHEN ({VALID_RETAINED_REPORT}) AND NOT EXISTS (SELECT 1 FROM agent_jobs WHERE id = agent_job_items.job_id AND status = 'cancelled') THEN 'completed' ELSE 'failed' END, completed_at = ?, updated_at = ?, last_error = CASE WHEN ({VALID_RETAINED_REPORT}) THEN NULL ELSE ? END, assigned_thread_id = NULL WHERE job_id = ? AND item_id = ? AND status = 'running' AND assigned_thread_id IS ?"))
            .build()
            .bind(now).bind(now).bind(reason).bind(job_id).bind(item_id).bind(thread_id).execute(self.pool.as_ref()).await?;
        if result.rows_affected() > 0 {
            self.notify_agent_job_change();
        }
        Ok(result.rows_affected() > 0)
    }

    pub async fn list_agent_job_attempts(
        &self,
        job_id: &str,
        item_id: &str,
    ) -> anyhow::Result<Vec<(i64, String)>> {
        Ok(sqlx::query_as("SELECT attempt_count, thread_id FROM agent_job_attempts WHERE job_id = ? AND item_id = ? ORDER BY attempt_count")
            .bind(job_id).bind(item_id).fetch_all(self.pool.as_ref()).await?)
    }

    pub async fn get_agent_job(&self, job_id: &str) -> anyhow::Result<Option<AgentJob>> {
        let row = sqlx::query_as::<_, AgentJobRow>(
            r#"
SELECT
    id,
    name,
    status,
    instruction,
    auto_export,
    max_runtime_seconds,
    output_schema_json,
    input_headers_json,
    input_csv_path,
    output_csv_path,
    created_at,
    updated_at,
    started_at,
    completed_at,
    last_error
FROM agent_jobs
WHERE id = ?
            "#,
        )
        .bind(job_id)
        .fetch_optional(self.pool.as_ref())
        .await?;
        row.map(AgentJob::try_from).transpose()
    }

    pub async fn list_agent_job_items(
        &self,
        job_id: &str,
        status: Option<AgentJobItemStatus>,
        limit: Option<usize>,
    ) -> anyhow::Result<Vec<AgentJobItem>> {
        let mut builder = QueryBuilder::<Sqlite>::new(
            r#"
SELECT
    job_id,
    item_id,
    row_index,
    source_id,
    row_json,
    status,
    assigned_thread_id,
    attempt_count,
    result_json,
    last_error,
    created_at,
    updated_at,
    completed_at,
    reported_at
FROM agent_job_items
WHERE job_id = 
            "#,
        );
        builder.push_bind(job_id);
        if let Some(status) = status {
            builder.push(" AND status = ");
            builder.push_bind(status.as_str());
        }
        builder.push(" ORDER BY row_index ASC");
        if let Some(limit) = limit {
            builder.push(" LIMIT ");
            // A negative SQLite LIMIT disables the retrieval bound.
            builder.push_bind(i64::try_from(limit).map_err(|_| {
                anyhow::anyhow!("agent job item list limit exceeds {}", i64::MAX)
            })?);
        }
        let rows: Vec<AgentJobItemRow> = builder
            .build_query_as::<AgentJobItemRow>()
            .fetch_all(self.pool.as_ref())
            .await?;
        rows.into_iter().map(AgentJobItem::try_from).collect()
    }

    pub async fn get_agent_job_item(
        &self,
        job_id: &str,
        item_id: &str,
    ) -> anyhow::Result<Option<AgentJobItem>> {
        let row: Option<AgentJobItemRow> = sqlx::query_as::<_, AgentJobItemRow>(
            r#"
SELECT
    job_id,
    item_id,
    row_index,
    source_id,
    row_json,
    status,
    assigned_thread_id,
    attempt_count,
    result_json,
    last_error,
    created_at,
    updated_at,
    completed_at,
    reported_at
FROM agent_job_items
WHERE job_id = ? AND item_id = ?
            "#,
        )
        .bind(job_id)
        .bind(item_id)
        .fetch_optional(self.pool.as_ref())
        .await?;
        row.map(AgentJobItem::try_from).transpose()
    }

    pub async fn mark_agent_job_running(&self, job_id: &str) -> anyhow::Result<()> {
        let now = Utc::now().timestamp();
        let result = sqlx::query(
            r#"
UPDATE agent_jobs
SET
    status = ?,
    updated_at = ?,
    started_at = COALESCE(started_at, ?),
    completed_at = NULL,
    last_error = NULL
WHERE id = ? AND status = ?
            "#,
        )
        .bind(AgentJobStatus::Running.as_str())
        .bind(now)
        .bind(now)
        .bind(job_id)
        .bind(AgentJobStatus::Pending.as_str())
        .execute(self.pool.as_ref())
        .await?;
        self.notify_agent_job_rows_changed(result.rows_affected());
        Ok(())
    }

    pub async fn mark_agent_job_completed(&self, job_id: &str) -> anyhow::Result<()> {
        let now = Utc::now().timestamp();
        let result = sqlx::query(
            r#"
UPDATE agent_jobs
SET status = ?, updated_at = ?, completed_at = ?, last_error = NULL
WHERE id = ? AND status = ?
            "#,
        )
        .bind(AgentJobStatus::Completed.as_str())
        .bind(now)
        .bind(now)
        .bind(job_id)
        .bind(AgentJobStatus::Running.as_str())
        .execute(self.pool.as_ref())
        .await?;
        self.notify_agent_job_rows_changed(result.rows_affected());
        Ok(())
    }

    pub async fn mark_agent_job_failed(
        &self,
        job_id: &str,
        error_message: &str,
    ) -> anyhow::Result<()> {
        let now = Utc::now().timestamp();
        let result = sqlx::query(
            r#"
UPDATE agent_jobs
SET status = ?, updated_at = ?, completed_at = ?, last_error = ?
WHERE id = ? AND status IN (?, ?)
            "#,
        )
        .bind(AgentJobStatus::Failed.as_str())
        .bind(now)
        .bind(now)
        .bind(error_message)
        .bind(job_id)
        .bind(AgentJobStatus::Pending.as_str())
        .bind(AgentJobStatus::Running.as_str())
        .execute(self.pool.as_ref())
        .await?;
        self.notify_agent_job_rows_changed(result.rows_affected());
        Ok(())
    }

    pub async fn mark_agent_job_cancelled(
        &self,
        job_id: &str,
        reason: &str,
    ) -> anyhow::Result<bool> {
        let now = Utc::now().timestamp();
        let result = sqlx::query(
            r#"
UPDATE agent_jobs
SET status = ?, updated_at = ?, completed_at = ?, last_error = ?
WHERE id = ? AND status IN (?, ?)
            "#,
        )
        .bind(AgentJobStatus::Cancelled.as_str())
        .bind(now)
        .bind(now)
        .bind(reason)
        .bind(job_id)
        .bind(AgentJobStatus::Pending.as_str())
        .bind(AgentJobStatus::Running.as_str())
        .execute(self.pool.as_ref())
        .await?;
        Ok(self.notify_agent_job_rows_changed(result.rows_affected()))
    }

    pub async fn is_agent_job_cancelled(&self, job_id: &str) -> anyhow::Result<bool> {
        let row = sqlx::query(
            r#"
SELECT status
FROM agent_jobs
WHERE id = ?
            "#,
        )
        .bind(job_id)
        .fetch_optional(self.pool.as_ref())
        .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        let status: String = row.try_get("status")?;
        Ok(AgentJobStatus::parse(status.as_str())? == AgentJobStatus::Cancelled)
    }

    pub async fn mark_agent_job_item_running(
        &self,
        job_id: &str,
        item_id: &str,
        expected_pending_attempt: i64,
    ) -> anyhow::Result<bool> {
        let now = Utc::now().timestamp();
        let result = sqlx::query(
            r#"
UPDATE agent_job_items
SET
    status = ?,
    assigned_thread_id = NULL,
    attempt_count = attempt_count + 1,
    result_json = NULL,
    reported_at = NULL,
    completed_at = NULL,
    updated_at = ?,
    last_error = NULL
WHERE
    job_id = ?
    AND item_id = ?
    AND status = ?
    AND attempt_count = ?
    AND assigned_thread_id IS NULL
    AND EXISTS (
        SELECT 1
        FROM agent_jobs
        WHERE agent_jobs.id = agent_job_items.job_id AND agent_jobs.status = ?
          AND agent_jobs.runner_instance_id = ?
    )
            "#,
        )
        .bind(AgentJobItemStatus::Running.as_str())
        .bind(now)
        .bind(job_id)
        .bind(item_id)
        .bind(AgentJobItemStatus::Pending.as_str())
        .bind(expected_pending_attempt)
        .bind(AgentJobStatus::Running.as_str())
        .bind(self.agent_job_runner_instance_id())
        .execute(self.pool.as_ref())
        .await?;
        Ok(self.notify_agent_job_rows_changed(result.rows_affected()))
    }

    pub async fn mark_agent_job_item_running_with_thread(
        &self,
        job_id: &str,
        item_id: &str,
        expected_pending_attempt: i64,
        thread_id: &str,
    ) -> anyhow::Result<bool> {
        let now = Utc::now().timestamp();
        let result = sqlx::query(
            r#"
UPDATE agent_job_items
SET
    status = ?,
    assigned_thread_id = ?,
    attempt_count = attempt_count + 1,
    result_json = NULL,
    reported_at = NULL,
    completed_at = NULL,
    updated_at = ?,
    last_error = NULL
WHERE
    job_id = ?
    AND item_id = ?
    AND status = ?
    AND attempt_count = ?
    AND assigned_thread_id IS NULL
    AND EXISTS (
        SELECT 1
        FROM agent_jobs
        WHERE agent_jobs.id = agent_job_items.job_id AND agent_jobs.status = ?
          AND agent_jobs.runner_instance_id = ?
    )
            "#,
        )
        .bind(AgentJobItemStatus::Running.as_str())
        .bind(thread_id)
        .bind(now)
        .bind(job_id)
        .bind(item_id)
        .bind(AgentJobItemStatus::Pending.as_str())
        .bind(expected_pending_attempt)
        .bind(AgentJobStatus::Running.as_str())
        .bind(self.agent_job_runner_instance_id())
        .execute(self.pool.as_ref())
        .await?;
        Ok(self.notify_agent_job_rows_changed(result.rows_affected()))
    }

    pub async fn mark_agent_job_item_pending(
        &self,
        job_id: &str,
        item_id: &str,
        expected_attempt: i64,
        expected_thread_id: Option<&str>,
        error_message: Option<&str>,
    ) -> anyhow::Result<bool> {
        let now = Utc::now().timestamp();
        let result = sqlx::query(concat!(
            r#"
UPDATE agent_job_items
SET
    status = CASE WHEN ("#,
            valid_retained_report!(),
            r#") THEN 'completed' ELSE 'pending' END,
    assigned_thread_id = NULL,
    updated_at = ?,
    completed_at = CASE WHEN ("#,
            valid_retained_report!(),
            r#") THEN ? ELSE NULL END,
    last_error = CASE WHEN ("#,
            valid_retained_report!(),
            r#") THEN NULL ELSE ? END,
    result_json = CASE WHEN ("#,
            valid_retained_report!(),
            r#") THEN result_json ELSE NULL END,
    reported_at = CASE WHEN ("#,
            valid_retained_report!(),
            r#") THEN reported_at ELSE NULL END
WHERE job_id = ? AND item_id = ? AND status = 'running'
  AND attempt_count = ? AND assigned_thread_id IS ?
            "#,
        ))
        .bind(now)
        .bind(now)
        .bind(error_message)
        .bind(job_id)
        .bind(item_id)
        .bind(expected_attempt)
        .bind(expected_thread_id)
        .execute(self.pool.as_ref())
        .await?;
        Ok(self.notify_agent_job_rows_changed(result.rows_affected()))
    }

    pub async fn mark_agent_job_item_spawn_failed(
        &self,
        job_id: &str,
        item_id: &str,
        expected_pending_attempt: i64,
        spawned_thread_id: Option<&str>,
        error_message: &str,
    ) -> anyhow::Result<bool> {
        let now = Utc::now().timestamp();
        let result = sqlx::query(
            r#"
UPDATE agent_job_items
SET
    status = ?,
    completed_at = ?,
    updated_at = ?,
    last_error = ?,
    assigned_thread_id = NULL
WHERE
    job_id = ?
    AND item_id = ?
    AND ((status = 'pending' AND attempt_count = ? AND assigned_thread_id IS NULL)
         OR (status = 'running' AND attempt_count = ? + 1 AND assigned_thread_id IS ?))
    AND EXISTS (
        SELECT 1
        FROM agent_jobs
        WHERE agent_jobs.id = agent_job_items.job_id AND agent_jobs.status = ?
          AND agent_jobs.runner_instance_id = ?
    )
            "#,
        )
        .bind(AgentJobItemStatus::Failed.as_str())
        .bind(now)
        .bind(now)
        .bind(error_message)
        .bind(job_id)
        .bind(item_id)
        .bind(expected_pending_attempt)
        .bind(expected_pending_attempt)
        .bind(spawned_thread_id)
        .bind(AgentJobStatus::Running.as_str())
        .bind(self.agent_job_runner_instance_id())
        .execute(self.pool.as_ref())
        .await?;
        Ok(self.notify_agent_job_rows_changed(result.rows_affected()))
    }

    pub async fn set_agent_job_item_thread(
        &self,
        job_id: &str,
        item_id: &str,
        expected_attempt: i64,
        expected_thread_id: Option<&str>,
        thread_id: &str,
    ) -> anyhow::Result<bool> {
        let now = Utc::now().timestamp();
        let result = sqlx::query(
            r#"
UPDATE agent_job_items
SET assigned_thread_id = ?, updated_at = ?, result_json = NULL, reported_at = NULL
WHERE job_id = ? AND item_id = ? AND status = 'running'
    AND attempt_count = ? AND assigned_thread_id IS ? AND assigned_thread_id IS NOT ?
            "#,
        )
        .bind(thread_id)
        .bind(now)
        .bind(job_id)
        .bind(item_id)
        .bind(expected_attempt)
        .bind(expected_thread_id)
        .bind(thread_id)
        .execute(self.pool.as_ref())
        .await?;
        Ok(self.notify_agent_job_rows_changed(result.rows_affected()))
    }



    pub async fn report_agent_job_item_result_with_receipt(
        &self,
        job_id: &str,
        item_id: &str,
        reporting_thread_id: &str,
        result_json: &Value,
        cancel_job: bool,
        cancellation_reason: &str,
    ) -> anyhow::Result<Option<&'static str>> {
        anyhow::ensure!(result_json.is_object(), "result must be a JSON object");
        let now = Utc::now().timestamp();
        let serialized = serde_json::to_string(result_json)?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let replay: i64 = sqlx::query_scalar(
            r#"
SELECT EXISTS(
    SELECT 1 FROM agent_job_report_provenance p
    JOIN agent_job_items i USING (job_id, item_id)
    WHERE p.job_id = ?1 AND p.item_id = ?2 AND p.thread_id = ?3 AND i.result_json = ?4
      AND p.cancel_job = ?5 AND p.cancellation_reason = ?6
      AND i.status = 'completed' AND i.attempt_count = p.attempt_count AND i.reported_at = p.reported_at
    UNION ALL
    SELECT 1 FROM legacy_agent_job_report_receipts r
    JOIN agent_job_items i USING (job_id, item_id)
    WHERE r.job_id = ?1 AND r.item_id = ?2 AND r.thread_id = ?3 AND r.result_json = ?4
      AND r.cancel_job = ?5 AND r.cancellation_reason = ?6
      AND i.status = 'completed' AND i.attempt_count = r.attempt_count AND i.reported_at = r.reported_at
      AND i.result_json = r.result_json
)
            "#,
        )
            .bind(job_id).bind(item_id).bind(reporting_thread_id).bind(&serialized)
            .bind(i64::from(cancel_job)).bind(cancellation_reason).fetch_one(&mut *tx).await?;
        if replay != 0 {
            tx.commit().await?;
            return Ok(Some("accepted_replay"));
        }
        let result = sqlx::query(
            r#"
UPDATE agent_job_items
SET
    status = ?,
    result_json = ?,
    reported_at = ?,
    completed_at = ?,
    updated_at = ?,
    last_error = NULL,
    assigned_thread_id = NULL
WHERE
    job_id = ?
    AND item_id = ?
    AND status = ?
    AND assigned_thread_id = ?
    AND EXISTS (
        SELECT 1
        FROM agent_jobs
        WHERE agent_jobs.id = agent_job_items.job_id AND agent_jobs.status = ?
    )
            "#,
        )
        .bind(AgentJobItemStatus::Completed.as_str())
        .bind(&serialized)
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(job_id)
        .bind(item_id)
        .bind(AgentJobItemStatus::Running.as_str())
        .bind(reporting_thread_id)
        .bind(AgentJobStatus::Running.as_str())
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() == 0 {
            tx.commit().await?;
            return Ok(None);
        }

        sqlx::query("INSERT INTO agent_job_report_provenance (job_id, item_id, attempt_count, thread_id, cancel_job, cancellation_reason, reported_at) SELECT job_id, item_id, attempt_count, ?, ?, ?, ? FROM agent_job_items WHERE job_id = ? AND item_id = ?")
            .bind(reporting_thread_id).bind(i64::from(cancel_job))
            .bind(cancellation_reason).bind(now).bind(job_id).bind(item_id).execute(&mut *tx).await?;

        if cancel_job {
            let cancellation = sqlx::query(
                r#"
UPDATE agent_jobs
SET status = ?, updated_at = ?, completed_at = ?, last_error = ?
WHERE id = ? AND status = ?
                "#,
            )
            .bind(AgentJobStatus::Cancelled.as_str())
            .bind(now)
            .bind(now)
            .bind(cancellation_reason)
            .bind(job_id)
            .bind(AgentJobStatus::Running.as_str())
            .execute(&mut *tx)
            .await?;
            if cancellation.rows_affected() == 0 {
                tx.rollback().await?;
                return Ok(None);
            }
        }

        tx.commit().await?;
        self.notify_agent_job_change();
        Ok(Some("accepted_new"))
    }

    pub async fn mark_agent_job_item_completed(
        &self,
        job_id: &str,
        item_id: &str,
        expected_attempt: i64,
        expected_thread_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        let now = Utc::now().timestamp();
        let result = QueryBuilder::<Sqlite>::new(
            format!(r#"
UPDATE agent_job_items
SET
    status = ?,
    completed_at = ?,
    updated_at = ?,
    assigned_thread_id = NULL
WHERE
    job_id = ?
    AND item_id = ?
    AND status = ?
    AND attempt_count = ? AND assigned_thread_id IS ?
    AND ({VALID_RETAINED_REPORT})
            "#),
        )
        .build()
        .bind(AgentJobItemStatus::Completed.as_str())
        .bind(now)
        .bind(now)
        .bind(job_id)
        .bind(item_id)
        .bind(AgentJobItemStatus::Running.as_str())
        .bind(expected_attempt)
        .bind(expected_thread_id)
        .execute(self.pool.as_ref())
        .await?;
        Ok(self.notify_agent_job_rows_changed(result.rows_affected()))
    }

    pub async fn mark_agent_job_item_failed(
        &self,
        job_id: &str,
        item_id: &str,
        expected_attempt: i64,
        expected_thread_id: Option<&str>,
        error_message: &str,
    ) -> anyhow::Result<bool> {
        let now = Utc::now().timestamp();
        let result = sqlx::query(
            r#"
UPDATE agent_job_items
SET
    status = ?,
    completed_at = ?,
    updated_at = ?,
    last_error = ?,
    assigned_thread_id = NULL
WHERE
    job_id = ?
    AND item_id = ?
    AND status = ?
    AND attempt_count = ? AND assigned_thread_id IS ?
            "#,
        )
        .bind(AgentJobItemStatus::Failed.as_str())
        .bind(now)
        .bind(now)
        .bind(error_message)
        .bind(job_id)
        .bind(item_id)
        .bind(AgentJobItemStatus::Running.as_str())
        .bind(expected_attempt)
        .bind(expected_thread_id)
        .execute(self.pool.as_ref())
        .await?;
        Ok(self.notify_agent_job_rows_changed(result.rows_affected()))
    }

    pub fn subscribe_agent_job_changes(&self) -> watch::Receiver<u64> {
        self.agent_job_updates.subscribe()
    }

    pub(super) fn notify_agent_job_change(&self) {
        self.agent_job_updates
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    fn notify_agent_job_rows_changed(&self, rows_affected: u64) -> bool {
        let changed = rows_affected != 0;
        if changed {
            self.notify_agent_job_change();
        }
        changed
    }

    pub async fn get_agent_job_progress(&self, job_id: &str) -> anyhow::Result<AgentJobProgress> {
        // A normalized receipt points at the validated immutable item result.
        // Check the attempt and timestamps without loading the result body;
        // only legacy completions need payload validation here. Full item
        // reads and CSV export still decode the actual result.
        let row = sqlx::query(
            r#"
SELECT
    COUNT(*) AS total_items,
    SUM(status = 'pending') AS pending_items,
    SUM(status = 'running') AS running_items,
    SUM(status = 'completed') AS completed_items,
    SUM(status = 'failed') AS failed_items,
    MIN(CASE WHEN i.status = 'completed' AND (
        typeof(i.attempt_count) <> 'integer' OR i.attempt_count <= 0
        OR typeof(i.completed_at) <> 'integer' OR i.completed_at NOT BETWEEN ?2 AND ?3
        OR typeof(i.reported_at) <> 'integer' OR i.reported_at NOT BETWEEN ?2 AND ?3
        OR typeof(i.created_at) <> 'integer' OR i.created_at NOT BETWEEN ?2 AND ?3
        OR typeof(i.updated_at) <> 'integer' OR i.updated_at NOT BETWEEN ?2 AND ?3
        OR typeof(i.row_json) <> 'text'
        OR CASE WHEN p.job_id IS NOT NULL THEN
            r.job_id IS NOT NULL OR i.attempt_count <> p.attempt_count OR i.reported_at <> p.reported_at
            OR typeof(i.result_json) <> 'text'
        WHEN r.job_id IS NOT NULL THEN
            i.attempt_count <> r.attempt_count OR i.reported_at <> r.reported_at
            OR i.result_json IS NOT r.result_json
            OR CASE WHEN json_valid(i.result_json) THEN json_type(i.result_json) <> 'object' ELSE 1 END
        ELSE
            NOT json_valid(i.row_json) OR CASE WHEN json_valid(i.result_json)
                THEN json_type(i.result_json) <> 'object' ELSE 1 END
        END
    ) THEN i.item_id END) AS invalid_completed_item
FROM agent_job_items AS i
LEFT JOIN agent_job_report_provenance AS p
    ON i.status = 'completed' AND p.job_id = i.job_id AND p.item_id = i.item_id
LEFT JOIN legacy_agent_job_report_receipts AS r
    ON i.status = 'completed' AND r.job_id = i.job_id AND r.item_id = i.item_id
WHERE i.job_id = ?1
            "#,
        )
        .bind(job_id)
        .bind(chrono::DateTime::<Utc>::MIN_UTC.timestamp())
        .bind(chrono::DateTime::<Utc>::MAX_UTC.timestamp())
        .fetch_one(self.pool.as_ref())
        .await?;
        if let Some(item_id) = row.try_get::<Option<String>, _>("invalid_completed_item")? {
            anyhow::bail!("inconsistent_persisted_completion: job {job_id} item {item_id} lacks valid report provenance");
        }

        let total_items: i64 = row.try_get("total_items")?;
        let pending_items: Option<i64> = row.try_get("pending_items")?;
        let running_items: Option<i64> = row.try_get("running_items")?;
        let completed_items: Option<i64> = row.try_get("completed_items")?;
        let failed_items: Option<i64> = row.try_get("failed_items")?;
        Ok(AgentJobProgress {
            total_items: usize::try_from(total_items).unwrap_or_default(),
            pending_items: usize::try_from(pending_items.unwrap_or_default()).unwrap_or_default(),
            running_items: usize::try_from(running_items.unwrap_or_default()).unwrap_or_default(),
            completed_items: usize::try_from(completed_items.unwrap_or_default())
                .unwrap_or_default(),
            failed_items: usize::try_from(failed_items.unwrap_or_default()).unwrap_or_default(),
        })
    }
}

