use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_mcp::McpResourceClient;
use codex_mcp::McpResourceServerCacheKey;
use codex_protocol::capabilities::CapabilityRootLocation;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_utils_path_uri::PathUri;
use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use tokio::sync::OnceCell;

use crate::SkillsExtensionConfig;
use crate::catalog::SkillAuthority;
use crate::catalog::SharedSkillCatalog;
use crate::catalog::SkillPackageId;
use crate::catalog::SkillProviderError;
use crate::catalog::SkillProviderErrorKind;
use crate::catalog::SkillProviderResult;
use crate::catalog::SkillReadResult;
use crate::catalog::SkillResourceId;
use crate::catalog::SkillSourceKind;
use crate::provider::SkillListQuery;
use crate::provider::SkillReadRequest;
use crate::sources::ListedSkillCatalog;
use crate::sources::OrchestratorCatalogSnapshot;
use crate::sources::SkillProviders;

const MAX_CACHED_ORCHESTRATOR_RESOURCES: usize = 100;
const MAX_CACHED_ORCHESTRATOR_CONTENT_BYTES: usize = 8 * 1024 * 1024;
const MAX_CACHED_EXECUTOR_PLANNING_READS: usize = 32;
const MAX_CACHED_EXECUTOR_PLANNING_BYTES: usize = 2 * 1024 * 1024;
// Each root already bounds its own file reads; cap the outer fanout too.
const MAX_CONCURRENT_EXECUTOR_ROOTS: usize = 4;
const MAX_CACHED_EXECUTOR_ROOTS: usize = 64;
// Settle an optional discovery result before the host's five-second phase
// deadline can drop the initializer. Keep the deadline across cancellation so
// another projection cannot restart a full wait. Explicit cancellation still
// leaves the cell retryable, and no background task survives its caller.
const CATALOG_DISCOVERY_BUDGET: std::time::Duration = std::time::Duration::from_secs(4);
const CONTINUED_DISCOVERY_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

fn discovery_timeout() -> SkillProviderError {
    SkillProviderError::new("Skill discovery timed out; retry discovery to try again.")
        .with_kind(SkillProviderErrorKind::Timeout)
}

pub(crate) struct ExecutorCatalogSnapshot {
    pub(crate) catalog: SharedSkillCatalog,
    /// False if the contribution cutoff left any root without a result.
    pub(crate) all_roots_settled: bool,
}

pub(crate) struct SkillsThreadState {
    config: Mutex<SkillsExtensionConfig>,
    orchestrator_skills_available: bool,
    executor_cache: Mutex<ExecutorCatalogCaches>,
    executor_discovery_start: AtomicUsize,
    executor_estimate_start: AtomicUsize,
    orchestrator_cache: Mutex<Option<Arc<OrchestratorGenerationCache>>>,
    orchestrator_observation: Mutex<Option<Arc<OrchestratorInitialObservation>>>,
    pub(crate) list_projections: crate::tools::ListProjections,
}

impl SkillsThreadState {
    pub(crate) fn new(config: SkillsExtensionConfig, orchestrator_skills_available: bool) -> Self {
        Self {
            config: Mutex::new(config),
            orchestrator_skills_available,
            executor_cache: Mutex::new(ExecutorCatalogCaches::default()),
            executor_discovery_start: AtomicUsize::new(0),
            executor_estimate_start: AtomicUsize::new(0),
            orchestrator_cache: Mutex::new(None),
            orchestrator_observation: Mutex::new(None),
            list_projections: Default::default(),
        }
    }

