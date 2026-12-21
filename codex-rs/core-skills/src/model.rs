use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;
use std::hash::Hash;
use std::hash::Hasher;
use std::io;
use std::sync::Arc;

use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::LOCAL_FS;
use codex_protocol::protocol::Product;
pub use codex_protocol::protocol::SkillDependencies;
pub use codex_protocol::protocol::SkillInterface;
use codex_protocol::protocol::SkillScope;
pub use codex_protocol::protocol::SkillToolDependency;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use sha2::Digest;
use sha2::Sha256;

use crate::root_loader::InstallationReadLease;

const SKILL_CATALOG_ID_DOMAIN: &[u8] = b"codex.skill-catalog-id.v1";
pub const SKILL_CATALOG_LOCATOR_PREFIX: &str = "skill:";

pub fn skill_instruction_role(scope: SkillScope) -> &'static str {
    match scope {
        SkillScope::System => "system",
        SkillScope::Admin => "developer",
        SkillScope::Repo | SkillScope::User => "user",
    }
}

pub fn skill_scope_label(scope: SkillScope) -> &'static str {
    match scope {
        SkillScope::Repo => "repo",
        SkillScope::User => "user",
        SkillScope::System => "system",
        SkillScope::Admin => "admin",
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SkillMetadata {
    /// Bound non-host source. The owner is retained for the catalog lifetime.
    pub source: Option<SkillSource>,
    pub name: String,
    pub description: String,
    pub short_description: Option<String>,
    pub interface: Option<SkillInterface>,
    pub dependencies: Option<SkillDependencies>,
    pub policy: Option<SkillPolicy>,
    /// Canonical path to the SKILL.md file, used for identity and reads.
    pub path_to_skills_md: AbsolutePathBuf,
    /// Logical paths observed during discovery, retained only for explicit selection.
    pub discovery_paths: Vec<AbsolutePathBuf>,
    pub scope: SkillScope,
    pub plugin_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SkillSource {
    pub(crate) root: AbsolutePathBuf,
    pub(crate) file_system: FileSystemIdentity,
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

pub(crate) fn is_skill_enabled(
    skill: &SkillMetadata,
    disabled_paths: &HashSet<AbsolutePathBuf>,
) -> bool {
    // Native configuration cannot disable a same-path skill owned by another provider.
    skill.source.is_some() || !disabled_paths.contains(&skill.path_to_skills_md)
}

impl SkillMetadata {
    pub fn catalog_locator(&self) -> String {
        format!("{SKILL_CATALOG_LOCATOR_PREFIX}{}", skill_catalog_id(self))
    }

    pub fn allows_implicit_invocation(&self) -> bool {
        SkillPolicy::implicit_invocation_allowed(self.policy.as_ref())
    }

    pub fn matches_product_restriction_for_product(
        &self,
        restriction_product: Option<Product>,
    ) -> bool {
        SkillPolicy::product_allowed(self.policy.as_ref(), restriction_product)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SkillPolicy {
    pub allow_implicit_invocation: Option<bool>,
    // Enforced at load and selection through `matches_product_restriction`.
    pub products: Vec<Product>,
}

impl SkillPolicy {
    // Both host and environment metadata may omit the policy altogether.
    pub(crate) fn implicit_invocation_allowed(policy: Option<&Self>) -> bool {
        policy.is_none_or(Self::allows_implicit_invocation)
    }

    pub(crate) fn product_allowed(policy: Option<&Self>, product: Option<Product>) -> bool {
        policy.is_none_or(|policy| policy.matches_product_restriction(product))
    }

    pub fn allows_implicit_invocation(&self) -> bool {
        self.allow_implicit_invocation.unwrap_or(true)
    }

    pub fn matches_product_restriction(&self, restriction_product: Option<Product>) -> bool {
        self.products.is_empty()
            || restriction_product
                .is_some_and(|product| product.matches_product_restriction(&self.products))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillError {
    pub path: AbsolutePathBuf,
    pub message: String,
    /// Optional metadata was ignored while the skill itself loaded successfully.
    pub is_warning: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SkillLoadOutcome {
    pub skills: Vec<SkillMetadata>,
    pub errors: Vec<SkillError>,
    pub disabled_paths: HashSet<AbsolutePathBuf>,
    pub(crate) skill_roots: Vec<AbsolutePathBuf>,
    pub(crate) discovery_dependencies: HashSet<AbsolutePathBuf>,
    pub(crate) skill_root_by_path: Arc<HashMap<AbsolutePathBuf, AbsolutePathBuf>>,
    pub(crate) file_systems_by_skill_path: SkillFileSystemsByPath,
    pub(crate) plugin_installations: Option<crate::PluginSkillSnapshots>,
    /// Partial discovery must be returned to the caller but not memoized as complete.
    pub(crate) has_retryable_read_failures: bool,
    /// The turn's filesystem authority that discovered repository-scoped skills;
    /// reads of those skills stay under it. Host-owned scopes are unaffected.
    pub(crate) repository_sandbox: Option<codex_exec_server::FileSystemSandboxContext>,
    pub(crate) implicit_skills_by_scripts_dir: Arc<HashMap<AbsolutePathBuf, usize>>,
    pub(crate) implicit_skills_by_doc_path: Arc<HashMap<AbsolutePathBuf, usize>>,
}

impl SkillLoadOutcome {
    /// True when a later read may recover previously unavailable discovery data.
    pub fn has_retryable_read_failures(&self) -> bool {
        self.has_retryable_read_failures
    }

    pub fn is_skill_enabled(&self, skill: &SkillMetadata) -> bool {
        is_skill_enabled(skill, &self.disabled_paths)
    }

    pub fn is_skill_allowed_for_implicit_invocation(&self, skill: &SkillMetadata) -> bool {
        self.is_skill_enabled(skill) && skill.allows_implicit_invocation()
    }

    pub fn allowed_skills_for_implicit_invocation(&self) -> Vec<SkillMetadata> {
        self.skills
            .iter()
            .filter(|skill| self.is_skill_allowed_for_implicit_invocation(skill))
            .cloned()
            .collect()
    }

    pub fn skills_with_enabled(&self) -> impl Iterator<Item = (&SkillMetadata, bool)> {
        self.skills
            .iter()
            .map(|skill| (skill, self.is_skill_enabled(skill)))
    }

    async fn acquire_skill_read_lease(
        &self,
        skill: &SkillMetadata,
    ) -> io::Result<Option<InstallationReadLease>> {
        match (&self.plugin_installations, skill.plugin_id.as_deref()) {
            (Some(installations), Some(plugin_id)) => {
                installations.read_guard_for_plugin(plugin_id).await
            }
            _ => Ok(None),
        }
    }

    pub(crate) async fn read_skill_text(&self, skill: &SkillMetadata) -> io::Result<String> {
        let _installation_read = self.acquire_skill_read_lease(skill).await?;
        let fs = self.file_system_for_skill(skill).unwrap_or_else(|| Arc::clone(&LOCAL_FS));
        let path = PathUri::from_abs_path(&skill.path_to_skills_md);
        fs.read_file_text(&path, self.sandbox_for_skill(skill)).await
    }

    pub(crate) async fn read_skill_text_prefix(
        &self,
        skill: &SkillMetadata,
        max_bytes: usize,
    ) -> io::Result<String> {
        let _installation_read = self.acquire_skill_read_lease(skill).await?;
        let fs = self.file_system_for_skill(skill).unwrap_or_else(|| Arc::clone(&LOCAL_FS));
        let path = PathUri::from_abs_path(&skill.path_to_skills_md);
        fs.read_file_text_prefix(&path, max_bytes, self.sandbox_for_skill(skill)).await
    }

    pub(crate) fn sandbox_for_skill(
        &self,
        skill: &SkillMetadata,
    ) -> Option<&codex_exec_server::FileSystemSandboxContext> {
        self.repository_sandbox
            .as_ref()
            .filter(|_| skill.scope == SkillScope::Repo)
    }

    pub(crate) fn file_system_for_skill(
        &self,
        skill: &SkillMetadata,
    ) -> Option<Arc<dyn ExecutorFileSystem>> {
        if let Some(source) = &skill.source {
            return Some(Arc::clone(&source.file_system.0));
        }
        self.file_systems_by_skill_path
            .get(&skill.path_to_skills_md)
    }
}

/// Immutable snapshot of host-owned skills and the filesystem mapping needed
/// to read each skill through the environment that discovered it.
#[derive(Debug, Clone)]
pub struct HostSkillsSnapshot {
    outcome: Arc<SkillLoadOutcome>,
    skills_by_catalog_id: Arc<HashMap<String, usize>>,
    pub(crate) rendered_available_skills: Arc<crate::render::AvailableSkillsCache>,
}

impl HostSkillsSnapshot {
    pub fn new(outcome: Arc<SkillLoadOutcome>) -> Self {
        let mut skills_by_catalog_id = HashMap::with_capacity(outcome.skills.len());
        for (index, skill) in outcome.skills.iter().enumerate() {
            let catalog_id = skill_catalog_id(skill);
            assert!(
                skills_by_catalog_id
                    .insert(catalog_id.clone(), index)
                    .is_none(),
                "duplicate deterministic skill catalog ID: {catalog_id}"
            );
        }
        Self {
            outcome,
            skills_by_catalog_id: Arc::new(skills_by_catalog_id),
            rendered_available_skills: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    pub fn outcome(&self) -> &SkillLoadOutcome {
        self.outcome.as_ref()
    }

    pub async fn read_skill_text(&self, skill: &SkillMetadata) -> io::Result<String> {
        self.outcome.read_skill_text(skill).await
    }

    /// Reads at most the first `max_bytes` bytes of a skill's `SKILL.md` as text
    /// through the provider that discovered it, without materializing the rest.
    /// See [`ExecutorFileSystem::read_file_text_prefix`] for the prefix contract.
    pub async fn read_skill_text_prefix(
        &self,
        skill: &SkillMetadata,
        max_bytes: usize,
    ) -> io::Result<String> {
        self.outcome.read_skill_text_prefix(skill, max_bytes).await
    }

    /// Reads a skill's `SKILL.md` through the provider that discovered it,
    /// refusing anything past `max_bytes`, and reports the resolved path.
    ///
    /// The unbounded [`Self::read_skill_text`] is fine for rendering a catalog
    /// the host already sized. A model-facing read needs a ceiling it can
    /// report instead of loading whatever is on disk.
    pub async fn read_skill_text_bounded(
        &self,
        skill: &SkillMetadata,
        max_bytes: usize,
    ) -> io::Result<(String, AbsolutePathBuf)> {
        let _installation_read = self.outcome.acquire_skill_read_lease(skill).await?;
        let fs = self
            .outcome
            .file_system_for_skill(skill)
            .unwrap_or_else(|| Arc::clone(&LOCAL_FS));
        let path = PathUri::from_abs_path(&skill.path_to_skills_md);
        let bytes = fs
            .read_file_bounded(&path, max_bytes, self.outcome.sandbox_for_skill(skill))
            .await?;
        let text = decode_bounded_skill_text(bytes, max_bytes)?;
        Ok((text, skill.path_to_skills_md.clone()))
    }

    pub fn resolve_catalog_locator(&self, locator: &str) -> Option<&SkillMetadata> {
        let catalog_id = locator.strip_prefix(SKILL_CATALOG_LOCATOR_PREFIX)?;
        self.skills_by_catalog_id
            .get(catalog_id)
            .map(|&index| &self.outcome.skills[index])
            .filter(|skill| self.outcome.is_skill_enabled(skill))
    }

    /// Enabled skills that `skill:<name>` could mean; catalog IDs take precedence over names.
    pub fn enabled_skills_named(&self, locator: &str) -> Vec<&SkillMetadata> {
        let Some(name) = locator.strip_prefix(SKILL_CATALOG_LOCATOR_PREFIX) else {
            return Vec::new();
        };
        self.outcome
            .skills
            .iter()
            .filter(|skill| skill.name == name && self.outcome.is_skill_enabled(skill))
            .collect()
    }
}

pub(crate) fn decode_bounded_skill_text(
    bytes: Option<Vec<u8>>,
    max_bytes: usize,
) -> io::Result<String> {
    let bytes = bytes.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("skill exceeds the {max_bytes} byte read limit or changed while being read"),
        )
    })?;
    String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "skill is not UTF-8 text"))
}

pub fn skill_catalog_id(skill: &SkillMetadata) -> String {
    let source_kind = "host";
    let scope = skill_scope_label(skill.scope);
    let plugin_id = skill.plugin_id.as_deref().unwrap_or_default();
    let canonical_host_locator = PathUri::from_abs_path(&skill.path_to_skills_md).to_string();
    let mut hasher = Sha256::new();
    hasher.update(SKILL_CATALOG_ID_DOMAIN);
    if let Some(source) = &skill.source {
        // This locator is bound to an in-memory catalog, not durable source proof.
        hasher.update(b"bound-executor-source");
        hasher.update((Arc::as_ptr(&source.file_system.0).cast::<()>() as usize).to_be_bytes());
        hasher.update(source.root.as_path().to_string_lossy().as_bytes());
    }
    for part in [
        source_kind,
        scope,
        plugin_id,
        canonical_host_locator.as_str(),
    ] {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    let digest: [u8; 32] = hasher.finalize().into();
    digest[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Clone, Default)]
pub(crate) struct SkillFileSystemsByPath {
    values: Arc<HashMap<AbsolutePathBuf, Arc<dyn ExecutorFileSystem>>>,
}

impl SkillFileSystemsByPath {
    pub(crate) fn new(values: HashMap<AbsolutePathBuf, Arc<dyn ExecutorFileSystem>>) -> Self {
        Self {
            values: Arc::new(values),
        }
    }

    fn get(&self, path: &AbsolutePathBuf) -> Option<Arc<dyn ExecutorFileSystem>> {
        self.values.get(path).map(Arc::clone)
    }

    fn retain_paths(&mut self, paths: &HashSet<AbsolutePathBuf>) {
        self.values = Arc::new(
            self.values
                .iter()
                .filter(|(path, _)| paths.contains(*path))
                .map(|(path, fs)| (path.clone(), Arc::clone(fs)))
                .collect(),
        );
    }
}

impl fmt::Debug for SkillFileSystemsByPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SkillFileSystemsByPath")
            .field("len", &self.values.len())
            .finish()
    }
}

pub fn filter_skill_load_outcome_for_product(
    mut outcome: SkillLoadOutcome,
    restriction_product: Option<Product>,
) -> SkillLoadOutcome {
    let mut retained_indices = Vec::with_capacity(outcome.skills.len());
    let mut next_index = 0;
    outcome.skills.retain(|skill| {
        let keep = skill.matches_product_restriction_for_product(restriction_product);
        retained_indices.push(keep.then_some(next_index));
        next_index += usize::from(keep);
        keep
    });
    let retained_paths: HashSet<AbsolutePathBuf> = outcome
        .skills
        .iter()
        .map(|skill| skill.path_to_skills_md.clone())
        .collect();
    outcome
        .file_systems_by_skill_path
        .retain_paths(&retained_paths);
    outcome.skill_root_by_path = Arc::new(
        outcome
            .skill_root_by_path
            .iter()
            .filter(|(path, _)| retained_paths.contains(*path))
            .map(|(path, root)| (path.clone(), root.clone()))
            .collect(),
    );
    let retained_roots: HashSet<AbsolutePathBuf> =
        outcome.skill_root_by_path.values().cloned().collect();
    outcome
        .skill_roots
        .retain(|root| retained_roots.contains(root));
    outcome.implicit_skills_by_scripts_dir = Arc::new(
        outcome
            .implicit_skills_by_scripts_dir
            .iter()
            .filter_map(|(path, index)| {
                retained_indices.get(*index)?.map(|new_index| (path.clone(), new_index))
            })
            .collect(),
    );
    outcome.implicit_skills_by_doc_path = Arc::new(
        outcome
            .implicit_skills_by_doc_path
            .iter()
            .filter_map(|(path, index)| {
                retained_indices.get(*index)?.map(|new_index| (path.clone(), new_index))
            })
            .collect(),
    );
    outcome
}
