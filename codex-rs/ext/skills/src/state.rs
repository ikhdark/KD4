use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_utils_path_uri::PathUri;
use futures::StreamExt;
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
use crate::sources::SkillProviders;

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
    executor_cache: Mutex<ExecutorCatalogCaches>,
    executor_discovery_start: AtomicUsize,
    executor_estimate_start: AtomicUsize,
}

impl SkillsThreadState {
    pub(crate) fn new(config: SkillsExtensionConfig) -> Self {
        Self {
            config: Mutex::new(config),
            executor_cache: Mutex::new(ExecutorCatalogCaches::default()),
            executor_discovery_start: AtomicUsize::new(0),
            executor_estimate_start: AtomicUsize::new(0),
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

    pub(crate) async fn read_main_skill(
        &self,
        providers: &SkillProviders,
        request: SkillReadRequest,
        planning_reads: &ExecutorSkillPlanningReads,
    ) -> SkillProviderResult<Arc<SkillReadResult>> {
        let Some(key) = ExecutorPlanningReadKey::for_request(&request) else {
            return providers.read(request).await.map(Arc::new);
        };
        let cached = planning_reads
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key);
        if let Some(read) = cached {
            return Ok(read);
        }
        let read = Arc::new(providers.read(request).await?);
        planning_reads
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, Arc::clone(&read));
        Ok(read)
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
    query: &SkillListQuery,
) -> Option<codex_exec_server::FileSystemSandboxContext> {
    crate::provider::local_sandbox_for(
        query.local_file_system_sandbox.as_ref(),
        codex_exec_server::LOCAL_ENVIRONMENT_ID,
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
    path: PathUri,
}

impl From<&SelectedCapabilityRoot> for ExecutorRootLocationKey {
    fn from(root: &SelectedCapabilityRoot) -> Self {
        Self { id: root.id.clone(), path: PathUri::from_abs_path(&root.path) }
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
            sandbox: executor_root_sandbox(query),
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
        let sandbox = crate::provider::local_sandbox_for(
            request.local_file_system_sandbox.as_ref(),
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
