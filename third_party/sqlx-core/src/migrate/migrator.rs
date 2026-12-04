use crate::acquire::Acquire;
use crate::migrate::{AppliedMigration, Migrate, MigrateError, Migration, MigrationSource};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Deref;
use std::slice;

/// A resolved set of migrations, ready to be run.
///
/// Can be constructed statically using `migrate!()` or at runtime using [`Migrator::new()`].
#[derive(Debug)]
// Forbids `migrate!()` from constructing this:
// #[non_exhaustive]
pub struct Migrator {
    // NOTE: these fields are semver-exempt and may be changed or removed in any future version.
    // These have to be public for `migrate!()` to be able to initialize them in an implicitly
    // const-promotable context. A `const fn` constructor isn't implicitly const-promotable.
    #[doc(hidden)]
    pub migrations: Cow<'static, [Migration]>,
    #[doc(hidden)]
    pub ignore_missing: bool,
    #[doc(hidden)]
    pub locking: bool,
    #[doc(hidden)]
    pub no_tx: bool,
    #[doc(hidden)]
    pub table_name: Cow<'static, str>,

    #[doc(hidden)]
    pub create_schemas: Cow<'static, [Cow<'static, str>]>,
}

impl Migrator {
    #[doc(hidden)]
    pub const DEFAULT: Migrator = Migrator {
        migrations: Cow::Borrowed(&[]),
        ignore_missing: false,
        no_tx: false,
        locking: true,
        table_name: Cow::Borrowed("_sqlx_migrations"),
        create_schemas: Cow::Borrowed(&[]),
    };

    /// Creates a new instance with the given source.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # use sqlx_core::migrate::MigrateError;
    /// # fn main() -> Result<(), MigrateError> {
    /// # sqlx::__rt::test_block_on(async move {
    /// # use sqlx_core::migrate::Migrator;
    /// use std::path::Path;
    ///
    /// // Read migrations from a local folder: ./migrations
    /// let m = Migrator::new(Path::new("./migrations")).await?;
    /// # Ok(())
    /// # })
    /// # }
    /// ```
    /// See [MigrationSource] for details on structure of the `./migrations` directory.
    pub async fn new<'s, S>(source: S) -> Result<Self, MigrateError>
    where
        S: MigrationSource<'s>,
    {
        let migrations = source.resolve().await.map_err(MigrateError::Source)?;
        Ok(Self::with_migrations(migrations))
    }

    /// Creates a new instance with the given migrations.
    ///
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use sqlx::{ SqlSafeStr, migrate::{Migration, MigrationType::*, Migrator}};
    ///
    /// // Define your migrations.
    /// // You can also use include_str!("./xxx.sql") instead of hard-coded SQL statements.
    /// let migrations = vec![
    ///     Migration::new(1, "user".into(), ReversibleUp, "create table users ( ... )".into_sql_str(), false),
    ///     Migration::new(2, "post".into(), ReversibleUp, "create table posts ( ... )".into_sql_str(), false),
    ///     // add more...
    ///  ];
    ///  let m = Migrator::with_migrations(migrations);
    /// ```
    pub fn with_migrations(mut migrations: Vec<Migration>) -> Self {
        migrations.sort();
        Self {
            migrations: Cow::Owned(migrations),
            ..Self::DEFAULT
        }
    }

    /// Override the name of the table used to track executed migrations.
    ///
    /// May be schema-qualified and/or contain quotes. Defaults to `_sqlx_migrations`.
    ///
    /// Potentially useful for multi-tenant databases.
    ///
    /// ### Warning: Potential Data Loss or Corruption!
    /// Changing this option for a production database will likely result in data loss or corruption
    /// as the migration machinery will no longer be aware of what migrations have been applied
    /// and will attempt to re-run them.
    ///
    /// You should create the new table as a copy of the existing migrations table (with contents!),
    /// and be sure all instances of your application have been migrated to the new
    /// table before deleting the old one.
    pub fn dangerous_set_table_name(&mut self, table_name: impl Into<Cow<'static, str>>) -> &Self {
        self.table_name = table_name.into();
        self
    }

