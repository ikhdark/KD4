use crate::connection::{ConnectOptions, Connection};
use crate::error::Error;
use crate::executor::Executor;
use crate::fs;
use crate::migrate::MigrateError;
use crate::migrate::{AppliedMigration, Migration};
use crate::migrate::{Migrate, MigrateDatabase};
use crate::query::query;
use crate::query_as::query_as;
use crate::{Sqlite, SqliteConnectOptions, SqliteConnection, SqliteJournalMode};
use futures_core::future::BoxFuture;
use sqlx_core::sql_str::AssertSqlSafe;
use std::str::FromStr;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

pub(crate) use sqlx_core::migrate::*;
use sqlx_core::query_scalar::query_scalar;

impl MigrateDatabase for Sqlite {
    async fn create_database(url: &str) -> Result<(), Error> {
        let mut opts = SqliteConnectOptions::from_str(url)?.create_if_missing(true);

        // Since it doesn't make sense to include this flag in the connection URL,
        // we just use an `AtomicBool` to pass it.
        if super::CREATE_DB_WAL.load(Ordering::Acquire) {
            opts = opts.journal_mode(SqliteJournalMode::Wal);
        }

        // Opening a connection to sqlite creates the database
        opts.connect()
            .await?
            // Ensure WAL mode tempfiles are cleaned up
            .close()
            .await?;

        Ok(())
    }

    async fn database_exists(url: &str) -> Result<bool, Error> {
        let options = SqliteConnectOptions::from_str(url)?;

        if options.in_memory {
            Ok(true)
        } else {
            Ok(options.filename.exists())
        }
    }

    async fn drop_database(url: &str) -> Result<(), Error> {
        let options = SqliteConnectOptions::from_str(url)?;

        if !options.in_memory {
            fs::remove_file(&*options.filename).await?;
        }

        Ok(())
    }
}

