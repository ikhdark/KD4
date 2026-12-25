//! Owns what is known about a path that does not exist.

use std::time::Duration;

pub(super) const MISSING_PATH_SUGGESTION_TIMEOUT: Duration = Duration::from_millis(50);

// Walk relative to pinned parents. Only a genuine missing component is
// absence; links, inaccessible ancestors and existing non-directories fail.
pub(in crate::tools::handlers) async fn confirmed_missing(path: std::path::PathBuf) -> bool {
    crate::tools::run_blocking_command_analysis(move || {
        codex_file_system::lock_directory_chain(&path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    }).await.unwrap_or(false)
}
