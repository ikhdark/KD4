use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use sqlx::SqliteConnection;
use sqlx::SqlitePool;
use sqlx::migrate::Migrate;
use sqlx::migrate::Migrator;

use crate::StoreError;
use crate::StoreResult;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");
const LEGACY_ATTEMPTS: &str = include_str!("../migrations/0019_repeated_legacy_turns.sql");
const LEGACY_REVISIONS: &str = include_str!("../migrations/0026_task_state_revision.sql");
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(50);

async fn acquire_owner(database_path: &Path, timeout: Duration) -> io::Result<File> {
    // Resolve directory junctions and file symlinks before deriving the sidecar.
    // Never truncate or unlink it: other initializers must lock the same file.
    let canonical_path = tokio::fs::canonicalize(database_path).await?;
    let file = tokio::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(canonical_path.with_added_extension("migration-lock"))
        .await?
        .into_std()
        .await;
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {
                let remaining = timeout.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for task database migration ownership",
                    ));
                }
                tokio::time::sleep(remaining.min(LOCK_RETRY_INTERVAL)).await;
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

pub(super) async fn run(pool: &SqlitePool, database_path: &Path, timeout: Duration) -> StoreResult<()> {
    // SQLite's SQLx lock is a no-op; the ledger must not be read until we own
    // migration, including the non-transactional scripts and their ledger writes.
    let owner = acquire_owner(database_path, timeout).await?;
    let pool = pool.clone();
    // A cancelled opener must not release the file lock while an SQLx worker
    // can still execute an already-submitted script. Once started, this owner
    // runs independently of caller cancellation and of its async runtime.
    tokio::task::spawn_blocking(move || {
        let _owner = owner;
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?
            .block_on(async move {
                let mut connection = pool.acquire().await?;
                let result = migrate_locked(&mut connection).await;
                if result.is_err() {
                    // In particular, a failed no-transaction migration can
                    // leave SQLx's connection inside a raw SQLite transaction.
                    let _ = connection.close().await;
                } else {
                    connection.return_to_pool().await;
                }
                result
            })
    })
    .await
    .map_err(io::Error::other)?
}

// SQLite omits the final semicolon in sqlite_schema and may have recorded the
// schema from a checkout with a different newline convention.
fn normalized_ddl(sql: &str) -> String {
    sql.trim().trim_end_matches(';').replace("\r\n", "\n")
}

fn shipped_ddl<'a>(migration: &'a str, start: &str, end: &str) -> StoreResult<&'a str> {
    migration
        .find(start)
        .and_then(|offset| migration[offset..].split_once(end))
        .map(|(ddl, _)| ddl)
        .ok_or_else(|| StoreError::CorruptData("missing embedded legacy task-store DDL".into()))
}

async fn migrate_locked(connection: &mut SqliteConnection) -> StoreResult<()> {
    let has_ledger = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = '_sqlx_migrations')",
    )
    .fetch_one(&mut *connection)
    .await?;
    let latest = if has_ledger {
        sqlx::query_scalar::<_, Option<i64>>("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(&mut *connection)
            .await?
    } else {
        None
    };
    if let Some(version @ 26..=34) = latest {
        restore_legacy_attempt_triggers(connection, version).await?;
    }
    if latest.is_none_or(|version| version < 44) {
        // Earlier versions include non-transactional scripts. Only wrap the
        // data transfer, schema removal and version 44 ledger entry together.
        MIGRATOR.run_direct(Some(43), &mut *connection, false).await?;
        let mut tx = sqlx::Connection::begin_with(&mut *connection, "BEGIN IMMEDIATE").await?;
        MIGRATOR.run_direct(Some(44), &mut *tx, false).await?;
        if !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM migration_44_data)")
            .fetch_one(&mut *tx).await?
        {
            sqlx::query("DROP TABLE migration_44_data").execute(&mut *tx).await?;
        }
        tx.commit().await?;
    }
    MIGRATOR.run_direct(None, connection, false).await?;
    Ok(())
}