impl Migrate for SqliteConnection {
    fn create_schema_if_not_exists<'e>(
        &'e mut self,
        schema_name: &'e str,
    ) -> BoxFuture<'e, Result<(), MigrateError>> {
        Box::pin(async move {
            // Check if the schema already exists; if so, don't error.
            let schema_version: Option<i64> = query_scalar(AssertSqlSafe(format!(
                "PRAGMA {schema_name}.schema_version"
            )))
            .fetch_optional(&mut *self)
            .await?;

            if schema_version.is_some() {
                return Ok(());
            }

            Err(MigrateError::CreateSchemasNotSupported(
                format!("cannot create new schema {schema_name}; creation of additional schemas in SQLite requires attaching extra database files"),
            ))
        })
    }

    fn ensure_migrations_table<'e>(
        &'e mut self,
        table_name: &'e str,
    ) -> BoxFuture<'e, Result<(), MigrateError>> {
        Box::pin(async move {
            // language=SQLite
            self.execute(AssertSqlSafe(format!(
                r#"
CREATE TABLE IF NOT EXISTS {table_name} (
    version BIGINT PRIMARY KEY,
    description TEXT NOT NULL,
    installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    success BOOLEAN NOT NULL,
    checksum BLOB NOT NULL,
    execution_time BIGINT NOT NULL
);
                "#
            )))
            .await?;

            Ok(())
        })
    }

    fn dirty_version<'e>(
        &'e mut self,
        table_name: &'e str,
    ) -> BoxFuture<'e, Result<Option<i64>, MigrateError>> {
        Box::pin(async move {
            // language=SQLite
            let row: Option<(i64,)> = query_as(AssertSqlSafe(format!(
                "SELECT version FROM {table_name} WHERE success = false ORDER BY version LIMIT 1"
            )))
            .fetch_optional(self)
            .await?;

            Ok(row.map(|r| r.0))
        })
    }

    fn list_applied_migrations<'e>(
        &'e mut self,
        table_name: &'e str,
    ) -> BoxFuture<'e, Result<Vec<AppliedMigration>, MigrateError>> {
        Box::pin(async move {
            // language=SQLite
            let rows: Vec<(i64, Vec<u8>)> = query_as(AssertSqlSafe(format!(
                "SELECT version, checksum FROM {table_name} ORDER BY version"
            )))
            .fetch_all(self)
            .await?;

            let migrations = rows
                .into_iter()
                .map(|(version, checksum)| AppliedMigration {
                    version,
                    checksum: checksum.into(),
                })
                .collect();

            Ok(migrations)
        })
    }

    fn lock(&mut self) -> BoxFuture<'_, Result<(), MigrateError>> {
        Box::pin(async move { Ok(()) })
    }

    fn unlock(&mut self) -> BoxFuture<'_, Result<(), MigrateError>> {
        Box::pin(async move { Ok(()) })
    }

    fn apply<'e>(
        &'e mut self,
        table_name: &'e str,
        migration: &'e Migration,
    ) -> BoxFuture<'e, Result<Duration, MigrateError>> {
        Box::pin(async move {
            let start = Instant::now();

            if migration.no_tx {
                execute_migration(self, table_name, migration).await?;
            } else {
                // Use a single transaction for the actual migration script and the essential bookkeeping so we never
                // execute migrations twice. See https://github.com/launchbadge/sqlx/issues/1966.
                // The `execution_time` however can only be measured for the whole transaction. This value _only_ exists for
                // data lineage and debugging reasons, so it is not super important if it is lost. So we initialize it to -1
                // and update it once the actual transaction completed.
                let mut tx = self.begin().await?;
                execute_migration(&mut tx, table_name, migration).await?;
                tx.commit().await?;
            }

            // Update `elapsed_time`.
            // NOTE: The process may disconnect/die at this point, so the elapsed time value might be lost. We accept
            //       this small risk since this value is not super important.
            let elapsed = start.elapsed();

            // language=SQLite
            #[allow(clippy::cast_possible_truncation)]
            let _ = query(AssertSqlSafe(format!(
                r#"
    UPDATE {table_name}
    SET execution_time = ?1
    WHERE version = ?2
                "#
            )))
            .bind(elapsed.as_nanos() as i64)
            .bind(migration.version)
            .execute(self)
            .await?;

            Ok(elapsed)
        })
    }

    fn revert<'e>(
        &'e mut self,
        table_name: &'e str,
        migration: &'e Migration,
    ) -> BoxFuture<'e, Result<Duration, MigrateError>> {
        Box::pin(async move {
            let start = Instant::now();

            if migration.no_tx {
                revert_migration(self, table_name, migration).await?;
            } else {
                // Use a single transaction for the actual migration script and the essential bookkeeping so we never
                // execute migrations twice. See https://github.com/launchbadge/sqlx/issues/1966.
                let mut tx = self.begin().await?;
                revert_migration(&mut tx, table_name, migration).await?;
                tx.commit().await?;
            }

            let elapsed = start.elapsed();

            Ok(elapsed)
        })
    }

    fn skip<'e>(
        &'e mut self,
        table_name: &'e str,
        migration: &'e Migration,
    ) -> BoxFuture<'e, Result<(), MigrateError>> {
        Box::pin(async move {
            // language=SQLite
            let _ = query(AssertSqlSafe(format!(
                r#"
    INSERT INTO {table_name} ( version, description, success, checksum, execution_time )
    VALUES ( ?1, ?2, TRUE, ?3, -1 )
        "#
            )))
            .bind(migration.version)
            .bind(&*migration.description)
            .bind(&*migration.checksum)
            .execute(self)
            .await?;

            Ok(())
        })
    }
}

async fn execute_migration(
    conn: &mut SqliteConnection,
    table_name: &str,
    migration: &Migration,
) -> Result<(), MigrateError> {
    let _ = conn
        .execute(migration.sql.clone())
        .await
        .map_err(|e| MigrateError::ExecuteMigration(e, migration.version))?;

    // language=SQLite
    let _ = query(AssertSqlSafe(format!(
        r#"
    INSERT INTO {table_name} ( version, description, success, checksum, execution_time )
    VALUES ( ?1, ?2, TRUE, ?3, -1 )
        "#
    )))
    .bind(migration.version)
    .bind(&*migration.description)
    .bind(&*migration.checksum)
    .execute(conn)
    .await?;

    Ok(())
}

