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

/// Names that many folders have, so that another file with the name proves nothing.
const COMMON_NAMES: [&str; 14] = [
    "mod.rs", "lib.rs", "main.rs", "build.rs", "cargo.toml", "package.json", "tsconfig.json", "index.js",
    "index.ts", "index.tsx", "index.html", "index.css", "types.ts", "__init__.py",
];

/// The file below the working directory that has the name of the missing one, if the search
/// near the missing path finds exactly one.
pub(in crate::tools::handlers) async fn only_file_with_same_name(missing: &Path, cwd: &Path) -> Option<PathBuf> {
    let name = missing.file_name()?.to_str()?.to_ascii_lowercase();
    if COMMON_NAMES.contains(&name.as_str()) {
        return None;
    }
    let found = nearest_existing_paths(missing.to_owned(), cwd.to_owned()).await;
    let mut same = found.into_iter().filter(|path| {
        path.starts_with(cwd) && path.is_file()
            && path.file_name().and_then(|found| found.to_str()).is_some_and(|found| found.eq_ignore_ascii_case(&name))
    });
    same.next().filter(|_| same.next().is_none())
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
