use crate::any::AnyConnection;
use crate::connection::{ConnectOptions, LogSettings};
use crate::error::Error;
use log::LevelFilter;
use std::fmt;
use std::future::Future;
use std::str::FromStr;
use std::time::Duration;
use url::Url;

/// Opaque options for connecting to a database. These may only be constructed by parsing from
/// a connection url.
///
/// ```text
/// postgres://postgres:password@localhost/database
/// mysql://root:password@localhost/database
/// ```
#[derive(Clone)]
#[non_exhaustive]
pub struct AnyConnectOptions {
    pub database_url: Url,
    pub log_settings: LogSettings,
}
impl fmt::Debug for AnyConnectOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // URL components can carry credentials, including in paths and query strings.
        f.debug_struct("AnyConnectOptions")
            .field("scheme", &self.database_url.scheme())
            .field("log_settings", &self.log_settings)
            .finish_non_exhaustive()
    }
}

impl FromStr for AnyConnectOptions {
    type Err = Error;

    fn from_str(url: &str) -> Result<Self, Self::Err> {
        Ok(AnyConnectOptions {
            database_url: url
                .parse::<Url>()
                .map_err(|e| Error::Configuration(e.into()))?,
            log_settings: LogSettings::default(),
        })
    }
}

impl ConnectOptions for AnyConnectOptions {
    type Connection = AnyConnection;

    fn from_url(url: &Url) -> Result<Self, Error> {
        Ok(AnyConnectOptions {
            database_url: url.clone(),
            log_settings: LogSettings::default(),
        })
    }

    fn to_url_lossy(&self) -> Url {
        self.database_url.clone()
    }

    #[inline]
    fn connect(&self) -> impl Future<Output = Result<AnyConnection, Error>> + Send + '_ {
        AnyConnection::connect(self)
    }

    fn log_statements(mut self, level: LevelFilter) -> Self {
        self.log_settings.statements_level = level;
        self
    }

    fn log_slow_statements(mut self, level: LevelFilter, duration: Duration) -> Self {
        self.log_settings.slow_statements_level = level;
        self.log_settings.slow_statements_duration = duration;
        self
    }
}

impl AnyConnectOptions {}

#[test]
fn debug_does_not_format_url_components() {
    let url = "postgres://USER_MARK:PASSWORD_MARK@host/PATH_MARK?password=QUERY_MARK#FRAGMENT_MARK";
    let options: AnyConnectOptions = url.parse().unwrap();
    for formatted in [format!("{options:?}"), format!("{options:#?}")] {
        assert!(formatted.contains("postgres"));
        assert!(formatted.contains("log_settings"));
        for secret in [
            "USER_MARK",
            "PASSWORD_MARK",
            "PATH_MARK",
            "QUERY_MARK",
            "FRAGMENT_MARK",
        ] {
            assert!(!formatted.contains(secret));
        }
    }
    assert_eq!(options.to_url_lossy().as_str(), url);
}
