use std::collections::HashSet;
use std::sync::Arc;

pub(crate) const MAX_QUALIFIED_SKILL_NAME_CHARS: usize = 128;

use codex_core_skills::model::SkillDependencies;
use codex_protocol::protocol::SkillScope;
use codex_utils_path_uri::PathUri;

/// Source authority that owns a skill package and must be used to read it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SkillSourceKind {
    /// Codex-hosted skills, including bundled, user, repo, plugin-installed,
    /// and downloaded/materialized remote skills.
    Host,
    /// Skills owned by an execution environment.
    Executor,
    /// Skills owned by the orchestrator rather than an execution environment.
    Orchestrator,
    /// Extension-private source kind for future providers that do not fit an
    /// existing transport category.
    Custom(String),
}

impl SkillSourceKind {
    pub fn custom(kind: impl Into<String>) -> Self {
        Self::Custom(kind.into())
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Host => "host",
            Self::Executor => "executor",
            Self::Orchestrator => "orchestrator",
            Self::Custom(kind) => kind,
        }
    }
}

impl std::fmt::Display for SkillSourceKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_str().fmt(formatter)
    }
}

/// Opaque authority identity for list/read routing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SkillAuthority {
    pub kind: SkillSourceKind,
    pub id: String,
}

impl SkillAuthority {
    pub fn new(kind: SkillSourceKind, id: impl Into<String>) -> Self {
        Self {
            kind,
            id: id.into(),
        }
    }
}

/// Opaque package id. Callers should not parse local paths out of this value.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SkillPackageId(pub String);

/// Opaque resource id inside a skill package, optionally bound to the
/// environment path that owns its contents.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SkillResourceId {
    id: String,
    environment_path: Option<EnvironmentSkillResource>,
    bound_root: Option<codex_exec_server::ResolvedSelectedCapabilityRoot>,
    executor_authority_id: Option<String>,
    unbound_environment: Option<SkillEnvironmentInstance>,
    host_catalog_locator: Option<String>,
    host_skill_index: Option<usize>,
}

impl SkillResourceId {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            environment_path: None,
            bound_root: None,
            executor_authority_id: None,
            unbound_environment: None,
            host_catalog_locator: None,
            host_skill_index: None,
        }
    }

    pub fn environment(
        id: impl Into<String>,
        environment_id: impl Into<String>,
        path: PathUri,
    ) -> Self {
        Self {
            id: id.into(),
            environment_path: Some(EnvironmentSkillResource {
                environment_id: environment_id.into(),
                path,
            }),
            bound_root: None,
            executor_authority_id: None,
            unbound_environment: None,
            host_catalog_locator: None,
            host_skill_index: None,
        }
    }

    pub fn as_str(&self) -> &str {
        &self.id
    }

    pub(crate) fn with_host_catalog_locator(mut self, locator: String) -> Self {
        self.host_catalog_locator = Some(locator);
        self
    }

    pub(crate) fn with_host_skill_index(mut self, index: usize) -> Self {
        self.host_skill_index = Some(index);
        self
    }

    pub(crate) fn host_skill_index(&self) -> Option<usize> {
        self.host_skill_index
    }

    pub(crate) fn host_catalog_locator(&self) -> Option<&str> {
        self.host_catalog_locator.as_deref()
    }

    pub(crate) fn with_executor_owner(
        mut self,
        authority_id: String,
        root: Option<codex_exec_server::ResolvedSelectedCapabilityRoot>,
        environment: Arc<codex_exec_server::Environment>,
    ) -> Self {
        self.executor_authority_id = Some(authority_id);
        if root.is_none() {
            self.unbound_environment = Some(SkillEnvironmentInstance(environment));
        }
        self.bound_root = root;
        self
    }

    pub(crate) fn executor_authority_id(&self) -> Option<&str> {
        match &self.bound_root {
            Some(root) => Some(root.selected_root().id.as_str()),
            None => self.executor_authority_id.as_deref(),
        }
    }

    pub(crate) fn executor_environment(&self) -> Option<&Arc<codex_exec_server::Environment>> {
        self.bound_root
            .as_ref()
            .map(codex_exec_server::ResolvedSelectedCapabilityRoot::environment)
            .or_else(|| self.unbound_environment.as_ref().map(|instance| &instance.0))
    }

    pub(crate) fn bound_root(&self) -> Option<&codex_exec_server::ResolvedSelectedCapabilityRoot> {
        self.bound_root.as_ref()
    }

    pub(crate) fn environment_path(&self) -> Option<(&str, &PathUri)> {
        self.environment_path
            .as_ref()
            .map(|resource| (resource.environment_id.as_str(), &resource.path))
    }
}

