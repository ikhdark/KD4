//! Owns which workspace paths an operation claims.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use super::Access;
use super::OperationPhase;
use super::OperationWait;
use super::ScopedWorkspaceGate;
use super::WorkspaceLease;

const MAX_CLAIMED_PATHS: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Claimed {
    /// The files that a patch adds or updates.
    Endpoints,
    /// Files or folders, with everything below them, that must hold still.
    Subtrees,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct NativeFootprint {
    claimed: Claimed,
    root: PathBuf,
    cwd: PathBuf,
    paths: Vec<PathBuf>,
    resources: BTreeSet<PathBuf>,
}

fn is_single_link_file(path: &Path) -> bool {
    codex_file_system::open_regular_file_no_follow(path)
        .and_then(|file| codex_file_system::file_link_count(&file))
        .is_ok_and(|links| links == 1)
}

/// A name that Windows cannot resolve to some other object.
fn is_plain_name(name: &str) -> bool {
    if !name.is_ascii() || name.contains(':') || name.ends_with('.') || name.ends_with(' ') {
        return false;
    }
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    !(matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(*prefix).is_some_and(|suffix| {
                suffix.len() == 1 && matches!(suffix.as_bytes()[0], b'1'..=b'9')
            })
        }))
}

/// A path split where the filesystem ends: the canonical folder that exists, and the plain
/// names below it that do not exist yet.
struct Located {
    existing: PathBuf,
    missing: Vec<OsString>,
}

fn locate(path: &Path) -> Option<Located> {
    let mut missing = Vec::new();
    let mut folder = path;
    loop {
        match std::fs::canonicalize(folder) {
            Ok(existing) => {
                missing.reverse();
                return Some(Located { existing, missing });
            }
            // A link whose target is absent exists, so it is not a name that is free to claim.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
                && std::fs::symlink_metadata(folder).is_err() =>
            {
                let name = folder.file_name()?;
                if !is_plain_name(name.to_str()?) {
                    return None;
                }
                missing.push(name.to_os_string());
                folder = folder.parent()?;
            }
            Err(_) => return None,
        }
    }
}

fn names_git(path: &Path) -> bool {
    path.components().any(|part| {
        part.as_os_str().to_str().is_some_and(|part| part.eq_ignore_ascii_case(".git"))
    })
}

/// The spelling under which claims are compared.
fn resource(path: &Path) -> Option<PathBuf> {
    let text = path.to_str()?;
    text.is_ascii().then(|| PathBuf::from(text.to_ascii_lowercase()))
}

impl NativeFootprint {
    /// Existing ordinary files and absent files claim their own path. A file in a folder that does
    /// not exist claims the first folder it has to create, which another patch may create as well.
    /// Renames, deletions, links, remote paths and ambiguous Windows names retain the opaque
    /// workspace lease.
    pub(crate) async fn resolve(root: &Path, cwd: &Path, paths: &[PathBuf]) -> Option<Self> {
        Self::resolve_as(Claimed::Endpoints, root, cwd, paths).await
    }

    /// Claims whole files or folders below `root`.
    pub(crate) async fn resolve_subtrees(root: &Path, paths: &[PathBuf]) -> Option<Self> {
        Self::resolve_as(Claimed::Subtrees, root, root, paths).await
    }

    async fn resolve_as(claimed: Claimed, root: &Path, cwd: &Path, paths: &[PathBuf]) -> Option<Self> {
        if paths.is_empty() || paths.len() > MAX_CLAIMED_PATHS {
            return None;
        }
        let root = root.to_path_buf();
        let cwd = cwd.to_path_buf();
        let paths = paths.to_vec();
        // One filesystem worker per bounded footprint. The post-admission probe still reads freshly.
        tokio::task::spawn_blocking(move || {
            let canonical_root = std::fs::canonicalize(&root).ok()?;
            let resources = match claimed {
                Claimed::Endpoints => endpoint_resources(&canonical_root, &cwd, &paths),
                Claimed::Subtrees => subtree_resources(&canonical_root, &cwd, &paths),
            }?;
            Some(Self { claimed, root: canonical_root, cwd, paths, resources })
        })
            .await.ok().flatten()
    }

