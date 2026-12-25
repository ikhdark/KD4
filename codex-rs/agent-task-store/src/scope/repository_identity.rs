//! Owns the identity of a checkout with its Git lineage.

use std::path::Path;
use std::path::PathBuf;

use sha2::Digest;
use sha2::Sha256;

use crate::StoreError;
use crate::StoreResult;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RepositoryIdentity {
    pub id: String,
    pub workspace_id: String,
    pub canonical_root: PathBuf,
    pub canonical_path: String,
}

pub(crate) fn repository_identity(repo_root: &Path) -> StoreResult<RepositoryIdentity> {
    let canonical_root = std::fs::canonicalize(repo_root).map_err(|error| {
        StoreError::InvalidScope(format!(
            "repository root {} cannot be canonicalized: {error}",
            repo_root.display()
        ))
    })?;
    let canonical_path = canonical_root.to_str().ok_or_else(|| {
        StoreError::InvalidScope("repository root is not representable as UTF-8".into())
    })?.to_owned();
    let workspace_identity_input = filesystem_identity_bytes(&canonical_root);
    let repository_identity_input = match git_common_directory(&canonical_root)? {
        Some(path) => {
            let path = std::fs::canonicalize(&path).map_err(|error| {
                StoreError::InvalidScope(format!(
                    "Git directory {} cannot be canonicalized: {error}",
                    path.display()
                ))
            })?;
            filesystem_identity_bytes(&path)
        }
        None => workspace_identity_input.clone(),
    };
    Ok(RepositoryIdentity {
        id: hex::encode(Sha256::digest(&repository_identity_input)),
        workspace_id: hex::encode(Sha256::digest(&workspace_identity_input)),
        canonical_root,
        canonical_path,
    })
}

pub(crate) async fn repository_identity_async(repo_root: &Path) -> StoreResult<RepositoryIdentity> {
    let repo_root = repo_root.to_path_buf();
    tokio::task::spawn_blocking(move || repository_identity(&repo_root))
        .await
        .map_err(|error| StoreError::CorruptData(format!("repository task failed: {error}")))?
}

/// Stable repository-lineage identity shared by the coordination store and its callers.
///
/// Linked worktrees resolve to the same lineage through Git's common directory, while
/// non-Git directories fall back to their canonical filesystem identity.
pub fn repository_lineage_id(repo_root: &Path) -> StoreResult<String> {
    Ok(repository_identity(repo_root)?.id)
}

/// Stable identity for one concrete checkout or linked worktree.
pub fn repository_workspace_id(repo_root: &Path) -> StoreResult<String> {
    Ok(repository_identity(repo_root)?.workspace_id)
}

fn git_metadata_exists(path: &Path) -> StoreResult<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(StoreError::InvalidScope(format!(
            "Git metadata {} cannot be inspected: {error}",
            path.display()
        ))),
    }
}

fn read_git_metadata(path: &Path) -> StoreResult<String> {
    std::fs::read_to_string(path).map_err(|error| {
        StoreError::InvalidScope(format!(
            "Git metadata {} cannot be read: {error}",
            path.display()
        ))
    })
}

fn git_common_directory(canonical_root: &Path) -> StoreResult<Option<PathBuf>> {
    let dot_git = canonical_root.join(".git");
    if !git_metadata_exists(&dot_git)? {
        return Ok(None);
    }
    if dot_git.is_dir() {
        return Ok(Some(dot_git));
    }
    let marker = read_git_metadata(&dot_git)?;
    let git_dir = marker
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| {
            StoreError::InvalidScope(format!(
                "Git metadata {} has no nonempty gitdir",
                dot_git.display()
            ))
        })?;
    let git_dir = Path::new(git_dir);
    let git_dir = if git_dir.is_absolute() {
        git_dir.to_path_buf()
    } else {
        canonical_root.join(git_dir)
    };
    let common_path = git_dir.join("commondir");
    if !git_metadata_exists(&common_path)? {
        return Ok(Some(git_dir));
    }
    let common = read_git_metadata(&common_path)?;
    let common = common.trim();
    if common.is_empty() {
        return Err(StoreError::InvalidScope(format!(
            "Git metadata {} has an empty commondir",
            common_path.display()
        )));
    }
    let common = Path::new(common);
    Ok(Some(if common.is_absolute() {
        common.to_path_buf()
    } else {
        git_dir.join(common)
    }))
}

fn filesystem_identity_bytes(path: &Path) -> Vec<u8> {
    // A new domain keeps legacy folded identities from being treated as proof
    // of equality. The old store rows remain intact, not silently merged.
    let mut identity = b"windows-exact-v2\0".to_vec();
    identity.extend(native_os_bytes(path.as_os_str()));
    identity
}

/// Recognize old folded bindings only to leave them historical during upgrade.
/// This must not be used as current filesystem identity or scope authorization.
pub(crate) fn is_legacy_workspace_id(path: &Path, id: &str) -> bool {
    let bytes = if let Some(path) = path.to_str() {
        path.to_lowercase().into_bytes()
    } else {
        let mut bytes = b"windows\0".to_vec();
        bytes.extend(native_os_bytes(path.as_os_str()));
        bytes
    };
    hex::encode(Sha256::digest(bytes)) == id
}

fn native_os_bytes(value: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    value
        .encode_wide()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>()
}