/// Process-local identity for public provider callers that omit a step binding.
#[derive(Clone, Debug)]
struct SkillEnvironmentInstance(Arc<codex_exec_server::Environment>);

impl PartialEq for SkillEnvironmentInstance {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for SkillEnvironmentInstance {}

impl std::hash::Hash for SkillEnvironmentInstance {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::ptr::hash(Arc::as_ptr(&self.0), state);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct EnvironmentSkillResource {
    environment_id: String,
    path: PathUri,
}

/// Metadata shown in the always-visible skills catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillCatalogEntry {
    pub id: SkillPackageId,
    pub authority: SkillAuthority,
    pub name: String,
    pub description: String,
    pub short_description: Option<String>,
    pub main_prompt: SkillResourceId,
    pub display_path: Option<String>,
    /// Discovery aliases accepted for selection, never used to route reads.
    pub selection_paths: Vec<String>,
    pub dependencies: Option<SkillDependencies>,
    pub enabled: bool,
    pub prompt_visible: bool,
    pub source_scope: Option<SkillScope>,
}

impl SkillCatalogEntry {
    pub fn new(
        id: SkillPackageId,
        authority: SkillAuthority,
        name: impl Into<String>,
        description: impl Into<String>,
        main_prompt: SkillResourceId,
    ) -> Self {
        Self {
            id,
            authority,
            name: name.into(),
            description: description.into(),
            short_description: None,
            main_prompt,
            display_path: None,
            selection_paths: Vec::new(),
            dependencies: None,
            enabled: true,
            prompt_visible: true,
            source_scope: None,
        }
    }

    pub fn with_short_description(mut self, short_description: Option<String>) -> Self {
        self.short_description = short_description;
        self
    }

    pub fn with_display_path(mut self, display_path: impl Into<String>) -> Self {
        self.display_path = Some(display_path.into());
        self
    }

    pub fn with_dependencies(mut self, dependencies: Option<SkillDependencies>) -> Self {
        self.dependencies = dependencies;
        self
    }

    pub fn with_source_scope(mut self, source_scope: SkillScope) -> Self {
        self.source_scope = Some(source_scope);
        self
    }

    pub fn disabled(mut self) -> Self {
        self.enabled = false;
        self
    }

    pub fn hidden_from_prompt(mut self) -> Self {
        self.prompt_visible = false;
        self
    }

    pub(crate) fn rendered_path(&self) -> &str {
        self.display_path
            .as_deref()
            .unwrap_or_else(|| self.main_prompt.as_str())
    }
}

/// Merged catalog for one turn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillCatalog {
    /// Work remaining in bounded orchestrator discovery, distinct from warnings.
    pub continuation: Option<SkillDiscoveryContinuation>,
    /// At least one discovery source failed or omitted potentially matching entries.
    /// Advisory diagnostics alone do not make the inventory incomplete.
    pub discovery_incomplete: bool,
    pub entries: Vec<SkillCatalogEntry>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillDiscoveryContinuation {
    pub cursor: Option<String>,
    pub resource_offset: usize,
    pub(crate) pending_page: Option<crate::provider::OrchestratorResourcePage>,
    pub seen_cursors: HashSet<String>,
    /// This bounded attempt stopped on a repeated cursor; an explicit listing can retry.
    pub blocked: bool,
}

impl SkillCatalog {
    /// Whether this snapshot can establish absence or an unambiguous plain name.
    pub fn is_complete(&self) -> bool {
        !self.discovery_incomplete && self.continuation.is_none()
    }

    pub fn extend(&mut self, other: SkillCatalog) {
        self.extend_entries(other.entries);
        self.warnings.extend(other.warnings);
        self.discovery_incomplete |= other.discovery_incomplete;
        if other.continuation.is_some() {
            self.continuation = other.continuation;
        }
    }