    pub(crate) fn config(&self) -> SkillsExtensionConfig {
        self.config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn set_config(&self, config: SkillsExtensionConfig) {
        *self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = config;
    }

    pub(crate) fn orchestrator_skills_enabled(&self) -> bool {
        self.orchestrator_skills_available && self.config().orchestrator_skills_enabled
    }

    /// Returns catalogs for stable selected roots.
    ///
    /// Healthy bound catalogs remain reusable until their LRU slot is evicted.
    /// Warning-bearing results retry periodically: warnings can wrap transient I/O failures.
    /// Failures are retained for the current turn, then retried on the next real observation.
    /// Availability controls projection into the current step. Cross-turn reuse requires
    /// the same bound environment instance and current filesystem permissions.
    #[tracing::instrument(
        name = "skills.executor.catalog_snapshot",
        level = "info",
        skip_all,
        fields(root_count = query.executor_roots.len())
    )]
    pub(crate) async fn executor_catalog_snapshot(
        &self,
        providers: &SkillProviders,
        query: SkillListQuery,
        settlement_deadline: tokio::time::Instant,
    ) -> ExecutorCatalogSnapshot {
        self.collect_executor_catalog(query, settlement_deadline, &self.executor_discovery_start, |root, query| {
            self.observe_executor_root(providers, root, query, true)
        })
        .await
    }

    /// Warm runtime catalogs are stable; cold estimates share neutral discovery
    /// observations, which only a live contribution can adopt into the runtime cache.
    pub(crate) async fn estimate_executor_catalog_snapshot(
        &self,
        providers: &SkillProviders,
        query: SkillListQuery,
        settlement_deadline: tokio::time::Instant,
    ) -> SharedSkillCatalog {
        self.collect_executor_catalog(query, settlement_deadline, &self.executor_estimate_start, |root, query| {
            self.observe_executor_root(providers, root, query, false)
        })
        .await
        .catalog
    }

    async fn collect_executor_catalog<F>(
        &self,
        mut query: SkillListQuery,
        settlement_deadline: tokio::time::Instant,
        discovery_start: &AtomicUsize,
        mut load_root: impl FnMut(SelectedCapabilityRoot, SkillListQuery) -> F,
    ) -> ExecutorCatalogSnapshot
    where
        F: Future<Output = Arc<SharedSkillCatalog>>,
    {
        let roots = std::mem::take(&mut query.executor_roots);
        // New admissions can evict warm locations before the observer cutoff.
        // Keep the already-authorized catalogs alive for this observation only.
        let baseline: Vec<_> = roots.iter()
            .map(|root| self.cached_executor_catalog(root, &query))
            .collect();
        let mut results = vec![None; roots.len()];
        if !roots.is_empty() {
            // Rotate admission, not publication: a short observation must not
            // always give the first four unresolved roots all the time.
            let start = discovery_start.fetch_add(1, Ordering::Relaxed) % roots.len();
            let ordered = (start..roots.len()).chain(0..start);
            let pending = futures::stream::iter(ordered)
                .map(|index| {
                    let root = roots[index].clone();
                    let mut root_query = query.clone();
                    root_query.executor_roots = vec![root.clone()];
                    let load = load_root(root, root_query);
                    async move { (index, load.await) }
                })
                .buffer_unordered(MAX_CONCURRENT_EXECUTOR_ROOTS)
                .take_until(tokio::time::sleep_until(settlement_deadline));
            let mut pending = std::pin::pin!(pending);
            while let Some((index, catalog)) = pending.next().await {
                results[index] = Some(catalog);
            }
            // Drop unfinished work rather than caching a short contribution cutoff
            // as a root failure. Existing live slots keep their own retry deadlines.
        }

        let mut resolved = Vec::with_capacity(roots.len());
        let mut incomplete = false;
        for ((root, result), baseline) in roots.iter().zip(results).zip(baseline) {
            // A queued root might already have a reusable catalog without ever
            // getting a fanout slot in this observation.
            if let Some(result) = result.or(baseline).or_else(|| self.cached_executor_catalog(root, &query)) {
                resolved.push(result);
            } else {
                incomplete = true;
            }
        }
        let mut catalog = SharedSkillCatalog::default();
        catalog.extend_refs(resolved.iter().map(Arc::as_ref));
        if incomplete {
            catalog.discovery_incomplete = true;
            catalog.warnings.push(discovery_timeout().message);
        }
        ExecutorCatalogSnapshot {
            catalog,
            all_roots_settled: !incomplete,
        }
    }

    pub(crate) async fn orchestrator_catalog_snapshot(
        &self,
        providers: &SkillProviders,
        query: SkillListQuery,
        settlement_deadline: Option<tokio::time::Instant>,
    ) -> SharedSkillCatalog {
        self.orchestrator_catalog_snapshot_shared(providers, query, settlement_deadline)
            .await
            .as_ref()
            .clone()
    }

    /// Estimate may share a discovery observation, but it does not publish a
    /// runtime inventory or advance/retry a published continuation.
    pub(crate) async fn estimate_orchestrator_catalog_snapshot(
        &self,
        providers: &SkillProviders,
        query: SkillListQuery,
        settlement_deadline: Option<tokio::time::Instant>,
    ) -> SharedSkillCatalog {
        let mcp_resources = query.mcp_resources.clone();
        let cache_key = orchestrator_cache_key(mcp_resources.as_deref());
        let published = || {
            self.orchestrator_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .filter(|cache| cache.mcp_cache_key == cache_key)
                .and_then(|cache| cache.published())
        };
        if let Some(snapshot) = published() {
            return snapshot.catalog.as_ref().clone();
        }
        let observation =
            self.observe_orchestrator(providers, query, cache_key.clone(), settlement_deadline);
        // A concurrent live caller may have just adopted the observation.
        if let Some(snapshot) = published() {
            self.drop_orchestrator_observation(&observation);
            return snapshot.catalog.as_ref().clone();
        }
        let snapshot = observation.snapshot(settlement_deadline).await;
        if orchestrator_cache_key(mcp_resources.as_deref()) != cache_key {
            return discovery_warning(discovery_generation_changed());
        }
        snapshot.map_or_else(
            || discovery_warning(discovery_timeout()),
            |snapshot| snapshot.catalog.as_ref().clone(),
        )
    }

    pub(crate) async fn orchestrator_catalog_snapshot_shared(
        &self,
        providers: &SkillProviders,
        query: SkillListQuery,
        settlement_deadline: Option<tokio::time::Instant>,
    ) -> Arc<SharedSkillCatalog> {
        let mcp_resources = query.mcp_resources.clone();
        let cache = self.orchestrator_cache(mcp_resources.as_deref());
        if let Some(snapshot) = cache.published() {
            return Arc::clone(&snapshot.catalog);
        }
        let observation = self.observe_orchestrator(
            providers,
            query,
            cache.mcp_cache_key.clone(),
            settlement_deadline,
        );
        if let Some(snapshot) = cache.published() {
            self.drop_orchestrator_observation(&observation);
            return Arc::clone(&snapshot.catalog);
        }
        let snapshot = observation.snapshot(settlement_deadline).await;
        if !cache.is_current(mcp_resources.as_deref()) {
            return Arc::new(discovery_warning(discovery_generation_changed()));
        }
        if let Some(snapshot) = snapshot {
            let catalog = cache.publish_initial(snapshot);
            self.drop_orchestrator_observation(&observation);
            return catalog;
        }
        cache.published().map_or_else(
            || Arc::new(discovery_warning(discovery_timeout())),
            |snapshot| Arc::clone(&snapshot.catalog),
        )
    }

    fn observe_orchestrator(
        &self,
        providers: &SkillProviders,
        query: SkillListQuery,
        cache_key: Option<McpResourceServerCacheKey>,
        settlement_deadline: Option<tokio::time::Instant>,
    ) -> Arc<OrchestratorInitialObservation> {
        let mut slot = self
            .orchestrator_observation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(observation) = slot.as_ref().filter(|slot| slot.mcp_cache_key == cache_key) {
            return Arc::clone(observation);
        }
        let deadline = initial_discovery_deadline(settlement_deadline);
        let providers = providers.clone();
        let observation = Arc::new(OrchestratorInitialObservation {
            mcp_cache_key: cache_key,
            deadline,
            discovery: async move {
                Arc::new(
                    providers
                        .list_orchestrator_for_turn(query, deadline, None, false)
                        .await,
                )
            }
            .boxed()
            .shared(),
        });
        *slot = Some(Arc::clone(&observation));
        observation
    }

    fn drop_orchestrator_observation(&self, used: &Arc<OrchestratorInitialObservation>) {
        let mut slot = self
            .orchestrator_observation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.as_ref().is_some_and(|slot| Arc::ptr_eq(slot, used)) {
            // After runtime publication do not retain an old page tail through
            // the neutral observation's result.
            *slot = None;
        }
    }

    pub(crate) async fn continue_orchestrator_catalog_shared(
        &self,
        providers: &SkillProviders,
        query: SkillListQuery,
        expected: &Arc<SharedSkillCatalog>,
    ) -> Arc<SharedSkillCatalog> {
        let cache = self.orchestrator_cache(query.mcp_resources.as_deref());
        cache.advance(providers, query, expected, false).await
    }

    /// A first-page explicit listing can retry a failed provider. Ordinary
    /// readers continue to receive the last published catalog during that retry.
    pub(crate) async fn retry_orchestrator_catalog_shared(
        &self,
        providers: &SkillProviders,
        query: SkillListQuery,
    ) -> Arc<SharedSkillCatalog> {
        let cache = self.orchestrator_cache(query.mcp_resources.as_deref());
        let Some(prior) = cache.published() else {
            return self
                .orchestrator_catalog_snapshot_shared(providers, query, None)
                .await;
        };
        if prior.catalog.continuation.is_some() || !prior.can_retry_failed_discovery() {
            return Arc::clone(&prior.catalog);
        }
        cache.advance(providers, query, &prior.catalog, true).await
    }

    pub(crate) async fn read_skill(
        &self,
        providers: &SkillProviders,
        request: SkillReadRequest,
    ) -> SkillProviderResult<Arc<SkillReadResult>> {
        if request.authority.kind == SkillSourceKind::Orchestrator {
            let cached = self.read_orchestrator_skill(providers, request).await?;
            Ok(Arc::clone(&cached.result))
        } else {
            providers.read(request).await.map(Arc::new)
        }
    }

    pub(crate) async fn read_main_skill(
        &self,
        providers: &SkillProviders,
        request: SkillReadRequest,
        planning_reads: &ExecutorSkillPlanningReads,
    ) -> SkillProviderResult<Arc<SkillReadResult>> {
        let Some(key) = ExecutorPlanningReadKey::for_request(&request) else {
            return self.read_skill(providers, request).await;
        };
        let cached = planning_reads
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key);
        if let Some(read) = cached {
            return Ok(read);
        }
        let read = self.read_skill(providers, request).await?;
        planning_reads
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, Arc::clone(&read));
        Ok(read)
    }

    pub(crate) async fn read_orchestrator_skill(
        &self,
        providers: &SkillProviders,
        request: SkillReadRequest,
    ) -> SkillProviderResult<Arc<CachedOrchestratorSkillRead>> {
        let mcp_resources = request.mcp_resources.clone();
        let cache = self.orchestrator_cache(mcp_resources.as_deref());
        let cache_key = SkillReadCacheKey::from(&request);
        let slot = {
            let mut resources = cache
                .resources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(result) = resources.get(&cache_key) {
                return Ok(result);
            }
            resources
                .in_flight
                .retain(|_, slot| slot.strong_count() > 0);
            if let Some(slot) = resources.in_flight.get(&cache_key).and_then(Weak::upgrade) {
                slot
            } else {
                let slot = Arc::new(OnceCell::new());
                resources
                    .in_flight
                    .insert(cache_key.clone(), Arc::downgrade(&slot));
                slot
            }
        };
        // Cancelled initialization leaves the cell empty. Failures are shared
        // only with current waiters; the weak slot permits a later retry.
        let result = slot
            .get_or_init(|| async {
                providers.read(request).await.map(|read| {
                    Arc::new(CachedOrchestratorSkillRead::new(read))
                })
            })
            .await
            .clone()?;
        if !cache.is_current(mcp_resources.as_deref()) {
            return Err(discovery_generation_changed());
        }
        Ok(cache
            .resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(cache_key, result))
    }

    fn orchestrator_cache(
        &self,
        mcp_resources: Option<&McpResourceClient>,
    ) -> Arc<OrchestratorGenerationCache> {
        let mut cache = self
            .orchestrator_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cache_key = orchestrator_cache_key(mcp_resources);
        if let Some(cache) = cache
            .as_ref()
            .filter(|cache| cache.mcp_cache_key == cache_key)
        {
            return Arc::clone(cache);
        }

        let next_cache = Arc::new(OrchestratorGenerationCache {
            mcp_cache_key: cache_key,
            published: Mutex::new(None),
            advance_lock: tokio::sync::Mutex::new(()),
            resources: Mutex::new(OrchestratorResourceCache::default()),
        });
        *cache = Some(Arc::clone(&next_cache));
        next_cache
    }

    #[tracing::instrument(name = "skills.executor.catalog_root", level = "info", skip_all)]
    async fn observe_executor_root(
        &self,
        providers: &SkillProviders,
        root: SelectedCapabilityRoot,
        query: SkillListQuery,
        adopt: bool,
    ) -> Arc<SharedSkillCatalog> {
        let key = ExecutorCatalogRootKey::new(&root, &query);
        let slot = {
            let mut cache = self
                .executor_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(runtime) = cache.runtime.get(&key, &query.turn_id, adopt) {
                runtime
            } else {
                let slot = cache
                    .observations
                    .iter()
                    .find(|cached| {
                        cached.key == key
                            && cached.turn_id == query.turn_id
                            && (!adopt
                                || cached.catalog.get().is_none_or(|seen| !seen.all_sources_failed))
                    })
                    .cloned()
                    .unwrap_or_else(|| {
                        let slot = Arc::new(CachedExecutorCatalog {
                            key,
                            turn_id: query.turn_id.clone(),
                            catalog: OnceCell::new(),
                            discovery_deadline: tokio::time::Instant::now() + CATALOG_DISCOVERY_BUDGET,
                        });
                        cache.observations.retain(|cached| {
                            cached.turn_id == query.turn_id && cached.key.root != root
                        });
                        cache.observations.push(Arc::clone(&slot));
                        slot
                    });
                if adopt {
                    // Only real observation may replace the stable runtime projection.
                    cache.runtime.insert(Arc::clone(&slot));
                    cache.observations.retain(|pending| !Arc::ptr_eq(pending, &slot));
                }
                slot
            }
        };
        // Estimates and live calls share the same slot without holding a cache
        // mutex across I/O. A cancelled poll leaves the slot retryable.
        let observed = slot
            .catalog
            .get_or_init(|| async {
                providers
                    .list_executor_for_turn(query, slot.discovery_deadline)
                    .await
                    .into()
            })
            .await;
        Arc::clone(&observed.catalog)
    }

    fn cached_executor_catalog(
        &self,
        root: &SelectedCapabilityRoot,
        query: &SkillListQuery,
    ) -> Option<Arc<SharedSkillCatalog>> {
        let key = ExecutorCatalogRootKey::new(root, query);
        let mut cache = self
            .executor_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache
            .runtime
            .get(&key, &query.turn_id, false)
            .and_then(|cached| cached.catalog.get().map(|observed| Arc::clone(&observed.catalog)))
            .or_else(|| {
                cache
                    .observations
                    .iter()
                    .find(|cached| cached.key == key && cached.turn_id == query.turn_id)
                    .and_then(|cached| cached.catalog.get())
                    .map(|observed| Arc::clone(&observed.catalog))
            })
    }
}

