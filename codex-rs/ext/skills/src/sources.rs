use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::sync::Mutex;

use futures::StreamExt;
use tokio::time::Instant;

use crate::catalog::SharedSkillCatalog;
use crate::catalog::SkillAuthority;
use crate::catalog::SkillCatalog;
use crate::catalog::SkillDiscoveryContinuation;
use crate::catalog::SkillPackageId;
use crate::catalog::SkillProviderError;
use crate::catalog::SkillReadResult;
use crate::catalog::SkillSourceKind;
use crate::catalog::provider_entry_refs;
use crate::provider::OrchestratorSkillProvider;
use crate::provider::SkillListQuery;
use crate::provider::SkillProvider;
use crate::provider::SkillReadRequest;

const MAX_CONCURRENT_DISCOVERY_PROVIDERS: usize = 4;

#[derive(Clone)]
pub struct SkillProviderSource {
    kind: SkillSourceKind,
    label: String,
    provider: Arc<dyn SkillProvider>,
}

impl SkillProviderSource {
    pub fn new(
        kind: SkillSourceKind,
        label: impl Into<String>,
        provider: Arc<dyn SkillProvider>,
    ) -> Self {
        Self {
            kind,
            label: label.into(),
            provider,
        }
    }

    pub fn host(label: impl Into<String>, provider: Arc<dyn SkillProvider>) -> Self {
        Self::new(SkillSourceKind::Host, label, provider)
    }

    pub fn executor(label: impl Into<String>, provider: Arc<dyn SkillProvider>) -> Self {
        Self::new(SkillSourceKind::Executor, label, provider)
    }

    pub fn orchestrator(label: impl Into<String>, provider: Arc<dyn SkillProvider>) -> Self {
        Self::new(SkillSourceKind::Orchestrator, label, provider)
    }

    fn should_list(&self, query: &SkillListQuery) -> bool {
        match &self.kind {
            SkillSourceKind::Host => query.include_host_skills,
            SkillSourceKind::Executor => !query.executor_roots.is_empty(),
            SkillSourceKind::Orchestrator => query.include_orchestrator_skills,
            SkillSourceKind::Custom(_) => true,
        }
    }

    fn owns_kind(&self, kind: &SkillSourceKind) -> bool {
        &self.kind == kind
    }
}

impl fmt::Debug for SkillProviderSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SkillProviderSource")
            .field("kind", &self.kind)
            .field("label", &self.label)
            .finish()
    }
}

#[derive(Clone, Default, Debug)]
pub struct SkillProviders {
    sources: Vec<SkillProviderSource>,
}

impl SkillProviders {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_provider(mut self, source: SkillProviderSource) -> Self {
        self.sources.push(source);
        self
    }

    pub fn with_host_provider(mut self, provider: Arc<dyn SkillProvider>) -> Self {
        self.sources
            .push(SkillProviderSource::host("host", provider));
        self
    }

    pub fn with_executor_provider(mut self, provider: Arc<dyn SkillProvider>) -> Self {
        self.sources
            .push(SkillProviderSource::executor("executor", provider));
        self
    }

    pub fn with_orchestrator_provider(mut self, provider: Arc<dyn SkillProvider>) -> Self {
        self.sources
            .push(SkillProviderSource::orchestrator("orchestrator", provider));
        self
    }

    pub(crate) fn has_orchestrator_provider(&self) -> bool {
        self.sources
            .iter()
            .any(|source| source.kind == SkillSourceKind::Orchestrator)
    }

    pub(crate) async fn list_for_turn(
        &self,
        query: SkillListQuery,
        deadline: Option<Instant>,
    ) -> SharedSkillCatalog {
        self.list_matching(&query, deadline, |source| source.should_list(&query))
            .await
            .catalog
    }

    pub(crate) async fn list_executor_for_turn(
        &self,
        query: SkillListQuery,
        deadline: Instant,
    ) -> ListedSkillCatalog {
        self.list_matching(&query, Some(deadline), |source| {
            source.kind == SkillSourceKind::Executor
        })
        .await
    }

