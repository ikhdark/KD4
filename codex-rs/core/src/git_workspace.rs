//! Git roots and ordinary display metadata. No filesystem generations, tree
//! hashes, source watches or freshness attestations are captured.
mod metadata;
mod root_lookup;

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use codex_config::ProjectDiscoveryContext;
use codex_file_system::ExecutorFileSystem;
use codex_git_utils::get_git_repo_root_with_fs;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use tokio::sync::Mutex;
use crate::project_discovery::{DiscoveryConsumer, DiscoveryOutcome};
use crate::environment_selection::TurnEnvironmentSnapshot;
pub(crate) use metadata::GitWorkspaceMetadataSource;
pub(crate) use root_lookup::WorkspaceRootCache;
pub(crate) use root_lookup::nearest_git_marker;
use root_lookup::DependencyFingerprint;
use root_lookup::snapshot_root_dependencies;

#[derive(Clone, Debug, Eq, PartialEq)]
struct RootCacheKey {
    environment_generation: u64,
    cwd: AbsolutePathBuf,
}

#[derive(Clone, Debug)]
struct GitWorkspaceEntry {
    cwd: AbsolutePathBuf,
    repo_root: Option<AbsolutePathBuf>,
}

/// Shared, stable workspace identity for one environment generation.
///
/// The snapshot deliberately excludes worktree dirtiness. Local Git metadata is
/// resolved lazily through [`GitWorkspaceMetadataSource`] and dirtiness is read
/// fresh for every enrichment.
#[derive(Clone)]
pub(crate) struct GitWorkspaceSnapshot {
    environment_generation: u64,
    entry: Option<GitWorkspaceEntry>,
}

impl std::fmt::Debug for GitWorkspaceSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GitWorkspaceSnapshot")
            .field("environment_generation", &self.environment_generation)
            .field("entry", &self.entry)
            .finish_non_exhaustive()
    }
}

impl GitWorkspaceSnapshot {
    pub(crate) fn display_root(&self) -> Option<PathBuf> {
        self.entry
            .as_ref()
            .map(|entry| entry.repo_root.as_ref().unwrap_or(&entry.cwd).to_path_buf())
    }

    pub(crate) fn primary_is_git(&self) -> Option<bool> {
        self.entry.as_ref().map(|entry| entry.repo_root.is_some())
    }

    pub(crate) fn primary_local_metadata_source(&self) -> Option<GitWorkspaceMetadataSource> {
        let entry = self.entry.as_ref()?;
        let repo_root = entry.repo_root.clone()?;
        Some(GitWorkspaceMetadataSource {
            cwd: entry.cwd.clone(),
            repo_root,
        })
    }

}

pub(crate) use codex_git_utils::GitWorkspaceMetadata;

#[derive(Default)]
pub(crate) struct GitWorkspaceCache {
    pub(crate) roots: Arc<WorkspaceRootCache>,
    state: Mutex<RootState>,
}
#[derive(Default)]
struct RootState { root: Option<RootCacheEntry> }
struct RootCacheEntry {
    key: RootCacheKey,
    dependencies: Vec<DependencyFingerprint>,
    entry: GitWorkspaceEntry,
}

impl GitWorkspaceCache {
    pub(crate) fn new() -> Arc<Self> { Arc::new(Self::default()) }

    pub(crate) async fn resolve_workspace_root(&self, cwd: &Path) -> std::io::Result<Option<PathBuf>> {
        let roots = Arc::clone(&self.roots);
        let cwd = cwd.to_path_buf();
        tokio::task::spawn_blocking(move || roots.resolve(&cwd))
            .await.map_err(std::io::Error::other)?
    }

    pub(crate) async fn snapshot(self: &Arc<Self>, environments: &TurnEnvironmentSnapshot) -> GitWorkspaceSnapshot {
        self.snapshot_with_project_discovery(environments, None).await
    }

    pub(crate) async fn snapshot_with_project_discovery(
        self: &Arc<Self>, environments: &TurnEnvironmentSnapshot,
        project_discovery: Option<&ProjectDiscoveryContext>,
    ) -> GitWorkspaceSnapshot {
        let generation = environments.generation;
        let Some(environment) = environments.primary() else {
            return GitWorkspaceSnapshot {
                environment_generation: generation,
                entry: None,
            };
        };
        let fs = environment.environment.get_filesystem();
        let key = RootCacheKey {
            environment_generation: generation,
            cwd: environment.native_cwd().clone(),
        };
        let dependencies = snapshot_root_dependencies(key.cwd.clone()).await;
        if let Some(dependencies) = dependencies.as_ref() {
            let state = self.state.lock().await;
            if let Some(cached) = state.root.as_ref()
                && cached.key == key
                && cached.dependencies == *dependencies
            {
                return GitWorkspaceSnapshot {
                    environment_generation: generation,
                    entry: Some(cached.entry.clone()),
                };
            }
        }

        let cwd = &key.cwd;
        let repo_root =
            match matching_checkout_root(project_discovery, cwd, fs.as_ref()).await {
                Some(root) => Some(root),
                None => get_git_repo_root_with_fs(fs.as_ref(), cwd).await,
            };
        let entry = GitWorkspaceEntry {
            cwd: cwd.clone(),
            repo_root,
        };
        if let Some(before_dependencies) = dependencies {
            let after_dependencies = snapshot_root_dependencies(cwd.clone()).await;
            if after_dependencies.as_ref() == Some(&before_dependencies) {
                self.state.lock().await.root = Some(RootCacheEntry {
                    key,
                    dependencies: before_dependencies,
                    entry: entry.clone(),
                });
            }
        }

        GitWorkspaceSnapshot {
            environment_generation: generation,
            entry: Some(entry),
        }
    }

}
async fn matching_checkout_root(
    project_discovery: Option<&ProjectDiscoveryContext>,
    cwd: &AbsolutePathBuf,
    fs: &dyn ExecutorFileSystem,
) -> Option<AbsolutePathBuf> {
    let Some(discovery) = project_discovery else {
        DiscoveryConsumer::Git.record(DiscoveryOutcome::ContextUnavailable);
        return None;
    };
    if !discovery.matches_cwd(cwd) {
        DiscoveryConsumer::Git.record(DiscoveryOutcome::CwdMismatch);
        return None;
    }
    let Some(checkout_root) = discovery.git_checkout_root() else {
        DiscoveryConsumer::Git.record(DiscoveryOutcome::CheckoutRootUnavailable);
        return None;
    };
    if !cwd.as_path().starts_with(checkout_root.as_path()) {
        return None;
    }
    for ancestor in cwd.as_path().ancestors() {
        if ancestor == checkout_root.as_path() {
            break;
        }
        let marker = AbsolutePathBuf::from_absolute_path(ancestor.join(".git")).ok()?;
        match fs
            .get_metadata(&PathUri::from_abs_path(&marker))
            .await
        {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            _ => {
                DiscoveryConsumer::Git.record(DiscoveryOutcome::NearerMarkerOrUnavailable);
                return None;
            }
        }
    }
    let marker = PathUri::from_abs_path(&checkout_root.join(".git"));
    let Ok(metadata) = fs.get_metadata(&marker).await else {
        DiscoveryConsumer::Git.record(DiscoveryOutcome::GitMarkerUnavailable);
        return None;
    };
    if metadata.is_directory || metadata.is_file {
        DiscoveryConsumer::Git.record(DiscoveryOutcome::Matched);
        Some(checkout_root.clone())
    } else {
        DiscoveryConsumer::Git.record(DiscoveryOutcome::GitMarkerInvalid);
        None
    }
}
