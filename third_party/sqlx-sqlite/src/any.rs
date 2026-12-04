use crate::{
    Either, Sqlite, SqliteArgumentValue, SqliteArguments, SqliteColumn, SqliteConnectOptions,
    SqliteConnection, SqliteQueryResult, SqliteRow, SqliteTransactionManager, SqliteTypeInfo,
};
use futures_core::future::BoxFuture;
use futures_core::stream::BoxStream;
use futures_util::{FutureExt, StreamExt, TryFutureExt, TryStreamExt};

use sqlx_core::any::{
    AnyArguments, AnyColumn, AnyConnectOptions, AnyConnectionBackend, AnyQueryResult, AnyRow,
    AnyStatement, AnyTypeInfo, AnyTypeInfoKind, AnyValueKind,
};
use sqlx_core::sql_str::SqlStr;

use crate::arguments::SqliteArgumentsBuffer;
use crate::type_info::DataType;
use sqlx_core::connection::{ConnectOptions, Connection};
use sqlx_core::database::Database;
use sqlx_core::executor::Executor;
use sqlx_core::transaction::TransactionManager;
use std::pin::pin;
use std::sync::Arc;

sqlx_core::declare_driver_with_optional_migrate!(DRIVER = Sqlite);

impl AnyConnectionBackend for SqliteConnection {
    fn name(&self) -> &str {
        <Sqlite as Database>::NAME
    }

    fn close(self: Box<Self>) -> BoxFuture<'static, sqlx_core::Result<()>> {
        Connection::close(*self).boxed()
    }

    fn close_hard(self: Box<Self>) -> BoxFuture<'static, sqlx_core::Result<()>> {
        Connection::close_hard(*self).boxed()
    }

    fn ping(&mut self) -> BoxFuture<'_, sqlx_core::Result<()>> {
        Connection::ping(self).boxed()
    }

    fn begin(&mut self, statement: Option<SqlStr>) -> BoxFuture<'_, sqlx_core::Result<()>> {
        SqliteTransactionManager::begin(self, statement).boxed()
    }

    fn begin_rollback_marker(&self) -> Option<usize> {
        SqliteTransactionManager::begin_rollback_marker(self)
    }

    fn commit(&mut self) -> BoxFuture<'_, sqlx_core::Result<()>> {
        SqliteTransactionManager::commit(self).boxed()
    }

    fn rollback(&mut self) -> BoxFuture<'_, sqlx_core::Result<()>> {
        SqliteTransactionManager::rollback(self).boxed()
    }

    fn start_rollback(&mut self) {
        SqliteTransactionManager::start_rollback(self)
    }

    fn get_transaction_depth(&self) -> usize {
        SqliteTransactionManager::get_transaction_depth(self)
    }

    fn shrink_buffers(&mut self) {
        // NO-OP.
    }

    fn flush(&mut self) -> BoxFuture<'_, sqlx_core::Result<()>> {
        Connection::flush(self).boxed()
    }

    fn should_flush(&self) -> bool {
        Connection::should_flush(self)
    }

    #[cfg(feature = "migrate")]
    fn as_migrate(
        &mut self,
    ) -> sqlx_core::Result<&mut (dyn sqlx_core::migrate::Migrate + Send + 'static)> {
        Ok(self)
    }

    fn fetch_many(
        &mut self,
        query: SqlStr,
        persistent: bool,
        arguments: Option<AnyArguments>,
    ) -> BoxStream<'_, sqlx_core::Result<Either<AnyQueryResult, AnyRow>>> {
        let persistent = persistent && arguments.is_some();
        let args = arguments.map(map_arguments);

        Box::pin(
            self.worker
                .execute(query, args, self.row_channel_size, persistent, None)
                .map_ok(flume::Receiver::into_stream)
                .try_flatten_stream()
                .map(
                    move |res: sqlx_core::Result<Either<SqliteQueryResult, SqliteRow>>| match res? {
                        Either::Left(result) => Ok(Either::Left(result.into())),
                        Either::Right(row) => Ok(Either::Right(AnyRow::try_from(&row)?)),
                    },
                ),
        )
    }

    fn fetch_optional(
        &mut self,
        query: SqlStr,
        persistent: bool,
        arguments: Option<AnyArguments>,
    ) -> BoxFuture<'_, sqlx_core::Result<Option<AnyRow>>> {
        let persistent = persistent && arguments.is_some();
        let args = arguments.map(map_arguments);

        Box::pin(async move {
            let mut stream = pin!(
                self.worker
                    .execute(query, args, self.row_channel_size, persistent, Some(1))
                    .map_ok(flume::Receiver::into_stream)
                    .await?
            );

            if let Some(Either::Right(row)) = stream.try_next().await? {
                return Ok(Some(AnyRow::try_from(&row)?));
            }

            Ok(None)
        })
    }

    fn prepare_with<'c, 'q: 'c>(
        &'c mut self,
        sql: SqlStr,
        _parameters: &[AnyTypeInfo],
    ) -> BoxFuture<'c, sqlx_core::Result<AnyStatement>> {
        Box::pin(async move {
            let statement = Executor::prepare_with(self, sql, &[]).await?;
            let column_names = statement.column_names.clone();
            AnyStatement::try_from_statement(statement, column_names)
        })
    }

    #[cfg(feature = "offline")]
    fn describe(
        &mut self,
        sql: SqlStr,
    ) -> BoxFuture<'_, sqlx_core::Result<sqlx_core::describe::Describe<sqlx_core::any::Any>>> {
        Box::pin(async move { Executor::describe(self, sql).await?.try_into_any() })
    }
}