/// The current-turn filesystem permissions that authorize discovery of `root`.
fn executor_root_sandbox(
    root: &SelectedCapabilityRoot,
    query: &SkillListQuery,
) -> Option<codex_exec_server::FileSystemSandboxContext> {
    let codex_protocol::capabilities::CapabilityRootLocation::Environment { environment_id, .. } =
        &root.location;
    codex_extension_api::environment_file_system_sandbox(
        &query.executor_file_system_sandboxes,
        environment_id,
    )
    .cloned()
}

#[derive(Default)]
struct ExecutorCatalogCaches {
    runtime: ExecutorCatalogLru,
    observations: Vec<Arc<CachedExecutorCatalog>>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ExecutorRootLocationKey {
    id: String,
    environment_id: String,
    path: PathUri,
}

impl From<&SelectedCapabilityRoot> for ExecutorRootLocationKey {
    fn from(root: &SelectedCapabilityRoot) -> Self {
        let CapabilityRootLocation::Environment { environment_id, path } = &root.location;
        Self { id: root.id.clone(), environment_id: environment_id.clone(), path: path.clone() }
    }
}

#[derive(Default)]
struct ExecutorCatalogLru {
    // Keep one slot per location, and validate the complete binding, sandbox
    // and policy key before reuse. Estimates do not modify recency or contents.
    slots: HashMap<ExecutorRootLocationKey, (u64, Arc<CachedExecutorCatalog>)>,
    access: u64,
}

impl ExecutorCatalogLru {
    fn get(
        &mut self,
        key: &ExecutorCatalogRootKey,
        turn_id: &str,
        touch: bool,
    ) -> Option<Arc<CachedExecutorCatalog>> {
        let (last_access, slot) = self.slots.get_mut(&ExecutorRootLocationKey::from(&key.root))?;
        if slot.key != *key || !slot.reusable_for(turn_id) {
            return None;
        }
        if touch {
            self.access += 1;
            *last_access = self.access;
        }
        Some(Arc::clone(slot))
    }

