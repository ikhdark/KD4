//! Owns the temporary index copy that keeps read-only commands from refreshing the real index.

use std::path::Path;
use std::path::PathBuf;

use crate::operations::read::read_git;
use crate::operations::read::strip_git_line_ending;
use crate::operations::GitCommandControl;

/// A private copy of the live index (absent before the first add); Git may
/// rewrite the copy, never the live index or its lock.
pub(crate) fn private_index_copy(
    root: &Path,
    control: &GitCommandControl,
) -> Result<(tempfile::TempDir, PathBuf), String> {
    let live = read_git(
        root,
        &["rev-parse", "--git-path", "index"],
        32 * 1024,
        control,
    )?;
    let live = root.join(strip_git_line_ending(&live));
    let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
    let copy = directory.path().join("index");
    // std opens files share-delete, so Git's lock-and-rename updates proceed.
    match std::fs::File::open(live) {
        Ok(mut source) => {
            let modified = source
                .metadata()
                .and_then(|metadata| metadata.modified())
                .map_err(|error| error.to_string())?;
            let mut target = std::fs::File::create(&copy).map_err(|error| error.to_string())?;
            std::io::copy(&mut source, &mut target).map_err(|error| error.to_string())?;
            // Git uses the index timestamp to detect racily-clean entries.
            // A fresh timestamp can hide same-size worktree edits whose stat
            // data matches the cache. Preserve it on the private copy only.
            target
                .set_times(std::fs::FileTimes::new().set_modified(modified))
                .map_err(|error| error.to_string())?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot copy the Git index: {error}")),
    }
    Ok((directory, copy))
}
