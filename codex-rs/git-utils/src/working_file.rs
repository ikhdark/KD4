//! Owns reading one working-tree file that belongs to the repository itself.

use std::io::Read;
use std::path::Path;

use crate::git_path::repository_root;
use crate::operations::GitCommandControl;

const NOT_A_WORKING_TREE_FILE: &str = "line history requires a regular file inside the repository";
const INVALID_WORKING_TREE_PATH: &str = "invalid working-tree path";
const PATH_NOT_ATTRIBUTABLE: &str = "path is neither tracked at the baseline commit nor exactly an untracked file of this repository (check case, symlinked directories and submodules)";

/// Bytes of a regular file inside the repository, or None when it is larger than `limit`.
pub(crate) fn read_working_file(
    root: &Path,
    path: &str,
    limit: usize,
) -> Result<Option<Vec<u8>>, String> {
    let live = root.join(path);
    let canonical_root = root.canonicalize().map_err(|error| error.to_string())?;
    let canonical_path = live.canonicalize().map_err(|error| error.to_string())?;
    if !canonical_path.starts_with(&canonical_root)
        || !std::fs::symlink_metadata(&live)
            .map_err(|error| error.to_string())?
            .is_file()
    {
        return Err(NOT_A_WORKING_TREE_FILE.into());
    }
    let file = codex_file_system::open_regular_file_no_follow(&canonical_root.join(path))
        .map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    Ok((bytes.len() <= limit).then_some(bytes))
}

/// Untracked bytes have no history to follow. Require the exact on-disk name and this
/// repository as owner, so case aliases, symlinked directories, submodules and nested
/// repositories never pose as new uncommitted files.
pub(crate) fn require_owned_untracked_path(
    root: &Path,
    path: &str,
    control: &GitCommandControl,
) -> Result<(), String> {
    let live = root.join(path);
    let canonical_root = root.canonicalize().map_err(|error| error.to_string())?;
    let canonical_path = live.canonicalize().map_err(|error| error.to_string())?;
    let Ok(inside) = canonical_path.strip_prefix(&canonical_root) else {
        return Err(NOT_A_WORKING_TREE_FILE.into());
    };
    let exact = inside.iter().eq(path.split('/').map(std::ffi::OsStr::new));
    let parent = live.parent().ok_or(INVALID_WORKING_TREE_PATH)?;
    let owner = repository_root(parent, control)?
        .canonicalize()
        .map_err(|error| error.to_string())?;
    if !exact || owner != canonical_root {
        return Err(PATH_NOT_ATTRIBUTABLE.into());
    }
    Ok(())
}