    pub(super) fn resources(&self) -> &BTreeSet<PathBuf> {
        &self.resources
    }

    pub(crate) async fn acquire(self, gate: Arc<ScopedWorkspaceGate>) -> WorkspaceLease {
        self.acquire_tracked(gate, None).await
    }

    pub(crate) async fn acquire_tracked(
        self,
        gate: Arc<ScopedWorkspaceGate>,
        mut wait: Option<&mut OperationWait>,
    ) -> WorkspaceLease {
        let lease = Arc::clone(&gate)
            .acquire(Access::Additions(self.resources.clone()), wait.as_deref_mut())
            .await;
        if let Some(wait) = wait.as_deref_mut() {
            wait.phase = OperationPhase::Revalidation;
            lease.set_phase(wait.phase);
        }
        // A preceding opaque writer may have replaced a parent or created a
        // target while we waited. Do not retain a stale footprint in that case.
        if Self::resolve_as(self.claimed, &self.root, &self.cwd, &self.paths)
            .await
            .as_ref()
            == Some(&self)
        {
            lease
        } else {
            drop(lease);
            match wait {
                Some(wait) => {
                    wait.phase = OperationPhase::ExclusiveFallback;
                    gate.write_tracked(wait).await
                }
                None => gate.write_owned().await,
            }
        }
    }
}

fn endpoint_resources(root: &Path, cwd: &Path, paths: &[PathBuf]) -> Option<BTreeSet<PathBuf>> {
    let mut resources = BTreeSet::new();
    // Endpoints often share a parent.
    let mut parents: BTreeMap<PathBuf, (PathBuf, Option<OsString>)> = BTreeMap::new();
    for path in paths {
        if path.components().any(|part| matches!(part, Component::ParentDir)) {
            return None;
        }
        let target = cwd.join(path);
        let name = target.file_name()?.to_str()?;
        if !is_plain_name(name) {
            return None;
        }
        let raw_parent = target.parent()?;
        let (parent, created) = match parents.get(raw_parent) {
            Some(known) => known.clone(),
            None => {
                let Located { existing, missing } = locate(raw_parent)?;
                if missing.iter().any(|name| name.eq_ignore_ascii_case(".git")) {
                    return None;
                }
                let known = (existing, missing.into_iter().next());
                parents.insert(raw_parent.to_path_buf(), known.clone());
                known
            }
        };
        if names_git(parent.strip_prefix(root).ok()?) || name.eq_ignore_ascii_case(".git") {
            return None;
        }
        if let Some(created) = created {
            resources.insert(resource(&parent.join(created))?);
            continue;
        }
        let endpoint = parent.join(name);
        let claimed = match std::fs::symlink_metadata(&endpoint) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => endpoint,
            Ok(metadata) if metadata.is_file()
                && !metadata.file_type().is_symlink()
                && is_single_link_file(&endpoint) =>
            {
                std::fs::canonicalize(&endpoint).ok()?
            }
            _ => return None,
        };
        resources.insert(resource(&claimed)?);
    }
    Some(resources)
}

fn subtree_resources(root: &Path, cwd: &Path, paths: &[PathBuf]) -> Option<BTreeSet<PathBuf>> {
    paths.iter().map(|path| {
        if path.components().any(|part| matches!(part, Component::ParentDir)) {
            return None;
        }
        let Located { existing, missing } = locate(&cwd.join(path))?;
        // Claims compare canonical paths, and a folder that is claimed covers what lies below it.
        // A link inside it can lead elsewhere, as it could under the whole workspace's lease.
        existing.starts_with(root).then(|| missing.iter().fold(existing, |path, name| path.join(name)))
            .and_then(|path| resource(&path))
    }).collect()
}
