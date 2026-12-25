//! Git roots and ordinary display metadata.
//! Historical evidence types remain deserializable, but no filesystem
//! generations, tree hashes, source watches, or freshness attestations are captured.
mod metadata;
mod root_lookup;

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use codex_config::ProjectDiscoveryContext;
use codex_file_system::ExecutorFileSystem;
use codex_git_utils::get_git_repo_root_with_fs;
use codex_otel::MetricsClient;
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
struct EnvironmentWorkspaceKey {
    environment_id: String,
    cwd: AbsolutePathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RootCacheKey {
    environment_generation: u64,
    workspace: EnvironmentWorkspaceKey,
}

#[derive(Clone, Debug)]
struct GitWorkspaceEntry {
    environment_id: String,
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
    pub(crate) fn display_roots(&self) -> Vec<(String, PathBuf)> {
        self.entry
            .iter()
            .map(|entry| {
                (
                    entry.environment_id.clone(),
                    entry.repo_root.as_ref().unwrap_or(&entry.cwd).to_path_buf(),
                )
            })
            .collect()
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

pub(crate) use codex_conversation::workspace::WorkspaceEvidenceIdentity;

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
        discovery: Option<&ProjectDiscoveryContext>,
    ) -> GitWorkspaceSnapshot {
        self.snapshot_with_project_discovery_and_metrics(environments, discovery, codex_otel::global().as_ref()).await
    }

    async fn snapshot_with_project_discovery_and_metrics(
        self: &Arc<Self>,
        environments: &TurnEnvironmentSnapshot,
        project_discovery: Option<&ProjectDiscoveryContext>,
        metrics: Option<&MetricsClient>,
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
            workspace: EnvironmentWorkspaceKey {
                environment_id: environment.environment_id.clone(),
                cwd: environment.native_cwd().clone(),
            },
        };
        let dependencies = snapshot_root_dependencies(key.workspace.cwd.clone()).await;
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

        let cwd = &key.workspace.cwd;
        let repo_root =
            match matching_checkout_root(project_discovery, cwd, fs.as_ref(), metrics).await {
                Some(root) => Some(root),
                None => get_git_repo_root_with_fs(fs.as_ref(), cwd).await,
            };
        let entry = GitWorkspaceEntry {
            environment_id: key.workspace.environment_id.clone(),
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

    /// Workspace root identity for native command attempt keys, not source
    /// freshness or authority to reuse execution results.
    pub(crate) async fn command_receipt_workspace_identity(&self, cwd: &Path) -> Option<WorkspaceEvidenceIdentity> {
        let root = self.resolve_workspace_root(cwd).await.ok()?;
        Some(WorkspaceEvidenceIdentity {
            unavailable: false,
            repository_root: root.map(|path| path.to_string_lossy().into_owned()),
            head_identity: None,
            index_identity: None,
            worktree_identity: None,
        })
    }
}
async fn matching_checkout_root(
    project_discovery: Option<&ProjectDiscoveryContext>,
    cwd: &AbsolutePathBuf,
    fs: &dyn ExecutorFileSystem,
    metrics: Option<&MetricsClient>,
) -> Option<AbsolutePathBuf> {
    let Some(discovery) = project_discovery else {
        DiscoveryConsumer::Git.record(metrics, DiscoveryOutcome::ContextUnavailable);
        return None;
    };
    if !discovery.matches_cwd(cwd) {
        DiscoveryConsumer::Git.record(metrics, DiscoveryOutcome::CwdMismatch);
        return None;
    }
    let Some(checkout_root) = discovery.git_checkout_root() else {
        DiscoveryConsumer::Git.record(metrics, DiscoveryOutcome::CheckoutRootUnavailable);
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
            .get_metadata(&PathUri::from_abs_path(&marker), None)
            .await
        {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            _ => {
                DiscoveryConsumer::Git.record(metrics, DiscoveryOutcome::NearerMarkerOrUnavailable);
                return None;
            }
        }
    }
    let marker = PathUri::from_abs_path(&checkout_root.join(".git"));
    let Ok(metadata) = fs.get_metadata(&marker, /*sandbox*/ None).await else {
        DiscoveryConsumer::Git.record(metrics, DiscoveryOutcome::GitMarkerUnavailable);
        return None;
    };
    if metadata.is_directory || metadata.is_file {
        DiscoveryConsumer::Git.record(metrics, DiscoveryOutcome::Matched);
        Some(checkout_root.clone())
    } else {
        DiscoveryConsumer::Git.record(metrics, DiscoveryOutcome::GitMarkerInvalid);
        None
    }
}
