//! Owns the list of runtime database files with their paths.

use std::path::Path;
use std::path::PathBuf;

use crate::LOGS_DB_FILENAME;
use crate::STATE_DB_FILENAME;
use crate::telemetry::DbKind;

/// Name the databases in diagnostics; callers tell them apart by these.
pub const STATE_DB_LABEL: &str = "state DB";
pub const LOG_DB_LABEL: &str = "log DB";

#[derive(Clone, Copy)]
pub(super) struct RuntimeDbSpec {
    pub(super) label: &'static str,
    pub(super) filename: &'static str,
    pub(super) kind: DbKind,
    pub(super) open_phase: &'static str,
    pub(super) migrate_phase: &'static str,
}

impl RuntimeDbSpec {
    pub(super) fn path(self, codex_home: &Path) -> PathBuf {
        codex_home.join(self.filename)
    }
}

pub(super) const STATE_DB: RuntimeDbSpec = RuntimeDbSpec {
    label: STATE_DB_LABEL,
    filename: STATE_DB_FILENAME,
    kind: DbKind::State,
    open_phase: "open_state",
    migrate_phase: "migrate_state",
};

pub(super) const LOGS_DB: RuntimeDbSpec = RuntimeDbSpec {
    label: LOG_DB_LABEL,
    filename: LOGS_DB_FILENAME,
    kind: DbKind::Logs,
    open_phase: "open_logs",
    migrate_phase: "migrate_logs",
};

pub(super) const RUNTIME_DBS: [RuntimeDbSpec; 2] = [STATE_DB, LOGS_DB];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeDbPath {
    pub label: &'static str,
    pub path: PathBuf,
}

pub fn state_db_path(codex_home: &Path) -> PathBuf {
    STATE_DB.path(codex_home)
}

pub fn logs_db_path(codex_home: &Path) -> PathBuf {
    LOGS_DB.path(codex_home)
}

pub fn runtime_db_paths(codex_home: &Path) -> Vec<RuntimeDbPath> {
    RUNTIME_DBS
        .iter()
        .map(|spec| RuntimeDbPath {
            label: spec.label,
            path: spec.path(codex_home),
        })
        .collect()
}