async fn restore_legacy_attempt_triggers(
    connection: &mut SqliteConnection,
    latest: i64,
) -> StoreResult<()> {

    // The legacy migration 19 table rebuild removes all three 26 attempt
    // triggers in one transaction. After 32, external validation-call triggers
    // reference attempts and prevent that stale rename, so the root revision
    // triggers must still be present when the ledger has reached 32.
    let mut tx = sqlx::Connection::begin_with(connection, "BEGIN IMMEDIATE").await?;
    let objects: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, sql FROM sqlite_schema WHERE sql IS NOT NULL AND
         (tbl_name = 'attempts' OR name IN (
             'task_revision_attempts_insert', 'task_revision_attempts_update',
             'task_revision_attempts_delete'))",
    )
    .fetch_all(&mut *tx)
    .await?;
    let lookup = |name: &str| {
        objects
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, sql)| sql.as_str())
    };
    let global_count = [
        "task_revision_attempts_insert",
        "task_revision_attempts_update",
        "task_revision_attempts_delete",
    ]
    .into_iter()
    .filter(|name| lookup(name).is_some())
    .count();
    if global_count == 3 {
        tx.rollback().await?;
        return Ok(());
    }

    // Use SQLx itself to validate every recorded checksum and the dirty flag
    // without applying anything. Also require an unbroken legacy ledger.
    MIGRATOR.run_direct(Some(0), &mut *tx, false).await?;
    let applied = tx.list_applied_migrations(&MIGRATOR.table_name).await?;
    let contiguous = applied
        .iter()
        .map(|migration| migration.version)
        .eq(1..=latest);
    let attempts = shipped_ddl(LEGACY_ATTEMPTS, "CREATE TABLE attempts_expanded", ";")?;
    let expected_attempts = normalized_ddl(&attempts.replacen(
        "CREATE TABLE attempts_expanded",
        "CREATE TABLE \"attempts\"",
        1,
    ));
    let immutable = shipped_ddl(
        LEGACY_ATTEMPTS,
        "CREATE TRIGGER attempts_amendment_immutable",
        "COMMIT;",
    )?;
    let index = shipped_ddl(
        LEGACY_ATTEMPTS,
        "CREATE INDEX attempts_assignment_ordinal_idx",
        ";",
    )?;
    let matches_ddl = |name: &str, expected: &str| {
        lookup(name).is_some_and(|recorded| normalized_ddl(recorded) == normalized_ddl(expected))
    };
    let root_count = [
        "root_task_revision_attempts_insert",
        "root_task_revision_attempts_update",
        "root_task_revision_attempts_delete",
    ]
    .into_iter()
    .filter(|name| lookup(name).is_some())
    .count();
    let has_revision = sqlx::query_scalar::<_, bool>(
        "SELECT COUNT(*) = 1 AND COALESCE(MAX(id = 1 AND typeof(revision) = 'integer'), 0)
         FROM task_state_revision",
    )
    .fetch_one(&mut *tx)
    .await?;
    let expected_root_count = if latest >= 32 { 3 } else { 0 };
    if !contiguous
        || global_count != 0
        || root_count != expected_root_count
        || !matches_ddl("attempts", &expected_attempts)
        || !matches_ddl("attempts_amendment_immutable", immutable)
        || !matches_ddl("attempts_assignment_ordinal_idx", index)
        || !has_revision
    {
        return Err(StoreError::CorruptData(
            "missing task revision attempt triggers without the recognized migration 19 replay state"
                .into(),
        ));
    }

    let triggers = shipped_ddl(
        LEGACY_REVISIONS,
        "CREATE TRIGGER task_revision_attempts_insert",
        "CREATE TRIGGER task_revision_receipts_insert",
    )?;
    sqlx::raw_sql(triggers).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}
