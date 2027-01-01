//! Owns opening a SQLite pool with its settings, startup retry, migration.

use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context as _;
use log::LevelFilter;
use sqlx::ConnectOptions;
use sqlx::SqlitePool;
use sqlx::migrate::Migrator;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::sqlite::SqliteSynchronous;

use crate::migrations::migrate_tolerating_concurrent_initializers;
use crate::telemetry::DbKind;
use super::database_files::LOGS_DB;
use super::database_files::RuntimeDbSpec;
use super::database_files::STATE_DB;
use super::recovery::sqlite_error_detail_is_lock;
use super::recovery;

pub(super) async fn close_sqlite_pools(pools: &[&SqlitePool]) {
    for pool in pools {
        pool.close().await;
    }
}

fn base_sqlite_options(path: &Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(5))
        .log_statements(LevelFilter::Off)
}

pub(super) async fn open_state_sqlite(
    path: &Path,
    migrator: &Migrator,
    initialization: &mut recovery::Initialization,
) -> anyhow::Result<SqlitePool> {
    // New state DBs should use incremental auto-vacuum, but retrofitting an
    // existing DB requires a full VACUUM. Do not attempt that during process
    // startup: it is maintenance work that can contend with foreground writers.
    open_sqlite(path, migrator, initialization, STATE_DB).await
}

pub(super) async fn open_logs_sqlite(
    path: &Path,
    migrator: &Migrator,
    initialization: &mut recovery::Initialization,
) -> anyhow::Result<SqlitePool> {
    open_sqlite(path, migrator, initialization, LOGS_DB).await
}

// The budget limits retry admission, not the duration of an admitted SQLite operation.
async fn wait_for_sqlite_startup_retry(started: Instant) -> bool {
    let deadline = started + Duration::from_secs(5);
    let now = Instant::now();
    if now >= deadline {
        return false;
    }

    let retry_at = deadline.min(now + Duration::from_millis(25));
    tokio::time::sleep_until(tokio::time::Instant::from_std(retry_at)).await;
    Instant::now() < deadline
}

/// Connect a SQLite pool using the shared bounded retry for startup PRAGMA contention.
pub async fn connect_sqlite_pool_with_retry(
    options: SqliteConnectOptions,
    max_connections: u32,
    started: Instant,
) -> anyhow::Result<SqlitePool> {
    // Initial WAL/auto-vacuum pragmas can report SQLITE_BUSY before SQLite's
    // busy handler takes effect when another process creates the same database.
    loop {
        let result = SqlitePoolOptions::new()
            .max_connections(max_connections)
            // An idle connection's worker is an in-process thread that the
            // on-release ping already found alive with an empty command queue,
            // and nothing can send to it while idle. A dead worker still fails
            // its first command with WorkerCrashed and is discarded on release.
            .test_before_acquire(false)
            .connect_with(options.clone())
            .await;
        match result {
            Ok(pool) => return Ok(pool),
            Err(error) => {
                if !sqlite_error_detail_is_lock(&error.to_string())
                    || !wait_for_sqlite_startup_retry(started).await
                {
                    return Err(error.into());
                }
            }
        }
    }
}