    fn insert(&mut self, slot: Arc<CachedExecutorCatalog>) {
        self.access += 1;
        let key = ExecutorRootLocationKey::from(&slot.key.root);
        if self.slots.len() == MAX_CACHED_EXECUTOR_ROOTS
            && !self.slots.contains_key(&key)
            && let Some((oldest, _)) = self.slots.iter().min_by_key(|(_, (access, _))| *access)
        {
            let oldest = oldest.clone();
            self.slots.remove(&oldest);
        }
        self.slots.insert(key, (self.access, slot));
    }
}

#[derive(PartialEq, Eq)]
struct ExecutorCatalogRootKey {
    root: SelectedCapabilityRoot,
    binding: Option<codex_exec_server::ResolvedSelectedCapabilityRoot>,
    sandbox: Option<codex_exec_server::FileSystemSandboxContext>,
    include_bundled: bool,
}

impl ExecutorCatalogRootKey {
    fn new(root: &SelectedCapabilityRoot, query: &SkillListQuery) -> Self {
        Self {
            root: root.clone(),
            binding: query
                .bound_executor_roots
                .iter()
                .find(|bound| bound.selected_root() == root)
                .cloned(),
            // Discovery is authorized by the requesting turn, not by the root.
            sandbox: executor_root_sandbox(root, query),
            include_bundled: query.include_bundled_skills,
        }
    }
}

struct CachedExecutorCatalog {
    key: ExecutorCatalogRootKey,
    turn_id: String,
    catalog: OnceCell<ObservedExecutorCatalog>,
    discovery_deadline: tokio::time::Instant,
}

impl CachedExecutorCatalog {
    fn reusable_for(&self, turn_id: &str) -> bool {
        self.turn_id == turn_id || (self.key.binding.is_some() && self.reusable_success())
    }

