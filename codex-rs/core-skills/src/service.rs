use std::collections::HashMap;
use std::collections::HashSet;
use std::hash::Hash;
use std::hash::Hasher;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use codex_config::ConfigLayerStack;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileSystemSandboxContext;
use codex_plugin::PluginSkillRoot;
use codex_protocol::protocol::Product;
use codex_protocol::protocol::SkillScope;
use codex_utils_absolute_path::AbsolutePathBuf;
use tracing::info;
use tracing::instrument;

use crate::HostSkillsSnapshot;
use crate::PluginSkillSnapshots;
use crate::SkillLoadOutcome;
use crate::build_implicit_skill_path_indexes;
use crate::config_rules::SkillConfigRules;
use crate::config_rules::resolve_disabled_skill_paths;
use crate::config_rules::skill_config_rules_from_stack;
use crate::loader::SkillRoot;
use crate::loader::SkillRootSnapshot;
use crate::loader::load_skills_from_roots_with_repository_sandbox;
use crate::loader::skill_roots;
use crate::system::install_system_skills;

const MAX_CACHED_SKILL_SNAPSHOTS: usize = 64;

struct SnapshotCacheOptions<'a> {
    generation: u64,
    discovery_errors: Vec<crate::model::SkillError>,
    force_reload: bool,
    cwd_cache_key: Option<&'a AbsolutePathBuf>,
    plugin_skill_preload: Option<&'a PluginSkillSnapshots>,
    repository_sandbox: Option<&'a FileSystemSandboxContext>,
}

#[derive(Debug, Clone)]
pub struct SkillsLoadInput {
    pub cwd: AbsolutePathBuf,
    pub effective_skill_roots: Vec<PluginSkillRoot>,
    pub config_layer_stack: Arc<ConfigLayerStack>,
    pub bundled_skills_enabled: bool,
    plugin_skill_snapshots: Option<PluginSkillSnapshots>,
}

impl SkillsLoadInput {
    pub fn new(
        cwd: AbsolutePathBuf,
        effective_skill_roots: Vec<PluginSkillRoot>,
        config_layer_stack: impl Into<Arc<ConfigLayerStack>>,
        bundled_skills_enabled: bool,
    ) -> Self {
        Self {
            cwd,
            effective_skill_roots,
            config_layer_stack: config_layer_stack.into(),
            bundled_skills_enabled,
            plugin_skill_snapshots: None,
        }
    }

    /// Attaches plugin skill snapshots parsed during plugin loading, when available.
    pub fn with_plugin_skill_snapshots(
        mut self,
        plugin_skill_snapshots: Option<PluginSkillSnapshots>,
    ) -> Self {
        self.plugin_skill_snapshots = plugin_skill_snapshots;
        self
    }
}

/// Owns host skill discovery, immutable snapshots, cache invalidation, and extra roots.
///
/// Source-specific model exposure remains the responsibility of the skills extension.
pub struct SkillsService {
    codex_home: AbsolutePathBuf,
    restriction_product: Option<Product>,
    extra_roots: RwLock<Vec<AbsolutePathBuf>>,
    cache_generation: AtomicU64,
    input_snapshot_cache: RwLock<HashMap<SkillsInputCacheKey, InputSnapshot>>,
    snapshot_cache: RwLock<HashMap<SkillsCacheKey, CachedSnapshot>>,
    root_snapshot_cache: RwLock<HashMap<RootSnapshotCacheKey, CachedRootSnapshot>>,
    input_loads: std::sync::Mutex<HashMap<SkillsInputCacheKey, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    snapshot_loads: std::sync::Mutex<HashMap<SkillsCacheKey, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    cache_reuse_disabled: AtomicBool,
    /// Orders cache uses so a full cache evicts its least recently used entry.
    cache_clock: AtomicU64,
}

struct InputSnapshot {
    snapshot: HostSkillsSnapshot,
    roots: Vec<AbsolutePathBuf>,
    last_used: AtomicU64,
}

