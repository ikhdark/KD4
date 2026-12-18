//! Git roots and ordinary display metadata.
//! Historical evidence types remain deserializable, but no filesystem
//! generations, tree hashes, source watches, or freshness attestations are captured.
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use codex_config::ProjectDiscoveryContext;
use codex_file_system::ExecutorFileSystem;
use codex_git_utils::{get_git_remote_urls_result, get_git_repo_root_with_fs, get_has_changes, get_head_commit_hash_result};
use codex_otel::MetricsClient;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use tokio::sync::Mutex;
use tracing::warn;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::file_dependency::DependencyState;
use crate::file_dependency::file_dependency_state;
const RETAINED_REPOSITORY_CAPACITY: usize = 64;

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

#[derive(Clone)]
pub(crate) struct GitWorkspaceMetadataSource {
    cwd: AbsolutePathBuf,
    repo_root: AbsolutePathBuf,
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

pub(crate) use codex_git_utils::GitWorkspaceMetadata;


pub(crate) use codex_conversation::workspace::WorkspaceEvidenceIdentity;

type WorkspaceRootCacheEntry = (Option<PathBuf>, Vec<DependencyFingerprint>);

#[derive(Debug, Default)]
pub(crate) struct WorkspaceRootCache {
    entries: StdMutex<HashMap<PathBuf, WorkspaceRootCacheEntry>>,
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
        for ancestor in base.ancestors() {
            let path = ancestor.join(".git");
            let exists = match std::fs::symlink_metadata(&path) {
                Ok(_) => true,
                Err(error) if error.kind() == ErrorKind::NotFound => false,
                Err(error) => return Err(error),
            };
            let dependency = if exists {
                dependency_fingerprint(path)
                    .filter(|dependency| !matches!(dependency.state, DependencyState::Missing))
                    .ok_or_else(|| std::io::Error::other("cannot inspect repository marker"))?
            } else {
                DependencyFingerprint {
                    path,
                    state: DependencyState::Missing,
                }
            };
            dependencies.push(dependency);
            if exists {
                break;
            }
        }
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((root, previous)) = entries.get(base)
            && *previous == dependencies
        {
            return Ok(root.clone());
        }
        let root = dependencies.iter().find_map(|dependency| {
            (!matches!(dependency.state, DependencyState::Missing))
                .then(|| dependency.path.parent().map(Path::to_path_buf))
                .flatten()
        });
        if entries.len() >= RETAINED_REPOSITORY_CAPACITY && !entries.contains_key(base) {
            entries.clear();
        }
        entries.insert(base.to_path_buf(), (root.clone(), dependencies));
        Ok(root)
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
        let (Some(environment), Some(fs)) = (
            environments.primary(),
            environments.primary_host_path_filesystem(),
        ) else {
            return GitWorkspaceSnapshot {
                environment_generation: generation,
                entry: None,
            };
        };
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
        record_project_discovery_reuse(metrics, "git", "miss", "context_unavailable");
        return None;
    };
    if !discovery.matches_cwd(cwd) {
        record_project_discovery_reuse(metrics, "git", "miss", "cwd_mismatch");
        return None;
    }
    let Some(checkout_root) = discovery.git_checkout_root() else {
        record_project_discovery_reuse(metrics, "git", "miss", "checkout_root_unavailable");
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
                record_project_discovery_reuse(
                    metrics,
                    "git",
                    "miss",
                    "nearer_marker_or_unavailable",
                );
                return None;
            }
        }
    }
    let marker = PathUri::from_abs_path(&checkout_root.join(".git"));
    let Ok(metadata) = fs.get_metadata(&marker, /*sandbox*/ None).await else {
        record_project_discovery_reuse(metrics, "git", "miss", "git_marker_unavailable");
        return None;
    };
    if metadata.is_directory || metadata.is_file {
        record_project_discovery_reuse(metrics, "git", "hit", "matched");
        Some(checkout_root.clone())
    } else {
        record_project_discovery_reuse(metrics, "git", "miss", "git_marker_invalid");
        None
    }
}

fn record_project_discovery_reuse(
    metrics: Option<&MetricsClient>,
    consumer: &'static str,
    result: &'static str,
    reason: &'static str,
) {
    if let Err(err) = crate::project_discovery::record_project_discovery_reuse(
        metrics, consumer, result, reason,
    ) {
        warn!("project discovery reuse metric failed: {err}");
    }
}

async fn snapshot_root_dependencies(cwd: AbsolutePathBuf) -> Option<Vec<DependencyFingerprint>> {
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
struct DependencyFingerprint {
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