    fn reusable_success(&self) -> bool {
        self.catalog.get().is_some_and(|observed| {
            !observed.all_sources_failed
                && ((observed.catalog.is_complete() && observed.catalog.warnings.is_empty())
                    || tokio::time::Instant::now()
                        < self.discovery_deadline + std::time::Duration::from_secs(30))
        })
    }
}

struct ObservedExecutorCatalog {
    catalog: Arc<SharedSkillCatalog>,
    all_sources_failed: bool,
}

impl From<ListedSkillCatalog> for ObservedExecutorCatalog {
    fn from(listed: ListedSkillCatalog) -> Self {
        Self {
            catalog: Arc::new(listed.catalog),
            all_sources_failed: listed.all_sources_failed,
        }
    }
}

struct OrchestratorInitialObservation {
    mcp_cache_key: Option<McpResourceServerCacheKey>,
    deadline: tokio::time::Instant,
    discovery: Shared<BoxFuture<'static, Arc<OrchestratorCatalogSnapshot>>>,
}

impl OrchestratorInitialObservation {
    async fn snapshot(
        &self,
        settlement_deadline: Option<tokio::time::Instant>,
    ) -> Option<Arc<OrchestratorCatalogSnapshot>> {
        let discovery = self.discovery.clone();
        if let Some(cutoff) = settlement_deadline.filter(|cutoff| *cutoff < self.deadline) {
            // A shorter observer releases its own wait, not the shared work.
            // The future is polled only by observers; it has no detached task.
            tokio::time::timeout_at(cutoff, discovery).await.ok()
        } else {
            // Let each provider enforce the deadline and publish its accumulated
            // pages instead of cancelling the shared attempt at that instant.
            Some(discovery.await)
        }
    }
}

struct OrchestratorGenerationCache {
    mcp_cache_key: Option<McpResourceServerCacheKey>,
    published: Mutex<Option<Arc<OrchestratorCatalogSnapshot>>>,
    advance_lock: tokio::sync::Mutex<()>,
    resources: Mutex<OrchestratorResourceCache>,
}

impl OrchestratorGenerationCache {
    fn is_current(&self, mcp_resources: Option<&McpResourceClient>) -> bool {
        self.mcp_cache_key == orchestrator_cache_key(mcp_resources)
    }