struct CachedSnapshot {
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

struct CachedRootSnapshot {
    snapshot: Arc<SkillRootSnapshot>,
    last_used: AtomicU64,
}

/// Lets one catalog load reuse and publish complete scans of non-plugin roots,
/// so a catalog with an incomplete root retries that root without rescanning
/// the complete ones. Entries follow the same generation fence and root
/// invalidation as whole catalogs; an incomplete scan is never retained.
pub(crate) struct RootSnapshotReuse<'a> {
    service: &'a SkillsService,
    generation: u64,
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
    pub fn new(codex_home: AbsolutePathBuf, bundled_skills_enabled: bool) -> Self {
        Self::new_with_restriction_product(codex_home, bundled_skills_enabled, Some(Product::Codex))
    }

    pub fn new_with_restriction_product(
        codex_home: AbsolutePathBuf,
        bundled_skills_enabled: bool,
        restriction_product: Option<Product>,
    ) -> Self {
        let service = Self {
            codex_home,
            restriction_product,
            extra_roots: RwLock::new(Vec::new()),
            cache_generation: AtomicU64::new(0),
            input_snapshot_cache: RwLock::new(HashMap::new()),
            snapshot_cache: RwLock::new(HashMap::new()),
            root_snapshot_cache: RwLock::new(HashMap::new()),
            input_loads: Default::default(),
            snapshot_loads: Default::default(),
            cache_reuse_disabled: AtomicBool::new(false),
            cache_clock: AtomicU64::new(0),
        };
        // This cache may be in use by another service sharing CODEX_HOME.
        // Disabling discovery must not remove that service's bundled instructions.
        if bundled_skills_enabled
            && let Err(err) = install_system_skills(&service.codex_home)
        {
            tracing::error!("failed to install system skills: {err}");
        }
        service
    }

    pub fn set_extra_roots(&self, extra_roots: Vec<AbsolutePathBuf>) {
        {
            let mut roots = self
                .extra_roots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *roots = extra_roots;
        }
        self.clear_cache();
    }

