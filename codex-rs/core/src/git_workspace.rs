//! Git roots and ordinary display metadata.
//! Historical evidence types remain deserializable, but no filesystem
//! generations, tree hashes, source watches, or freshness attestations are captured.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime};
use codex_config::ProjectDiscoveryContext;
use codex_file_system::ExecutorFileSystem;
use codex_git_utils::{get_git_remote_urls_result, get_git_repo_root_with_fs, get_has_changes, get_head_commit_hash_result};
use codex_otel::MetricsClient;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tracing::warn;
use crate::environment_selection::TurnEnvironmentSnapshot;
const RETAINED_REPOSITORY_CAPACITY: usize = 64;
const PROJECT_DISCOVERY_REUSE_METRIC: &str = "codex.project_discovery_reuse";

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
    let Some(metrics) = metrics else {
        return;
    };
    if let Err(err) = metrics.counter(
        PROJECT_DISCOVERY_REUSE_METRIC,
        /*inc*/ 1,
        &[
            ("consumer", consumer),
            ("result", result),
            ("reason", reason),
        ],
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

#[derive(Clone, Debug, Eq, PartialEq)]
enum StableFileIdentity {
    Windows { volume: u64, index: [u8; 16] },
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum DependencyState {
    Missing,
    Directory {
        modified: Option<SystemTime>,
        created: Option<SystemTime>,
    },
    File {
        len: u64,
        modified: Option<SystemTime>,
        created: Option<SystemTime>,
        stable_id: Option<StableFileIdentity>,
        digest: [u8; 32],
    },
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

fn file_dependency_state(
    mut file: File, max_bytes: Option<u64>, mut read_budget: Option<&mut u64>,
) -> Option<DependencyState> {
    let metadata = file.metadata().ok()?;
    if max_bytes.is_some_and(|limit| metadata.len() > limit) { return None; }
    let stable_id = stable_file_identity(&file);
    let digest = {
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 8192];
        let mut read_bytes = 0u64;
        loop {
            let capacity = max_bytes.map_or(buffer.len(), |limit|
                limit.saturating_sub(read_bytes).saturating_add(1).min(buffer.len() as u64) as usize);
            match file.read(&mut buffer[..capacity]) {
                Ok(0) => break,
                Ok(count) => {
                    if let Some(remaining) = read_budget.as_deref_mut() {
                        *remaining = remaining.saturating_sub(count as u64);
                    }
                    read_bytes = read_bytes.saturating_add(count as u64);
                    if max_bytes.is_some_and(|limit| read_bytes > limit) { return None; }
                    hasher.update(&buffer[..count]);
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
        if max_bytes.is_some() {
            let after = file.metadata().ok()?;
            if after.len() != metadata.len() || after.modified().ok() != metadata.modified().ok()
                || stable_file_identity(&file) != stable_id { return None; }
        }
        hasher.finalize().into()
    };
    Some(DependencyState::File {
        len: metadata.len(),
        modified: metadata.modified().ok(),
        created: metadata.created().ok(),
        stable_id,
        digest,
    })
}

/// Reobserve only named compilation inputs; never enumerate the repository.
/// Unavailable/oversized/concurrently changed files provide no change proof.
pub(crate) fn compilation_input_fingerprints(paths: Vec<PathBuf>) -> BTreeMap<PathBuf, String> {
    let mut result = BTreeMap::new();
    let mut remaining = 16 * 1024 * 1024u64;
    for path in paths.into_iter().take(256) {
        let limit = remaining.min(8 * 1024 * 1024);
        let state = match File::open(&path) {
            Ok(file) => file_dependency_state(file, Some(limit), Some(&mut remaining)),
            Err(error) if error.kind() == ErrorKind::NotFound => Some(DependencyState::Missing),
            Err(_) => None,
        };
        let fingerprint = match state {
            Some(DependencyState::Missing) => "missing".to_owned(),
            Some(DependencyState::File { digest, .. }) => hex::encode(digest),
            _ => continue,
        };
        result.insert(path, fingerprint);
    }
    result
}

/// Follow only selected Cargo manifests and declared Rust module links. This
/// names inputs before the first compilation, including missing generated
/// modules, so external repairs need neither an apply_patch receipt nor a
/// repository-wide traversal. The existing source parser owns module syntax.
pub(crate) fn compilation_rust_inputs(
    manifests: Vec<PathBuf>, roots: Vec<PathBuf>,
) -> Option<(Vec<PathBuf>, BTreeMap<PathBuf, String>)> {
    const MAX_INPUTS: usize = 16_384;
    const MAX_PATH_BYTES: usize = 16 * 1024 * 1024;
    const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
    const MAX_DISCOVERY_TIME: Duration = Duration::from_secs(10);
    let deadline = Instant::now() + MAX_DISCOVERY_TIME;
    let mut paths_left = MAX_INPUTS;
    let mut path_bytes_left = MAX_PATH_BYTES;
    let mut read_bytes_left = 128 * 1024 * 1024u64;
    let mut enqueue = |pending: &mut std::collections::VecDeque<_>, path: PathBuf, crate_root| {
        paths_left = paths_left.checked_sub(1)?;
        path_bytes_left = path_bytes_left.checked_sub(path.as_os_str().len())?;
        pending.push_back((path, crate_root));
        Some(())
    };
    let mut pending = std::collections::VecDeque::new();
    for path in roots {
        enqueue(&mut pending, path, true)?;
    }
    for path in manifests {
        enqueue(&mut pending, path, false)?;
    }
    let mut named = BTreeSet::new();
    let mut expanded = BTreeSet::new();
    let mut fingerprints = BTreeMap::new();
    while let Some((path, crate_root)) = pending.pop_front() {
        if Instant::now() >= deadline {
            return None;
        }
        let Ok(path) = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path_checked(path) else { continue; };
        let path = path.to_path_buf();
        if !named.insert(path.clone()) { continue; }
        let bytes = match File::open(&path) {
            Ok(mut file) => {
                let before = file.metadata().ok();
                let mut bytes = Vec::new();
                let allowance = (MAX_FILE_BYTES + 1).min(read_bytes_left);
                if allowance == 0 {
                    return None;
                }
                let mut limited = (&mut file).take(allowance);
                let read = limited.read_to_end(&mut bytes);
                read_bytes_left -= allowance - limited.limit();
                if read_bytes_left == 0 {
                    return None;
                }
                if read.is_err() || bytes.len() as u64 > MAX_FILE_BYTES { continue; }
                let after = file.metadata().ok();
                if before.as_ref().map(|value| (value.len(), value.modified().ok()))
                    != after.as_ref().map(|value| (value.len(), value.modified().ok())) { continue; }
                bytes
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                fingerprints.insert(path, "missing".into());
                continue;
            }
            Err(_) => continue,
        };
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        fingerprints.insert(path.clone(), hex::encode(digest));
        if path.extension().is_some_and(|extension| extension == "rs")
            && expanded.insert(dunce::canonicalize(&path).unwrap_or_else(|_| path.clone()))
            && let Ok(source) = std::str::from_utf8(&bytes) {
            for dependency in cached_compilation_module_paths(&path, source, digest, crate_root, deadline)? {
                enqueue(&mut pending, dependency, false)?;
            }
        }
    }
    // An expired traversal cannot publish partial fingerprints as repair or
    // reuse proof; only a returned observation reaches the validation owner.
    (Instant::now() < deadline).then(|| (named.into_iter().collect(), fingerprints))
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct CompilationModuleKey {
    path: PathBuf,
    digest: [u8; 32],
    crate_root: bool,
}

struct CompilationModuleEntry {
    paths: Vec<PathBuf>,
    bytes: usize,
}

struct CompilationModuleCache {
    entries: lru::LruCache<CompilationModuleKey, CompilationModuleEntry>,
    bytes: usize,
}

// Only compact derived module links are retained, never source bytes, input
// fingerprints or compilation results. Binary-local lifetime versions the parser.
const COMPILATION_MODULE_CACHE_BYTES: usize = 8 * 1024 * 1024;
const COMPILATION_MODULE_CACHE_ENTRIES: usize = 4096;
static COMPILATION_MODULES: std::sync::LazyLock<StdMutex<CompilationModuleCache>> =
    std::sync::LazyLock::new(|| StdMutex::new(CompilationModuleCache {
        entries: lru::LruCache::unbounded(), bytes: 0,
    }));

fn cached_compilation_module_paths(
    path: &Path, source: &str, digest: [u8; 32], crate_root: bool, deadline: Instant,
) -> Option<Vec<PathBuf>> {
    let key = CompilationModuleKey { path: path.to_owned(), digest, crate_root };
    if let Some(paths) = COMPILATION_MODULES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .entries.get(&key).map(|entry| entry.paths.clone())
    {
        return Some(paths);
    }
    // Fresh reads/hashes remain with the graph owner. Neither parsing nor graph
    // traversal holds the cache lock; concurrent cold misses may parse twice.
    let parsed = crate::tools::handlers::compilation_module_paths(
        path, source, crate_root, deadline.min(Instant::now() + Duration::from_secs(2)),
    )?;
    let complete = parsed.syntax_complete && parsed.discovery_complete;
    let paths = parsed.paths;
    let bytes = std::mem::size_of::<CompilationModuleKey>()
        .saturating_add(std::mem::size_of::<CompilationModuleEntry>())
        .saturating_add(key.path.capacity().saturating_mul(2))
        .saturating_add(paths.capacity().saturating_mul(std::mem::size_of::<PathBuf>()))
        .saturating_add(paths.iter().map(|path| path.capacity().saturating_mul(2)).sum::<usize>());
    // Failed, timed-out and recovered parses never become complete warm hits.
    if complete && bytes <= COMPILATION_MODULE_CACHE_BYTES {
        let mut cache = COMPILATION_MODULES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !cache.entries.contains(&key) {
            while cache.entries.len() >= COMPILATION_MODULE_CACHE_ENTRIES
                || cache.bytes.saturating_add(bytes) > COMPILATION_MODULE_CACHE_BYTES
            {
                let Some((_, entry)) = cache.entries.pop_lru() else { break; };
                cache.bytes = cache.bytes.saturating_sub(entry.bytes);
            }
            cache.bytes += bytes;
            cache.entries.put(key, CompilationModuleEntry { paths: paths.clone(), bytes });
        }
    }
    Some(paths)
}

fn stable_file_identity(file: &File) -> Option<StableFileIdentity> {
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::FILE_ID_INFO;
    use windows_sys::Win32::Storage::FileSystem::FileIdInfo;
    use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandleEx;

    let mut info = MaybeUninit::<FILE_ID_INFO>::zeroed();
    // SAFETY: `file` owns a live handle for this call, and `info` is an aligned
    // FILE_ID_INFO buffer whose exact size is supplied to the matching query class.
    let success = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            info.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if success == 0 {
        return None;
    }
    // SAFETY: the successful FileIdInfo query initialized the complete buffer above.
    let info = unsafe { info.assume_init() };
    let index = info.FileId.Identifier;
    (info.VolumeSerialNumber != 0 || index.iter().any(|byte| *byte != 0)).then_some(
        StableFileIdentity::Windows {
            volume: info.VolumeSerialNumber,
            index,
        },
    )
}