pub(super) async fn open_sqlite(
    path: &Path,
    migrator: &Migrator,
    initialization: &mut recovery::Initialization,
    spec: RuntimeDbSpec,
) -> anyhow::Result<SqlitePool> {
    let started = Instant::now();
    initialization.resume_pending(path).await?;
    let pool_result = open_runtime_sqlite_pool(path, started).await;
    crate::telemetry::record_init_result(
        spec.kind,
        spec.open_phase,
        started.elapsed(),
        &pool_result,
    );
    let pool = pool_result
        .map_err(|source| recovery::RuntimeDbInitError::new(spec.label, "open", path, source))?;
    let started = Instant::now();
    let pool_ref = &pool;
    let migrate_result = migrate_tolerating_concurrent_initializers(pool_ref, move || async move {
        if matches!(spec.kind, DbKind::State) {
            crate::migrations::run_state_migrations(pool_ref, migrator).await?;
        } else {
            migrator.run(pool_ref).await.map_err(anyhow::Error::from)?;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await;
    crate::telemetry::record_init_result(
        spec.kind,
        spec.migrate_phase,
        started.elapsed(),
        &migrate_result,
    );
    if let Err(source) = migrate_result {
        pool.close().await;
        return Err(recovery::RuntimeDbInitError::new(spec.label, "migrate", path, source).into());
    }
    Ok(pool)
}

async fn open_runtime_sqlite_pool(path: &Path, started: Instant) -> anyhow::Result<SqlitePool> {
    let options = base_sqlite_options(path);
    loop {
        let pool = connect_sqlite_pool_with_retry(options.clone(), 5, started).await?;
        // The pool has one connection and is not published until initialization
        // completes. Durable settings belong here, not on every lazy connection.
        let initialized: anyhow::Result<()> = async {
            let mut connection = pool.acquire().await?;
            let empty = sqlx::query_scalar::<_, bool>(
                "SELECT NOT EXISTS (SELECT 1 FROM sqlite_schema)",
            )
            .fetch_one(&mut *connection)
            .await?;
            if empty {
                // A header left by interrupted initialization is not a schema.
                // Set auto-vacuum before WAL writes the first database page.
                let mode: i64 = sqlx::query_scalar("PRAGMA auto_vacuum")
                    .fetch_one(&mut *connection)
                    .await?;
                if mode == 0 {
                    sqlx::query("PRAGMA auto_vacuum = INCREMENTAL")
                        .execute(&mut *connection)
                        .await?;
                }
                sqlx::query("PRAGMA journal_mode = WAL")
                    .execute(&mut *connection)
                    .await?;
            }
            let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
                .fetch_one(&mut *connection)
                .await?;
            let (synchronous, pragma) = if journal == "delete" {
                (SqliteSynchronous::Extra, "PRAGMA synchronous = EXTRA")
            } else {
                (SqliteSynchronous::Normal, "PRAGMA synchronous = NORMAL")
            };
            sqlx::query(pragma).execute(&mut *connection).await?;
            // Match lazy connections without repeating journal/vacuum setters.
            pool.set_connect_options(options.clone().synchronous(synchronous));
            connection.return_to_pool().await;
            Ok(())
        }
        .await;
        match initialized {
            Ok(()) => return Ok(pool),
            Err(error) => {
                // Release every worker before retrying, and preserve the actual
                // initialization error rather than an after_connect timeout.
                pool.close().await;
                if !sqlite_error_detail_is_lock(&error.to_string())
                    || !wait_for_sqlite_startup_retry(started).await
                {
                    return Err(error);
                }
            }
        }
    }
}

/// Read one text value of an existing database before this process may change it.
/// Returns `None` when there is no such file, when it is damaged or lacks the column, or when
/// `exists` is false.
/// Any other failure is an error, never a guess.
pub(super) async fn read_existing(
    path: &Path,
    exists: &'static str,
    value: &'static str,
) -> anyhow::Result<Option<Option<String>>> {
    match tokio::fs::metadata(path).await {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let mut found = read_existing_as(path, exists, value, /*read_only*/ true).await;
    // A read-only connection cannot roll back a transaction that a crash interrupted.
    if found.as_ref().is_err_and(|error| !recovery::sqlite_content_error(error)) {
        found = read_existing_as(path, exists, value, /*read_only*/ false).await;
    }
    match found {
        Err(error) if recovery::sqlite_content_error(&error) => Ok(None),
        found => found.with_context(|| format!("cannot inspect {}", path.display())),
    }
}

async fn read_existing_as(
    path: &Path,
    exists: &'static str,
    value: &'static str,
    read_only: bool,
) -> anyhow::Result<Option<Option<String>>> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .read_only(read_only)
        .busy_timeout(Duration::from_secs(5))
        .log_statements(LevelFilter::Off);
    let pool = SqlitePoolOptions::new().max_connections(1).connect_with(options).await?;
    let found = async {
        if !sqlx::query_scalar::<_, bool>(exists).fetch_one(&pool).await? {
            return Ok(None);
        }
        let row = sqlx::query_scalar::<_, Option<String>>(value).fetch_optional(&pool).await?;
        Ok(Some(row.flatten()))
    }
    .await;
    pool.close().await;
    found
}

pub(crate) async fn open_read_only_state_pool(path: &Path) -> anyhow::Result<SqlitePool> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .read_only(true)
        .log_statements(LevelFilter::Off);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await?;
    Ok(pool)
}

/// Run SQLite's built-in integrity check against an existing database file.
pub async fn sqlite_integrity_check(path: &Path) -> anyhow::Result<Vec<String>> {
    let pool = open_read_only_state_pool(path).await?;
    let rows = sqlx::query_scalar::<_, String>("PRAGMA integrity_check")
        .fetch_all(&pool)
        .await?;
    pool.close().await;
    Ok(rows)
}
