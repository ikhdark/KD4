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
