use std::ffi::OsStr;
use std::sync::{Arc, Mutex, Weak};

use codex_core_skills::HostSkillsSnapshot;
use codex_core_skills::SkillLoadOutcome;
use codex_core_skills::SkillMetadata;
use tokio::sync::OnceCell;

use crate::catalog::SkillAuthority;
use crate::catalog::SkillCatalog;
use crate::catalog::SkillCatalogEntry;
use crate::catalog::SkillPackageId;
use crate::catalog::SkillProviderError;
use crate::catalog::SkillReadResult;
use crate::catalog::SkillResourceId;
use crate::catalog::SkillSourceKind;
use crate::provider::SkillListQuery;
use crate::provider::SkillProvider;
use crate::provider::SkillProviderFuture;
use crate::provider::SkillReadRequest;

const HOST_AUTHORITY_ID: &str = "host";

type SnapshotCatalog = (Weak<HostSkillsSnapshot>, Arc<OnceCell<Arc<SkillCatalog>>>);

/// Host-owned skill provider backed by an immutable service snapshot.
///
/// Discovery and caching belong to `SkillsService`; this provider only maps a
/// snapshot into the authority-aware catalog/read contract.
#[derive(Clone, Default)]
pub struct HostSkillProvider {
    catalogs: Arc<Mutex<Vec<SnapshotCatalog>>>,
}

impl HostSkillProvider {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SkillProvider for HostSkillProvider {
    fn list(&self, query: SkillListQuery) -> SkillProviderFuture<'_, SkillCatalog> {
        Box::pin(async move { self.list_shared(query).await.map(|catalog| catalog.as_ref().clone()) })
    }

    fn list_shared(&self, query: SkillListQuery) -> SkillProviderFuture<'_, Arc<SkillCatalog>> {
        Box::pin(async move {
            let Some(host_snapshot) = query.host_snapshot else {
                return Err(SkillProviderError::new(
                    "host skill provider requires a host skills snapshot",
                ));
            };

            let slot = {
                let mut catalogs = self
                    .catalogs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                catalogs.retain(|(snapshot, _)| snapshot.strong_count() != 0);
                if let Some((_, slot)) = catalogs.iter().find(|(snapshot, _)| {
                    snapshot
                        .upgrade()
                        .is_some_and(|snapshot| Arc::ptr_eq(&snapshot, &host_snapshot))
                }) {
                    if let Some(catalog) = slot.get() {
                        return Ok(Arc::clone(catalog));
                    }
                    Arc::clone(slot)
                } else {
                    let slot = Arc::new(OnceCell::new());
                    catalogs.push((Arc::downgrade(&host_snapshot), Arc::clone(&slot)));
                    slot
                }
            };

            // Initialize without the shared cache lock. The live snapshot keeps
            // its slot from being pruned, and other callers for it wait asynchronously.
            let catalog = slot
                .get_or_init(|| async { Arc::new(catalog_from_outcome(host_snapshot.outcome())) })
                .await;
            Ok(Arc::clone(catalog))
        })
    }

    fn read(&self, request: SkillReadRequest) -> SkillProviderFuture<'_, SkillReadResult> {
        Box::pin(async move {
            if request.authority != SkillAuthority::new(SkillSourceKind::Host, HOST_AUTHORITY_ID) {
                return Err(SkillProviderError::new(
                    "host skill provider cannot read this authority",
                ));
            }
            let Some(host_snapshot) = request.host_snapshot else {
                return Err(SkillProviderError::new(
                    "host skill provider requires a host skills snapshot",
                ));
            };
            let Some(skill) = host_skill_metadata(&host_snapshot, &request.resource) else {
                return Err(SkillProviderError::new(format!(
                    "host skill resource is not loaded: {}",
                    request.resource.as_str()
                )));
            };

            let package_matches = if skill.source.is_some() {
                request.resource.host_catalog_locator() == Some(request.package.0.as_str())
            } else {
                request.package.0 == request.resource.as_str()
                    || find_host_skill(&host_snapshot, &request.package.0)
                        .is_some_and(|package| std::ptr::eq(package, skill))
            };
            if !package_matches {
                return Err(SkillProviderError::new(
                    "host skill resource does not match its package",
                ));
            }

            let contents = match request.max_text_bytes {
                Some(max_bytes) => host_snapshot.read_skill_text_prefix(skill, max_bytes).await,
                None => host_snapshot.read_skill_text(skill).await,
            }
            .map_err(|err| {
                SkillProviderError::new(format!(
                    "failed to read host skill resource {}: {err}",
                    request.resource.as_str()
                ))
            })?;

            Ok(SkillReadResult {
                resource: request.resource,
                contents,
            })
        })
    }
}

