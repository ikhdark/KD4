//! Owns the binding of one state database to one rollout home.

use std::path::Path;

use sqlx::SqlitePool;

use super::super::STATE_DB;
use super::super::connections::read_existing;
use super::super::thread_queues;

const BOUND_TO_OTHER_HOME: &str = "state database is already bound to rollout home";
const ROOT_QUERY: &str = "SELECT rollout_root FROM backfill_state WHERE id = 1";

/// Refuse the databases of another rollout home before anything opens them for writing.
/// A separate SQLite directory is supported; using one database as the catalog for two
/// homes is not. The queue authority answers when the catalog is missing or damaged.
pub(in crate::runtime) async fn refuse_other_home(
    sqlite_home: &Path,
    root: &str,
) -> anyhow::Result<()> {
    let catalog = read_existing(
        &STATE_DB.path(sqlite_home),
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('backfill_state') WHERE name = 'rollout_root')",
        ROOT_QUERY,
    )
    .await?
    .flatten();
    let bound = match catalog {
        Some(bound) => Some(bound),
        None => thread_queues::recorded_rollout_root(sqlite_home).await?,
    };
    match bound {
        Some(bound) => ensure_same_home(&bound, root),
        None => Ok(()),
    }
}

fn ensure_same_home(bound: &str, root: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        bound == root,
        "{BOUND_TO_OTHER_HOME} {bound}, not {root}. Nothing was changed. Point CODEX_HOME and CODEX_SQLITE_HOME at the same installation"
    );
    Ok(())
}

/// Bind this database to one canonical rollout home. After binding, another home
/// cannot adopt this database. The caller holds the initialization locks.
pub(in crate::runtime) async fn bind_rollout_root(
    pool: &SqlitePool,
    root: &str,
) -> anyhow::Result<()> {
    if let Some(bound) = sqlx::query_scalar::<_, Option<String>>(ROOT_QUERY)
        .fetch_one(pool)
        .await?
    {
        return ensure_same_home(&bound, root);
    }

    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(bound) = sqlx::query_scalar::<_, Option<String>>(ROOT_QUERY)
        .fetch_one(&mut *tx)
        .await?
    {
        ensure_same_home(&bound, root)?;
        tx.commit().await?;
        return Ok(());
    }

    sqlx::query("UPDATE backfill_state SET rollout_root = ? WHERE id = 1")
        .bind(root)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}