    /// Add a schema name to be created if it does not already exist.
    ///
    /// May be used with [`Self::dangerous_set_table_name()`] to place the migrations table
    /// in a new schema without requiring it to exist first.
    ///
    /// ### Note: Support Depends on Database
    /// SQLite cannot create new schemas without attaching them to a database file,
    /// the path of which must be specified separately in an [`ATTACH DATABASE`](https://www.sqlite.org/lang_attach.html) command.
    pub fn create_schema(&mut self, schema_name: impl Into<Cow<'static, str>>) -> &Self {
        self.create_schemas.to_mut().push(schema_name.into());
        self
    }

    /// Specify whether applied migrations that are missing from the resolved migrations should be ignored.
    pub fn set_ignore_missing(&mut self, ignore_missing: bool) -> &mut Self {
        self.ignore_missing = ignore_missing;
        self
    }

    /// Specify whether or not to lock the database during migration. Defaults to `true`.
    ///
    /// ### Warning
    /// Disabling locking can lead to errors or data loss if multiple clients attempt to apply migrations simultaneously
    /// without some sort of mutual exclusion.
    ///
    /// This should only be used if the database does not support locking, e.g. CockroachDB which talks the Postgres
    /// protocol but does not support advisory locks used by SQLx's migrations support for Postgres.
    pub fn set_locking(&mut self, locking: bool) -> &mut Self {
        self.locking = locking;
        self
    }

