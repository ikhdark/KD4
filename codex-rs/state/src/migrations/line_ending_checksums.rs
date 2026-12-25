//! Owns accepting a migration checksum from either line-ending checkout.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::LazyLock;
use std::sync::OnceLock;

use sha2::Digest;
use sha2::Sha384;
use sqlx::SqlitePool;
use sqlx::migrate::Migrator;

use super::LOGS_MIGRATOR;
use super::STATE_MIGRATOR;
use super::migrations_table_exists;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum MigrationLineEndings {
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
    for migrator in [&STATE_MIGRATOR, &LOGS_MIGRATOR] {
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

pub(super) fn matching_line_endings(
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
