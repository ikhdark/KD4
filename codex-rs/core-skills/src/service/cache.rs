//! Snapshot identity, shared load gates, publication and generation-fenced invalidation.

use std::collections::HashMap;
use std::hash::Hash;
use std::hash::Hasher;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use codex_config::ConfigLayerStack;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileSystemSandboxContext;
use codex_plugin::PluginSkillRoot;
use codex_protocol::protocol::SkillScope;
use codex_utils_absolute_path::AbsolutePathBuf;
use tracing::info;

use super::SkillsLoadInput;
use super::SkillsService;
use crate::HostSkillsSnapshot;
use crate::PluginSkillSnapshots;
use crate::config_rules::SkillConfigRules;
use crate::loader::SkillRoot;
use crate::loader::SkillRootSnapshot;
use crate::model::FileSystemIdentity;

const MAX_CACHED_SKILL_SNAPSHOTS: usize = 64;

pub(super) struct InputSnapshot {
    snapshot: HostSkillsSnapshot,
    roots: Vec<AbsolutePathBuf>,
    last_used: AtomicU64,
}

pub(super) struct CachedSnapshot {
    snapshot: HostSkillsSnapshot,
    last_used: AtomicU64,
}

const MAX_CACHED_SKILL_ROOTS: usize = 256;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct RootSnapshotCacheKey {
    generation: u64,
    root: SkillRootCacheKey,
    repository_sandbox: RepositorySandboxIdentity,
}

pub(super) struct CachedRootSnapshot {
    snapshot: Arc<SkillRootSnapshot>,
    last_used: AtomicU64,
}

/// Lets one catalog load reuse and publish complete scans of non-plugin roots,
/// so a catalog with an incomplete root retries that root without rescanning
/// the complete ones. Entries follow the same generation fence and root
/// invalidation as whole catalogs; an incomplete scan is never retained.
pub(crate) struct RootSnapshotReuse<'a> {
    pub(super) service: &'a SkillsService,
    pub(super) generation: u64,
}

impl RootSnapshotReuse<'_> {
    pub(crate) fn key(
        &self,
        root: &SkillRoot,
        repository_sandbox: Option<&FileSystemSandboxContext>,
    ) -> Option<RootSnapshotCacheKey> {
        // Plugin roots change with plugin publication, not this generation.
        if root.plugin_id.is_some() || root.plugin_namespace.is_some() || root.plugin_root.is_some() {
            return None;
        }
        Some(RootSnapshotCacheKey {
            generation: self.generation,
            root: skill_root_cache_key(root),
            // Only repository roots are scanned under the turn's authority.
            repository_sandbox: RepositorySandboxIdentity(
                repository_sandbox
                    .filter(|_| root.scope == SkillScope::Repo)
                    .cloned(),
            ),
        })
    }

    pub(crate) fn get(&self, key: &RootSnapshotCacheKey) -> Option<Arc<SkillRootSnapshot>> {
        let service = self.service;
        if service.cache_reuse_disabled.load(Ordering::Acquire) {
            return None;
        }
        let cache = service
            .root_snapshot_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.get(key).map(|entry| {
            entry.last_used.store(service.next_cache_use(), Ordering::Relaxed);
            Arc::clone(&entry.snapshot)
        })
    }

    pub(crate) fn put(&self, key: RootSnapshotCacheKey, snapshot: &Arc<SkillRootSnapshot>) {
        let service = self.service;
        if snapshot.has_retryable_read_failures
            || service.cache_reuse_disabled.load(Ordering::Acquire)
        {
            return;
        }
        let mut cache = service
            .root_snapshot_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if key.generation != service.snapshot_generation()
            || service.cache_reuse_disabled.load(Ordering::Acquire)
        {
            return;
        }
        if !cache.contains_key(&key)
            && cache.len() >= MAX_CACHED_SKILL_ROOTS
            && let Some(evicted_key) =
                least_recently_used_key(&cache, |entry: &CachedRootSnapshot| &entry.last_used)
        {
            cache.remove(&evicted_key);
        }
        cache.insert(
            key,
            CachedRootSnapshot {
                snapshot: Arc::clone(snapshot),
                last_used: AtomicU64::new(service.next_cache_use()),
            },
        );
    }
}

