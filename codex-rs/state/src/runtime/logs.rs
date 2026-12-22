use super::*;
use crate::LogEntry;
use crate::LogQuery;
use crate::telemetry::LogOperation;
use crate::telemetry::LogPhase;
use crate::telemetry::LogRetentionEvent;
use std::collections::BTreeSet;

mod queries;

pub use queries::LogReader;
use queries::max_log_id;

// "Partition" is the retained-log-content bucket we cap at 10 MiB:
// - one bucket per non-null thread_id
// - one bucket per threadless (thread_id IS NULL) non-null process_uuid
// - one bucket for threadless rows with process_uuid IS NULL
// This budget tracks each row's persisted rendered log body plus non-body
// metadata, rather than the exact sum of all persisted SQLite column bytes.
const LOG_PARTITION_SIZE_LIMIT_BYTES: i64 = 10 * 1024 * 1024;
const LOG_PARTITION_ROW_LIMIT: i64 = 1_000;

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

impl StateRuntime {
    pub(crate) fn record_log_retention_event(&self, event: LogRetentionEvent) {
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
            LogOperation::Insert,
            LogPhase::PoolAcquire,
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
                LogOperation::Insert,
                LogPhase::FencePoolAcquire,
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
            LogOperation::Insert,
            LogPhase::TransactionBegin,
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
                // `query_logs` reads the persisted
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
                LogOperation::Insert,
                LogPhase::Execute,
                started.elapsed(),
                &insert_result,
            );
            insert_result?;
        }
        let started = Instant::now();
        let commit_result = tx.commit().await.map_err(anyhow::Error::from);
        crate::telemetry::record_log_phase(
            self.db_telemetry.as_deref(),
            LogOperation::Insert,
            LogPhase::Commit,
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
                    LogOperation::Retention,
                    LogPhase::Decision,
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
                    LogOperation::Retention,
                    LogPhase::Decision,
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
                        LogOperation::Retention,
                        LogPhase::Decision,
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
            LogOperation::Retention,
            LogPhase::PoolAcquire,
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
            LogOperation::Retention,
            LogPhase::TransactionBegin,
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
            LogOperation::Retention,
            LogPhase::Deletion,
            started.elapsed(),
            &deletion_result,
        );
        let removed = deletion_result?;
        let started = Instant::now();
        let commit_result = tx.commit().await.map_err(anyhow::Error::from);
        crate::telemetry::record_log_phase(
            self.db_telemetry.as_deref(),
            LogOperation::Retention,
            LogPhase::Commit,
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
            LogOperation::Retention,
            LogPhase::Vacuum,
            started.elapsed(),
            &result,
        );
        if let Err(err) = &result {
            warn!("failed to reclaim free log database pages: {err}");
        }
        result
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

async fn log_freelist_count(pool: &SqlitePool) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar::<_, i64>("PRAGMA freelist_count")
        .fetch_one(pool)
        .await?)
}

