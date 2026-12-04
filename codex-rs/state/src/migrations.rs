use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::future::Future;
use std::sync::LazyLock;
use std::sync::OnceLock;

use sha2::Digest;
use sha2::Sha384;
use sqlx::SqlitePool;
use sqlx::migrate::Migrate;
use sqlx::migrate::Migrator;


pub(crate) static STATE_MIGRATOR: Migrator = sqlx::migrate!("./migrations");
pub(crate) static LOGS_MIGRATOR: Migrator = sqlx::migrate!("./logs_migrations");
pub(crate) static BUGS_MIGRATOR: Migrator = sqlx::migrate!("./bugs_migrations");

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

/// Keep the deployed DROP and the compatibility restoration invisible until
/// both have committed. SQLx's inner migration transactions become savepoints.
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
        migrator.run_direct(None, &mut *transaction, false).await?;
        transaction.commit().await?;
    }
    Ok(())
}

pub(crate) fn runtime_logs_migrator() -> Migrator {
    runtime_migrator(&LOGS_MIGRATOR)
}

pub(crate) fn runtime_bugs_migrator() -> Migrator {
    runtime_migrator(&BUGS_MIGRATOR)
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

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum MigrationLineEndings {
    Lf,
    Crlf,
}

type MigrationChecksums = [Vec<u8>; 2];

fn build_migration_checksums(sql: &str) -> MigrationChecksums {
    let lf = sql.replace("\r\n", "\n");
    let crlf = lf.replace('\n', "\r\n");
    [
        Sha384::digest(lf.as_bytes()).to_vec(),
        Sha384::digest(crlf.as_bytes()).to_vec(),
    ]
}

struct EmbeddedChecksumEntry {
    sql: &'static str,
    checksums: OnceLock<MigrationChecksums>,
}

type EmbeddedChecksumIndex = BTreeMap<i64, Vec<EmbeddedChecksumEntry>>;

static EMBEDDED_CHECKSUMS: LazyLock<EmbeddedChecksumIndex> = LazyLock::new(|| {
    let mut index = EmbeddedChecksumIndex::new();
    for migrator in [&STATE_MIGRATOR, &LOGS_MIGRATOR, &BUGS_MIGRATOR] {
        for migration in migrator.migrations.iter() {
            index.entry(migration.version).or_default().push(EmbeddedChecksumEntry {
                sql: migration.sql.as_str(),
                checksums: OnceLock::new(),
            });
        }
    }
    index
});

fn migration_checksums(migration: &sqlx::migrate::Migration) -> Cow<'static, [Vec<u8>; 2]> {
    let sql = migration.sql.as_str();
    if let Some(entries) = EMBEDDED_CHECKSUMS.get(&migration.version)
        && let Some(known) = entries.iter().find(|known| std::ptr::eq(known.sql, sql))
    {
        // This path only caches the fixed embedded migration buffers; a
        // custom migrator cannot poison this index or grow it without bound.
        Cow::Borrowed(known.checksums.get_or_init(|| build_migration_checksums(known.sql)))
    } else {
        Cow::Owned(build_migration_checksums(sql))
    }
}

fn matching_line_endings(
    migration: &sqlx::migrate::Migration,
    checksum: &[u8],
) -> impl Iterator<Item = MigrationLineEndings> {
    let checksums = migration_checksums(migration);
    let matching = [checksums[0] == checksum, checksums[1] == checksum];
    [MigrationLineEndings::Lf, MigrationLineEndings::Crlf]
        .into_iter().zip(matching)
        .filter_map(|(line_endings, matches)| matches.then_some(line_endings))
}


