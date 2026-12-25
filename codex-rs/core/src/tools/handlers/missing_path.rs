//! Owns what is known about a path that does not exist.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

const MISSING_PATH_SUGGESTION_TIMEOUT: Duration = Duration::from_millis(50);

pub(in crate::tools::handlers) const SUGGESTION_LABEL: &str = "Possible existing paths (not verified replacements):";

/// Existing paths that resemble the missing one, best first, or none when the
/// search takes longer than a failure should wait for it.
pub(in crate::tools::handlers) async fn nearest_existing_paths(missing: PathBuf, cwd: PathBuf) -> Vec<PathBuf> {
    tokio::time::timeout(
        MISSING_PATH_SUGGESTION_TIMEOUT,
        crate::tools::run_blocking_command_analysis(move || {
            codex_command_analysis::command_search::nearest_existing_paths(&missing, &cwd)
        }),
    )
    .await
    .map(Result::unwrap_or_default)
    .unwrap_or_default()
}

/// The line that offers these paths under a failure, or nothing without any.
pub(in crate::tools::handlers) fn suggestion_note(suggestions: &[PathBuf]) -> Option<String> {
    (!suggestions.is_empty()).then(|| {
        format!(
            "\n{SUGGESTION_LABEL} {}",
            suggestions
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

/// Whether absence is an observation rather than a failure to look. The caller
/// checks that the filesystem is this host's and that all of it is readable.
pub(in crate::tools::handlers) async fn absence_is_settled(
    missing: &Path,
    cwd: &Path,
    cancellation: &CancellationToken,
) -> bool {
    missing.starts_with(cwd)
        && confirmed_missing(missing.to_owned()).await
        && !cancellation.is_cancelled()
}

// Walk relative to pinned parents. Only a genuine missing component is
// absence; links, inaccessible ancestors and existing non-directories fail.
async fn confirmed_missing(path: PathBuf) -> bool {
    crate::tools::run_blocking_command_analysis(move || {
        codex_file_system::lock_directory_chain(&path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    }).await.unwrap_or(false)
}