    /// Get an iterator over all known migrations.
    pub fn iter(&self) -> slice::Iter<'_, Migration> {
        self.migrations.iter()
    }

    /// Check if a migration version exists.
    pub fn version_exists(&self, version: i64) -> bool {
        self.iter().any(|m| m.version == version)
    }

    /// Run any pending migrations against the database; and, validate previously applied migrations
    /// against the current migration source to detect accidental changes in previously-applied migrations.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # use sqlx::migrate::MigrateError;
    /// # fn main() -> Result<(), MigrateError> {
    /// #     sqlx::__rt::test_block_on(async move {
    /// use sqlx::migrate::Migrator;
    /// use sqlx::sqlite::SqlitePoolOptions;
    ///
    /// let m = Migrator::new(std::path::Path::new("./migrations")).await?;
    /// let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
    /// m.run(&pool).await
    /// #     })
    /// # }
    /// ```
    pub async fn run<'a, A>(&self, migrator: A) -> Result<(), MigrateError>
    where
        A: Acquire<'a>,
        <A::Connection as Deref>::Target: Migrate,
    {
        let mut conn = migrator.acquire().await?;
        self.run_direct(None, &mut *conn, false).await
    }

    pub async fn run_to<'a, A>(&self, target: i64, migrator: A) -> Result<(), MigrateError>
    where
        A: Acquire<'a>,
        <A::Connection as Deref>::Target: Migrate,
    {
        let mut conn = migrator.acquire().await?;
        self.run_direct(Some(target), &mut *conn, false).await
    }

    /// Skip any pending migrations until a specific version against the database;
    /// Additionally validate previously applied migrations against the current migration
    /// source to detect accidental changes in previously-applied migrations.
    ///
    /// Skipping entails not executing the SQL of the migrations, but marking them as
    /// applied in the [_migrations] table.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # use sqlx::migrate::MigrateError;
    /// # fn main() -> Result<(), MigrateError> {
    /// #     sqlx::__rt::test_block_on(async move {
    /// use sqlx::migrate::Migrator;
    /// use sqlx::sqlite::SqlitePoolOptions;
    ///
    /// let m = Migrator::new(std::path::Path::new("./migrations")).await?;
    /// let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
    /// m.skip(&pool, Some(17)).await
    /// #     })
    /// # }
    /// ```
    pub async fn skip<'a, A>(&self, migrator: A, target: Option<i64>) -> Result<(), MigrateError>
    where
        A: Acquire<'a>,
        <A::Connection as Deref>::Target: Migrate,
    {
        let mut conn = migrator.acquire().await?;
        self.run_direct(target, &mut *conn, true).await
    }

    // Getting around the annoying "implementation of `Acquire` is not general enough" error
    #[doc(hidden)]
    pub async fn run_direct<C>(
        &self,
        target: Option<i64>,
        conn: &mut C,
        skip: bool,
    ) -> Result<(), MigrateError>
    where
        C: Migrate,
    {
        self.migrate(conn, MigrationOperation::Forward { target, skip })
            .await
    }

    /// Run down migrations against the database, leaving applied versions at or below `target`.
    ///
    /// Checks applied history and requires a down migration for every applied version above
    /// `target` before running any down SQL.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # use sqlx::migrate::MigrateError;
    /// # fn main() -> Result<(), MigrateError> {
    /// #     sqlx::__rt::test_block_on(async move {
    /// use sqlx::migrate::Migrator;
    /// use sqlx::sqlite::SqlitePoolOptions;
    ///
    /// let m = Migrator::new(std::path::Path::new("./migrations")).await?;
    /// let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
    /// m.undo(&pool, 4).await
    /// #     })
    /// # }
    /// ```
    pub async fn undo<'a, A>(&self, migrator: A, target: i64) -> Result<(), MigrateError>
    where
        A: Acquire<'a>,
        <A::Connection as Deref>::Target: Migrate,
    {
        let mut conn = migrator.acquire().await?;

        self.migrate(&mut *conn, MigrationOperation::Undo { target })
            .await
    }

    async fn migrate<C: Migrate>(
        &self,
        conn: &mut C,
        operation: MigrationOperation,
    ) -> Result<(), MigrateError> {
        let plan = MigrationPlan::new(self.iter())?;

        if self.locking {
            conn.lock().await?;
        }

        let result = self.migrate_locked(conn, plan, operation).await;

        if self.locking {
            let unlock = conn.unlock().await;
            if result.is_ok() {
                return unlock;
            }
            if let Err(error) = unlock {
                tracing::warn!(%error, "failed to release migration lock after a migration error");
            }
        }

        result
    }

    async fn migrate_locked<C: Migrate>(
        &self,
        conn: &mut C,
        plan: MigrationPlan<'_>,
        operation: MigrationOperation,
    ) -> Result<(), MigrateError> {
        for schema_name in self.create_schemas.iter() {
            conn.create_schema_if_not_exists(schema_name).await?;
        }
        conn.ensure_migrations_table(&self.table_name).await?;

        if let Some(version) = conn.dirty_version(&self.table_name).await? {
            return Err(MigrateError::Dirty(version));
        }

        let applied = conn
            .list_applied_migrations(&self.table_name)
            .await?
            .into_iter()
            .map(|migration| (migration.version, migration))
            .collect::<BTreeMap<_, _>>();

        plan.validate_history(&applied, self.ignore_missing)?;

        match operation {
            MigrationOperation::Forward { target, skip } => {
                for (&version, migration) in &plan.up {
                    if target.is_some_and(|target| target < version) {
                        break;
                    }
                    if !applied.contains_key(&version) {
                        if skip {
                            conn.skip(&self.table_name, migration).await?;
                        } else {
                            conn.apply(&self.table_name, migration).await?;
                        }
                    }
                }
            }
            MigrationOperation::Undo { target } => {
                let versions = applied
                    .keys()
                    .rev()
                    .take_while(|&&version| version > target);
                let down = versions
                    .map(|version| {
                        plan.down
                            .get(version)
                            .copied()
                            .ok_or(MigrateError::NoDownMigration(*version))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                for migration in down {
                    conn.revert(&self.table_name, migration).await?;
                }
            }
        }

        Ok(())
    }
}

enum MigrationOperation {
    Forward { target: Option<i64>, skip: bool },
    Undo { target: i64 },
}

#[derive(Default)]
struct MigrationPlan<'a> {
    up: BTreeMap<i64, &'a Migration>,
    down: BTreeMap<i64, &'a Migration>,
}

