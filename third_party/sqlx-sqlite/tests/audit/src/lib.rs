#[cfg(test)]
mod tests {
    use core_under_test::arguments::Arguments;
    use core_under_test::connection::Connection;
    use core_under_test::error::Error;
    use core_under_test::executor::{Execute, Executor};
    use core_under_test::query::{Query, query};
    use core_under_test::query_as::{QueryAs, query_as};
    use core_under_test::query_builder::QueryBuilder;
    use core_under_test::query_scalar::{QueryScalar, query_scalar};
    use core_under_test::raw_sql::raw_sql;
    use core_under_test::row::Row;
    use core_under_test::rt::test_block_on;
    use core_under_test::sql_str::{AssertSqlSafe, SqlSafeStr};
    use core_under_test::statement::Statement;
    use core_under_test::transaction::{Transaction, TransactionManager};
    use sqlx_sqlite::{
        Sqlite, SqliteArguments, SqliteConnection, SqliteStatement, SqliteTransactionManager,
    };
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::sync::Arc;

    #[test]
    fn numbered_and_positional_parameters_share_sqlite_slots() {
        test_block_on(async {
            let mut conn = SqliteConnection::connect("sqlite::memory:").await.unwrap();
            for (sql, expected) in [
                ("SELECT ?1, ?, ?", (11, 22, 33)),
                ("SELECT ?3, ?, ?1", (33, 44, 11)),
                ("SELECT ?, ?, ?", (11, 22, 33)),
                ("SELECT ?2, ?1, ?2", (22, 11, 22)),
                ("SELECT $2, $1, $2", (22, 11, 22)),
            ] {
                let actual = query_as::<Sqlite, (i64, i64, i64)>(sql)
                    .bind(11_i64)
                    .bind(22_i64)
                    .bind(33_i64)
                    .bind(44_i64)
                    .fetch_one(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(actual, expected, "{sql}");
            }
            conn.close().await.unwrap();
        });
    }

    #[test]
    fn nested_begin_error_and_drop_preserve_parent_and_remove_savepoint() {
        test_block_on(async {
            let mut conn = SqliteConnection::connect("sqlite::memory:").await.unwrap();
            raw_sql("CREATE TABLE records (n INTEGER)")
                .execute(&mut conn)
                .await
                .unwrap();

            let mut outer = conn.begin().await.unwrap();
            raw_sql("INSERT INTO records VALUES (1)")
                .execute(&mut *outer)
                .await
                .unwrap();

            assert!(matches!(
                Transaction::<Sqlite>::begin(&mut *outer, Some("BEGIN IMMEDIATE".into_sql_str()))
                    .await,
                Err(Error::InvalidSavePointStatement)
            ));

            for n in 2..=4 {
                let mut inner = outer.begin().await.unwrap();
                query("INSERT INTO records VALUES (?)")
                    .bind(n)
                    .execute(&mut *inner)
                    .await
                    .unwrap();
                if n == 3 {
                    inner.rollback().await.unwrap();
                } else {
                    drop(inner);
                }

                // Probe physical SQLite state, not just the SQLx logical depth.
                assert!(
                    raw_sql("ROLLBACK TO SAVEPOINT _sqlx_savepoint_1")
                        .execute(&mut *outer)
                        .await
                        .is_err()
                );
                assert_eq!(SqliteTransactionManager::get_transaction_depth(&outer), 1);
                assert_eq!(
                    query_scalar::<Sqlite, i64>("SELECT COUNT(*) FROM records")
                        .fetch_one(&mut *outer)
                        .await
                        .unwrap(),
                    1
                );
            }

            outer.commit().await.unwrap();
            assert_eq!(
                query_scalar::<Sqlite, i64>("SELECT n FROM records")
                    .fetch_all(&mut conn)
                    .await
                    .unwrap(),
                [1]
            );
            conn.close().await.unwrap();
        });
    }

    #[test]
    fn failed_custom_begin_owns_only_its_new_scope() {
        test_block_on(async {
            let mut conn = SqliteConnection::connect("sqlite::memory:").await.unwrap();
            assert!(
                conn.begin_with("BEGIN; INSERT INTO missing_table VALUES (1)")
                    .await
                    .is_err()
            );
            conn.begin().await.unwrap().commit().await.unwrap();

            raw_sql("BEGIN").execute(&mut conn).await.unwrap();
            assert!(conn.begin_with("BEGIN IMMEDIATE").await.is_err());
            raw_sql("COMMIT").execute(&mut conn).await.unwrap();
            conn.close().await.unwrap();
        });
    }

    #[test]
    fn abandoned_nested_begin_only_cleans_its_own_scope() {
        use futures_util::task::noop_waker_ref;
        use std::task::{Context, Poll};

        test_block_on(async {
            let mut conn = SqliteConnection::connect("sqlite::memory:").await.unwrap();
            let mut outer = conn.begin().await.unwrap();
            // An unpolled future never sends BEGIN; a once-polled future may be queued
            // or already executed at the worker, but its success remains unacknowledged.
            drop(outer.begin());
            for attempt in 0..12 {
                let statement = (attempt % 2 == 0).then(|| "BEGIN IMMEDIATE".into_sql_str());
                let mut begin = Transaction::<Sqlite>::begin(&mut *outer, statement);
                let mut cx = Context::from_waker(noop_waker_ref());
                match begin.as_mut().poll(&mut cx) {
                    Poll::Pending | Poll::Ready(Err(Error::InvalidSavePointStatement)) => {}
                    Poll::Ready(Ok(inner)) => drop(inner),
                    Poll::Ready(Err(err)) => panic!("unexpected begin error: {err}"),
                }
                drop(begin);
                outer.ping().await.unwrap();
                assert_eq!(SqliteTransactionManager::get_transaction_depth(&outer), 1);
                assert!(
                    raw_sql("ROLLBACK TO _sqlx_savepoint_1")
                        .execute(&mut *outer)
                        .await
                        .is_err()
                );
            }
            outer.commit().await.unwrap();
            conn.close().await.unwrap();
        });
    }

    #[test]
    fn sqlite_autocommit_and_explicit_script_have_different_boundaries() {
        test_block_on(async {
            let mut conn = SqliteConnection::connect("sqlite::memory:").await.unwrap();
            raw_sql("CREATE TABLE records (n INTEGER)")
                .execute(&mut conn)
                .await
                .unwrap();
            assert!(
                raw_sql("INSERT INTO records VALUES (1); INSERT INTO missing VALUES (1)")
                    .execute(&mut conn)
                    .await
                    .is_err()
            );
            let mut tx = conn.begin().await.unwrap();
            assert!(
                raw_sql("INSERT INTO records VALUES (2); INSERT INTO missing VALUES (2)")
                    .execute(&mut *tx)
                    .await
                    .is_err()
            );
            tx.rollback().await.unwrap();
            assert_eq!(
                query_scalar::<Sqlite, i64>("SELECT n FROM records")
                    .fetch_all(&mut conn)
                    .await
                    .unwrap(),
                [1]
            );
            conn.close().await.unwrap();
        });
    }

    #[test]
    fn builder_snapshots_do_not_break_binding_or_reset() {
        test_block_on(async {
            let mut conn = SqliteConnection::connect("sqlite::memory:").await.unwrap();
            let mut builder = QueryBuilder::<Sqlite>::new("SELECT ");
            let initial = builder.sql();
            builder.push_bind(1_i64);
            let first = builder.sql();
            builder.push(", ").push_bind(2_i64);
            assert_eq!(initial.as_str(), "SELECT ");
            assert_eq!(first.as_str(), "SELECT ?");
            assert_eq!(builder.sql().as_str(), "SELECT ?, ?");
            assert_eq!(
                builder
                    .build_query_as::<(i64, i64)>()
                    .fetch_one(&mut conn)
                    .await
                    .unwrap(),
                (1, 2)
            );
            builder.reset().push_bind(3_i64);
            assert_eq!(
                builder
                    .build_query_scalar::<i64>()
                    .fetch_one(&mut conn)
                    .await
                    .unwrap(),
                3
            );
            conn.close().await.unwrap();
        });
    }

    #[test]
    fn mapped_persistence_follows_the_flag_even_after_arguments_are_taken() {
        test_block_on(async {
            let mut conn = SqliteConnection::connect("sqlite::memory:").await.unwrap();
            for persistent in [false, true] {
                let mut base = query::<Sqlite>("SELECT ?").bind(1).persistent(persistent);
                let mut mapped = query::<Sqlite>("SELECT ?")
                    .bind(1)
                    .persistent(persistent)
                    .map(|row| row);
                assert_eq!(Execute::persistent(&base), persistent);
                assert_eq!(Execute::persistent(&mapped), persistent);
                assert_eq!(base.take_arguments().unwrap().unwrap().len(), 1);
                assert_eq!(mapped.take_arguments().unwrap().unwrap().len(), 1);
                assert_eq!(Execute::persistent(&base), persistent);
                assert_eq!(Execute::persistent(&mapped), persistent);

                let row = (&mut conn)
                    .fetch_one(
                        query("SELECT ?")
                            .bind(5)
                            .persistent(persistent)
                            .map(|row| row),
                    )
                    .await
                    .unwrap();
                assert_eq!(row.get::<i32, _>(0), 5);
                assert_eq!(conn.cached_statements_size(), usize::from(persistent));
            }
            conn.close().await.unwrap();
        });
    }

    #[test]
    fn each_bind_wrapper_owns_short_lived_encoded_arguments() {
        fn plain() -> Query<'static, Sqlite, SqliteArguments> {
            let text = String::from("plain");
            query("SELECT ?").bind(text.as_str())
        }
        fn typed() -> QueryAs<'static, Sqlite, (String,), SqliteArguments> {
            let text = String::from("typed");
            query_as("SELECT ?").bind(text.as_str())
        }
        fn scalar() -> QueryScalar<'static, Sqlite, String, SqliteArguments> {
            let text = String::from("scalar");
            query_scalar("SELECT ?").bind(text.as_str())
        }
        fn typed_stmt(stmt: &SqliteStatement) -> QueryAs<'_, Sqlite, (String,), SqliteArguments> {
            let text = String::from("typed stmt");
            stmt.query_as().bind(text.as_str())
        }
        fn scalar_stmt(stmt: &SqliteStatement) -> QueryScalar<'_, Sqlite, String, SqliteArguments> {
            let text = String::from("scalar stmt");
            stmt.query_scalar().bind(text.as_str())
        }
        test_block_on(async {
            let mut conn = SqliteConnection::connect("sqlite::memory:").await.unwrap();
            let statement = (&mut conn)
                .prepare("SELECT ?".into_sql_str())
                .await
                .unwrap();
            let row = plain().fetch_one(&mut conn).await.unwrap();
            assert_eq!(row.get::<&str, _>(0), "plain");
            assert_eq!(typed().fetch_one(&mut conn).await.unwrap().0, "typed");
            assert_eq!(scalar().fetch_one(&mut conn).await.unwrap(), "scalar");
            assert_eq!(
                typed_stmt(&statement).fetch_one(&mut conn).await.unwrap().0,
                "typed stmt"
            );
            assert_eq!(
                scalar_stmt(&statement).fetch_one(&mut conn).await.unwrap(),
                "scalar stmt"
            );
            conn.close().await.unwrap();
        });
    }

    struct MeteredAllocator;

    thread_local! {
        static ALLOCATIONS: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    }

    #[global_allocator]
    static ALLOCATOR: MeteredAllocator = MeteredAllocator;

    unsafe impl GlobalAlloc for MeteredAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            count_alloc(layout.size());
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            count_alloc(size);
            unsafe { System.realloc(ptr, layout, size) }
        }
    }

    fn count_alloc(size: usize) {
        let _ = ALLOCATIONS.try_with(|counter| {
            if let Some((allocations, bytes)) = counter.get() {
                counter.set(Some((allocations + 1, bytes + size)));
            }
        });
    }

    fn measure<T>(f: impl FnOnce() -> T) -> (T, (usize, usize)) {
        ALLOCATIONS.with(|counter| {
            counter.set(Some((0, 0)));
            let result = f();
            (result, counter.replace(None).unwrap())
        })
    }

    #[test]
    fn sqlite_reports_only_matching_datetime_mappings_as_ambiguous() {
        use core_under_test::config::macros::{DateTimeCrate, PreferredCrates};
        use core_under_test::type_checking::{Error, TypeChecking};
        use core_under_test::types::{Type, chrono::NaiveDate};

        let date = <NaiveDate as Type<Sqlite>>::type_info();
        let text = <String as Type<Sqlite>>::type_info();
        let mut preferred = PreferredCrates::default();
        for infer in [Sqlite::param_type_for_id, Sqlite::return_type_for_id] {
            assert_eq!(infer(&text, &preferred).unwrap(), "String");
            assert!(matches!(
                infer(&date, &preferred),
                Err(Error::AmbiguousDateTimeType { fallback }) if fallback.ends_with("::Date")
            ));
        }

        preferred.date_time = DateTimeCrate::Chrono;
        assert!(Sqlite::return_type_for_id(&date, &preferred)
            .unwrap()
            .ends_with("::NaiveDate"));
        preferred.date_time = DateTimeCrate::Time;
        assert!(Sqlite::return_type_for_id(&date, &preferred)
            .unwrap()
            .ends_with("::Date"));
    }

    #[test]
    fn streaming_mappers_keep_rows_error_order_and_early_drop() {
        use futures_util::TryStreamExt;

        test_block_on(async {
            let mut conn = SqliteConnection::connect("sqlite::memory:").await.unwrap();
            let map = query::<Sqlite>("SELECT 1; SELECT 2; SELECT 3").try_map(|row| {
                let n = row.try_get::<i64, _>(0)?;
                if n == 2 {
                    return Err(Error::RowNotFound);
                }
                Ok(n)
            });
            let (mut stream, map_allocations) = measure(|| map.fetch(&mut conn));
            assert_eq!(stream.try_next().await.unwrap(), Some(1));
            assert!(matches!(stream.try_next().await, Err(Error::RowNotFound)));
            assert_eq!(stream.try_next().await.unwrap(), None);
            drop(stream);

            let (mut stream, scalar_allocations) =
                measure(|| query_scalar::<Sqlite, i64>("SELECT 4").fetch(&mut conn));
            assert_eq!(stream.try_next().await.unwrap(), Some(4));
            drop(stream);
            assert_eq!(
                query_scalar::<Sqlite, i64>("SELECT 5")
                    .fetch_one(&mut conn)
                    .await
                    .unwrap(),
                5
            );
            println!("stream start: map {map_allocations:?}; scalar {scalar_allocations:?}");
        });
    }

    #[test]
    fn large_arc_clone_and_shared_reset_do_not_copy_the_discarded_sql() {
        const PREFIX: &str = "SELECT ";
        let long = " ".repeat(1_048_576);
        let shared_str = AssertSqlSafe(Arc::<str>::from(long.as_str())).into_sql_str();
        let owned = AssertSqlSafe(long.clone()).into_sql_str();
        let boxed = AssertSqlSafe(long.clone().into_boxed_str()).into_sql_str();
        for base in ["SELECT 1".into_sql_str(), shared_str] {
            let (clone, totals) = measure(|| base.clone());
            assert_eq!(totals, (0, 0));
            assert_eq!(clone.as_str().as_ptr(), base.as_str().as_ptr());
        }
        for base in [owned, boxed] {
            let (clone, totals) = measure(|| base.clone());
            assert_eq!(totals.0, 1);
            assert!(totals.1 >= long.len());
            let (_, repeat_original) = measure(|| base.clone());
            assert_eq!(repeat_original, totals);
            let (_, repeat_shared) = measure(|| clone.clone());
            assert_eq!(repeat_shared, (0, 0));
        }

        let mut builder = QueryBuilder::<Sqlite>::new(PREFIX);
        builder.push(long.as_str());
        let original = builder.sql();
        let (clone, clone_totals) = measure(|| original.clone());
        assert_eq!(clone_totals, (0, 0));
        assert_eq!(clone.as_str().as_ptr(), original.as_str().as_ptr());
        let (_, shared_reset) = measure(|| {
            builder.reset();
        });
        assert_eq!(shared_reset.0, 2);
        assert!(shared_reset.1 < 128);
        assert_eq!(builder.sql().as_str(), PREFIX);
        assert_eq!(clone.as_str().len(), PREFIX.len() + long.len());

        builder.push(long.as_str());
        let (_, unique_reset) = measure(|| {
            builder.reset();
        });
        assert_eq!(unique_reset, (0, 0));
        let (_, unique_regrowth) = measure(|| {
            builder.push(long.as_str());
        });
        assert_eq!(unique_regrowth, (0, 0));
        println!(
            "arc clone: {clone_totals:?}; shared reset: {shared_reset:?}; unique reset: {unique_reset:?}"
        );
    }
}
