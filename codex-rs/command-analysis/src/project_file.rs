//! Owns whether the project keeps a file.

use std::path::Path;
use std::path::PathBuf;

use codex_git_utils::get_git_repo_root;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;

/// The repository of a path, and its place in there as Git writes it.
pub(crate) fn repository_place(path: &AbsolutePathBuf) -> Option<(PathBuf, String)> {
    let root = get_git_repo_root(path)?;
    let relative = path.strip_prefix(&root).ok()?.to_string_lossy().replace('\\', "/");
    Some((root, relative))
}

/// Not when its repository ignores it, nor when it lies outside every repository and the
/// workspace. A file that cannot be placed counts as kept.
pub(crate) async fn belongs_to_project(workspace: &PathUri, path: &PathUri) -> bool {
    let Ok(path) = path.to_abs_path() else { return true; };
    let Some((root, relative)) = repository_place(&path) else {
        let Ok(workspace) = workspace.to_abs_path() else { return true; };
        // Patch paths are resolved through links, the workspace is as the user named it.
        return is_inside(&path, &workspace)
            || workspace.canonicalize().is_ok_and(|workspace| is_inside(&path, &workspace));
    };
    relative.is_empty()
        || codex_git_utils::ignored_paths(root, vec![relative]).await.map_or(true, |ignored| ignored.is_empty())
}

fn is_inside(path: &Path, folder: &Path) -> bool {
    let folded = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
    folded(path).starts_with(folded(folder))
}