    /// Load skills for an already-constructed [`Config`], avoiding any additional config-layer
    /// loading.
    ///
    /// This path uses a cache keyed by the effective skill-relevant config state rather than just
    /// cwd so role-local and session-local skill overrides cannot bleed across sessions that happen
    /// to share a directory.
    #[instrument(
        name = "skills_for_config",
        level = "info",
        skip_all,
        fields(otel.name = "skills_for_config")
    )]
    ///
    /// `repository_sandbox` is the turn's current filesystem authority for repository-scoped
    /// roots, which `fs` serves; discovery and later reads of those skills use it. Host-owned
    /// user, system, admin and plugin roots keep their own authority.
    pub async fn snapshot_for_config(
        &self,
        input: &SkillsLoadInput,
        fs: Option<Arc<dyn ExecutorFileSystem>>,
        repository_sandbox: Option<&FileSystemSandboxContext>,
    ) -> HostSkillsSnapshot {
        let generation = self.cache_generation.load(Ordering::SeqCst);
        let plugin_installations_current = match input.plugin_skill_snapshots.as_ref() {
            Some(snapshots) => snapshots.is_current_async().await,
            None => true,
        };
        let input_cache_key = (plugin_installations_current && !self.cache_reuse_disabled.load(Ordering::Acquire))
            .then(|| SkillsInputCacheKey::new(input, fs.as_ref(), repository_sandbox, generation));
        if let Some(snapshot) = input_cache_key
            .as_ref()
            .and_then(|key| self.cached_input_snapshot(key))
        {
            return snapshot;
        }
        let _flight = if self.cache_reuse_disabled.load(Ordering::Acquire) {
            None
        } else {
            match input_cache_key
                .as_ref()
                .and_then(|key| snapshot_load_flight(&self.input_loads, key))
            {
                Some(flight) => Some(flight.lock_owned().await),
                None => None,
            }
        };
        if let Some(snapshot) = input_cache_key
            .as_ref()
            .and_then(|key| self.cached_input_snapshot(key))
        {
            return snapshot;
        }
        let (roots, discovery_errors) = self.skill_roots_for_config_under(input, fs, repository_sandbox).await;
        let root_dependencies = input_cache_key
            .as_ref()
            .map(|_| roots.iter().map(|root| root.path.clone()).collect());
        let skill_config_rules = skill_config_rules_from_stack(&input.config_layer_stack);
        let snapshot = self
            .snapshot_for_roots(
                input,
                roots,
                skill_config_rules,
                SnapshotCacheOptions {
                    generation,
                    discovery_errors,
                    force_reload: false,
                    cwd_cache_key: None,
                    plugin_skill_preload: None,
                    repository_sandbox,
                },
            )
            .await;
        if let Some((input_cache_key, root_dependencies)) = input_cache_key.zip(root_dependencies) {
            self.cache_input_snapshot(input_cache_key, snapshot.clone(), root_dependencies);
        }
        snapshot
    }

    pub async fn skill_roots_for_config(
        &self,
        input: &SkillsLoadInput,
        fs: Option<Arc<dyn ExecutorFileSystem>>,
    ) -> Vec<SkillRoot> {
        self.skill_roots_for_config_under(input, fs, None).await.0
    }

    async fn skill_roots_for_config_under(
        &self,
        input: &SkillsLoadInput,
        fs: Option<Arc<dyn ExecutorFileSystem>>,
        repository_sandbox: Option<&FileSystemSandboxContext>,
    ) -> (Vec<SkillRoot>, Vec<crate::model::SkillError>) {
        let (mut roots, discovery_errors) = skill_roots(
            fs,
            &input.config_layer_stack,
            &input.cwd,
            input.effective_skill_roots.clone(),
            self.extra_roots(),
            repository_sandbox,
        )
        .await;
        if !input.bundled_skills_enabled {
            roots.retain(|root| root.scope != SkillScope::System);
        }
        (roots, discovery_errors)
    }

    /// Reuse request-local plugin parsing and its publication-bound cache identity.
    /// A cross-process reinstall must invalidate cwd results even before a watcher
    /// advances the local skills generation.
    /// Capture `snapshot_generation()` before parsing; invalidated preloads are
    /// ignored rather than published into a newer generation.
    pub async fn snapshot_for_cwd_with_plugin_skill_preload(
        &self,
        input: &SkillsLoadInput,
        force_reload: bool,
        fs: Option<Arc<dyn ExecutorFileSystem>>,
        plugin_skill_preload: Option<(u64, &PluginSkillSnapshots)>,
    ) -> HostSkillsSnapshot {
        if force_reload {
            self.clear_cache();
            if let Some(snapshots) = input.plugin_skill_snapshots.as_ref() {
                snapshots.invalidate_parsed_roots();
            }
        }
        let generation = self.cache_generation.load(Ordering::SeqCst);
        let plugin_skill_preload = plugin_skill_preload
            .filter(|(preload_generation, _)| *preload_generation == generation)
            .map(|(_, snapshots)| snapshots);
        let (roots, discovery_errors) = self.skill_roots_for_config_under(input, fs, None).await;
        let skill_config_rules = skill_config_rules_from_stack(&input.config_layer_stack);
        self.snapshot_for_roots(
            input,
            roots,
            skill_config_rules,
            SnapshotCacheOptions {
                generation,
                discovery_errors,
                force_reload,
                cwd_cache_key: Some(&input.cwd),
                plugin_skill_preload,
                // Thread-less listings have no turn authority to apply.
                repository_sandbox: None,
            },
        )
        .await
    }

    async fn snapshot_for_roots(
        &self,
        input: &SkillsLoadInput,
        roots: Vec<SkillRoot>,
        skill_config_rules: SkillConfigRules,
        cache_options: SnapshotCacheOptions<'_>,
    ) -> HostSkillsSnapshot {
        let SnapshotCacheOptions {
            generation,
            discovery_errors,
            force_reload,
            cwd_cache_key,
            plugin_skill_preload,
            repository_sandbox,
        } = cache_options;
        let plugin_installations_current = match input.plugin_skill_snapshots.as_ref().or(plugin_skill_preload) {
            Some(snapshots) => snapshots.is_current_async().await,
            None => true,
        };
        let cache_key = (discovery_errors.is_empty()
            && plugin_installations_current && !self.cache_reuse_disabled.load(Ordering::Acquire))
            .then(|| {
                skills_cache_key(
                    &roots,
                    &skill_config_rules,
                    input.plugin_skill_snapshots.as_ref().or(plugin_skill_preload),
                    cwd_cache_key,
                    repository_sandbox,
                    generation,
                )
            });
        if !force_reload
            && let Some(snapshot) = cache_key.as_ref().and_then(|key| self.cached_snapshot(key))
        {
            return snapshot;
        }
        let _flight = if force_reload || self.cache_reuse_disabled.load(Ordering::Acquire) {
            None
        } else {
            match cache_key
                .as_ref()
                .and_then(|key| snapshot_load_flight(&self.snapshot_loads, key))
            {
                Some(flight) => Some(flight.lock_owned().await),
                None => None,
            }
        };
        if !force_reload
            && let Some(snapshot) = cache_key.as_ref().and_then(|key| self.cached_snapshot(key))
        {
            return snapshot;
        }

        let mut outcome = self.build_skill_outcome(
            input,
            roots,
            &skill_config_rules,
            plugin_skill_preload,
            repository_sandbox,
            generation,
        ).await;
        outcome.has_retryable_read_failures |= !discovery_errors.is_empty();
        outcome.errors.extend(discovery_errors);
        let snapshot = HostSkillsSnapshot::new(Arc::new(outcome));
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

    fn next_cache_use(&self) -> u64 {
        self.cache_clock.fetch_add(1, Ordering::Relaxed)
    }

    #[instrument(level = "trace", skip_all)]
    async fn build_skill_outcome(
        &self,
        input: &SkillsLoadInput,
        roots: Vec<SkillRoot>,
        skill_config_rules: &SkillConfigRules,
        plugin_skill_preload: Option<&PluginSkillSnapshots>,
        repository_sandbox: Option<&FileSystemSandboxContext>,
        generation: u64,
    ) -> SkillLoadOutcome {
        let snapshots = input.plugin_skill_snapshots.as_ref().or(plugin_skill_preload);
        let root_reuse = RootSnapshotReuse { service: self, generation };
        let outcome = load_skills_from_roots_with_repository_sandbox(
            roots,
            snapshots,
            repository_sandbox,
            Some(&root_reuse),
        )
        .await;
        let mut outcome =
            crate::filter_skill_load_outcome_for_product(outcome, self.restriction_product);
        crate::config_rules::apply_skill_metadata_overrides(&mut outcome.skills, skill_config_rules);
        let disabled_paths = resolve_disabled_skill_paths(&outcome.skills, skill_config_rules);
        finalize_skill_outcome(outcome, disabled_paths)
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
        info!("skills cache cleared ({cleared} entries)");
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

    fn cached_snapshot(&self, cache_key: &SkillsCacheKey) -> Option<HostSkillsSnapshot> {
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

    fn cached_input_snapshot(&self, cache_key: &SkillsInputCacheKey) -> Option<HostSkillsSnapshot> {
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

    fn cache_input_snapshot(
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

    fn extra_roots(&self) -> Vec<AbsolutePathBuf> {
        match self.extra_roots.read() {
            Ok(roots) => roots.clone(),
            Err(err) => err.into_inner().clone(),
        }
    }
}

// Weak keyed gates share acquisition, not a detached initializer or permanent
// degraded result. Cancellation releases the gate so the next waiter can retry.
fn snapshot_load_flight<K: Clone + Eq + Hash>(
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

// Keep the allocation alive while its address is used as a cache identity.
// Otherwise a later executor can reuse the address and inherit stale skills.
#[derive(Clone)]
pub(crate) struct FileSystemIdentity(pub(crate) Arc<dyn ExecutorFileSystem>);

impl std::fmt::Debug for FileSystemIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("FileSystemIdentity")
            .field(&Arc::as_ptr(&self.0))
            .finish()
    }
}

impl PartialEq for FileSystemIdentity {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for FileSystemIdentity {}

impl Hash for FileSystemIdentity {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (Arc::as_ptr(&self.0).cast::<()>() as usize).hash(state);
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
struct SkillsInputCacheKey {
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
    fn new(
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
struct SkillsCacheKey {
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

fn skills_cache_key(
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

fn finalize_skill_outcome(
    mut outcome: SkillLoadOutcome,
    disabled_paths: HashSet<AbsolutePathBuf>,
) -> SkillLoadOutcome {
    outcome.disabled_paths = disabled_paths;
    // Usage-event detection should see any enabled skill file/script read, even when the
    // skill is not model-routable through implicit invocation.
    let (by_scripts_dir, by_doc_path) = build_implicit_skill_path_indexes(
        outcome
            .skills
            .iter()
            .enumerate()
            .filter(|(_, skill)| skill.source.is_none() && outcome.is_skill_enabled(skill)),
    );
    outcome.implicit_skills_by_scripts_dir = Arc::new(by_scripts_dir);
    outcome.implicit_skills_by_doc_path = Arc::new(by_doc_path);
    outcome
}
