use super::*;
use std::collections::BTreeSet;

const LOG_RETENTION_DAYS: i64 = 10;
const MAX_PENDING_RETENTION_KEYS: usize = 256;
const RETENTION_QUERY_KEY_BATCH: usize = 200;
const RETENTION_DELETE_ROW_BATCH: i64 = 1000;
const RETENTION_STEPS_PER_PASS: usize = 4;
// Both the pages in a statement and the statements in a pass are bounded.
const INCREMENTAL_VACUUM_STEP: &str = "PRAGMA incremental_vacuum(2048)";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct LogRetentionScope {
    reconciliation: Option<Reconciliation>,
    age: AgeRetention,
    thread_ids: BTreeSet<String>,
    threadless_process_uuids: BTreeSet<String>,
    has_threadless_null_process_uuid: bool,
    size_plan: Option<SizeRetentionPlan>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum AgeRetention {
    #[default]
    Pending,
    Through { cutoff: i64, id: i64 },
    Finished,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Reconciliation {
    Keys {
        partition: LogPartition,
        after: Option<String>,
        through: Option<String>,
    },
    NullProcess,
    Vacuum,
}

impl Reconciliation {
    fn keys(partition: LogPartition) -> Self {
        Self::Keys {
            partition,
            after: None,
            through: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LogPartition {
    Thread,
    Process,
    NullProcess,
}

impl LogPartition {
    fn kind(self) -> i64 {
        // Stored by the log partition usage migration.
        match self {
            Self::Thread => 0,
            Self::Process => 1,
            Self::NullProcess => 2,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Thread => "thread_id",
            Self::Process | Self::NullProcess => "process_uuid",
        }
    }

    fn predicate(self) -> &'static str {
        match self {
            Self::Thread => "thread_id IS NOT NULL",
            Self::Process => "thread_id IS NULL AND process_uuid IS NOT NULL",
            Self::NullProcess => "thread_id IS NULL AND process_uuid IS NULL",
        }
    }
}

impl LogRetentionScope {
    pub(crate) fn for_reconciliation() -> Self {
        Self {
            reconciliation: Some(Reconciliation::keys(LogPartition::Thread)),
            ..Self::default()
        }
    }

    fn from_entries(entries: &[LogEntry]) -> Self {
        let mut scope = Self::default();
        for entry in entries {
            if let Some(thread_id) = entry.thread_id.as_ref() {
                scope.thread_ids.insert(thread_id.clone());
            } else if let Some(process_uuid) = entry.process_uuid.as_ref() {
                scope.threadless_process_uuids.insert(process_uuid.clone());
            } else {
                scope.has_threadless_null_process_uuid = true;
            }
            if scope.key_limit_exceeded() {
                return Self::for_reconciliation();
            }
        }
        scope
    }

    // Only queued dirty work is merged. The writer owns the active cursor
    // separately so overflow cannot repeatedly restart the same reconciliation.
    pub(crate) fn merge(&mut self, other: Self) {
        if self.reconciliation.is_some() || other.reconciliation.is_some() {
            *self = Self::for_reconciliation();
            return;
        }
        self.thread_ids.extend(other.thread_ids);
        self.threadless_process_uuids
            .extend(other.threadless_process_uuids);
        self.has_threadless_null_process_uuid |= other.has_threadless_null_process_uuid;
        if self.key_limit_exceeded() {
            *self = Self::for_reconciliation();
        }
    }

    fn key_limit_exceeded(&self) -> bool {
        self.thread_ids.len() + self.threadless_process_uuids.len() > MAX_PENDING_RETENTION_KEYS
    }

    fn size_batch(&self) -> Option<(LogPartition, Vec<String>)> {
        let (partition, keys) = if !self.thread_ids.is_empty() {
            (LogPartition::Thread, &self.thread_ids)
        } else if !self.threadless_process_uuids.is_empty() {
            (LogPartition::Process, &self.threadless_process_uuids)
        } else {
            return self
                .has_threadless_null_process_uuid
                .then(|| (LogPartition::NullProcess, Vec::new()));
        };
        Some((
            partition,
            keys.iter().take(RETENTION_QUERY_KEY_BATCH).cloned().collect(),
        ))
    }

    fn complete_size_batch(&mut self, partition: LogPartition, keys: Vec<String>) {
        let pending = match partition {
            LogPartition::Thread => &mut self.thread_ids,
            LogPartition::Process => &mut self.threadless_process_uuids,
            LogPartition::NullProcess => {
                self.has_threadless_null_process_uuid = false;
                return;
            }
        };
        for key in keys {
            pending.remove(&key);
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SizeRetentionPlan {
    partition: LogPartition,
    keys: Vec<String>,
    usage: Vec<PartitionUsage>,
    candidates: Vec<i64>,
    next: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
struct PartitionUsage {
    partition_key: String,
    generation: i64,
    revision: i64,
    estimated_bytes: i64,
    ordinary_rows: i64,
}

enum RetentionDeletion<'a> {
    Age { cutoff: i64, through_id: i64 },
    Size(&'a SizeRetentionPlan),
}

enum RetentionBatchResult {
    AgeRows(u64),
    SizeApplied { usage: Vec<PartitionUsage>, count: usize },
    SizeStale,
}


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
                            warn!(%error, "deleted thread log cleanup deferred until the next runtime wake");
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

impl StateRuntime {
    pub(crate) fn record_log_retention_event(&self, event: &'static str) {
        crate::telemetry::record_log_retention_event(self.db_telemetry.as_deref(), event);
    }



    pub(crate) async fn insert_logs_deferred_retention(
        &self,
        entries: &[LogEntry],
    ) -> anyhow::Result<LogRetentionScope> {
        if entries.is_empty() {
            return Ok(LogRetentionScope::default());
        }

        let thread_ids: BTreeSet<&str> = entries
            .iter()
            .filter_map(|entry| entry.thread_id.as_deref())
            .collect();
        let thread_ids_json = (!thread_ids.is_empty())
            .then(|| serde_json::to_string(&thread_ids))
            .transpose()?;
        let observation_started = tracing::enabled!(target: "codex_state::log_batch_observation", tracing::Level::TRACE)
            .then(Instant::now);
        let pool = self.logs_pool().await?;
        let started = Instant::now();
        let connection_result = pool.acquire().await.map_err(anyhow::Error::from);
        crate::telemetry::record_log_phase(
            self.db_telemetry.as_deref(),
            "insert",
            "pool_acquire",
            started.elapsed(),
            &connection_result,
        );
        let mut connection = connection_result?;
        // Get the metadata slot without owning the log writer. Do not start a
        // metadata read transaction: the fence SELECT must see committed
        // deletions after we have reserved the log writer.
        let metadata = if let Some(thread_ids_json) = thread_ids_json {
            let started = Instant::now();
            let result = self.pool.acquire().await.map_err(anyhow::Error::from);
            crate::telemetry::record_log_phase(
                self.db_telemetry.as_deref(),
                "insert",
                "fence_pool_acquire",
                started.elapsed(),
                &result,
            );
            Some((result?, thread_ids_json))
        } else {
            None
        };
        let started = Instant::now();
        // Reserve the log writer before consulting the durable deletion fence.
        // Deletion releases its state transaction before purging logs, so a
        // concurrent batch is either filtered here or removed by that purge.
        let transaction_result = sqlx::Connection::begin_with(&mut *connection, "BEGIN IMMEDIATE")
            .await.map_err(anyhow::Error::from);
        crate::telemetry::record_log_phase(
            self.db_telemetry.as_deref(),
            "insert",
            "transaction_begin",
            started.elapsed(),
            &transaction_result,
        );
        let mut tx = transaction_result?;
        let deleted = if let Some((mut metadata, thread_ids_json)) = metadata {
            sqlx::query_scalar::<_, String>(
                "SELECT thread_id FROM deleted_thread_owners WHERE thread_id IN (SELECT value FROM json_each(?))",
            )
            .bind(thread_ids_json)
            .fetch_all(&mut *metadata)
            .await?
            .into_iter()
            .collect::<BTreeSet<_>>()
        } else {
            BTreeSet::new()
        };
        let admitted = entries.iter().filter(|entry| {
            entry.thread_id.as_ref().is_none_or(|id| !deleted.contains(id))
        }).collect::<Vec<_>>();
        // Eleven binds per row; cap each statement below SQLite's 32,766 limit.
        for entries in admitted.chunks(2_978) {
            let mut builder = QueryBuilder::<Sqlite>::new(
                "INSERT INTO logs (ts, ts_nanos, level, target, feedback_log_body, thread_id, process_uuid, module_path, file, line, estimated_bytes) ",
            );
            builder.push_values(entries, |mut row, entry| {
                let feedback_log_body = entry.feedback_log_body.as_ref().or(entry.message.as_ref());
                // Keep about 10 MiB of reader-visible log content per partition.
                // Both `query_logs` and `/feedback` read the persisted
                // `feedback_log_body`, while `LogEntry.message` is only a write-time
                // fallback for callers that still populate the old field.
                let estimated_bytes = feedback_log_body.map_or(0, String::len) as i64
                    + entry.level.len() as i64
                    + entry.target.len() as i64
                    + entry.module_path.as_ref().map_or(0, String::len) as i64
                    + entry.file.as_ref().map_or(0, String::len) as i64;
                row.push_bind(entry.ts)
                    .push_bind(entry.ts_nanos)
                    .push_bind(&entry.level)
                    .push_bind(&entry.target)
                    .push_bind(feedback_log_body)
                    .push_bind(&entry.thread_id)
                    .push_bind(&entry.process_uuid)
                    .push_bind(&entry.module_path)
                    .push_bind(&entry.file)
                    .push_bind(entry.line)
                    .push_bind(estimated_bytes);
            });
            let started = Instant::now();
            let insert_result = builder
                .build()
                .execute(&mut *tx)
                .await
                .map_err(anyhow::Error::from);
            crate::telemetry::record_log_phase(
                self.db_telemetry.as_deref(),
                "insert",
                "execute",
                started.elapsed(),
                &insert_result,
            );
            insert_result?;
        }
        let started = Instant::now();
        let commit_result = tx.commit().await.map_err(anyhow::Error::from);
        crate::telemetry::record_log_phase(
            self.db_telemetry.as_deref(),
            "insert",
            "commit",
            started.elapsed(),
            &commit_result,
        );
        commit_result?;
        if let Some(started) = observation_started {
            // Content-free, opt-in settlement evidence. This target is excluded
            // from the SQLite tracing exporter so observing a writer cannot
            // recursively enqueue more writer work.
            let mut counts = std::collections::BTreeMap::<&str, usize>::new();
            for entry in entries {
                if let Some(thread_id) = entry.thread_id.as_deref() {
                    *counts.entry(thread_id).or_default() += 1;
                }
            }
            for (thread_id, input_entries) in counts {
                let fenced_entries = if deleted.contains(thread_id) { input_entries } else { 0 };
                tracing::trace!(
                    target: "codex_state::log_batch_observation",
                    thread_id,
                    input_entries,
                    admitted_entries = input_entries - fenced_entries,
                    fenced_entries,
                    batch_entries = entries.len(),
                    batch_elapsed_us = started.elapsed().as_micros() as u64,
                    "log_batch_settled"
                );
            }
        }
        Ok(LogRetentionScope::from_entries(entries))
    }

    /// Run one bounded quantum, returning true only when all of its work is done.
    /// Progress is advanced only after the corresponding database work succeeds.
    pub(crate) async fn prune_log_retention(
        &self,
        scope: &mut LogRetentionScope,
    ) -> anyhow::Result<bool> {
        for _ in 0..RETENTION_STEPS_PER_PASS {
            if scope.age == AgeRetention::Pending {
                let started = Instant::now();
                let result = async {
                    let Some(cutoff) = Utc::now()
                        .checked_sub_signed(chrono::Duration::days(LOG_RETENTION_DAYS))
                        .map(|cutoff| cutoff.timestamp())
                    else {
                        return Ok(AgeRetention::Finished);
                    };
                    let id = max_log_id(self.logs_pool().await?, &LogQuery::default()).await?;
                    Ok(AgeRetention::Through { cutoff, id })
                }
                .await;
                crate::telemetry::record_log_phase(
                    self.db_telemetry.as_deref(),
                    "retention",
                    "decision",
                    started.elapsed(),
                    &result,
                );
                scope.age = result?;
            }
            if let AgeRetention::Through { cutoff, id } = scope.age {
                // Fence age work against concurrent insertion of older timestamps.
                let RetentionBatchResult::AgeRows(deleted) = self
                    .prune_log_retention_batch(RetentionDeletion::Age {
                        cutoff,
                        through_id: id,
                    })
                    .await?
                else {
                    unreachable!("age-retention result");
                };
                if deleted < RETENTION_DELETE_ROW_BATCH as u64 {
                    scope.age = AgeRetention::Finished;
                }
                continue;
            }
            if let Some(plan) = &mut scope.size_plan {
                match self.prune_log_retention_batch(RetentionDeletion::Size(plan)).await? {
                    RetentionBatchResult::SizeApplied { usage, count } => {
                        plan.next += count;
                        if plan.next == plan.candidates.len() {
                            let Some(plan) = scope.size_plan.take() else {
                                unreachable!("active size retention plan");
                            };
                            scope.complete_size_batch(plan.partition, plan.keys);
                        } else {
                            plan.usage = usage;
                        }
                    }
                    RetentionBatchResult::SizeStale => scope.size_plan = None,
                    RetentionBatchResult::AgeRows(_) => unreachable!("size-retention result"),
                }
                continue;
            }
            if let Some((partition, keys)) = scope.size_batch() {
                let started = Instant::now();
                let plan = async {
                    let pool = self.logs_pool().await?;
                    plan_log_partition_size(pool, partition, &keys).await
                }
                .await;
                crate::telemetry::record_log_phase(
                    self.db_telemetry.as_deref(),
                    "retention",
                    "decision",
                    started.elapsed(),
                    &plan,
                );
                let (usage, candidates) = plan?;
                if candidates.is_empty() {
                    scope.complete_size_batch(partition, keys);
                } else {
                    scope.size_plan = Some(SizeRetentionPlan {
                        partition, keys, usage, candidates, next: 0,
                    });
                }
                continue;
            }

            match scope.reconciliation.clone() {
                None => return Ok(true),
                Some(Reconciliation::Keys {
                    partition,
                    after,
                    through,
                }) => {
                    let started = Instant::now();
                    let result = self
                        .load_reconciliation_page(partition, after.as_deref(), through)
                        .await;
                    crate::telemetry::record_log_phase(
                        self.db_telemetry.as_deref(),
                        "retention",
                        "decision",
                        started.elapsed(),
                        &result,
                    );
                    match result? {
                        Some((mut keys, through)) => {
                            let after = keys.last().cloned();
                            match partition {
                                LogPartition::Thread => scope.thread_ids.append(&mut keys),
                                LogPartition::Process => {
                                    scope.threadless_process_uuids.append(&mut keys);
                                }
                                LogPartition::NullProcess => {
                                    unreachable!("NULL is not a keyed partition")
                                }
                            }
                            scope.reconciliation = Some(Reconciliation::Keys {
                                partition,
                                after,
                                through: Some(through),
                            });
                        }
                        None => {
                            scope.reconciliation = Some(match partition {
                                LogPartition::Thread => Reconciliation::keys(LogPartition::Process),
                                _ => Reconciliation::NullProcess,
                            });
                        }
                    }
                }
                Some(Reconciliation::NullProcess) => {
                    scope.has_threadless_null_process_uuid = true;
                    scope.reconciliation = Some(Reconciliation::Vacuum);
                }
                Some(Reconciliation::Vacuum) => {
                    // Do not spend the rest of this quantum reclaiming pages.
                    return self.reclaim_free_log_pages().await;
                }
            }
        }
        Ok(false)
    }

    async fn load_reconciliation_page(
        &self,
        partition: LogPartition,
        after: Option<&str>,
        through: Option<String>,
    ) -> anyhow::Result<Option<(BTreeSet<String>, String)>> {
        let pool = self.logs_pool().await?;
        let key = partition.key();
        let predicate = partition.predicate();
        let through = match through {
            Some(through) => through,
            None => {
                let mut query = QueryBuilder::<Sqlite>::new("SELECT ");
                query
                    .push(key)
                    .push(" FROM logs WHERE ")
                    .push(predicate)
                    .push(" ORDER BY ")
                    .push(key)
                    .push(" DESC LIMIT 1");
                let Some(through) = query
                    .build_query_scalar::<String>()
                    .fetch_optional(pool)
                    .await?
                else {
                    return Ok(None);
                };
                through
            }
        };
        // Index-seek successive distinct keys; a large single partition must
        // not turn discovery of the next partition into a scan over its rows.
        let mut page = QueryBuilder::<Sqlite>::new("WITH RECURSIVE keys(key) AS (SELECT (");
        let seek = format!("SELECT {key} FROM logs WHERE {predicate} AND {key} <= ");
        page.push(&seek).push_bind(&through);
        if let Some(after) = after {
            page.push(" AND ").push(key).push(" > ").push_bind(after);
        }
        page.push(" ORDER BY ").push(key).push(" LIMIT 1) UNION ALL SELECT (");
        page.push(&seek)
            .push_bind(&through)
            .push(" AND ")
            .push(key)
            .push(" > keys.key ORDER BY ")
            .push(key)
            .push(" LIMIT 1) FROM keys WHERE key IS NOT NULL LIMIT ")
            .push_bind(RETENTION_QUERY_KEY_BATCH as i64)
            .push(") SELECT key FROM keys WHERE key IS NOT NULL");
        let keys: BTreeSet<String> = page
            .build_query_scalar::<String>()
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();
        Ok((!keys.is_empty()).then_some((keys, through)))
    }

    async fn prune_log_retention_batch(
        &self,
        deletion: RetentionDeletion<'_>,
    ) -> anyhow::Result<RetentionBatchResult> {
        let pool = self.logs_pool().await?;
        let started = Instant::now();
        let connection_result = pool.acquire().await.map_err(anyhow::Error::from);
        crate::telemetry::record_log_phase(
            self.db_telemetry.as_deref(),
            "retention",
            "pool_acquire",
            started.elapsed(),
            &connection_result,
        );
        let mut connection = connection_result?;
        let started = Instant::now();
        // Compare the read-side retention plan under the write reservation;
        // its assumptions cannot change between this check and deletion.
        let transaction_result = sqlx::Connection::begin_with(&mut *connection, "BEGIN IMMEDIATE")
            .await
            .map_err(anyhow::Error::from);
        crate::telemetry::record_log_phase(
            self.db_telemetry.as_deref(),
            "retention",
            "transaction_begin",
            started.elapsed(),
            &transaction_result,
        );
        let mut tx = transaction_result?;
        let started = Instant::now();
        let deletion_result: anyhow::Result<RetentionBatchResult> = match deletion {
            RetentionDeletion::Age { cutoff, through_id } => sqlx::query(
                "DELETE FROM logs WHERE id IN (SELECT id FROM logs WHERE ts < ? AND id <= ? ORDER BY ts, ts_nanos, id LIMIT ?)",
            )
            .bind(cutoff)
            .bind(through_id)
            .bind(RETENTION_DELETE_ROW_BATCH)
            .execute(&mut *tx)
            .await
            .map(|result| RetentionBatchResult::AgeRows(result.rows_affected()))
            .map_err(anyhow::Error::from),
            RetentionDeletion::Size(plan) => apply_log_partition_size_plan(&mut tx, plan).await,
        };
        crate::telemetry::record_log_phase(
            self.db_telemetry.as_deref(),
            "retention",
            "deletion",
            started.elapsed(),
            &deletion_result,
        );
        let removed = deletion_result?;
        let started = Instant::now();
        let commit_result = tx.commit().await.map_err(anyhow::Error::from);
        crate::telemetry::record_log_phase(
            self.db_telemetry.as_deref(),
            "retention",
            "commit",
            started.elapsed(),
            &commit_result,
        );
        commit_result?;
        Ok(removed)
    }

    /// Return free pages to the filesystem without draining an arbitrary
    /// freelist in one pass. A later tick resumes from the current freelist.
    async fn reclaim_free_log_pages(&self) -> anyhow::Result<bool> {
        let started = Instant::now();
        let result = async {
            let pool = self.logs_pool().await?;
            let mut free_pages = log_freelist_count(pool).await?;
            for _ in 0..RETENTION_STEPS_PER_PASS {
                if free_pages == 0 {
                    return Ok(true);
                }
                sqlx::query(INCREMENTAL_VACUUM_STEP)
                    .execute(pool)
                    .await?;
                let remaining = log_freelist_count(pool).await?;
                if remaining >= free_pages {
                    // Databases without incremental auto-vacuum cannot shrink this way.
                    return Ok(true);
                }
                free_pages = remaining;
            }
            Ok(free_pages == 0)
        }
        .await;
        crate::telemetry::record_log_phase(
            self.db_telemetry.as_deref(),
            "retention",
            "vacuum",
            started.elapsed(),
            &result,
        );
        if let Err(err) = &result {
            warn!("failed to reclaim free log database pages: {err}");
        }
        result
    }

    /// Query logs with optional filters.
    pub async fn query_logs(&self, query: &LogQuery) -> anyhow::Result<Vec<LogRow>> {
        query_logs(self.logs_pool().await?, query, None).await
    }

    /// Query feedback logs for a set of threads, capped to the SQLite retention budget.
    pub async fn query_feedback_logs_for_threads(
        &self,
        thread_ids: &[&str],
    ) -> anyhow::Result<Vec<u8>> {
        if thread_ids.is_empty() {
            return Ok(Vec::new());
        }

        // The durable deletion fence takes effect before physical purge.
        // Feedback must not attach residual logs from a deleted partition.
        let thread_ids: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT requested.value FROM json_each(?) AS requested
             WHERE NOT EXISTS (
                 SELECT 1 FROM deleted_thread_owners WHERE thread_id = requested.value
             )",
        )
        .bind(sqlx::types::Json(thread_ids))
        .fetch_all(self.pool.as_ref())
        .await?;
        if thread_ids.is_empty() {
            return Ok(Vec::new());
        }

        let max_bytes = usize::try_from(LOG_PARTITION_SIZE_LIMIT_BYTES).unwrap_or(usize::MAX);
        // Use one read snapshot for process selection, pagination, and bodies.
        let mut tx = self.logs_pool().await?.begin().await?;
        let heads = sqlx::query_as::<_, FeedbackHead>(
            r#"
WITH requested_threads(key) AS MATERIALIZED (
    SELECT DISTINCT value FROM json_each(?)
),
latest_processes(key) AS MATERIALIZED (
    SELECT (
        SELECT process_uuid FROM logs
        WHERE thread_id = requested_threads.key AND process_uuid IS NOT NULL
        ORDER BY ts DESC, ts_nanos DESC, id DESC
        LIMIT 1
    ) FROM requested_threads
),
processes(key) AS (
    SELECT DISTINCT key FROM latest_processes WHERE key IS NOT NULL
),
heads(partition_key, threadless, id) AS MATERIALIZED (
    SELECT key, FALSE, (
        SELECT id FROM logs
        WHERE thread_id = requested_threads.key AND feedback_log_body IS NOT NULL
        ORDER BY ts DESC, ts_nanos DESC, id DESC
        LIMIT 1
    ) FROM requested_threads
    UNION ALL
    SELECT key, TRUE, (
        SELECT id FROM logs
        WHERE thread_id IS NULL AND process_uuid = processes.key
          AND feedback_log_body IS NOT NULL
        ORDER BY ts DESC, ts_nanos DESC, id DESC
        LIMIT 1
    ) FROM processes
)
SELECT heads.partition_key, heads.threadless, logs.ts, logs.ts_nanos, logs.id
FROM heads CROSS JOIN logs ON logs.id = heads.id
            "#,
        )
        .bind(sqlx::types::Json(&thread_ids))
        .fetch_all(&mut *tx)
        .await?;

        // Merge the partition indexes by the same global chronology as the
        // original query. Unselected partitions and older tails are not sorted
        // or loaded into memory to find the next matching page.
        let mut heap = std::collections::BinaryHeap::new();
        let mut cursors = Vec::with_capacity(heads.len());
        for head in heads {
            heap.push(((head.ts, head.ts_nanos, head.id), cursors.len()));
            cursors.push(FeedbackCursor {
                partition_key: head.partition_key,
                threadless: head.threadless,
                older: Vec::new(),
                next_page_size: 1,
                exhausted: false,
            });
        }

        let mut lines = Vec::new();
        let mut total_bytes = 0usize;
        let mut estimated_bytes = 0i64;
        'pages: while !heap.is_empty() {
            let mut ids = Vec::with_capacity(FEEDBACK_PAGE_ROWS);
            while ids.len() < FEEDBACK_PAGE_ROWS {
                let Some((key, index)) = heap.pop() else {
                    break;
                };
                ids.push(key.2);
                if let Some(next) = cursors[index].next(&mut tx, key).await? {
                    heap.push((next, index));
                }
            }

            let candidates = sqlx::query_as::<_, FeedbackBodyCandidate>(
                r#"
SELECT logs.id, length(CAST(feedback_log_body AS BLOB)) + length(CAST(level AS BLOB)) AS raw_bytes
FROM json_each(?) AS requested CROSS JOIN logs ON logs.id = requested.value
WHERE estimated_bytes <= ?
ORDER BY requested.key
                "#,
            )
            .bind(sqlx::types::Json(ids))
            .bind(LOG_PARTITION_SIZE_LIMIT_BYTES)
            .fetch_all(&mut *tx)
            .await?;

            // An individually oversized line cannot poison the prefix. Read
            // bodies in groups bounded by raw bytes as well as page length.
            let mut candidates = candidates
                .into_iter()
                .filter(|candidate| candidate.raw_bytes < LOG_PARTITION_SIZE_LIMIT_BYTES)
                .peekable();
            while candidates.peek().is_some() {
                let mut ids = Vec::new();
                let mut raw_bytes = 0i64;
                while let Some(candidate) = candidates.peek() {
                    if raw_bytes + candidate.raw_bytes > LOG_PARTITION_SIZE_LIMIT_BYTES {
                        break;
                    }
                    raw_bytes += candidate.raw_bytes;
                    ids.push(candidate.id);
                    candidates.next();
                }
                let rows = sqlx::query_as::<_, FeedbackLogRow>(
                    r#"
SELECT ts, ts_nanos, level, feedback_log_body, estimated_bytes
FROM json_each(?) AS requested CROSS JOIN logs ON logs.id = requested.value
ORDER BY requested.key
                    "#,
                )
                .bind(sqlx::types::Json(ids))
                .fetch_all(&mut *tx)
                .await?;
                for row in rows {
                    let line = format_feedback_log_line(
                        row.ts,
                        row.ts_nanos,
                        &row.level,
                        &row.feedback_log_body,
                    );
                    if line.len() > max_bytes {
                        continue;
                    }
                    if estimated_bytes.saturating_add(row.estimated_bytes)
                        > LOG_PARTITION_SIZE_LIMIT_BYTES
                        || total_bytes + line.len() > max_bytes
                    {
                        break 'pages;
                    }
                    estimated_bytes += row.estimated_bytes;
                    total_bytes += line.len();
                    lines.push(line);
                }
                if total_bytes == max_bytes {
                    break 'pages;
                }
            }
        }
        tx.commit().await?;

        let mut ordered_bytes = Vec::with_capacity(total_bytes);
        for line in lines.into_iter().rev() {
            ordered_bytes.extend_from_slice(line.as_bytes());
        }
        Ok(ordered_bytes)
    }

    /// Return the max log id matching optional filters.
    pub async fn max_log_id(&self, query: &LogQuery) -> anyhow::Result<i64> {
        max_log_id(self.logs_pool().await?, query).await
    }
}

/// Enforce independent byte/ordinary-row caps for thread, threadless process,
/// and threadless NULL-process partitions. Phase records count for bytes and
/// age but are exempt from the ordinary row cap.
async fn load_partition_usage(
    connection: &mut SqliteConnection,
    partition: LogPartition,
    keys: &[String],
) -> anyhow::Result<Vec<PartitionUsage>> {
    let mut query = QueryBuilder::<Sqlite>::new(
        "SELECT partition_key, generation, revision, estimated_bytes, ordinary_rows \
         FROM log_partition_usage WHERE kind = ",
    );
    query.push_bind(partition.kind());
    if partition != LogPartition::NullProcess {
        query.push(" AND partition_key IN (SELECT value FROM json_each(")
            .push_bind(sqlx::types::Json(keys))
            .push("))");
    }
    query.push(" ORDER BY partition_key");
    Ok(query.build_query_as().fetch_all(connection).await?)
}

async fn plan_log_partition_size(
    pool: &SqlitePool,
    partition: LogPartition,
    keys: &[String],
) -> anyhow::Result<(Vec<PartitionUsage>, Vec<i64>)> {
    // WAL planning does not reserve the writer. Pin usage and ranking to the
    // same snapshot and carry only ordered IDs to the write quanta.
    let mut tx = pool.begin().await?;
    let usage = load_partition_usage(&mut tx, partition, keys).await?;
    let over_limit = usage.iter()
        .filter(|row| row.estimated_bytes > LOG_PARTITION_SIZE_LIMIT_BYTES
            || row.ordinary_rows > LOG_PARTITION_ROW_LIMIT)
        .map(|row| row.partition_key.as_str())
        .collect::<Vec<_>>();
    if over_limit.is_empty() {
        tx.commit().await?;
        return Ok((usage, Vec::new()));
    }

    let key = partition.key();
    let mut query = QueryBuilder::<Sqlite>::new(r#"
WITH ranked AS (
    SELECT id, ts, ts_nanos, target, estimated_bytes,
        SUM(CASE WHEN estimated_bytes <= "#);
    query
        .push_bind(LOG_PARTITION_SIZE_LIMIT_BYTES)
        .push(r#" THEN estimated_bytes ELSE 0 END) OVER chronology AS kept_bytes,
        SUM(target != 'codex_core::tools::execution_phase' AND estimated_bytes <= "#)
        .push_bind(LOG_PARTITION_SIZE_LIMIT_BYTES)
        .push(r#") OVER chronology AS kept_ordinary_rows
    FROM logs
    WHERE "#)
        .push(partition.predicate());
    if partition != LogPartition::NullProcess {
        query.push(" AND ").push(key).push(" IN (SELECT value FROM json_each(")
            .push_bind(sqlx::types::Json(&over_limit))
            .push("))");
    }
    query
        .push(" WINDOW chronology AS (PARTITION BY ")
        .push(key)
        .push(" ORDER BY ts DESC, ts_nanos DESC, id DESC)")
        .push(r#"
)
SELECT id FROM ranked WHERE estimated_bytes > "#)
        .push_bind(LOG_PARTITION_SIZE_LIMIT_BYTES)
        .push(" OR kept_bytes > ")
        .push_bind(LOG_PARTITION_SIZE_LIMIT_BYTES)
        .push(" OR (target != 'codex_core::tools::execution_phase' AND kept_ordinary_rows > ")
        .push_bind(LOG_PARTITION_ROW_LIMIT)
        .push(") ORDER BY ts ASC, ts_nanos ASC, id ASC");
    let candidates = query.build_query_scalar().fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok((usage, candidates))
}

async fn apply_log_partition_size_plan(
    tx: &mut SqliteConnection,
    plan: &SizeRetentionPlan,
) -> anyhow::Result<RetentionBatchResult> {
    if load_partition_usage(tx, plan.partition, &plan.keys).await? != plan.usage {
        return Ok(RetentionBatchResult::SizeStale);
    }
    let end = plan.candidates.len().min(plan.next + RETENTION_DELETE_ROW_BATCH as usize);
    let candidates = &plan.candidates[plan.next..end];
    // Every remaining candidate is newer than these deletions. Its byte
    // and ordinary-row prefixes therefore stay exactly the same. Older
    // survivors can only see decreased usage, so none becomes a candidate.
    let result = sqlx::query("DELETE FROM logs WHERE id IN (SELECT value FROM json_each(?))")
        .bind(sqlx::types::Json(candidates))
        .execute(&mut *tx)
        .await?;
    anyhow::ensure!(result.rows_affected() == candidates.len() as u64,
        "size retention plan lost rows under the writer reservation");
    let usage = if end == plan.candidates.len() {
        Vec::new()
    } else {
        load_partition_usage(tx, plan.partition, &plan.keys).await?
    };
    Ok(RetentionBatchResult::SizeApplied { usage, count: candidates.len() })
}

/// Read-only access to an existing logs database, without initializing other stores.
pub struct LogReader {
    pool: SqlitePool,
}

impl LogReader {
    pub async fn open(path: &Path) -> anyhow::Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .disable_statement_logging();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        Ok(Self { pool })
    }

    pub async fn query_logs(&self, query: &LogQuery) -> anyhow::Result<Vec<LogRow>> {
        query_logs(&self.pool, query, None).await
    }

    /// Query a fixed ID interval without changing the caller's filters.
    pub async fn query_logs_through(
        &self,
        query: &LogQuery,
        through_id: i64,
    ) -> anyhow::Result<Vec<LogRow>> {
        query_logs(&self.pool, query, Some(through_id)).await
    }

    pub async fn max_log_id(&self, query: &LogQuery) -> anyhow::Result<i64> {
        max_log_id(&self.pool, query).await
    }
}

async fn query_logs(
    pool: &SqlitePool,
    query: &LogQuery,
    through_id: Option<i64>,
) -> anyhow::Result<Vec<LogRow>> {
    let mut builder = QueryBuilder::<Sqlite>::new(
        "SELECT id, ts, ts_nanos, level, target, feedback_log_body AS message, thread_id, process_uuid, file, line FROM logs WHERE 1 = 1",
    );
    push_log_filters(&mut builder, query);
    if let Some(through_id) = through_id {
        builder.push(" AND id <= ").push_bind(through_id);
    }
    if query.descending {
        builder.push(" ORDER BY id DESC");
    } else {
        builder.push(" ORDER BY id ASC");
    }
    if let Some(limit) = query.limit {
        let limit = i64::try_from(limit)
            .map_err(|_| anyhow::anyhow!("log query limit exceeds the SQLite integer range"))?;
        builder.push(" LIMIT ").push_bind(limit);
    }

    let rows = builder.build_query_as::<LogRow>().fetch_all(pool).await?;
    Ok(rows)
}

async fn log_freelist_count(pool: &SqlitePool) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar::<_, i64>("PRAGMA freelist_count")
        .fetch_one(pool)
        .await?)
}

async fn max_log_id(pool: &SqlitePool, query: &LogQuery) -> anyhow::Result<i64> {
    let mut builder = QueryBuilder::<Sqlite>::new("SELECT MAX(id) AS max_id FROM logs WHERE 1 = 1");
    push_log_filters(&mut builder, query);
    let row = builder.build().fetch_one(pool).await?;
    let max_id: Option<i64> = row.try_get("max_id")?;
    Ok(max_id.unwrap_or(0))
}

const FEEDBACK_PAGE_ROWS: usize = 64;
type FeedbackKey = (i64, i64, i64); // ts, ts_nanos, id

#[derive(sqlx::FromRow)]
struct FeedbackHead {
    partition_key: String,
    threadless: bool,
    ts: i64,
    ts_nanos: i64,
    id: i64,
}

struct FeedbackCursor {
    partition_key: String,
    threadless: bool,
    older: Vec<FeedbackKey>,
    next_page_size: usize,
    exhausted: bool,
}

impl FeedbackCursor {
    async fn next(
        &mut self,
        tx: &mut SqliteConnection,
        before: FeedbackKey,
    ) -> anyhow::Result<Option<FeedbackKey>> {
        if self.older.is_empty() && !self.exhausted {
            let sql = if self.threadless {
                r#"
SELECT ts, ts_nanos, id FROM logs
WHERE thread_id IS NULL AND process_uuid = ? AND feedback_log_body IS NOT NULL
  AND (ts, ts_nanos, id) < (?, ?, ?)
ORDER BY ts DESC, ts_nanos DESC, id DESC LIMIT ?
                "#
            } else {
                r#"
SELECT ts, ts_nanos, id FROM logs
WHERE thread_id = ? AND feedback_log_body IS NOT NULL
  AND (ts, ts_nanos, id) < (?, ?, ?)
ORDER BY ts DESC, ts_nanos DESC, id DESC LIMIT ?
                "#
            };
            self.older = sqlx::query_as::<_, FeedbackKey>(sql)
                .bind(&self.partition_key)
                .bind(before.0)
                .bind(before.1)
                .bind(before.2)
                .bind(self.next_page_size as i64)
                .fetch_all(tx)
                .await?;
            self.exhausted = self.older.len() < self.next_page_size;
            // Grow only for partitions actually consumed by the merge.
            self.next_page_size = (self.next_page_size * 2).min(FEEDBACK_PAGE_ROWS);
            self.older.reverse();
        }
        Ok(self.older.pop())
    }
}

#[derive(sqlx::FromRow)]
struct FeedbackBodyCandidate {
    id: i64,
    raw_bytes: i64,
}

#[derive(sqlx::FromRow)]
struct FeedbackLogRow {
    ts: i64,
    ts_nanos: i64,
    level: String,
    feedback_log_body: String,
    estimated_bytes: i64,
}

fn format_feedback_log_line(
    ts: i64,
    ts_nanos: i64,
    level: &str,
    feedback_log_body: &str,
) -> String {
    let nanos = u32::try_from(ts_nanos).unwrap_or(0);
    let timestamp = match DateTime::<Utc>::from_timestamp(ts, nanos) {
        Some(dt) => dt.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        None => format!("{ts}.{ts_nanos:09}Z"),
    };
    let mut line = format!("{timestamp} {level:>5} {feedback_log_body}");
    if !line.ends_with('\n') {
        line.push('\n');
    }
    line
}

fn push_log_filters(builder: &mut QueryBuilder<Sqlite>, query: &LogQuery) {
    if !query.levels_upper.is_empty() {
        builder.push(" AND UPPER(level) IN (");
        {
            let mut separated = builder.separated(", ");
            for level_upper in &query.levels_upper {
                separated.push_bind(level_upper.as_str());
            }
        }
        builder.push(")");
    }
    for (seconds, nanos, operator) in [
        (query.from_ts, query.from_ts_nanos, ">="),
        (query.to_ts, query.to_ts_nanos, "<="),
    ] {
        if let Some(seconds) = seconds {
            if let Some(nanos) = nanos {
                builder.push(" AND (ts, ts_nanos) ").push(operator).push(" (")
                    .push_bind(seconds).push(", ").push_bind(nanos).push(")");
            } else {
                builder.push(" AND ts ").push(operator).push(" ").push_bind(seconds);
            }
        }
    }
    push_like_filters(builder, "module_path", &query.module_like);
    push_like_filters(builder, "file", &query.file_like);
    let has_thread_filter = !query.thread_ids.is_empty() || query.include_threadless;
    if has_thread_filter {
        builder.push(" AND (");
        if !query.thread_ids.is_empty() {
            // IN is flat: an OR per thread reaches SQLite's expression-depth
            // limit well before its supported bind-parameter limit.
            builder.push("thread_id IN (SELECT value FROM json_each(");
            builder.push_bind(sqlx::types::Json(query.thread_ids.clone()));
            builder.push("))");
        }
        if query.include_threadless {
            if !query.thread_ids.is_empty() {
                builder.push(" OR ");
            }
            builder.push("thread_id IS NULL");
        }
        builder.push(")");
    }
    if let Some(after_id) = query.after_id {
        builder.push(" AND id > ").push_bind(after_id);
    }
    if let Some(search) = query.search.as_ref() {
        builder.push(" AND INSTR(COALESCE(feedback_log_body, ''), ");
        builder.push_bind(search.as_str());
        builder.push(") > 0");
    }
}

fn push_like_filters(builder: &mut QueryBuilder<Sqlite>, column: &str, filters: &[String]) {
    if filters.is_empty() {
        return;
    }
    let patterns = filters
        .iter()
        .map(|filter| {
            format!(
                "%{}%",
                filter
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            )
        })
        .collect::<BTreeSet<_>>();
    builder
        .push(" AND EXISTS (SELECT 1 FROM json_each(")
        .push_bind(sqlx::types::Json(patterns))
        .push(") AS pattern WHERE ")
        .push(column)
        .push(" LIKE pattern.value ESCAPE '\\')");
}

