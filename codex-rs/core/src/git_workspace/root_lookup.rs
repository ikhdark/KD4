//! Owns deciding which directory is the Git root of a native path.

use std::collections::HashMap;
use std::fs::File;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex as StdMutex;

use codex_utils_absolute_path::AbsolutePathBuf;

use crate::file_dependency::DependencyState;
use crate::file_dependency::file_dependency_state;

const RETAINED_REPOSITORY_CAPACITY: usize = 64;

type WorkspaceRootCacheEntry = (Option<PathBuf>, Vec<DependencyFingerprint>);

#[derive(Debug, Default)]
pub(crate) struct WorkspaceRootCache {
    entries: StdMutex<HashMap<PathBuf, WorkspaceRootCacheEntry>>,
}

/// Walk the supplied ancestors without resolving links or requiring the base
/// to exist. Only absence permits advancing to the next parent.
pub(crate) fn nearest_git_marker(
    base: &Path,
    mut missing: impl FnMut(PathBuf),
) -> std::io::Result<Option<(&Path, PathBuf)>> {
    for ancestor in base.ancestors() {
        let path = ancestor.join(".git");
        match std::fs::symlink_metadata(&path) {
            Ok(_) => return Ok(Some((ancestor, path))),
            Err(error) if error.kind() == ErrorKind::NotFound => missing(path),
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

impl WorkspaceRootCache {
    pub(crate) fn resolve(&self, cwd: &Path) -> std::io::Result<Option<PathBuf>> {
        // Only an exhaustive, successful ancestor walk proves absence. Missing
        // cwd, unreadable metadata and worker failure must not look like non-Git.
        let cwd = dunce::canonicalize(cwd)?;
        let base = if std::fs::metadata(&cwd)?.is_dir() {
            cwd.as_path()
        } else {
            cwd.parent()
                .ok_or_else(|| std::io::Error::other("cwd has no parent"))?
        };
        let mut dependencies = Vec::new();
        let marker = nearest_git_marker(base, |path| {
            dependencies.push(DependencyFingerprint {
                path,
                state: DependencyState::Missing,
            });
        })?;
        let root = if let Some((root, path)) = marker {
            let dependency = dependency_fingerprint(path)
                .filter(|dependency| !matches!(dependency.state, DependencyState::Missing))
                .ok_or_else(|| std::io::Error::other("cannot inspect repository marker"))?;
            dependencies.push(dependency);
            Some(root)
        } else {
            None
        };
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((root, previous)) = entries.get(base)
            && *previous == dependencies
        {
            return Ok(root.clone());
        }
        let root = root.map(Path::to_path_buf);
        if entries.len() >= RETAINED_REPOSITORY_CAPACITY && !entries.contains_key(base) {
            entries.clear();
        }
        entries.insert(base.to_path_buf(), (root.clone(), dependencies));
        Ok(root)
    }
}

pub(super) async fn snapshot_root_dependencies(cwd: AbsolutePathBuf) -> Option<Vec<DependencyFingerprint>> {
    tokio::task::spawn_blocking(move || root_dependencies(&cwd))
        .await
        .ok()
        .flatten()
}

fn root_dependencies(cwd: &AbsolutePathBuf) -> Option<Vec<DependencyFingerprint>> {
    let mut dependencies = Vec::new();
    for ancestor in cwd.ancestors() {
        let dependency = dependency_fingerprint(ancestor.join(".git").into_path_buf())?;
        let exists = !matches!(dependency.state, DependencyState::Missing);
        dependencies.push(dependency);
        if exists {
            break;
        }
    }
    Some(dependencies)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct DependencyFingerprint {
    path: PathBuf,
    state: DependencyState,
}

fn dependency_fingerprint(path: PathBuf) -> Option<DependencyFingerprint> {
    match std::fs::metadata(&path) {
        Ok(metadata) if metadata.is_dir() => Some(DependencyFingerprint {
            path,
            state: DependencyState::Directory {
                modified: metadata.modified().ok(),
                created: metadata.created().ok(),
            },
        }),
        Ok(metadata) if metadata.is_file() => {
            // Do not cache an unverified marker or mistake a read failure for absence.
            const MAX_GIT_MARKER_BYTES: u64 = 64 * 1024;
            let state =
                file_dependency_state(File::open(&path).ok()?, Some(MAX_GIT_MARKER_BYTES), None)?;
            Some(DependencyFingerprint { path, state })
        }
        Ok(_) => None,
        Err(err) if err.kind() == ErrorKind::NotFound => Some(DependencyFingerprint {
            path,
            state: DependencyState::Missing,
        }),
        Err(_) => None,
    }
}
