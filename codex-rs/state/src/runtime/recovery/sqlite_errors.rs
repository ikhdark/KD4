//! Owns which SQLite failures mean corruption or lock contention.

use std::borrow::Cow;
use std::path::Path;
use std::path::PathBuf;

#[derive(Debug)]
pub(crate) struct RuntimeDbInitError {
    label: &'static str,
    operation: &'static str,
    path: PathBuf,
    source: anyhow::Error,
}

impl RuntimeDbInitError {
    pub(crate) fn new(
        label: &'static str,
        operation: &'static str,
        path: &Path,
        source: anyhow::Error,
    ) -> Self {
        Self {
            label,
            operation,
            path: path.to_path_buf(),
            source,
        }
    }

    pub(super) fn path(&self) -> &Path {
        self.path.as_path()
    }
}

impl std::fmt::Display for RuntimeDbInitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "failed to {} {} at {}: {}",
            self.operation,
            self.label,
            self.path.display(),
            self.source
        )
    }
}

impl std::error::Error for RuntimeDbInitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

pub fn runtime_db_path_for_corruption_error(err: &anyhow::Error) -> Option<PathBuf> {
    if !is_sqlite_corruption_error(err) {
        return None;
    }
    err.chain()
        .find_map(|source| source.downcast_ref::<RuntimeDbInitError>())
        .map(|err| err.path().to_path_buf())
}

pub(in crate::runtime) const SQLITE_ERROR: i32 = 1;
pub(in crate::runtime) const SQLITE_READONLY: i32 = 8;
pub(in crate::runtime) const SQLITE_IOERR: i32 = 10;
pub(in crate::runtime) const SQLITE_CANTOPEN: i32 = 14;

/// The result code without SQLite's extended detail.
pub(in crate::runtime) fn sqlite_primary_code(err: &anyhow::Error) -> Option<i32> {
    let code = err.downcast_ref::<sqlx::Error>()?.as_database_error()?.code()?;
    Some(code.parse::<i32>().ok()? & 0xff)
}

/// The file could be read, and its content is damaged or lacks what was asked for.
pub(in crate::runtime) fn sqlite_content_error(err: &anyhow::Error) -> bool {
    is_sqlite_corruption_error(err) || sqlite_primary_code(err) == Some(SQLITE_ERROR)
}

pub fn is_sqlite_corruption_error(err: &anyhow::Error) -> bool {
    err.chain().any(sqlite_error_source_is_corruption)
}

fn sqlite_error_source_is_corruption(source: &(dyn std::error::Error + 'static)) -> bool {
    let Some(err) = source.downcast_ref::<sqlx::Error>() else {
        return false;
    };
    let sqlx::Error::Database(database_error) = err else {
        return false;
    };
    sqlite_error_detail_is_corruption(database_error.message())
        || database_error
            .code()
            .is_some_and(sqlite_database_code_is_corruption)
}

fn sqlite_database_code_is_corruption(code: Cow<'_, str>) -> bool {
    matches!(
        code.as_ref().to_ascii_lowercase().as_str(),
        "11" | "26" | "sqlite_corrupt" | "sqlite_notadb"
    )
}

pub fn sqlite_error_detail_is_corruption(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    detail.contains("database disk image is malformed")
        || detail.contains("database schema is malformed")
        || detail.contains("database is corrupt")
        || detail.contains("file is not a database")
        || detail.contains("sqlite_corrupt")
        || detail.contains("sqlite_notadb")
        || detail.contains("(code: 11)")
        || detail.contains("(code: 26)")
}

pub fn sqlite_error_detail_is_lock(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    detail.contains("database is locked") || detail.contains("database is busy")
}