/// Recency only selects the eviction victim; validity stays with the
/// generation in each key.
fn least_recently_used_key<K: Clone, V>(
    cache: &HashMap<K, V>,
    last_used: impl Fn(&V) -> &AtomicU64,
) -> Option<K> {
    cache
        .iter()
        .min_by_key(|(_, value)| last_used(value).load(Ordering::Relaxed))
        .map(|(key, _)| key.clone())
}

impl SkillsService {
    fn next_cache_use(&self) -> u64 {
        self.cache_clock.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn cache_snapshot(
        &self,
        cache_key: Option<SkillsCacheKey>,
        snapshot: HostSkillsSnapshot,
    ) -> HostSkillsSnapshot {
        if let Some(cache_key) = cache_key
            && !snapshot.outcome().has_retryable_read_failures
            && !self.cache_reuse_disabled.load(Ordering::Acquire)
        {
            let mut cache = self
                .snapshot_cache
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // In-flight loads may finish, but must not evict current entries.
            if cache_key.generation != self.snapshot_generation()
                || self.cache_reuse_disabled.load(Ordering::Acquire)
            {
                return snapshot;
            }
            if !cache.contains_key(&cache_key)
                && cache.len() >= MAX_CACHED_SKILL_SNAPSHOTS
                && let Some(evicted_key) =
                    least_recently_used_key(&cache, |entry: &CachedSnapshot| &entry.last_used)
            {
                cache.remove(&evicted_key);
            }
            cache.insert(
                cache_key,
                CachedSnapshot {
                    snapshot: snapshot.clone(),
                    last_used: AtomicU64::new(self.next_cache_use()),
                },
            );
        }
        snapshot
    }

    /// Capture before loading external preloads so invalidation fences them too.
    pub fn snapshot_generation(&self) -> u64 {
        self.cache_generation.load(Ordering::SeqCst)
    }

    /// External discovery may reuse this epoch only while its observer is live.
    pub fn reusable_snapshot_generation(&self) -> Option<u64> {
        if self.cache_reuse_disabled.load(Ordering::Acquire) {
            None
        } else {
            Some(self.snapshot_generation())
        }
    }

    pub fn clear_cache(&self) {
        // Loads already in flight may still publish, but their generation must
        // never satisfy a lookup that starts after this invalidation.
        self.cache_generation.fetch_add(1, Ordering::SeqCst);
        let mut input_cache = self
            .input_snapshot_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let input_entries = input_cache.len();
        input_cache.clear();
        let mut cache = self
            .snapshot_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cleared = cache.len() + input_entries;
        cache.clear();
        self.root_snapshot_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        info!(target: "codex_core_skills::service", "skills cache cleared ({cleared} entries)");
    }

    /// Reconcile a genuine observation gap without cooling unrelated catalogs.
    /// Rekey unaffected entries across the existing publication-generation fence;
    /// in-flight loads from a previous generation cannot repopulate the rekeyed caches.
    pub fn invalidate_roots(&self, roots: &[PathBuf]) {
        if roots.is_empty() {
            return;
        }
        let affected = |path: &AbsolutePathBuf| {
            roots
                .iter()
                .any(|root| path.as_path().starts_with(root) || root.starts_with(path.as_path()))
        };
        let mut inputs = self
            .input_snapshot_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut snapshots = self
            .snapshot_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut root_snapshots = self
            .root_snapshot_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous_generation = self.cache_generation.fetch_add(1, Ordering::SeqCst);
        let generation = previous_generation + 1;
        *root_snapshots = root_snapshots
            .drain()
            .filter_map(|(mut key, value)| {
                if key.generation != previous_generation
                    || affected(&key.root.path)
                    || affected(&value.snapshot.root)
                    || value.snapshot.discovery_dependencies.iter().any(&affected)
                {
                    return None;
                }
                key.generation = generation;
                Some((key, value))
            })
            .collect();
        *inputs = inputs
            .drain()
            .filter_map(|(mut key, value)| {
                if key.generation != previous_generation {
                    return None;
                }
                if value.roots.iter().any(&affected)
                    || value.snapshot.outcome().discovery_dependencies.iter().any(&affected)
                {
                    if let Some(snapshots) = &value.snapshot.outcome().plugin_installations {
                        snapshots.invalidate_parsed_roots();
                    }
                    return None;
                }
                key.generation = generation;
                Some((key, value))
            })
            .collect();
        *snapshots = snapshots
            .drain()
            .filter_map(|(mut key, value)| {
                if key.generation != previous_generation {
                    return None;
                }
                if key.roots.iter().any(|root| affected(&root.path))
                    || value.snapshot.outcome().discovery_dependencies.iter().any(&affected)
                {
                    if let Some(snapshots) = &value.snapshot.outcome().plugin_installations {
                        snapshots.invalidate_parsed_roots();
                    }
                    return None;
                }
                key.generation = generation;
                Some((key, value))
            })
            .collect();
    }

    /// A terminal observer cannot certify retained cache entries. Continue to
    /// serve fresh loads, but never reuse a snapshot across an unobserved edit.
    pub fn disable_cache_reuse(&self) {
        self.cache_reuse_disabled.store(true, Ordering::Release);
        self.clear_cache();
    }

    /// Call only once a replacement observer exists. The generation advances
    /// before reuse returns, so nothing loaded while unobserved is ever
    /// published; coverage of each root is then reconciled by its registration.
    pub fn restore_cache_reuse(&self) {
        self.clear_cache();
        self.cache_reuse_disabled.store(false, Ordering::Release);
    }

    pub(super) fn cached_snapshot(&self, cache_key: &SkillsCacheKey) -> Option<HostSkillsSnapshot> {
        if self.cache_reuse_disabled.load(Ordering::Acquire) {
            return None;
        }
        let cache = self
            .snapshot_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.get(cache_key).map(|entry| {
            entry.last_used.store(self.next_cache_use(), Ordering::Relaxed);
            entry.snapshot.clone()
        })
    }

    pub(super) fn cached_input_snapshot(&self, cache_key: &SkillsInputCacheKey) -> Option<HostSkillsSnapshot> {
        if self.cache_reuse_disabled.load(Ordering::Acquire) {
            return None;
        }
        let cache = self
            .input_snapshot_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.get(cache_key).map(|entry| {
            entry.last_used.store(self.next_cache_use(), Ordering::Relaxed);
            entry.snapshot.clone()
        })
    }

    pub(super) fn cache_input_snapshot(
        &self,
        cache_key: SkillsInputCacheKey,
        snapshot: HostSkillsSnapshot,
        roots: Vec<AbsolutePathBuf>,
    ) {
        if snapshot.outcome().has_retryable_read_failures
            || self.cache_reuse_disabled.load(Ordering::Acquire)
        {
            return;
        }
        let mut cache = self
            .input_snapshot_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache_key.generation != self.snapshot_generation()
            || self.cache_reuse_disabled.load(Ordering::Acquire)
        {
            return;
        }
        if !cache.contains_key(&cache_key)
            && cache.len() >= MAX_CACHED_SKILL_SNAPSHOTS
            && let Some(evicted_key) =
                least_recently_used_key(&cache, |entry: &InputSnapshot| &entry.last_used)
        {
            cache.remove(&evicted_key);
        }
        let last_used = AtomicU64::new(self.next_cache_use());
        cache.insert(cache_key, InputSnapshot { snapshot, roots, last_used });
    }
}

// Weak keyed gates share acquisition, not a detached initializer or permanent
// degraded result. Cancellation releases the gate so the next waiter can retry.
pub(super) fn snapshot_load_flight<K: Clone + Eq + Hash>(
    flights: &std::sync::Mutex<HashMap<K, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    key: &K,
) -> Option<Arc<tokio::sync::Mutex<()>>> {
    let mut flights = flights.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    flights.retain(|_, flight| flight.strong_count() != 0);
    if let Some(flight) = flights.get(key).and_then(std::sync::Weak::upgrade) {
        return Some(flight);
    }
    if flights.len() >= MAX_CACHED_SKILL_SNAPSHOTS {
        return None;
    }
    let flight = Arc::new(tokio::sync::Mutex::new(()));
    flights.insert(key.clone(), Arc::downgrade(&flight));
    Some(flight)
}

#[derive(Clone, Debug)]
struct ConfigLayerStackIdentity(Arc<ConfigLayerStack>);

impl PartialEq for ConfigLayerStackIdentity {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ConfigLayerStackIdentity {}

impl Hash for ConfigLayerStackIdentity {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (Arc::as_ptr(&self.0) as usize).hash(state);
    }
}

/// Repository-skill filesystem authority that produced a cached catalog, so a
/// narrowed turn never reuses a catalog discovered under broader authority.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RepositorySandboxIdentity(Option<FileSystemSandboxContext>);

impl Hash for RepositorySandboxIdentity {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // The context has no `Hash`; presence is consistent with its equality.
        self.0.is_some().hash(state);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct SkillsInputCacheKey {
    generation: u64,
    config_layer_stack: ConfigLayerStackIdentity,
    cwd: AbsolutePathBuf,
    effective_skill_roots: Vec<PluginSkillRoot>,
    bundled_skills_enabled: bool,
    plugin_skill_snapshots_identity: Option<u64>,
    file_system_identity: Option<FileSystemIdentity>,
    repository_sandbox: RepositorySandboxIdentity,
}

impl SkillsInputCacheKey {
    pub(super) fn new(
        input: &SkillsLoadInput,
        fs: Option<&Arc<dyn ExecutorFileSystem>>,
        repository_sandbox: Option<&FileSystemSandboxContext>,
        generation: u64,
    ) -> Self {
        Self {
            generation,
            config_layer_stack: ConfigLayerStackIdentity(Arc::clone(&input.config_layer_stack)),
            cwd: input.cwd.clone(),
            effective_skill_roots: input.effective_skill_roots.clone(),
            bundled_skills_enabled: input.bundled_skills_enabled,
            plugin_skill_snapshots_identity: input
                .plugin_skill_snapshots
                .as_ref()
                .map(PluginSkillSnapshots::cache_identity),
            file_system_identity: fs.map(|fs| FileSystemIdentity(Arc::clone(fs))),
            repository_sandbox: RepositorySandboxIdentity(repository_sandbox.cloned()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct SkillsCacheKey {
    generation: u64,
    cwd: Option<AbsolutePathBuf>,
    roots: Vec<SkillRootCacheKey>,
    skill_config_rules: SkillConfigRules,
    plugin_skill_snapshots_identity: Option<u64>,
    repository_sandbox: RepositorySandboxIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SkillRootCacheKey {
    path: AbsolutePathBuf,
    scope_rank: u8,
    file_system_identity: FileSystemIdentity,
    plugin_id: Option<String>,
    plugin_namespace: Option<String>,
    plugin_root: Option<AbsolutePathBuf>,
}

fn skill_root_cache_key(root: &SkillRoot) -> SkillRootCacheKey {
    let scope_rank = match root.scope {
        SkillScope::Repo => 0,
        SkillScope::User => 1,
        SkillScope::System => 2,
        SkillScope::Admin => 3,
    };
    SkillRootCacheKey {
        path: root.path.clone(),
        scope_rank,
        file_system_identity: FileSystemIdentity(Arc::clone(&root.file_system)),
        plugin_id: root.plugin_id.clone(),
        plugin_namespace: root.plugin_namespace.clone(),
        plugin_root: root.plugin_root.clone(),
    }
}

pub(super) fn skills_cache_key(
    roots: &[SkillRoot],
    skill_config_rules: &SkillConfigRules,
    plugin_skill_snapshots: Option<&PluginSkillSnapshots>,
    cwd_cache_key: Option<&AbsolutePathBuf>,
    repository_sandbox: Option<&FileSystemSandboxContext>,
    generation: u64,
) -> SkillsCacheKey {
    SkillsCacheKey {
        generation,
        cwd: cwd_cache_key.cloned(),
        roots: roots
            .iter()
            // Cache file contents until reload, not changes to the effective discovery roots
            // or the executor that owns them.
            .map(skill_root_cache_key)
            .collect(),
        skill_config_rules: skill_config_rules.clone(),
        plugin_skill_snapshots_identity: plugin_skill_snapshots
            .map(PluginSkillSnapshots::cache_identity),
        repository_sandbox: RepositorySandboxIdentity(repository_sandbox.cloned()),
    }
}