    /// Append a batch in order, retaining the first entry for each authority/package.
    pub fn extend_entries(&mut self, entries: impl IntoIterator<Item = SkillCatalogEntry>) {
        let mut seen: HashSet<_> = self
            .entries
            .iter()
            .map(|entry| (entry.authority.clone(), entry.id.clone()))
            .collect();
        self.entries.extend(
            entries
                .into_iter()
                .filter(|entry| seen.insert((entry.authority.clone(), entry.id.clone()))),
        );
    }

    pub fn push_entry(&mut self, entry: SkillCatalogEntry) {
        if self
            .entries
            .iter()
            .any(|existing| existing.authority == entry.authority && existing.id == entry.id)
        {
            return;
        }

        self.entries.push(entry);
    }
}


#[derive(Clone)]
pub(crate) struct CatalogEntryRef(Arc<SkillCatalog>, usize);

impl std::ops::Deref for CatalogEntryRef {
    type Target = SkillCatalogEntry;

    fn deref(&self) -> &Self::Target {
        &self.0.entries[self.1]
    }
}

pub(crate) fn provider_entry_refs(
    catalog: Arc<SkillCatalog>,
) -> impl Iterator<Item = CatalogEntryRef> {
    (0..catalog.entries.len()).map(move |index| CatalogEntryRef(Arc::clone(&catalog), index))
}

struct EntryChunk {
    previous: Option<Arc<Self>>,
    entries: Vec<CatalogEntryRef>,
}

impl Drop for EntryChunk {
    fn drop(&mut self) {
        // Avoid a recursive destructor on the last snapshot of a long listing.
        let mut previous = self.previous.take();
        while let Some(chunk) = previous {
            let Ok(mut chunk) = Arc::try_unwrap(chunk) else { break };
            previous = chunk.previous.take();
        }
    }
}

/// The tail is append-only; a snapshot can never see changes to its prefix.
#[derive(Clone, Default)]
pub(crate) struct SharedSkillEntries {
    lineage: Arc<()>,
    tail: Option<Arc<EntryChunk>>,
    len: usize,
}

pub(crate) struct SkillEntriesCheckpoint {
    lineage: std::sync::Weak<()>,
    tail: Option<std::sync::Weak<EntryChunk>>,
}

impl SharedSkillEntries {
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn checkpoint(&self) -> SkillEntriesCheckpoint {
        SkillEntriesCheckpoint {
            lineage: Arc::downgrade(&self.lineage),
            tail: self.tail.as_ref().map(Arc::downgrade),
        }
    }

    pub(crate) fn append(&mut self, entries: Vec<CatalogEntryRef>) {
        if !entries.is_empty() {
            self.len += entries.len();
            self.tail = Some(Arc::new(EntryChunk { previous: self.tail.take(), entries }));
        }
    }

    fn chunks_after<'a>(
        &'a self,
        checkpoint: Option<&SkillEntriesCheckpoint>,
    ) -> Option<Vec<&'a EntryChunk>> {
        if checkpoint.is_some_and(|previous| previous.lineage.as_ptr() != Arc::as_ptr(&self.lineage)) {
            return None;
        }
        let stop = checkpoint.and_then(|previous| previous.tail.as_ref()).map(std::sync::Weak::as_ptr);
        let mut chunks = Vec::new();
        let mut next = self.tail.as_deref();
        while let Some(chunk) = next {
            if stop == Some(std::ptr::from_ref(chunk)) {
                return Some(chunks);
            }
            chunks.push(chunk);
            next = chunk.previous.as_deref();
        }
        stop.is_none().then_some(chunks)
    }

    pub(crate) fn suffix<'a>(
        &'a self,
        checkpoint: &SkillEntriesCheckpoint,
    ) -> Option<impl Iterator<Item = &'a CatalogEntryRef>> {
        self.chunks_after(Some(checkpoint))
            .map(|chunks| chunks.into_iter().rev().flat_map(|chunk| chunk.entries.iter()))
    }

    pub(crate) fn iter_refs(&self) -> impl Iterator<Item = &CatalogEntryRef> {
        self.chunks_after(None).unwrap_or_default()
            .into_iter().rev().flat_map(|chunk| chunk.entries.iter())
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &SkillCatalogEntry> {
        self.iter_refs().map(std::ops::Deref::deref)
    }
}