pub(crate) fn host_skill_metadata<'a>(
    snapshot: &'a HostSkillsSnapshot,
    resource: &SkillResourceId,
) -> Option<&'a SkillMetadata> {
    if let Some(locator) = resource.host_catalog_locator() {
        // A different snapshot may contain the same path under another owner.
        // An owner-bound handle must not fall back to the replacement path.
        return snapshot.resolve_catalog_locator(locator);
    }
    find_host_skill(snapshot, resource.as_str()).filter(|skill| skill.source.is_none())
}

fn find_host_skill<'a>(snapshot: &'a HostSkillsSnapshot, path: &str) -> Option<&'a SkillMetadata> {
    let mut exact = snapshot.outcome().skills.iter().filter(|skill| {
        skill.path_to_skills_md.as_os_str() == OsStr::new(path)
    });
    if let Some(first) = exact.next() {
        return exact.next().is_none().then_some(first);
    }

    #[cfg(windows)]
    {
        let normalized = path.replace('\\', "/");
        let mut aliases = snapshot.outcome().skills.iter().filter(|skill| {
            skill.path_to_skills_md.to_string_lossy().replace('\\', "/") == normalized
        });
        let first = aliases.next()?;
        aliases.next().is_none().then_some(first)
    }

    #[cfg(not(windows))]
    {
        // A path without a UTF-8 representation has only the legacy display
        // handle. Use it only if it is unique and no exact native match exists.
        let mut aliases = snapshot.outcome().skills.iter().filter(|skill| {
            skill.path_to_skills_md.to_string_lossy() == path
        });
        let first = aliases.next()?;
        aliases.next().is_none().then_some(first)
    }
}

fn catalog_from_outcome(outcome: &SkillLoadOutcome) -> SkillCatalog {
    let mut catalog = SkillCatalog {
        continuation: None,
        entries: Vec::new(),
        discovery_incomplete: outcome.errors.iter().any(|error| !error.is_warning),
        // Optional-metadata warnings describe skills that loaded and are already
        // logged at session init; they are not per-turn model/user diagnostics.
        warnings: outcome
            .errors
            .iter()
            .filter(|err| !err.is_warning)
            .map(|err| format!("Failed to load skill at {}: {}", err.path.display(), err.message))
            .collect(),
    };

    catalog.extend_entries(
        outcome
            .skills_with_enabled()
            .enumerate()
            .map(|(index, (skill, enabled))| catalog_entry_from_skill(skill, enabled, index)),
    );

    catalog
}

fn catalog_entry_from_skill(
    skill: &SkillMetadata,
    enabled: bool,
    index: usize,
) -> SkillCatalogEntry {
    let skill_path = skill.path_to_skills_md.to_string_lossy().into_owned();
    #[cfg(windows)]
    let display_path = skill_path.replace('\\', "/");
    #[cfg(not(windows))]
    let display_path = skill_path.clone();
    let locator = format!("skill:{}", codex_core_skills::skill_catalog_id(skill));
    let package = if skill.source.is_some() { locator.clone() } else { skill_path.clone() };
    let mut entry = SkillCatalogEntry::new(
        SkillPackageId(package),
        SkillAuthority::new(SkillSourceKind::Host, HOST_AUTHORITY_ID),
        skill.name.clone(),
        skill.description.clone(),
        SkillResourceId::new(skill_path)
            .with_host_catalog_locator(locator)
            .with_host_skill_index(index),
    )
    .with_short_description(skill.short_description.clone())
    .with_display_path(display_path)
    .with_dependencies(skill.dependencies.clone())
    .with_source_scope(skill.scope);

    entry.selection_paths = skill
        .discovery_paths
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    if !enabled {
        entry = entry.disabled();
    }
    if !skill.allows_implicit_invocation() {
        entry = entry.hidden_from_prompt();
    }

    entry
}
