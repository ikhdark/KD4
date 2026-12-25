//! Owns deciding which main repository a checkout inherits trust from.

use codex_file_system::ExecutorFileSystem;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;

use super::repository_root::get_git_repo_root_with_fs;

/// Resolve the path that should be used for trust checks. Similar to
/// `[get_git_repo_root]`, but resolves to the root of the main
/// repository. Handles worktrees via filesystem inspection without invoking
/// the `git` executable.
pub async fn resolve_root_git_project_for_trust(
    fs: &dyn ExecutorFileSystem,
    cwd: &AbsolutePathBuf,
) -> Option<AbsolutePathBuf> {
    let repo_root = get_git_repo_root_with_fs(fs, cwd).await?;
    resolve_root_git_project_for_trust_from_checkout(fs, &repo_root).await
}

/// Resolve trust identity for a checkout root already discovered by the caller.
/// This performs the same linked-worktree interpretation without walking cwd again.
pub async fn resolve_root_git_project_for_trust_from_checkout(
    fs: &dyn ExecutorFileSystem,
    repo_root: &AbsolutePathBuf,
) -> Option<AbsolutePathBuf> {
    let dot_git = repo_root.join(".git");
    let dot_git_uri = PathUri::from_abs_path(&dot_git);
    if fs
        .get_metadata(&dot_git_uri, /*sandbox*/ None)
        .await
        .ok()?
        .is_directory
    {
        return Some(repo_root.clone());
    }

    let git_dir_s = fs
        .read_file_text(&dot_git_uri, /*sandbox*/ None)
        .await
        .ok()?;
    let git_dir_rel = git_dir_s.trim().strip_prefix("gitdir:")?.trim();
    if git_dir_rel.is_empty() {
        return None;
    }

    // Resolve pointer text using the selected target's native convention.
    let git_dir_uri = PathUri::from_abs_path(repo_root).join(git_dir_rel).ok()?;
    let worktrees_dir = git_dir_uri.parent()?;
    if worktrees_dir.encoded_path().trim_end_matches('/').rsplit('/').next() != Some("worktrees") {
        return None;
    }

    let common_uri = worktrees_dir.parent()?;
    if common_uri.encoded_path().trim_end_matches('/').rsplit('/').next() != Some(".git") {
        return None;
    }
    for directory in [&git_dir_uri, &common_uri] {
        if !fs.get_metadata(directory, None).await.ok()?.is_directory {
            return None;
        }
    }
    // The path shape alone is not authority. Authenticate both the worktree
    // backlink and its common directory on the selected filesystem.
    let backlink = fs.read_file_text(&git_dir_uri.join("gitdir").ok()?, None).await.ok()?;
    let backlink = git_dir_uri.join(backlink.trim()).ok()?;
    if fs.canonicalize(&backlink, None).await.ok()?
        != fs.canonicalize(&dot_git_uri, None).await.ok()?
    {
        return None;
    }
    // A symlink to another checkout's .git file has the same marker identity,
    // but does not make this directory that worktree. Authenticate its parent
    // separately, while still accepting aliases of the whole checkout.
    let backlink_root = backlink.parent()?;
    let checkout_root = PathUri::from_abs_path(repo_root);
    if fs.canonicalize(&backlink_root, None).await.ok()?
        != fs.canonicalize(&checkout_root, None).await.ok()?
    {
        return None;
    }
    let commondir = fs.read_file_text(&git_dir_uri.join("commondir").ok()?, None).await.ok()?;
    let commondir = git_dir_uri.join(commondir.trim()).ok()?;
    if fs.canonicalize(&commondir, None).await.ok()?
        != fs.canonicalize(&common_uri, None).await.ok()?
    {
        return None;
    }
    common_uri.parent()?.to_abs_path().ok()
}
