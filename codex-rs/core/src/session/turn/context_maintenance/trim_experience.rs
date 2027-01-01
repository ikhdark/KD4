//! Owns the stored shares of retired text that returned, for all threads of a KD4 home.
//!
//! The file holds identifiers and numbers, no text. It is an aid: if it cannot be
//! read or written, the estimate starts from its prior and the turn goes on.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use sqlx::ConnectOptions;
use sqlx::Connection;
use sqlx::SqliteConnection;
use sqlx::sqlite::SqliteConnectOptions;

/// `codex_rollout` exempts this name when it looks for loose rollouts in a home.
const DATABASE: &str = "trim-experience-v1.sqlite";
/// Enough to outweigh the prior, and few enough to follow another build or model.
const RECENT_TRIMS: i64 = 64;
/// Another thread may be writing. Waiting longer is worth less than the estimate.
const BUSY: Duration = Duration::from_millis(250);
const LIMIT: Duration = Duration::from_secs(1);

fn location(sqlite_home: &Path) -> PathBuf {
    sqlite_home.join(DATABASE)
}

fn options(sqlite_home: &Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(location(sqlite_home))
        .busy_timeout(BUSY)
        .disable_statement_logging()
}

/// What the latest trims of other threads saw return, newest first.
pub(super) async fn shares_of_others(sqlite_home: &Path, thread_id: &str) -> Vec<f64> {
    if !tokio::fs::try_exists(location(sqlite_home)).await.unwrap_or(false) {
        return Vec::new();
    }
    let read = async {
        let mut db = options(sqlite_home).read_only(true).connect().await?;
        let shares = sqlx::query_scalar(
            "SELECT share FROM trims WHERE thread_id <> ? ORDER BY rowid DESC LIMIT ?",
        )
        .bind(thread_id)
        .bind(RECENT_TRIMS)
        .fetch_all(&mut db)
        .await?;
        db.close().await?;
        Ok::<Vec<f64>, sqlx::Error>(shares)
    };
    match tokio::time::timeout(LIMIT, read).await {
        Ok(Ok(shares)) => shares,
        Ok(Err(error)) => {
            tracing::debug!(%error, "could not read earlier trims");
            Vec::new()
        }
        Err(_) => Vec::new(),
    }
}

async fn write(db: &mut SqliteConnection, thread_id: &str, event_id: &str, share: f64) -> sqlx::Result<()> {
    // Serialize the first open across threads and processes.
    let mut transaction = db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS trims(
            event_id TEXT PRIMARY KEY NOT NULL, thread_id TEXT NOT NULL,
            share REAL NOT NULL, recorded_at INTEGER NOT NULL DEFAULT(unixepoch()))",
    )
    .execute(&mut *transaction)
    .await?;
    // A later turn can show more of the same retired text.
    sqlx::query(
        "INSERT INTO trims(event_id, thread_id, share) VALUES(?, ?, ?)
         ON CONFLICT(event_id) DO UPDATE SET share = excluded.share",
    )
    .bind(event_id)
    .bind(thread_id)
    .bind(share)
    .execute(&mut *transaction)
    .await?;
    sqlx::query("DELETE FROM trims WHERE rowid <= (SELECT max(rowid) FROM trims) - ?")
        .bind(RECENT_TRIMS)
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await
}

/// Store the newest measurement of one trim. False if it was not stored.
pub(super) async fn record(sqlite_home: &Path, thread_id: &str, event_id: &str, share: f64) -> bool {
    let store = async {
        let mut db = options(sqlite_home).create_if_missing(true).connect().await?;
        write(&mut db, thread_id, event_id, share).await?;
        db.close().await
    };
    match tokio::time::timeout(LIMIT, store).await {
        Ok(Ok(())) => return true,
        Ok(Err(error)) => tracing::debug!(%error, "could not store what a trim saw return"),
        Err(_) => tracing::debug!("storing what a trim saw return took too long"),
    }
    false
}
