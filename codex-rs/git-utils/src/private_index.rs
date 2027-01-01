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
    copy_index(&root.join(strip_git_line_ending(&live)))
        .map_err(|error| format!("cannot copy the Git index: {error}"))
}

/// The temporary directory owns the copy. Git creates it if the live index does not exist.
pub(crate) fn copy_index(live: &Path) -> std::io::Result<(tempfile::TempDir, PathBuf)> {
    let directory = tempfile::tempdir()?;
    let copy = copy_index_into(live, directory.path())?;
    Ok((directory, copy))
}

/// The copy in `directory`, which has the time of the original.
pub(crate) fn copy_index_into(live: &Path, directory: &Path) -> std::io::Result<PathBuf> {
    let copy = directory.join("index");
    // std opens files share-delete, so Git's lock-and-rename updates proceed.
    match std::fs::File::open(live) {
        Ok(mut source) => {
            let modified = source.metadata()?.modified()?;
            let mut target = std::fs::File::create(&copy)?;
            std::io::copy(&mut source, &mut target)?;
            // Git uses the index timestamp to detect racily-clean entries.
            // A fresh timestamp can hide same-size worktree edits whose stat
            // data matches the cache. Preserve it on the private copy only.
            target.set_times(std::fs::FileTimes::new().set_modified(modified))?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(copy)
}
