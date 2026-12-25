//! Owns renumbering a migration that shipped under a different version.

use sqlx::SqlitePool;
use sqlx::migrate::Migrator;

use super::line_ending_checksums::matching_line_endings;
use super::migrations_table_exists;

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