async fn revert_migration(
    conn: &mut SqliteConnection,
    table_name: &str,
    migration: &Migration,
) -> Result<(), MigrateError> {
    let _ = conn
        .execute(migration.sql.clone())
        .await
        .map_err(|e| MigrateError::ExecuteMigration(e, migration.version))?;

    // language=SQLite
    let _ = query(AssertSqlSafe(format!(
        r#"
    DELETE FROM {table_name}
    WHERE version = ?1
        "#
    )))
    .bind(migration.version)
    .execute(conn)
    .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;

    fn script(version: i64, kind: MigrationType, sql: &'static str) -> Migration {
        use sqlx_core::sql_str::SqlSafeStr;
        Migration::new(version, "test".into(), kind, sql.into_sql_str(), false)
    }

    async fn versions(conn: &mut SqliteConnection) -> Vec<i64> {
        query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(conn)
            .await
            .unwrap()
    }

    #[derive(Debug)]
    struct CustomSource(Vec<Migration>);

    impl MigrationSource<'static> for CustomSource {
        fn resolve(
            self,
        ) -> BoxFuture<'static, Result<Vec<Migration>, sqlx_core::error::BoxDynError>> {
            Box::pin(async { Ok(self.0) })
        }
    }

    #[test]
    fn custom_source_runs_skips_and_reverts_in_order() {
        sqlx_core::rt::test_block_on(async {
            use MigrationType::*;
            let mut conn = SqliteConnection::connect("sqlite::memory:").await.unwrap();
            let migrator = Migrator::new(CustomSource(vec![
                script(2, ReversibleUp, "INSERT INTO example VALUES (2);"),
                script(1, ReversibleDown, "DROP TABLE example;"),
                script(3, Simple, "INSERT INTO example VALUES (3);"),
                script(2, ReversibleDown, "DELETE FROM example WHERE value = 2;"),
                script(1, ReversibleUp, "CREATE TABLE example(value INT);"),
            ]))
            .await
            .unwrap();
            assert_eq!(
                migrator.iter().map(|m| m.version).collect::<Vec<_>>(),
                [1, 1, 2, 2, 3]
            );
            migrator.run_to(1, &mut conn).await.unwrap();
            assert_eq!(versions(&mut conn).await, [1]);
            migrator.run_to(2, &mut conn).await.unwrap();
            assert_eq!(versions(&mut conn).await, [1, 2]);

            let permissive = Migrator {
                ignore_missing: true,
                migrations: Cow::Borrowed(&[]),
                ..Migrator::DEFAULT
            };
            permissive.run(&mut conn).await.unwrap();

            migrator.undo(&mut conn, 0).await.unwrap();
            assert!(versions(&mut conn).await.is_empty());

            migrator.run_to(1, &mut conn).await.unwrap();
            migrator.skip(&mut conn, Some(2)).await.unwrap();
            assert_eq!(versions(&mut conn).await, [1, 2]);
            let rows: i64 = query_scalar("SELECT COUNT(*) FROM example")
                .fetch_one(&mut conn)
                .await
                .unwrap();
            assert_eq!(rows, 0);

            migrator.run(&mut conn).await.unwrap();
            assert!(matches!(
                migrator.undo(&mut conn, 0).await,
                Err(MigrateError::NoDownMigration(3))
            ));
            assert_eq!(versions(&mut conn).await, [1, 2, 3]);
        });
    }

    #[test]
    fn targeted_operations_validate_all_history_before_pending_writes() {
        sqlx_core::rt::test_block_on(async {
            use MigrationType::*;
            let mut conn = SqliteConnection::connect("sqlite::memory:").await.unwrap();
            Migrator::with_migrations(vec![script(2, Simple, "SELECT 2;")])
                .run(&mut conn)
                .await
                .unwrap();
            let changed = Migrator::with_migrations(vec![
                script(1, Simple, "CREATE TABLE must_not_exist(value INT);"),
                script(2, Simple, "SELECT 22;"),
            ]);
            assert!(matches!(
                changed.run_to(1, &mut conn).await,
                Err(MigrateError::VersionMismatch(2))
            ));
            assert!(matches!(
                changed.skip(&mut conn, Some(1)).await,
                Err(MigrateError::VersionMismatch(2))
            ));
            assert!(matches!(
                changed.run(&mut conn).await,
                Err(MigrateError::VersionMismatch(2))
            ));
            assert_eq!(versions(&mut conn).await, [2]);
            let exists: bool = query_scalar(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'must_not_exist')",
            )
            .fetch_one(&mut conn)
            .await
            .unwrap();
            assert!(!exists);

            let mut only_down =
                Migrator::with_migrations(vec![script(2, ReversibleDown, "SELECT 2;")]);
            assert!(matches!(
                only_down.run(&mut conn).await,
                Err(MigrateError::VersionMissing(2))
            ));
            only_down.set_ignore_missing(true);
            only_down.run(&mut conn).await.unwrap();
        });
    }

    #[test]
    fn undo_uses_configured_schema_and_failed_scripts_roll_back() {
        sqlx_core::rt::test_block_on(async {
            use MigrationType::*;
            let mut conn = SqliteConnection::connect("sqlite::memory:").await.unwrap();
            conn.execute("ATTACH DATABASE ':memory:' AS ext;")
                .await
                .unwrap();
            let mut migrator = Migrator::with_migrations(vec![
                script(1, ReversibleUp, "CREATE TABLE example(value INT);"),
                script(
                    1,
                    ReversibleDown,
                    "DROP TABLE example; INSERT INTO missing VALUES (1);",
                ),
                script(
                    2,
                    Simple,
                    "CREATE TABLE partial(value INT); INSERT INTO missing VALUES (1);",
                ),
            ]);
            migrator.dangerous_set_table_name("ext.history");
            migrator.create_schema("ext");
            migrator.undo(&mut conn, 0).await.unwrap();
            migrator.run_to(1, &mut conn).await.unwrap();
            assert!(matches!(
                migrator.run(&mut conn).await,
                Err(MigrateError::ExecuteMigration(_, 2))
            ));
            assert!(matches!(
                migrator.undo(&mut conn, 0).await,
                Err(MigrateError::ExecuteMigration(_, 1))
            ));
            let applied: Vec<i64> = query_scalar("SELECT version FROM ext.history")
                .fetch_all(&mut conn)
                .await
                .unwrap();
            assert_eq!(applied, [1]);
            let tables: Vec<String> =
                query_scalar("SELECT name FROM sqlite_master WHERE name IN ('example', 'partial')")
                    .fetch_all(&mut conn)
                    .await
                    .unwrap();
            assert_eq!(tables, ["example"]);
            let mut unknown = Migrator::DEFAULT;
            unknown.dangerous_set_table_name("unattached.history");
            unknown.create_schema("unattached");
            let forward_error = unknown.run(&mut conn).await.unwrap_err().to_string();
            let undo_error = unknown.undo(&mut conn, 0).await.unwrap_err().to_string();
            assert_eq!(undo_error, forward_error);
        });
    }

    #[test]
    fn cancelling_sql_after_a_write_rolls_back_and_leaves_connection_reusable() {
        use std::future::{poll_fn, Future};
        use std::sync::{mpsc, Arc, Mutex};
        use std::task::{Poll, Waker};

        sqlx_core::rt::test_block_on(async {
            let mut conn = SqliteConnection::connect("sqlite::memory:").await.unwrap();
            conn.execute("CREATE TABLE example(value INT);")
                .await
                .unwrap();

            let (resume, wait) = mpsc::channel();
            let reached = Arc::new(Mutex::new((false, None::<Waker>)));
            let worker_state = Arc::clone(&reached);
            conn.lock_handle()
                .await
                .unwrap()
                .set_update_hook(move |update| {
                    if update.table == "example" {
                        let waker = {
                            let mut state = worker_state.lock().unwrap();
                            if state.0 {
                                return;
                            }
                            state.0 = true;
                            state.1.take()
                        };
                        if let Some(waker) = waker {
                            waker.wake();
                        }
                        let _ = wait.recv_timeout(Duration::from_secs(5));
                    }
                });

            let migrator = Migrator::with_migrations(vec![script(
                1,
                MigrationType::Simple,
                "INSERT INTO example VALUES (1);",
            )]);
            let mut migration = Box::pin(migrator.run(&mut conn));
            poll_fn(|cx| {
                {
                    let mut state = reached.lock().unwrap();
                    if state.0 {
                        return Poll::Ready(());
                    }
                    state.1 = Some(cx.waker().clone());
                }
                assert!(migration.as_mut().poll(cx).is_pending());
                Poll::Pending
            })
            .await;
            drop(migration);
            resume.send(()).unwrap();

            assert!(versions(&mut conn).await.is_empty());
            let count: i64 = query_scalar("SELECT COUNT(*) FROM example")
                .fetch_one(&mut conn)
                .await
                .unwrap();
            assert_eq!(count, 0);
            migrator.run(&mut conn).await.unwrap();
            assert_eq!(versions(&mut conn).await, [1]);
        });
    }
}