/// Internal snapshots share immutable entries; the provider API still accepts
/// owned vectors so custom providers need not change their implementations.
#[derive(Clone, Default)]
pub(crate) struct SharedSkillCatalog {
    pub(crate) continuation: Option<SkillDiscoveryContinuation>,
    pub(crate) discovery_incomplete: bool,
    pub(crate) entries: SharedSkillEntries,
    pub(crate) warnings: Vec<String>,
}

impl SharedSkillCatalog {
    pub(crate) fn is_complete(&self) -> bool {
        !self.discovery_incomplete && self.continuation.is_none()
    }

    pub(crate) fn discovery_blocked(&self) -> bool {
        self.continuation.as_ref().is_some_and(|progress| progress.blocked)
    }

    pub(crate) fn extend_refs<'a>(&mut self, others: impl IntoIterator<Item = &'a Self>) {
        let mut others = others.into_iter();
        if self.entries.len() == 0 && let Some(first) = others.next() {
            self.entries = first.entries.clone();
            self.merge_metadata(first);
        }
        let mut others = others.peekable();
        if others.peek().is_none() {
            return;
        }
        let mut seen: HashSet<_> = self.entries.iter()
            .map(|entry| (&entry.authority, &entry.id))
            .collect();
        let mut additions = Vec::new();
        let mut metadata = Vec::new();
        for other in others {
            additions.extend(other.entries.iter_refs()
                .filter(|entry| seen.insert((&entry.authority, &entry.id)))
                .cloned());
            metadata.push(other);
        }
        self.entries.append(additions);
        for other in metadata {
            self.merge_metadata(other);
        }
    }

    fn merge_metadata(&mut self, other: &Self) {
        self.warnings.extend(other.warnings.iter().cloned());
        self.discovery_incomplete |= other.discovery_incomplete;
        if other.continuation.is_some() {
            self.continuation = other.continuation.clone();
        }
    }

    pub(crate) fn extend(&mut self, other: Self) {
        self.extend_refs(std::iter::once(&other));
    }
}

/// Contents returned after resolving a skill resource through its owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillReadResult {
    pub resource: SkillResourceId,
    pub contents: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillProviderError {
    pub message: String,
    pub kind: SkillProviderErrorKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillProviderErrorKind {
    Unavailable,
    Timeout,
    InvalidResource,
    OversizedContent,
    InvalidResponse,
    Transport,
}

impl SkillProviderError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: SkillProviderErrorKind::Unavailable,
        }
    }

    pub fn with_kind(mut self, kind: SkillProviderErrorKind) -> Self {
        self.kind = kind;
        self
    }

    /// Fixed messages keep private provider errors out of model-visible context.
    pub(crate) fn model_message(&self) -> &'static str {
        match self.kind {
            SkillProviderErrorKind::Timeout => {
                "Skill read timed out. Retry if these instructions are still required."
            }
            SkillProviderErrorKind::Unavailable => {
                "Skill instructions are unavailable from this provider. Check availability before retrying; the instructions have not been loaded."
            }
            SkillProviderErrorKind::InvalidResource => {
                "Invalid skill resource or package. Use the exact authority, package, and resource handles from skills.list."
            }
            SkillProviderErrorKind::OversizedContent => {
                "Skill resource exceeds the provider's 1 MiB read limit. Output pagination cannot fix this; the provider must supply a smaller resource."
            }
            SkillProviderErrorKind::InvalidResponse => {
                "Skill provider returned an invalid resource response. The instructions have not been loaded; the provider must repair the response."
            }
            SkillProviderErrorKind::Transport => {
                "Skill provider could not be reached. No instructions were loaded; check availability before retrying."
            }
        }
    }
}

impl std::fmt::Display for SkillProviderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(formatter)
    }
}

impl std::error::Error for SkillProviderError {}

pub type SkillProviderResult<T> = Result<T, SkillProviderError>;
