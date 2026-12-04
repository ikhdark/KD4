// Annoying how deprecation warnings trigger in the same module as the deprecated item.
#![allow(deprecated)]
// Cargo features are broken in this file.
// `AnyKind` may return at some point but it won't be a simple enum.
#![allow(unexpected_cfgs)]

use crate::error::Error;
use std::str::FromStr;

/// Legacy URL classifier. Its compile-time features do not describe the
/// runtime drivers installed with [`super::driver::install_drivers`].
#[deprecated = "not used or returned by any API"]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AnyKind {
    #[cfg(feature = "postgres")]
    Postgres,

    #[cfg(feature = "mysql")]
    MySql,

    #[cfg(feature = "_sqlite")]
    Sqlite,

    #[cfg(feature = "mssql")]
    Mssql,
}

impl FromStr for AnyKind {
    type Err = Error;

    fn from_str(url: &str) -> Result<Self, Self::Err> {
        let scheme = url.split_once(':').map_or("", |(scheme, _)| scheme);
        match scheme {
            #[cfg(feature = "postgres")]
            _ if scheme.eq_ignore_ascii_case("postgres") || scheme.eq_ignore_ascii_case("postgresql") => {
                Ok(AnyKind::Postgres)
            }

            #[cfg(not(feature = "postgres"))]
            _ if scheme.eq_ignore_ascii_case("postgres") || scheme.eq_ignore_ascii_case("postgresql") => {
                Err(Error::Configuration("database URL has the scheme of a PostgreSQL database but the `postgres` feature is not enabled".into()))
            }

            #[cfg(feature = "mysql")]
            _ if scheme.eq_ignore_ascii_case("mysql") || scheme.eq_ignore_ascii_case("mariadb") => {
                Ok(AnyKind::MySql)
            }

            #[cfg(not(feature = "mysql"))]
            _ if scheme.eq_ignore_ascii_case("mysql") || scheme.eq_ignore_ascii_case("mariadb") => {
                Err(Error::Configuration("database URL has the scheme of a MySQL database but the `mysql` feature is not enabled".into()))
            }

            #[cfg(feature = "_sqlite")]
            _ if scheme.eq_ignore_ascii_case("sqlite") => {
                Ok(AnyKind::Sqlite)
            }

            #[cfg(not(feature = "_sqlite"))]
            _ if scheme.eq_ignore_ascii_case("sqlite") => {
                Err(Error::Configuration("database URL has the scheme of a SQLite database but the `sqlite` feature is not enabled".into()))
            }

            #[cfg(feature = "mssql")]
            _ if scheme.eq_ignore_ascii_case("mssql") || scheme.eq_ignore_ascii_case("sqlserver") => {
                Ok(AnyKind::Mssql)
            }

            #[cfg(not(feature = "mssql"))]
            _ if scheme.eq_ignore_ascii_case("mssql") || scheme.eq_ignore_ascii_case("sqlserver") => {
                Err(Error::Configuration("database URL has the scheme of a MSSQL database but the `mssql` feature is not enabled".into()))
            }

            _ => Err(Error::Configuration("unrecognized database URL scheme".into()))
        }
    }
}

#[test]
fn parsing_legacy_schemes_ignores_ascii_case() {
    for (spelling, canonical) in [
        ("PoStGrEs", "postgres"),
        ("POSTGRESQL", "postgresql"),
        ("MySQL", "mysql"),
        ("MARIADB", "mariadb"),
        ("SQLITE", "sqlite"),
        ("MsSql", "mssql"),
        ("SQLSERVER", "sqlserver"),
    ] {
        let legacy_result = |scheme| {
            format!("{scheme}://localhost/db")
                .parse::<AnyKind>()
                .map_err(|error| error.to_string())
        };
        let expected_backend = match canonical {
            "postgres" | "postgresql" => "PostgreSQL",
            "mysql" | "mariadb" => "MySQL",
            "sqlite" => "SQLite",
            _ => "MSSQL",
        };

        let expected = legacy_result(canonical);
        if let Some(error) = expected.as_ref().err() {
            assert!(error.contains(expected_backend));
        }
        assert_eq!(legacy_result(spelling), expected);
    }
}

#[test]
fn unrecognized_url_error_does_not_format_the_input() {
    for input in [
        "unknown://USER_MARK:PASSWORD_MARK@host?token=QUERY_MARK",
        "MALFORMED_MARK",
    ] {
        let error = input.parse::<AnyKind>().unwrap_err();
        assert_eq!(
            error.to_string(),
            "error with configuration: unrecognized database URL scheme"
        );
    }
}