/// Make migration checksums portable across Git's LF/CRLF checkout modes.
///
/// SQLx hashes the migration file bytes, so semantically identical SQL checked
/// out with different line endings otherwise fails as a modified migration.
/// Applied rows are never rewritten. Each known version is checked against the
/// exact embedded hash or its LF/CRLF equivalent. For pending migrations, keep
/// an unambiguous historical convention where possible for compatibility with
/// older binaries. An ambiguous or mixed history uses LF; a new database uses
/// the embedded checksums.
pub(crate) async fn runtime_migrator_for_pool(
    pool: &SqlitePool,
    migrator: &Migrator,
) -> anyhow::Result<Migrator> {
    let applied = if migrations_table_exists(pool).await? {
        sqlx::query_as::<_, (i64, Vec<u8>)>(
            "SELECT version, checksum FROM _sqlx_migrations ORDER BY version",
        )
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect::<BTreeMap<_, _>>()
    } else {
        BTreeMap::new()
    };

    let has_pending_migrations = migrator
        .migrations
        .iter()
        .any(|migration| !applied.contains_key(&migration.version));
    let infer_convention = has_pending_migrations && !applied.is_empty();

    let mut compatible = Migrator {
        migrations: migrator.migrations.clone(),
        ignore_missing: migrator.ignore_missing,
        locking: migrator.locking,
        no_tx: migrator.no_tx,
        table_name: migrator.table_name.clone(),
        create_schemas: migrator.create_schemas.clone(),
    };
    let mut recognized_line_endings = BTreeSet::new();
    for (index, migration) in migrator.migrations.iter().enumerate() {
        let Some(applied_checksum) = applied.get(&migration.version) else {
            continue;
        };
        let matches_embedded = migration.checksum.as_ref() == applied_checksum.as_slice();
        if matches_embedded && !infer_convention {
            continue;
        }
        let mut matching = matching_line_endings(migration, applied_checksum);
        if let Some(line_endings) = matching.next() {
            if !matches_embedded {
                compatible.migrations.to_mut()[index].checksum = Cow::Owned(applied_checksum.clone());
            }
            if matching.next().is_none() {
                recognized_line_endings.insert(line_endings);
            }
        }
    }

    if infer_convention {
        let line_endings = if recognized_line_endings.len() == 1 {
            recognized_line_endings.first().copied()
        } else {
            None
        }
        .unwrap_or(MigrationLineEndings::Lf);
        for (index, migration) in migrator.migrations.iter().enumerate() {
            if !applied.contains_key(&migration.version) {
                let checksums = migration_checksums(migration);
                let checksum = &checksums[match line_endings {
                    MigrationLineEndings::Lf => 0,
                    MigrationLineEndings::Crlf => 1,
                }];
                if migration.checksum.as_ref() != checksum.as_slice() {
                    compatible.migrations.to_mut()[index].checksum = Cow::Owned(checksum.clone());
                }
            }
        }
    }
    Ok(compatible)
}

/// Repair the short-lived KD4 migration ordering where the thread/agent-job
/// indexes were recorded as version 41 and validation history as version 42.
///
/// The repair is deliberately checksum-gated. It recognizes only the exact LF
/// or CRLF forms of the SQL that is now embedded as versions 42 and 41,
/// respectively, and changes only the SQLx ledger. The schema objects already
/// created by those migrations are unchanged.
pub(crate) async fn repair_legacy_validation_index_migration_order(
    pool: &SqlitePool,
    migrator: &Migrator,
) -> anyhow::Result<()> {
    let Some(validation_migration) = migrator
        .migrations
        .iter()
        .find(|migration| migration.version == 41)
    else {
        return Ok(());
    };
    let Some(index_migration) = migrator
        .migrations
        .iter()
        .find(|migration| migration.version == 42)
    else {
        return Ok(());
    };
    if !migrations_table_exists(pool).await? {
        return Ok(());
    }

    let rows = sqlx::query_as::<_, (i64, Vec<u8>)>(
        "SELECT version, checksum FROM _sqlx_migrations WHERE version IN (41, 42) ORDER BY version",
    )
    .fetch_all(pool)
    .await?;
    if !rows.iter().any(|(version, checksum)| {
        *version == 41 && matching_line_endings(index_migration, checksum).next().is_some()
    }) {
        return Ok(());
    }


    // Preflight is advisory: another initializer may repair the ledger while
    // we wait for the writer. Recognize and mutate the same protected state.
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    let rows = sqlx::query_as::<_, (i64, Vec<u8>)>(
        "SELECT version, checksum FROM _sqlx_migrations WHERE version IN (41, 42) ORDER BY version",
    )
    .fetch_all(&mut *transaction)
    .await?;
    let checksum_41 = rows
        .iter()
        .find_map(|(version, checksum)| (*version == 41).then_some(checksum.as_slice()));
    let checksum_42 = rows
        .iter()
        .find_map(|(version, checksum)| (*version == 42).then_some(checksum.as_slice()));
    let version_41_is_legacy_indexes = checksum_41
        .is_some_and(|checksum| matching_line_endings(index_migration, checksum).next().is_some());
    if !version_41_is_legacy_indexes {
        return Ok(());
    }

    let version_42_is_legacy_validation = checksum_42
        .is_some_and(|checksum| matching_line_endings(validation_migration, checksum).next().is_some());
    if checksum_42.is_some() && !version_42_is_legacy_validation {
        anyhow::bail!(
            "legacy migration 41 checksum matched thread/agent-job indexes, but migration 42 was not the recognized validation-history migration"
        );
    }

    if version_42_is_legacy_validation {
        sqlx::query("UPDATE _sqlx_migrations SET version = -41 WHERE version = 41")
            .execute(&mut *transaction)
            .await?;
        sqlx::query("UPDATE _sqlx_migrations SET version = 41, description = ? WHERE version = 42")
            .bind(validation_migration.description.as_ref())
            .execute(&mut *transaction)
            .await?;
        sqlx::query(
            "UPDATE _sqlx_migrations SET version = 42, description = ? WHERE version = -41",
        )
        .bind(index_migration.description.as_ref())
        .execute(&mut *transaction)
        .await?;
    } else {
        sqlx::query("UPDATE _sqlx_migrations SET version = 42, description = ? WHERE version = 41")
            .bind(index_migration.description.as_ref())
            .execute(&mut *transaction)
            .await?;
    }
    transaction.commit().await?;
    Ok(())
}

