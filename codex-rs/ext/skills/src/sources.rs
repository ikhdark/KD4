use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use futures::StreamExt;
use tokio::time::Instant;

use crate::catalog::SharedSkillCatalog;
use crate::catalog::SkillCatalog;
use crate::catalog::SkillProviderError;
use crate::catalog::SkillReadResult;
use crate::catalog::SkillSourceKind;
use crate::catalog::provider_entry_refs;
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

    fn should_list(&self, query: &SkillListQuery) -> bool {
        match &self.kind {
            SkillSourceKind::Host => query.include_host_skills,
            SkillSourceKind::Executor => !query.executor_roots.is_empty(),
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

fn provider_warning(source: &SkillProviderSource, error: SkillProviderError) -> SkillCatalog {
    SkillCatalog {
        discovery_incomplete: true,
        warnings: vec![format!("{} skills unavailable: {}", source.label, error.message)],
        ..Default::default()
    }
}
