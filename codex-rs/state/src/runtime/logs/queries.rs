use super::LOG_PARTITION_SIZE_LIMIT_BYTES;
use crate::LogQuery;
use crate::LogRow;
use crate::runtime::StateRuntime;
use chrono::DateTime;
use chrono::Utc;
use sqlx::ConnectOptions;
use sqlx::QueryBuilder;
use sqlx::Row;
use sqlx::Sqlite;
use sqlx::SqliteConnection;
use sqlx::SqlitePool;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::sqlite::SqlitePoolOptions;
use std::collections::BTreeSet;
use std::path::Path;

impl StateRuntime {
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

pub(super) async fn max_log_id(pool: &SqlitePool, query: &LogQuery) -> anyhow::Result<i64> {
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
