use crate::LogQuery;
use crate::LogRow;
use crate::runtime::StateRuntime;
use sqlx::ConnectOptions;
use sqlx::QueryBuilder;
use sqlx::Row;
use sqlx::Sqlite;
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