impl<'a> TryFrom<&'a SqliteTypeInfo> for AnyTypeInfo {
    type Error = sqlx_core::Error;

    fn try_from(sqlite_type: &'a SqliteTypeInfo) -> Result<Self, Self::Error> {
        Ok(AnyTypeInfo {
            kind: match &sqlite_type.0 {
                DataType::Null => AnyTypeInfoKind::Null,
                DataType::Int4 => AnyTypeInfoKind::Integer,
                DataType::Integer => AnyTypeInfoKind::BigInt,
                DataType::Float => AnyTypeInfoKind::Double,
                DataType::Blob => AnyTypeInfoKind::Blob,
                DataType::Text => AnyTypeInfoKind::Text,
                _ => {
                    return Err(sqlx_core::Error::AnyDriverError(
                        format!("Any driver does not support the SQLite type {sqlite_type:?}")
                            .into(),
                    ))
                }
            },
        })
    }
}

impl<'a> TryFrom<&'a SqliteColumn> for AnyColumn {
    type Error = sqlx_core::Error;

    fn try_from(col: &'a SqliteColumn) -> Result<Self, Self::Error> {
        let type_info =
            AnyTypeInfo::try_from(&col.type_info).map_err(|e| sqlx_core::Error::ColumnDecode {
                index: col.name.to_string(),
                source: e.into(),
            })?;

        Ok(AnyColumn {
            ordinal: col.ordinal,
            name: col.name.clone(),
            type_info,
        })
    }
}

impl<'a> TryFrom<&'a SqliteRow> for AnyRow {
    type Error = sqlx_core::Error;

    fn try_from(row: &'a SqliteRow) -> Result<Self, Self::Error> {
        AnyRow::map_from(row, row.column_names.clone())
    }
}

impl<'a> TryFrom<&'a AnyConnectOptions> for SqliteConnectOptions {
    type Error = sqlx_core::Error;

    fn try_from(opts: &'a AnyConnectOptions) -> Result<Self, Self::Error> {
        let mut opts_out = SqliteConnectOptions::from_url(&opts.database_url)?;
        opts_out.log_settings = opts.log_settings.clone();

        Ok(opts_out)
    }
}

// Infallible alternative to AnyArguments::convert_into()
fn map_arguments(args: AnyArguments) -> SqliteArguments {
    let values = args
        .values
        .0
        .into_iter()
        .map(|val| match val {
            AnyValueKind::Null(_) => SqliteArgumentValue::Null,
            AnyValueKind::Bool(b) => SqliteArgumentValue::Int(b as i32),
            AnyValueKind::SmallInt(i) => SqliteArgumentValue::Int(i as i32),
            AnyValueKind::Integer(i) => SqliteArgumentValue::Int(i),
            AnyValueKind::BigInt(i) => SqliteArgumentValue::Int64(i),
            AnyValueKind::Real(r) => SqliteArgumentValue::Double(r as f64),
            AnyValueKind::Double(d) => SqliteArgumentValue::Double(d),
            AnyValueKind::Text(t) => SqliteArgumentValue::Text(Arc::new(t.to_string())),
            AnyValueKind::Blob(b) => SqliteArgumentValue::Blob(Arc::new(b.to_vec())),
            // AnyValueKind is `#[non_exhaustive]` but we should have covered everything
            _ => unreachable!("BUG: missing mapping for {val:?}"),
        })
        .collect();

    SqliteArguments {
        values: SqliteArgumentsBuffer::new(values),
    }
}