    pub(crate) async fn list_orchestrator_for_turn(
        &self,
        query: SkillListQuery,
        deadline: Instant,
        previous: Option<&OrchestratorCatalogSnapshot>,
        retry_failed: bool,
    ) -> OrchestratorCatalogSnapshot {
        // Put owned indices on the stream: mapping borrowed provider items here
        // prevents the enclosing discovery future from satisfying Send.
        let mut observations = futures::stream::iter(
            (0..self.sources.len())
                .filter(|&index| self.sources[index].kind == SkillSourceKind::Orchestrator)
                .enumerate(),
        )
        .map(|(index, source_index)| {
            let source = &self.sources[source_index];
            let mut query = query.clone();
            // A continuation is opaque to every registration other than its owner.
            let prior = previous.and_then(|snapshot| snapshot.sources.get(index));
            async move {
                if let Some(prior) = prior {
                    if let Some(continuation) = prior.continuation.clone() {
                        query.continuation = Some(continuation);
                    } else if !(retry_failed && retryable_discovery(prior)) {
                        return (index, Arc::clone(prior), false);
                    }
                }
                let observed = source.provider.list_shared_until(query, deadline).await;
                let (next, has_new_entries) = match (prior, observed) {
                    (None, Ok(next)) => (next, true),
                    (None, Err(error)) => (Arc::new(provider_warning(source, error)), false),
                    (Some(prior), Ok(mut next)) => {
                        // The merged snapshot owns accepted entries. A provider only
                        // needs to carry its own continuation and permanent omissions.
                        if prior.continuation.is_some() {
                            let next = Arc::make_mut(&mut next);
                            next.discovery_incomplete |= prior.discovery_incomplete;
                            retain_malformed_warning(&mut next.warnings, &prior.warnings);
                        }
                        (next, true)
                    }
                    (Some(prior), Err(error)) => {
                        let mut catalog = provider_warning(source, error);
                        catalog.continuation = prior.continuation.clone();
                        retain_malformed_warning(&mut catalog.warnings, &prior.warnings);
                        // A transient continuation failure leaves its existing progress usable.
                        catalog.discovery_incomplete =
                            prior.discovery_incomplete || catalog.continuation.is_none();
                        (Arc::new(catalog), false)
                    }
                };
                (index, next, has_new_entries)
            }
        })
        .buffer_unordered(MAX_CONCURRENT_DISCOVERY_PROVIDERS)
        .collect::<Vec<_>>()
        .await;
        observations.sort_unstable_by_key(|(index, _, _)| *index);

        // Keep the already published prefix stable even when providers finish or
        // continue independently. New entries are appended in registration order.
        let mut merged = SharedSkillCatalog {
            entries: previous.map_or_else(Default::default, |snapshot| snapshot.catalog.entries.clone()),
            ..Default::default()
        };
        // The next snapshot normally consumes the previous build index, not
        // its entries. Rebuild only if that immutable snapshot is advanced again.
        let mut entry_keys = previous
            .and_then(OrchestratorCatalogSnapshot::take_entry_keys)
            .unwrap_or_else(|| {
                merged
                    .entries
                    .iter()
                    .map(|entry| (entry.authority.clone(), entry.id.clone()))
                    .collect()
            });
        let mut sources = Vec::with_capacity(observations.len());
        let mut has_continuation = false;
        let mut all_continuations_blocked = true;
        let mut additions = Vec::new();
        for (_, catalog, has_new_entries) in observations {
            let catalog = if has_new_entries {
                let (catalog, records) = separate_provider_entries(catalog);
                additions.extend(provider_entry_refs(records).filter(|entry| {
                    entry_keys.insert((entry.authority.clone(), entry.id.clone()))
                }));
                catalog
            } else {
                catalog
            };
            merged.warnings.extend(catalog.warnings.iter().cloned());
            merged.discovery_incomplete |= catalog.discovery_incomplete;
            if let Some(continuation) = &catalog.continuation {
                has_continuation = true;
                all_continuations_blocked &= continuation.blocked;
            }
            sources.push(catalog);
        }
        merged.entries.append(additions);
        // Only the private per-provider snapshots own the real cursors and page tails.
        merged.continuation = has_continuation.then(|| SkillDiscoveryContinuation {
            blocked: all_continuations_blocked,
            ..Default::default()
        });
        OrchestratorCatalogSnapshot {
            catalog: Arc::new(merged),
            sources,
            entry_keys: Mutex::new(Some(entry_keys)),
        }
    }

    async fn list_matching(
        &self,
        query: &SkillListQuery,
        deadline: Option<Instant>,
        should_list: impl Fn(&SkillProviderSource) -> bool + Send + Sync,
    ) -> ListedSkillCatalog {
        let source_indices =
            (0..self.sources.len()).filter(|&index| should_list(&self.sources[index]));
        let mut observations = futures::stream::iter(source_indices)
            .map(|index| async move {
                let source = &self.sources[index];
                let catalog = match deadline {
                    Some(deadline) => {
                        source
                            .provider
                            .list_shared_until(query.clone(), deadline)
                            .await
                    }
                    None => source.provider.list_shared(query.clone()).await,
                };
                (index, catalog)
            })
            .buffer_unordered(MAX_CONCURRENT_DISCOVERY_PROVIDERS)
            .collect::<Vec<_>>()
            .await;
        observations.sort_unstable_by_key(|(index, _)| *index);

        let all_sources_failed = !observations.is_empty()
            && observations.iter().all(|(_, result)| result.is_err());
        let sources: Vec<_> = observations
            .into_iter()
            .map(|(index, result)| {
                result.unwrap_or_else(|error| {
                    Arc::new(provider_warning(&self.sources[index], error))
                })
            })
            .collect();
        let mut catalog = SharedSkillCatalog::default();
        let mut seen = HashSet::new();
        let mut records = Vec::new();
        for source in sources {
            catalog.warnings.extend(source.warnings.iter().cloned());
            catalog.discovery_incomplete |= source.discovery_incomplete;
            if source.continuation.is_some() {
                catalog.continuation = source.continuation.clone();
            }
            records.extend(provider_entry_refs(source).filter(|entry| {
                seen.insert((entry.authority.clone(), entry.id.clone()))
            }));
        }
        catalog.entries.append(records);
        ListedSkillCatalog { catalog, all_sources_failed }
    }

