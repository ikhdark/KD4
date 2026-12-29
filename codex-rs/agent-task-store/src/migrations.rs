//! Runs the embedded migrations of the task database under one cross-process owner.

use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use sqlx::SqliteConnection;
use sqlx::SqlitePool;
use sqlx::migrate::Migrator;

use crate::StoreResult;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");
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

async fn migrate_locked(connection: &mut SqliteConnection) -> StoreResult<()> {
    let has_ledger = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = '_sqlx_migrations')",
    )
    .fetch_one(&mut *connection)
    .await?;
    MIGRATOR.run_direct(None, &mut *connection, false).await?;
    if !has_ledger {
        // Migration 44 archives data that a new database never had.
        sqlx::query("DROP TABLE IF EXISTS migration_44_data").execute(&mut *connection).await?;
    }
    Ok(())
}