impl From<SqliteQueryResult> for AnyQueryResult {
    fn from(done: SqliteQueryResult) -> Self {
        // logic as per: https://www.sqlite.org/c3ref/last_insert_rowid.html
        let last_insert_id = match done.last_insert_rowid() {
            0 => None,
            n => Some(n),
        };
        AnyQueryResult {
            rows_affected: done.rows_affected(),
            last_insert_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx_core::any::{driver::install_drivers, Any, AnyArgumentBuffer, AnyConnection};
    use sqlx_core::encode::{Encode, IsNull};
    use sqlx_core::error::BoxDynError;
    use sqlx_core::query::query;
    use sqlx_core::query_builder::QueryBuilder;
    use sqlx_core::row::Row;
    use sqlx_core::types::Type;
    use sqlx_core::value::{Value, ValueRef};

    enum TestBind {
        Null,
        Fails,
    }

    impl Type<Any> for TestBind {
        fn type_info() -> AnyTypeInfo {
            <String as Type<Any>>::type_info()
        }
    }

    impl Encode<'_, Any> for TestBind {
        fn encode_by_ref(&self, buf: &mut AnyArgumentBuffer) -> Result<IsNull, BoxDynError> {
            match self {
                Self::Null => Ok(IsNull::Yes),
                Self::Fails => {
                    buf.0.push(AnyValueKind::Text(Arc::new("wrong".into())));
                    Err("test encoding error".into())
                }
            }
        }
    }

    #[test]
    fn any_sqlite_bind_recovery_row_types_and_column_errors() -> sqlx_core::Result<()> {
        futures_executor::block_on(async {
            static DRIVERS: &[sqlx_core::any::driver::AnyDriver] = &[DRIVER];
            install_drivers(DRIVERS).unwrap();
            let mut connection = <AnyConnection as Connection>::connect("sqlite::memory:").await?;

            query::<Any>("CREATE TABLE entries (id INTEGER, label TEXT, extra TEXT)")
                .execute(&mut connection)
                .await?;
            let mut insert = query::<Any>("INSERT INTO entries VALUES (?, ?, ?)");
            insert.try_bind(17_i64).unwrap();
            assert_eq!(
                insert.try_bind(TestBind::Fails).unwrap_err().to_string(),
                "test encoding error"
            );
            insert.try_bind(TestBind::Null).unwrap();
            insert.try_bind(Some("kept")).unwrap();
            insert.execute(&mut connection).await?;

            let row = query::<Any>("SELECT id, label, extra, NULL FROM entries")
                .fetch_one(&mut connection)
                .await?;
            assert_eq!(row.try_get::<i64, _>("id")?, 17);
            assert_eq!(row.try_get::<Option<String>, _>("label")?, None);
            assert_eq!(row.try_get::<&str, _>("extra")?, "kept");
            let mismatch = row.try_get::<Vec<u8>, _>("extra").unwrap_err();
            assert!(matches!(mismatch, sqlx_core::Error::ColumnDecode { .. }));
            assert!(!mismatch.to_string().contains("kept"));
            let typed = row.try_get_raw("label")?;
            assert!(typed.is_null());
            assert_eq!(typed.type_info().kind(), AnyTypeInfoKind::Text);
            assert_eq!(
                ValueRef::to_owned(&typed).type_info().kind(),
                AnyTypeInfoKind::Text
            );
            let untyped = row.try_get_raw(3)?;
            assert!(untyped.is_null());
            assert_eq!(untyped.type_info().kind(), AnyTypeInfoKind::Null);

            let mut builder = QueryBuilder::<Any>::new("SELECT ");
            builder.push_bind(None::<i32>).push(", ").push_bind(23_i64);
            assert_eq!(builder.sql().as_str(), "SELECT ?, ?");
            let row = builder.build().fetch_one(&mut connection).await?;
            assert_eq!(row.try_get::<Option<i32>, _>(0)?, None);
            assert_eq!(row.try_get::<i64, _>(1)?, 23);

            let error = query::<Any>("SELECT 1, CAST(x'FF' AS TEXT)")
                .fetch_one(&mut connection)
                .await
                .err()
                .expect("invalid UTF-8 must fail value decoding");
            match error {
                sqlx_core::Error::ColumnDecode { index, source } => {
                    assert_eq!(index, "1");
                    assert!(source.is::<std::str::Utf8Error>());
                }
                other => panic!("expected a ColumnDecode error, got {other:?}"),
            }

            connection.close().await
        })
    }

    #[test]
    fn sqlite_without_statement_cache_still_executes_persistent_queries() -> sqlx_core::Result<()> {
        futures_executor::block_on(async {
            let mut connection = "sqlite::memory:"
                .parse::<SqliteConnectOptions>()?
                .statement_cache_capacity(0)
                .connect()
                .await?;
            for value in [31_i32, 43] {
                let row = query::<Sqlite>("SELECT ?")
                    .bind(value)
                    .fetch_one(&mut connection)
                    .await?;
                assert_eq!(row.try_get::<i32, _>(0)?, value);
                assert_eq!(Connection::cached_statements_size(&connection), 0);
            }
            Connection::close(connection).await
        })
    }
}
