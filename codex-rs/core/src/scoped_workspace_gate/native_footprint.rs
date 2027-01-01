//! Owns which workspace paths a native patch claims.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use super::Access;
use super::OperationPhase;
use super::OperationWait;
use super::ScopedWorkspaceGate;
use super::WorkspaceLease;

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct NativeFootprint {
    root: PathBuf,
    cwd: PathBuf,
    paths: Vec<PathBuf>,
    directories: BTreeSet<PathBuf>,
}

fn is_single_link_file(path: &Path) -> bool {
    codex_file_system::open_regular_file_no_follow(path)
        .and_then(|file| codex_file_system::file_link_count(&file))
        .is_ok_and(|links| links == 1)
}

impl NativeFootprint {
    /// Absent targets claim their parent; existing ordinary files claim their
    /// canonical endpoint. Renames, symlinks, directory creation, remote paths
    /// and ambiguous Windows names retain the opaque workspace lease.
    pub(crate) async fn resolve(root: &Path, cwd: &Path, paths: &[PathBuf]) -> Option<Self> {
        if paths.is_empty() || paths.len() > 64 {
            return None;
        }
        let root = root.to_path_buf();
        let cwd = cwd.to_path_buf();
        let paths = paths.to_vec();
        // One filesystem worker per bounded footprint; cache parents shared
        // by multiple endpoints. The post-admission probe still reads freshly.
        tokio::task::spawn_blocking(move || Self::resolve_blocking(&root, &cwd, &paths))
            .await.ok().flatten()
    }

    fn resolve_blocking(root: &Path, cwd: &Path, paths: &[PathBuf]) -> Option<Self> {
        let root = std::fs::canonicalize(root).ok()?;
        let mut directories = BTreeSet::new();
        let mut canonical_parents: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
        for path in paths {
            if path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return None;
            }
            let target = cwd.join(path);
            let name = target.file_name()?.to_str()?;
            if !name.is_ascii() || name.contains(':') {
                return None;
            }
            let stem = name.split('.').next()?.to_ascii_uppercase();
            if name.ends_with('.')
                || name.ends_with(' ')
                || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                || ["COM", "LPT"].iter().any(|prefix| {
                    stem.strip_prefix(*prefix).is_some_and(|suffix| {
                        suffix.len() == 1 && matches!(suffix.as_bytes()[0], b'1'..=b'9')
                    })
                })
            {
                return None;
            }
            let raw_parent = target.parent()?;
            let parent = match canonical_parents.entry(raw_parent.to_path_buf()) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.get().clone(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(std::fs::canonicalize(raw_parent).ok()?).clone()
                }
            };
            let relative = parent.strip_prefix(&root).ok()?;
            if relative.components().any(|part| {
                part.as_os_str()
                    .to_str()
                    .is_some_and(|part| part.eq_ignore_ascii_case(".git"))
            }) || name.eq_ignore_ascii_case(".git")
            {
                return None;
            }
            let parent_text = parent.to_str()?;
            if !parent_text.is_ascii() {
                return None;
            }
            let endpoint = parent.join(name);
            let resource = match std::fs::symlink_metadata(&endpoint) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => parent,
                Ok(metadata) if metadata.is_file()
                    && !metadata.file_type().is_symlink()
                    && is_single_link_file(&endpoint) =>
                {
                    std::fs::canonicalize(&endpoint).ok()?
                }
                _ => return None,
            };
            let resource_text = resource.to_str()?;
            if !resource_text.is_ascii() {
                return None;
            }
            directories.insert(PathBuf::from(resource_text.to_ascii_lowercase()));
        }
        Some(Self {
            root,
            cwd: cwd.to_path_buf(),
            paths: paths.to_vec(),
            directories,
        })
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
            .acquire(Access::Additions(self.directories.clone()), wait.as_deref_mut())
            .await;
        if let Some(wait) = wait.as_deref_mut() {
            wait.phase = OperationPhase::Revalidation;
            lease.set_phase(wait.phase);
        }
        // A preceding opaque writer may have replaced a parent or created a
        // target while we waited. Do not retain a stale footprint in that case.
        if Self::resolve(&self.root, &self.cwd, &self.paths)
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