pub(crate) async fn repair_legacy_recency_migration_version(
    pool: &SqlitePool,
    migrator: &Migrator,
) -> anyhow::Result<()> {
    let Some(recency_migration) = migrator
        .migrations
        .iter()
        .find(|migration| migration.version == 39)
    else {
        return Ok(());
    };
    if !migrations_table_exists(pool).await? {
        return Ok(());
    }

    // Read the candidate before asking for SQLite's writer slot. The exact
    // SQL checksum is enough to recognize the old version independent of the
    // line-ending convention inferred after all version repairs.
    let checksum = sqlx::query_scalar::<_, Vec<u8>>(
        r#"
SELECT checksum FROM _sqlx_migrations
WHERE version = ?
  AND NOT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = ?)
        "#,
    )
    .bind(38_i64)
    .bind(recency_migration.version)
    .fetch_optional(pool)
    .await?;
    let Some(checksum) = checksum else {
        return Ok(());
    };
    if checksum.as_slice() != recency_migration.checksum.as_ref()
        && matching_line_endings(recency_migration, &checksum).next().is_none()
    {
        return Ok(());
    }

    // Retain the exact checksum and absent-target predicates if another
    // initializer changed the ledger after the candidate read.

    sqlx::query(
        r#"
UPDATE _sqlx_migrations
SET version = ?, description = ?
WHERE version = ?
  AND checksum = ?
  AND NOT EXISTS (
      SELECT 1 FROM _sqlx_migrations WHERE version = ?
  )
        "#,
    )
    .bind(recency_migration.version)
    .bind(recency_migration.description.as_ref())
    .bind(38_i64)
    .bind(checksum)
    .bind(recency_migration.version)
    .execute(pool)
    .await?;
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn state_migrations_initialize_reopen_and_validate_known_checksums() {
        // The single-connection pool keeps this database private and in memory.
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let migrator = runtime_state_migrator();
        run_state_migrations(&pool, &migrator).await.unwrap();
        assert_eq!(
            applied_migration_count(&pool).await.unwrap(),
            migrator.iter().count() as i64
        );

        // A newer binary may have already applied a migration unknown to us.
        sqlx::query(
            "INSERT INTO _sqlx_migrations \
             (version, description, success, checksum, execution_time) \
             VALUES (9999, 'future', TRUE, X'00', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        run_state_migrations(&pool, &migrator).await.unwrap();

        let version = migrator.iter().next().unwrap().version;
        sqlx::query("UPDATE _sqlx_migrations SET checksum = X'01' WHERE version = ?")
            .bind(version)
            .execute(&pool)
            .await
            .unwrap();
        let error = run_state_migrations(&pool, &migrator).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<sqlx::migrate::MigrateError>(),
            Some(sqlx::migrate::MigrateError::VersionMismatch(found)) if *found == version
        ));
        pool.close().await;
    }
}