    pub(crate) async fn read(
        &self,
        request: SkillReadRequest,
    ) -> Result<SkillReadResult, SkillProviderError> {
        let mut last_error = None;
        for source in self
            .sources
            .iter()
            .filter(|source| source.owns_kind(&request.authority.kind))
        {
            match source.provider.read(request.clone()).await {
                Ok(result) => {
                    if result.resource != request.resource {
                        return Err(SkillProviderError::new(
                            "skill provider returned a different resource",
                        )
                        .with_kind(crate::catalog::SkillProviderErrorKind::InvalidResponse));
                    }
                    return Ok(result);
                }
                Err(err) => last_error = Some(err),
            }
        }

        match last_error {
            Some(err) => Err(err),
            None => Err(SkillProviderError::new(format!(
                "{} skill provider is not configured",
                request.authority.kind
            ))),
        }
    }
}

pub(crate) struct ListedSkillCatalog {
    pub(crate) catalog: SharedSkillCatalog,
    pub(crate) all_sources_failed: bool,
}

type CatalogEntryKeys = HashSet<(SkillAuthority, SkillPackageId)>;

pub(crate) struct OrchestratorCatalogSnapshot {
    pub(crate) catalog: Arc<SharedSkillCatalog>,
    sources: Vec<Arc<SkillCatalog>>,
    entry_keys: Mutex<Option<CatalogEntryKeys>>,
}

impl OrchestratorCatalogSnapshot {
    fn take_entry_keys(&self) -> Option<CatalogEntryKeys> {
        self.entry_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    pub(crate) fn can_retry_failed_discovery(&self) -> bool {
        self.sources.iter().any(|catalog| retryable_discovery(catalog))
    }
}

// Entry buffers outlive their discovery pages; don't retain old continuation
// tokens or buffered transports solely because their entries are still listed.
fn separate_provider_entries(catalog: Arc<SkillCatalog>) -> (Arc<SkillCatalog>, Arc<SkillCatalog>) {
    match Arc::try_unwrap(catalog) {
        Ok(mut catalog) => {
            let entries = std::mem::take(&mut catalog.entries);
            (Arc::new(catalog), Arc::new(SkillCatalog { entries, ..Default::default() }))
        }
        Err(shared) => {
            let metadata = SkillCatalog {
                continuation: shared.continuation.clone(),
                discovery_incomplete: shared.discovery_incomplete,
                warnings: shared.warnings.clone(),
                ..Default::default()
            };
            (Arc::new(metadata), shared)
        }
    }
}

fn retryable_discovery(catalog: &SkillCatalog) -> bool {
    catalog.discovery_incomplete
        && catalog.continuation.is_none()
        && catalog.warnings.iter().any(|warning| {
            OrchestratorSkillProvider::skipped_resource_count(warning).is_none()
        })
}

fn provider_warning(source: &SkillProviderSource, error: SkillProviderError) -> SkillCatalog {
    SkillCatalog {
        discovery_incomplete: true,
        warnings: vec![format!("{} skills unavailable: {}", source.label, error.message)],
        ..Default::default()
    }
}

// Malformed records are evidence of omissions in the accumulated generation.
// Transport and pagination warnings describe only the latest attempt.
fn retain_malformed_warning(current: &mut Vec<String>, prior: &[String]) {
    let mut skipped = prior
        .iter()
        .filter_map(|warning| OrchestratorSkillProvider::skipped_resource_count(warning))
        .fold(0, usize::saturating_add);
    current.retain(|warning| {
        if let Some(count) = OrchestratorSkillProvider::skipped_resource_count(warning) {
            skipped = skipped.saturating_add(count);
            false
        } else {
            true
        }
    });
    if skipped > 0 {
        current.push(OrchestratorSkillProvider::skipped_resource_warning(skipped));
    }
}
