//! Host instruction admission, rendering and revision authority.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use super::selection::native_skill_path;
use crate::SkillMetadata;
use crate::skill_catalog_id;
use crate::tool_mentions::normalize_skill_path;
use codex_context_fragments::ContextualUserFragment;
use codex_protocol::protocol::SkillScope;
use codex_utils_string::xml_text as escape_fragment_text;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInjection {
    /// Owner-bound catalog identity; None retains conservative legacy behavior.
    pub source_id: Option<String>,
    pub name: String,
    pub path: String,
    pub contents: String,
    pub scope: SkillScope,
}

/// Revision authority created by the skill owner, never parsed from model text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInstructionRevision {
    source_id: String,
    revision: String,
}

impl SkillInstructionRevision {
    fn new(source_id: String, contents: &str) -> Self {
        Self {
            source_id,
            revision: Self::content_digest(contents),
        }
    }

    fn content_digest(contents: &str) -> String {
        use sha2::Digest;
        sha2::Sha256::digest(contents.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    pub fn message_id(&self) -> codex_protocol::ResponseItemId {
        codex_protocol::ResponseItemId::new(&format!(
            "msg_sctx_skill_revision_v1_{}_{}",
            self.source_id, self.revision,
        ))
    }
}

impl SkillInjection {
    /// Shared by host delivery and the extension's budget counter and renderer.
    /// Only complete host injections include an in-band revision.
    pub fn write_body(
        output: &mut impl std::fmt::Write,
        name: &str,
        path: &str,
        contents: &str,
        scope: Option<SkillScope>,
        source_id: Option<&str>,
    ) -> std::fmt::Result {
        write!(
            output,
            "\n<name>{}</name>\n<path>{}</path>",
            escape_fragment_text(name),
            escape_fragment_text(path)
        )?;
        if let Some(scope) = scope {
            write!(output, "\n<scope>{}</scope>", crate::skill_scope_label(scope))?;
        }
        output.write_str("\n")?;
        if let Some(source) = source_id {
            let revision = SkillInstructionRevision::content_digest(contents);
            writeln!(output, "<source_id>{source}</source_id>\n<revision>{revision}</revision>")?;
            output.write_str(
                "This successful read replaces earlier instructions from this same source_id and authority role only; independent user constraints remain.\n",
            )?;
        }
        writeln!(output, "{}", escape_fragment_text(contents))
    }

    /// Only callers delivering the complete body may stamp this identity.
    pub fn revision_identity(&self) -> Option<SkillInstructionRevision> {
        self.source_id
            .as_ref()
            .map(|source| SkillInstructionRevision::new(source.clone(), &self.contents))
    }
}

pub(super) fn revision_source_id(skill: &SkillMetadata) -> String {
    use std::hash::BuildHasher;
    use std::hash::Hasher;
    use sha2::Digest;
    let catalog = crate::model::skill_catalog_id(skill);
    let Some(source) = &skill.source else { return catalog; };
    // Catalog locators use Arc addresses and are intentionally not durable
    // source proof. Add a process-salted lifetime token for revision authority.
    // Weak owners prevent address reuse while registered, without retaining a
    // dead filesystem; re-created owners always receive a new generation.
    type Owner = (std::sync::Weak<dyn codex_exec_server::ExecutorFileSystem>, u64);
    static OWNERS: std::sync::OnceLock<std::sync::Mutex<Vec<Owner>>> = std::sync::OnceLock::new();
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    static SALT: std::sync::OnceLock<std::collections::hash_map::RandomState> = std::sync::OnceLock::new();
    let owner = Arc::downgrade(&source.file_system.0);
    let mut owners = OWNERS.get_or_init(Default::default).lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    owners.retain(|(owner, _)| owner.strong_count() != 0);
    let generation = if let Some((_, generation)) = owners.iter().find(|(prior, _)| prior.ptr_eq(&owner)) {
        *generation
    } else {
        let generation = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        owners.push((owner, generation)); generation
    };
    let mut salted = SALT.get_or_init(Default::default).build_hasher();
    salted.write_u64(generation); salted.write(catalog.as_bytes());
    sha2::Sha256::digest(salted.finish().to_be_bytes())[..12]
        .iter().map(|byte| format!("{byte:02x}")).collect()
}

impl ContextualUserFragment for SkillInjection {
    fn role(&self) -> &'static str {
        crate::skill_instruction_role(self.scope)
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        codex_context_fragments::user_context::SKILL
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        let mut body = String::new();
        let _ = Self::write_body(
            &mut body,
            &self.name,
            &self.path,
            &self.contents,
            Some(self.scope),
            self.source_id.as_deref(),
        );
        std::borrow::Cow::Owned(body)
    }
}

/// Extension-owned selection and host instruction delivery for one planning attempt.
/// Presence suppresses host-only selection even while discovery/reads are incomplete;
/// completed resolutions also prevent duplicate legacy host `SKILL.md` injection.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InjectedHostSkillPrompts {
    selection_incomplete: bool,
    paths: HashSet<PathBuf>,
    // Selection precedence, a failed load, or a prompt budget can suppress
    // legacy host injection without implying successful instruction delivery.
    suppressed_paths: HashSet<PathBuf>,
    suppressed_skills: HashSet<String>,
    pub selected: Vec<SkillMetadata>,
    pub(super) resolved: HashMap<String, HostSkillResolution>,
    admission_order: Vec<AdmittedFragment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HostSkillResolution {
    pub(super) body: Result<String, String>,
    pub(super) fragment: Option<HostSkillInstructionFragment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HostSkillInstructionFragment {
    role: String,
    rendered: String,
    pub(super) revision: Option<SkillInstructionRevision>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AdmittedFragment {
    Host(String),
    Other {
        role: String,
        rendered: String,
        body: String,
    },
}

impl InjectedHostSkillPrompts {
    /// Claim selection authority before discovery or selected-body reads can be cancelled.
    /// A pending owner is not a successful empty selection, nor permission for host fallback.
    pub fn pending_selection() -> Self {
        Self {
            selection_incomplete: true,
            ..Self::default()
        }
    }

    pub fn selection_incomplete(&self) -> bool {
        self.selection_incomplete
    }

    pub fn record_resolution(&mut self, skill: SkillMetadata, result: Result<String, String>) {
        let id = skill_catalog_id(&skill);
        self.record_host_resolution(id, skill, result, None);
    }

    fn record_host_resolution(
        &mut self,
        id: String,
        skill: SkillMetadata,
        body: Result<String, String>,
        fragment: Option<HostSkillInstructionFragment>,
    ) {
        if !self.resolved.contains_key(&id) {
            self.selected.push(skill);
        }
        self.admission_order
            .retain(|item| !matches!(item, AdmittedFragment::Host(prior) if prior == &id));
        if fragment.is_some() {
            self.admission_order.push(AdmittedFragment::Host(id.clone()));
        }
        self.resolved
            .insert(id, HostSkillResolution { body, fragment });
    }

    pub fn admitted_skills(&self) -> Vec<SkillMetadata> {
        self.selected
            .iter()
            .filter(|skill| {
                self.resolved
                    .get(&skill_catalog_id(skill))
                    .is_some_and(|resolution| resolution.body.is_ok())
            })
            .cloned()
            .collect()
    }

    pub fn admitted_instruction_bodies(&self) -> impl Iterator<Item = &str> {
        self.admission_order
            .iter()
            .filter_map(|item| match item {
                AdmittedFragment::Host(id) => self.resolved.get(id)?.body.as_deref().ok(),
                AdmittedFragment::Other { body, .. } => Some(body.as_str()),
            })
            .chain(self.selected.iter().filter_map(|skill| {
                let resolution = self.resolved.get(&skill_catalog_id(skill))?;
                if resolution.fragment.is_some() {
                    return None;
                }
                resolution.body.as_deref().ok()
            }))
    }

    pub fn record_instruction_fragment(&mut self, role: &str, rendered: String, body: String) {
        self.admission_order.push(AdmittedFragment::Other {
            role: role.to_string(),
            rendered,
            body,
        });
    }

    /// Associate a host resolution with the exact envelope emitted by its producer.
    /// Completeness comes from the producer's read/budget result, not body tags;
    /// only a complete fragment at the metadata's role has revision authority.
    pub fn record_host_instruction_fragment(
        &mut self,
        skill: SkillMetadata,
        role: &str,
        rendered: String,
        body: String,
        complete: bool,
    ) {
        let id = skill_catalog_id(&skill);
        let revision = (complete && role == crate::skill_instruction_role(skill.scope))
            .then(|| SkillInstructionRevision::new(revision_source_id(&skill), &body));
        self.record_host_resolution(
            id,
            skill,
            Ok(body),
            Some(HostSkillInstructionFragment {
                role: role.to_string(),
                rendered,
                revision,
            }),
        );
    }

    /// Return authority only for the exact, uniquely identifiable, complete
    /// owner envelope. Generic fragments, rejected reads and body tags confer none.
    pub fn host_instruction_revision(
        &self,
        role: &str,
        rendered: &str,
    ) -> Option<&SkillInstructionRevision> {
        let mut matching = self.admission_order.iter().filter_map(|item| match item {
            AdmittedFragment::Host(id) => {
                let resolution = self.resolved.get(id)?;
                let fragment = resolution.fragment.as_ref()?;
                (resolution.body.is_ok() && fragment.role == role && fragment.rendered == rendered)
                    .then_some(fragment.revision.as_ref())
            }
            AdmittedFragment::Other {
                role: actual_role,
                rendered: actual,
                ..
            } => (actual_role == role && actual == rendered).then_some(None),
        });
        let revision = matching.next()??;
        matching.next().is_none().then_some(revision)
    }

    /// Final aggregate admission may reject a fragment admitted by its producer.
    /// Runtime consumers must see exactly the same accepted body, never reread it.
    pub fn retain_admitted_items(&mut self, items: &[codex_protocol::models::ResponseItem]) {
        use codex_protocol::models::ContentItem;
        use codex_protocol::models::ResponseItem;
        let mut admitted_items = HashMap::new();
        for item in items {
            if let ResponseItem::Message { role, content, .. } = item {
                for part in content {
                    if let ContentItem::InputText { text } = part {
                        *admitted_items
                            .entry(role.as_str())
                            .or_insert_with(HashMap::new)
                            .entry(text.as_str())
                            .or_insert(0usize) += 1;
                    }
                }
            }
        }
        let mut take = |role: &str, text: &str| {
            let Some(remaining) = admitted_items
                .get_mut(role)
                .and_then(|texts| texts.get_mut(text))
            else {
                return false;
            };
            if *remaining == 0 {
                return false;
            }
            *remaining -= 1;
            true
        };
        let not_admitted = || {
            Err("Selected skill was not admitted by the final context budget".to_string())
        };
        self.admission_order.retain(|item| match item {
            AdmittedFragment::Host(id) => {
                let Some(resolution) = self.resolved.get_mut(id) else {
                    return false;
                };
                let Some(fragment) = &resolution.fragment else {
                    return false;
                };
                if take(&fragment.role, &fragment.rendered) {
                    true
                } else {
                    resolution.body = not_admitted();
                    resolution.fragment = None;
                    false
                }
            }
            AdmittedFragment::Other { role, rendered, .. } => take(role, rendered),
        });

        // Some callers only record a body, without a producer envelope.
        // Check legacy renderings after matching actual producer envelopes.
        for skill in &self.selected {
            let Some(resolution) = self.resolved.get_mut(&skill_catalog_id(skill)) else {
                continue;
            };
            if resolution.fragment.is_some() {
                continue;
            }
            let Ok(body) = &resolution.body else {
                continue;
            };
            let injection = SkillInjection {
                source_id: Some(revision_source_id(skill)),
                name: skill.name.clone(),
                path: skill.path_to_skills_md.to_string_lossy().into_owned(),
                contents: body.clone(),
                scope: skill.scope,
            };
            if !take(injection.role(), &injection.render()) {
                resolution.body = not_admitted();
            }
        }
    }

    /// Legacy path claims can only suppress native, unbound skills.
    pub fn insert_path(&mut self, path: impl Into<String>) {
        self.paths
            .insert(native_skill_path(Path::new(normalize_skill_path(&path.into()))));
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.suppressed_paths.is_empty() && self.suppressed_skills.is_empty()
    }

    pub fn suppress_path(&mut self, path: impl Into<String>) {
        self.suppressed_paths
            .insert(native_skill_path(Path::new(normalize_skill_path(&path.into()))));
    }

    pub fn suppress_skill(&mut self, skill: &SkillMetadata) {
        self.suppressed_skills.insert(skill_catalog_id(skill));
    }

    pub fn contains_path(&self, path: &str) -> bool {
        self.contains_native_path(Path::new(normalize_skill_path(path)))
    }

    fn contains_native_path(&self, path: &Path) -> bool {
        let path = native_skill_path(path);
        self.paths.contains(&path) || self.suppressed_paths.contains(&path)
    }

    pub(super) fn suppresses_skill(&self, id: &str, skill: &SkillMetadata) -> bool {
        self.suppressed_skills.contains(id)
            || (skill.source.is_none()
                && std::iter::once(&skill.path_to_skills_md)
                    .chain(&skill.discovery_paths)
                    .any(|path| self.contains_native_path(path.as_path())))
    }
}