    fn published(&self) -> Option<Arc<OrchestratorCatalogSnapshot>> {
        self.published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn publish_initial(&self, snapshot: Arc<OrchestratorCatalogSnapshot>) -> Arc<SharedSkillCatalog> {
        let mut published = self
            .published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(&published.get_or_insert(snapshot).catalog)
    }

    fn publish(&self, snapshot: OrchestratorCatalogSnapshot) -> Arc<SharedSkillCatalog> {
        let catalog = Arc::clone(&snapshot.catalog);
        *self
            .published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(snapshot));
        catalog
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize advances of the same snapshot; readers only use the publication lock"
    )]
    async fn advance(
        &self,
        providers: &SkillProviders,
        query: SkillListQuery,
        expected: &Arc<SharedSkillCatalog>,
        retry_failed: bool,
    ) -> Arc<SharedSkillCatalog> {
        let _advance = self.advance_lock.lock().await;
        let mcp_resources = query.mcp_resources.clone();
        if !self.is_current(mcp_resources.as_deref()) {
            return Arc::new(discovery_warning(discovery_generation_changed()));
        }
        let Some(prior) = self.published() else {
            // Continuation cannot initialize discovery for a replacement generation.
            return Arc::new(discovery_warning(discovery_generation_changed()));
        };
        let can_advance = if retry_failed {
            prior.can_retry_failed_discovery()
        } else {
            prior.catalog.continuation.is_some()
        };
        if !Arc::ptr_eq(&prior.catalog, expected) || !can_advance {
            return Arc::clone(&prior.catalog);
        }

        let next = providers
            .list_orchestrator_for_turn(
                query,
                tokio::time::Instant::now() + CONTINUED_DISCOVERY_BUDGET,
                Some(prior.as_ref()),
                retry_failed,
            )
            .await;
        if !self.is_current(mcp_resources.as_deref()) {
            return Arc::new(discovery_warning(discovery_generation_changed()));
        }
        self.publish(next)
    }
}

