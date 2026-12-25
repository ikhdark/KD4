//! Owns the commit, remote or dirtiness metadata shown for a repository.

use std::collections::BTreeMap;

use codex_git_utils::GitWorkspaceMetadata;
use codex_git_utils::get_git_remote_urls_result;
use codex_git_utils::get_has_changes;
use codex_git_utils::get_head_commit_hash_result;
use codex_utils_absolute_path::AbsolutePathBuf;

#[derive(Clone)]
pub(crate) struct GitWorkspaceMetadataSource {
    pub(super) cwd: AbsolutePathBuf,
    pub(super) repo_root: AbsolutePathBuf,
}

impl std::fmt::Debug for GitWorkspaceMetadataSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GitWorkspaceMetadataSource")
            .field("cwd", &self.cwd)
            .field("repo_root", &self.repo_root)
            .finish_non_exhaustive()
    }
}

impl GitWorkspaceMetadataSource {
    pub(crate) fn repo_root(&self) -> &AbsolutePathBuf {
        &self.repo_root
    }

    pub(crate) async fn metadata(&self) -> GitWorkspaceMetadata {
        let (stable, has_changes) = tokio::join!(
            self.stable_metadata(),
            get_has_changes(self.cwd.as_path()),
        );
        GitWorkspaceMetadata {
            associated_remote_urls: stable.associated_remote_urls,
            latest_git_commit_hash: stable.latest_git_commit_hash,
            has_changes,
        }
    }

    async fn stable_metadata(&self) -> StableGitMetadata {
        let (head, remotes) = tokio::join!(
            get_head_commit_hash_result(self.cwd.as_path()),
            get_git_remote_urls_result(self.cwd.as_path()),
        );
        StableGitMetadata {
            associated_remote_urls: remotes.ok().flatten(),
            latest_git_commit_hash: head.ok().flatten().map(|sha| sha.0),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct StableGitMetadata {
    associated_remote_urls: Option<BTreeMap<String, String>>,
    latest_git_commit_hash: Option<String>,
}
