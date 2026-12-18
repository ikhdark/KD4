mod cache;

use std::collections::HashMap;
use std::collections::HashSet;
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
use tracing::instrument;

use crate::HostSkillsSnapshot;
use crate::PluginSkillSnapshots;
use crate::SkillLoadOutcome;
use crate::build_implicit_skill_path_indexes;
use crate::config_rules::SkillConfigRules;
use crate::config_rules::resolve_disabled_skill_paths;
use crate::config_rules::skill_config_rules_from_stack;
use crate::loader::SkillRoot;
use crate::loader::load_skills_from_roots_with_repository_sandbox;
use crate::loader::skill_roots;
use crate::system::install_system_skills;

use cache::CachedRootSnapshot;
use cache::CachedSnapshot;
use cache::InputSnapshot;
pub(crate) use cache::RootSnapshotCacheKey;
pub(crate) use cache::RootSnapshotReuse;
use cache::SkillsCacheKey;
use cache::SkillsInputCacheKey;
use cache::skills_cache_key;
use cache::snapshot_load_flight;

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
        self.cache_snapshot(cache_key, snapshot)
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

    fn extra_roots(&self) -> Vec<AbsolutePathBuf> {
        match self.extra_roots.read() {
            Ok(roots) => roots.clone(),
            Err(err) => err.into_inner().clone(),
        }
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
