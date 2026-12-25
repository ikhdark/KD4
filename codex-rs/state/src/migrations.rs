//! Runs the embedded migrations: migrators, state data transfers, tolerance of concurrent initializers.

mod legacy_ledger_repair;
mod line_ending_checksums;

use std::borrow::Cow;
use std::future::Future;

use sqlx::SqlitePool;
use sqlx::migrate::Migrate;
use sqlx::migrate::Migrator;
pub(crate) use legacy_ledger_repair::repair_legacy_recency_migration_version;
pub(crate) use line_ending_checksums::runtime_migrator_for_pool;

pub(crate) static STATE_MIGRATOR: Migrator = sqlx::migrate!("./migrations");
pub(crate) static LOGS_MIGRATOR: Migrator = sqlx::migrate!("./logs_migrations");

/// Allow an older Codex binary to open a database that has already been
/// migrated by a newer binary running in parallel.
///
/// We intentionally ignore applied migration versions that are newer than the
/// embedded migration set. Known migration versions are still validated by
/// checksum, so this only relaxes the "database is ahead of me" case.
fn runtime_migrator(base: &'static Migrator) -> Migrator {
    Migrator {
        migrations: Cow::Borrowed(base.migrations.as_ref()),
        ignore_missing: true,
        locking: base.locking,
        no_tx: base.no_tx,
        table_name: base.table_name.clone(),
        create_schemas: base.create_schemas.clone(),
    }
}

pub(crate) fn runtime_state_migrator() -> Migrator {
    runtime_migrator(&STATE_MIGRATOR)
}

/// Keep historical data transfers atomic with the corresponding schema drops.
/// SQLx's inner migration transactions become savepoints.
pub(crate) async fn run_state_migrations(
    pool: &SqlitePool,
    migrator: &Migrator,
) -> anyhow::Result<()> {
    let latest = migrator
        .iter()
        .map(|migration| migration.version)
        .max()
        .unwrap_or(0);
    const GOALS_RETIREMENT: i64 = 34;
    let retires_goals = migrator.version_exists(GOALS_RETIREMENT);
    let current = migrations_table_exists(pool).await?
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version = ?)
                AND (NOT ? OR EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version = ?))",
        )
        .bind(latest)
        .bind(retires_goals)
        .bind(GOALS_RETIREMENT)
        .fetch_one(pool)
        .await?;
    if current {
        // Still validate known checksums; no writer reservation on warm opens.
        migrator.run(pool).await?;
    } else {
        let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
        if retires_goals {
            // Read the retirement row under the writer lock. A later upgrade
            // (or another initializer that applied 34 first) must not archive
            // a leftover/restored thread_goals table again.
            transaction
                .ensure_migrations_table(&migrator.table_name)
                .await?;
            let retirement_pending = !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version = ?)",
            )
            .bind(GOALS_RETIREMENT)
            .fetch_one(&mut *transaction)
            .await?;
            if retirement_pending {
                let legacy_goals = sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'thread_goals')",
                )
                .fetch_one(&mut *transaction)
                .await?;
                if legacy_goals {
                    // Reach the final legacy schema before copying existing
                    // data. Fresh databases do not need an empty archive.
                    migrator
                        .run_direct(Some(GOALS_RETIREMENT - 1), &mut *transaction, false)
                        .await?;
                    sqlx::query("CREATE TABLE IF NOT EXISTS thread_goals_legacy_archive AS SELECT * FROM thread_goals WHERE 0")
                        .execute(&mut *transaction)
                        .await?;
                    sqlx::query("INSERT INTO thread_goals_legacy_archive SELECT * FROM thread_goals")
                        .execute(&mut *transaction)
                        .await?;
                    // Failure of this copy or the subsequent DROP rolls back
                    // both together with the rest of the upgrade.
                }
            }
        }
        // On a direct upgrade from 18..46, migration 47 drops the original
        // values and 51 recreates only defaults. Stage them under the same
        // writer lock so 73 can archive them without changing shipped SQL.
        let preserve_modes = migrator.version_exists(73)
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version = 18)
                    AND NOT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version = 47)",
            )
            .fetch_one(&mut *transaction).await?;
        if preserve_modes {
            sqlx::query(
                "CREATE TEMP TABLE migration_47_modes AS
                 SELECT id, memory_mode FROM threads WHERE memory_mode <> 'enabled'",
            )
            .execute(&mut *transaction).await?;
        }
        migrator.run_direct(None, &mut *transaction, false).await?;
        if preserve_modes {
            sqlx::query(
                "INSERT INTO migration_73_data (source, thread_id, payload)
                 SELECT 'threads', id, json_object('memory_mode', memory_mode)
                 FROM temp.migration_47_modes",
            )
            .execute(&mut *transaction).await?;
            sqlx::query("DROP TABLE temp.migration_47_modes").execute(&mut *transaction).await?;
        }
        if migrator.version_exists(73)
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'migration_73_data')",
            )
            .fetch_one(&mut *transaction).await?
            && !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM migration_73_data)")
                .fetch_one(&mut *transaction).await?
        {
            sqlx::query("DROP TABLE migration_73_data").execute(&mut *transaction).await?;
        }
        transaction.commit().await?;
    }
    Ok(())
}

pub(crate) fn runtime_logs_migrator() -> Migrator {
    runtime_migrator(&LOGS_MIGRATOR)
}

/// SQLx takes no migration lock on SQLite, so concurrent initializers can both try to apply the
/// same pending migration and the later one fails replaying it. Retry while the ledger shows that
/// a writer made progress; a failure without ledger progress is returned unchanged.
pub async fn migrate_tolerating_concurrent_initializers<F, Fut>(
    pool: &SqlitePool,
    mut migrate: F,
) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    loop {
        let applied_before = applied_migration_count(pool).await.ok();
        let Err(err) = migrate().await else {
            return Ok(());
        };
        match (applied_before, applied_migration_count(pool).await.ok()) {
            (Some(before), Some(after)) if after > before => {}
            _ => return Err(err),
        }
    }
}

async fn applied_migration_count(pool: &SqlitePool) -> anyhow::Result<i64> {
    if !migrations_table_exists(pool).await? {
        return Ok(0);
    }
    Ok(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM _sqlx_migrations")
            .fetch_one(pool)
            .await?,
    )
}

async fn migrations_table_exists(pool: &SqlitePool) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_optional(pool)
    .await?
    .is_some())
}
