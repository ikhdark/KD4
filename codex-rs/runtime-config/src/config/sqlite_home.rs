//! Owns reading the SQLite home from the environment.

use std::path::Path;
use std::path::PathBuf;

/// Whether the runtime SQLite home fallback has a usable environment value.
pub fn sqlite_home_environment_applies(resolved_cwd: &Path) -> bool {
    resolve_sqlite_home_env(resolved_cwd).is_some()
}

pub(super) fn resolve_sqlite_home_env(resolved_cwd: &Path) -> Option<PathBuf> {
    resolve_sqlite_home_env_value(
        std::env::var_os(codex_state::SQLITE_HOME_ENV)?,
        resolved_cwd,
    )
}

fn resolve_sqlite_home_env_value(raw: std::ffi::OsString, resolved_cwd: &Path) -> Option<PathBuf> {
    let path = match raw.to_str() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            PathBuf::from(trimmed)
        }
        None => PathBuf::from(raw),
    };
    if path.is_absolute() {
        Some(path)
    } else {
        Some(resolved_cwd.join(path))
    }
}