impl<'a> MigrationPlan<'a> {
    fn new(migrations: impl Iterator<Item = &'a Migration>) -> Result<Self, MigrateError> {
        let mut plan = Self::default();
        for migration in migrations {
            let direction = if migration.migration_type.is_up_migration() {
                &mut plan.up
            } else {
                &mut plan.down
            };
            if direction.insert(migration.version, migration).is_some() {
                return Err(MigrateError::DuplicateVersion {
                    version: migration.version,
                    direction: migration.migration_type.label(),
                });
            }
        }
        Ok(plan)
    }

    fn validate_history(
        &self,
        applied: &BTreeMap<i64, AppliedMigration>,
        ignore_missing: bool,
    ) -> Result<(), MigrateError> {
        for (&version, applied) in applied {
            match self.up.get(&version) {
                None if !ignore_missing => return Err(MigrateError::VersionMissing(version)),
                Some(migration) if migration.checksum != applied.checksum => {
                    return Err(MigrateError::VersionMismatch(version));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrate::MigrationType::{ReversibleDown, ReversibleUp, Simple};
    use crate::sql_str::SqlSafeStr;
    use futures_core::future::BoxFuture;
    use std::time::Duration;

    #[derive(Default)]
    struct Backend {
        calls: Vec<&'static str>,
        fail: Option<&'static str>,
        fail_unlock: bool,
        applied: Vec<AppliedMigration>,
        dirty: Option<i64>,
    }

    impl Backend {
        fn record(&mut self, call: &'static str) -> Result<(), MigrateError> {
            self.calls.push(call);
            if self.fail == Some(call) || (call == "unlock" && self.fail_unlock) {
                return Err(MigrateError::CreateSchemasNotSupported(call.into()));
            }
            Ok(())
        }
    }

    impl Migrate for Backend {
        fn create_schema_if_not_exists<'a>(
            &'a mut self,
            _: &'a str,
        ) -> BoxFuture<'a, Result<(), MigrateError>> {
            Box::pin(async { self.record("schema") })
        }
        fn ensure_migrations_table<'a>(
            &'a mut self,
            _: &'a str,
        ) -> BoxFuture<'a, Result<(), MigrateError>> {
            Box::pin(async { self.record("table") })
        }
        fn dirty_version<'a>(
            &'a mut self,
            _: &'a str,
        ) -> BoxFuture<'a, Result<Option<i64>, MigrateError>> {
            Box::pin(async { Ok(self.dirty) })
        }
        fn list_applied_migrations<'a>(
            &'a mut self,
            _: &'a str,
        ) -> BoxFuture<'a, Result<Vec<AppliedMigration>, MigrateError>> {
            Box::pin(async { Ok(self.applied.clone()) })
        }
        fn lock(&mut self) -> BoxFuture<'_, Result<(), MigrateError>> {
            Box::pin(async { self.record("lock") })
        }
        fn unlock(&mut self) -> BoxFuture<'_, Result<(), MigrateError>> {
            Box::pin(async { self.record("unlock") })
        }
        fn apply<'a>(
            &'a mut self,
            _: &'a str,
            _: &'a Migration,
        ) -> BoxFuture<'a, Result<Duration, MigrateError>> {
            Box::pin(async {
                self.record("apply")?;
                Ok(Duration::ZERO)
            })
        }
        fn revert<'a>(
            &'a mut self,
            _: &'a str,
            _: &'a Migration,
        ) -> BoxFuture<'a, Result<Duration, MigrateError>> {
            Box::pin(async {
                self.record("revert")?;
                Ok(Duration::ZERO)
            })
        }
        fn skip<'a>(
            &'a mut self,
            _: &'a str,
            _: &'a Migration,
        ) -> BoxFuture<'a, Result<(), MigrateError>> {
            Box::pin(async { self.record("skip") })
        }
    }

    fn script(kind: crate::migrate::MigrationType) -> Migration {
        Migration::new(1, "test".into(), kind, "SELECT 1;".into_sql_str(), false)
    }

    fn run<F: std::future::Future>(f: F) -> F::Output {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        match std::pin::pin!(f).poll(&mut context) {
            std::task::Poll::Ready(result) => result,
            std::task::Poll::Pending => panic!("fake backend is synchronous"),
        }
    }

    #[test]
    fn migration_unlocks_on_completion_and_failures_it_owns() {
        let up = script(ReversibleUp);
        let mut migrator = Migrator::with_migrations(vec![up.clone(), script(ReversibleDown)]);
        migrator.create_schema("test");
        for failing in ["schema", "table", "apply", "skip", "revert"] {
            let mut backend = Backend {
                fail: Some(failing),
                fail_unlock: true,
                ..Backend::default()
            };
            let operation = if failing == "revert" {
                backend.applied = vec![AppliedMigration {
                    version: 1,
                    checksum: up.checksum.clone(),
                }];
                MigrationOperation::Undo { target: 0 }
            } else {
                MigrationOperation::Forward {
                    target: None,
                    skip: failing == "skip",
                }
            };
            assert!(matches!(
                run(migrator.migrate(&mut backend, operation)),
                Err(MigrateError::CreateSchemasNotSupported(step)) if step == failing
            ));
            assert_eq!(backend.calls.first(), Some(&"lock"));
            assert_eq!(backend.calls.last(), Some(&"unlock"));
        }

        let mut backend = Backend {
            fail_unlock: true,
            ..Backend::default()
        };
        assert!(matches!(
            run(migrator.run_direct(None, &mut backend, false)),
            Err(MigrateError::CreateSchemasNotSupported(step)) if step == "unlock"
        ));
        assert_eq!(
            backend.calls,
            ["lock", "schema", "table", "apply", "unlock"]
        );

        let mut backend = Backend {
            fail: Some("lock"),
            ..Backend::default()
        };
        assert!(run(migrator.run_direct(None, &mut backend, false)).is_err());
        assert_eq!(backend.calls, ["lock"]);
        backend.calls.clear();
        migrator.set_locking(false);
        run(migrator.run_direct(None, &mut backend, false)).unwrap();
        assert_eq!(backend.calls, ["schema", "table", "apply"]);
    }

    #[test]
    fn migration_unlocks_on_dirty_version_and_checksum_mismatch() {
        let migrator = Migrator::with_migrations(vec![script(Simple)]);
        let mut backend = Backend {
            dirty: Some(1),
            ..Backend::default()
        };
        assert!(matches!(
            run(migrator.run_direct(None, &mut backend, false)),
            Err(MigrateError::Dirty(1))
        ));
        assert_eq!(backend.calls, ["lock", "table", "unlock"]);

        backend.calls.clear();
        backend.dirty = None;
        backend.applied = vec![AppliedMigration {
            version: 1,
            checksum: Cow::Borrowed(&[]),
        }];
        assert!(matches!(
            run(migrator.run_direct(Some(0), &mut backend, false)),
            Err(MigrateError::VersionMismatch(1))
        ));
        assert_eq!(backend.calls, ["lock", "table", "unlock"]);
    }

    #[test]
    fn migration_rejects_duplicate_directions_before_any_db_callback() {
        for kinds in [
            [Simple, Simple],
            [Simple, ReversibleUp],
            [ReversibleDown, ReversibleDown],
        ] {
            let migrator = Migrator::with_migrations(kinds.into_iter().map(script).collect());
            let mut backend = Backend::default();
            assert!(matches!(
                run(migrator.run_direct(None, &mut backend, false)),
                Err(MigrateError::DuplicateVersion { version: 1, .. })
            ));
            assert!(backend.calls.is_empty());
        }
    }
}