fn orchestrator_cache_key(
    mcp_resources: Option<&McpResourceClient>,
) -> Option<McpResourceServerCacheKey> {
    mcp_resources.and_then(|resources| resources.server_cache_key(CODEX_APPS_MCP_SERVER_NAME))
}

fn initial_discovery_deadline(
    settlement_deadline: Option<tokio::time::Instant>,
) -> tokio::time::Instant {
    let local_deadline = tokio::time::Instant::now() + CATALOG_DISCOVERY_BUDGET;
    settlement_deadline.map_or(local_deadline, |cutoff| local_deadline.min(cutoff))
}

fn discovery_generation_changed() -> SkillProviderError {
    SkillProviderError::new("Orchestrator skill discovery changed generation; retry discovery.")
}

fn discovery_warning(error: SkillProviderError) -> SharedSkillCatalog {
    SharedSkillCatalog {
        discovery_incomplete: true,
        warnings: vec![error.message],
        ..Default::default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SkillReadCacheKey {
    authority: SkillAuthority,
    package: SkillPackageId,
    resource: SkillResourceId,
}

impl From<&SkillReadRequest> for SkillReadCacheKey {
    fn from(request: &SkillReadRequest) -> Self {
        Self {
            authority: request.authority.clone(),
            package: request.package.clone(),
            resource: request.resource.clone(),
        }
    }
}

// Completed prefixes are scoped to one turn's pre-sampling planning store.
// A history-only replan does not change a stable selected environment's
// contents. Do not reuse unbound resources, missing authority, failed reads
// or prefixes discovered under a different binding or permission context.
#[derive(Default)]
pub(crate) struct ExecutorSkillPlanningReads(Mutex<ExecutorPlanningReadCache>);

#[derive(PartialEq, Eq)]
struct ExecutorPlanningReadKey {
    read: SkillReadCacheKey,
    sandbox: codex_exec_server::FileSystemSandboxContext,
    max_text_bytes: usize,
}

impl ExecutorPlanningReadKey {
    fn for_request(request: &SkillReadRequest) -> Option<Self> {
        if request.authority.kind != SkillSourceKind::Executor {
            return None;
        }
        // The opaque resource identity includes the exact process-local root binding.
        request.resource.bound_root()?;
        let (environment_id, _) = request.resource.environment_path()?;
        let sandbox = codex_extension_api::environment_file_system_sandbox(
            &request.executor_file_system_sandboxes,
            environment_id,
        )?;
        Some(Self {
            read: SkillReadCacheKey::from(request),
            sandbox: sandbox.clone(),
            max_text_bytes: request.max_text_bytes?,
        })
    }
}

#[derive(Default)]
struct ExecutorPlanningReadCache {
    recent: VecDeque<(ExecutorPlanningReadKey, Arc<SkillReadResult>)>,
    contents_bytes: usize,
}

impl ExecutorPlanningReadCache {
    fn get(&mut self, key: &ExecutorPlanningReadKey) -> Option<Arc<SkillReadResult>> {
        let index = self.recent.iter().position(|(cached, _)| cached == key)?;
        let (key, result) = self.recent.remove(index)?;
        self.recent.push_back((key, Arc::clone(&result)));
        Some(result)
    }

    fn insert(&mut self, key: ExecutorPlanningReadKey, result: Arc<SkillReadResult>) {
        let bytes = result.contents.len();
        if bytes > MAX_CACHED_EXECUTOR_PLANNING_BYTES || self.get(&key).is_some() {
            return;
        }
        while self.recent.len() >= MAX_CACHED_EXECUTOR_PLANNING_READS
            || self.contents_bytes.saturating_add(bytes) > MAX_CACHED_EXECUTOR_PLANNING_BYTES
        {
            let Some((_, oldest)) = self.recent.pop_front() else {
                break;
            };
            self.contents_bytes -= oldest.contents.len();
        }
        self.contents_bytes += bytes;
        self.recent.push_back((key, result));
    }
}

pub(crate) struct CachedOrchestratorSkillRead {
    pub(crate) result: Arc<SkillReadResult>,
    fingerprint: OnceLock<u64>,
}

impl CachedOrchestratorSkillRead {
    fn new(result: SkillReadResult) -> Self {
        Self {
            result: Arc::new(result),
            fingerprint: OnceLock::new(),
        }
    }

    pub(crate) fn fingerprint(&self) -> u64 {
        *self.fingerprint.get_or_init(|| {
            crate::tools::read::value_fingerprint(self.result.contents.as_str())
        })
    }
}

type ResourceReadSlot = OnceCell<SkillProviderResult<Arc<CachedOrchestratorSkillRead>>>;

#[derive(Default)]
struct OrchestratorResourceCache {
    entries: HashMap<SkillReadCacheKey, Arc<CachedOrchestratorSkillRead>>,
    recent: VecDeque<SkillReadCacheKey>,
    in_flight: HashMap<SkillReadCacheKey, Weak<ResourceReadSlot>>,
    contents_bytes: usize,
}

impl OrchestratorResourceCache {
    fn get(&mut self, key: &SkillReadCacheKey) -> Option<Arc<CachedOrchestratorSkillRead>> {
        let result = self.entries.get(key).cloned()?;
        self.recent.retain(|entry| entry != key);
        self.recent.push_back(key.clone());
        Some(result)
    }

    fn insert(
        &mut self,
        key: SkillReadCacheKey,
        result: Arc<CachedOrchestratorSkillRead>,
    ) -> Arc<CachedOrchestratorSkillRead> {
        if let Some(cached) = self.get(&key) {
            return cached;
        }
        let bytes = result.result.contents.len();
        if bytes > MAX_CACHED_ORCHESTRATOR_CONTENT_BYTES {
            return result;
        }
        while self.entries.len() >= MAX_CACHED_ORCHESTRATOR_RESOURCES
            || self.contents_bytes.saturating_add(bytes) > MAX_CACHED_ORCHESTRATOR_CONTENT_BYTES
        {
            let Some(oldest) = self.recent.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.contents_bytes -= evicted.result.contents.len();
            }
        }
        self.contents_bytes += bytes;
        self.recent.push_back(key.clone());
        self.entries.insert(key, Arc::clone(&result));
        result
    }
}

/// Warnings already shown for one turn.
///
/// Turn input can be contributed again when a pending plan is rebuilt, for example after pre-turn
/// compaction, so the same diagnostic can reach that turn more than once.
#[derive(Default)]
pub(crate) struct EmittedTurnWarnings(Mutex<HashSet<String>>);

impl EmittedTurnWarnings {
    /// Records `warning` and returns whether this is its first emission in the turn.
    pub(crate) fn first_emission(&self, warning: &str) -> bool {
        let mut emitted = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !emitted.contains(warning) && emitted.insert(warning.to_string())
    }
}
