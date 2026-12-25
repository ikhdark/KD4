//! Inserts a log batch behind the thread deletion fence.

use super::*;
use crate::LogEntry;
use crate::telemetry::LogOperation;
use crate::telemetry::LogPhase;
use std::collections::BTreeSet;

mod queries;
mod retention;

pub use queries::LogReader;
pub(crate) use retention::LogRetentionScope;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

impl StateRuntime {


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
        let pool = &self.logs_pool;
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

}
