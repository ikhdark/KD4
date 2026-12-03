use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use crate::SKILL_CATALOG_LOCATOR_PREFIX;
use crate::SkillLoadOutcome;
use crate::SkillMetadata;
use crate::build_skill_name_counts;
use crate::mention_counts::is_skill_enabled;
use crate::skill_catalog_id;
use codex_analytics::AnalyticsEventsClient;
use codex_analytics::InvocationType;
use codex_analytics::SkillInvocation;
use codex_analytics::TrackEventsContext;
use codex_context_fragments::ContextualUserFragment;
use codex_context_fragments::ModelContextBudget;
use codex_exec_server::LOCAL_FS;
use codex_otel::SessionTelemetry;
use codex_plugin::mention_syntax::TOOL_MENTION_SIGIL;
use codex_protocol::protocol::SkillScope;
use codex_protocol::user_input::UserInput;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::normalize_for_native_workdir;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use codex_utils_string::xml_text as escape_fragment_text;
use futures::StreamExt;
use futures::stream::FuturesUnordered;

#[derive(Debug, Default)]
pub struct SkillInjections {
    pub items: Vec<SkillInjection>,
    pub warnings: Vec<String>,
}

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
        use sha2::Digest;
        Self {
            source_id,
            revision: sha2::Sha256::digest(contents.as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        }
    }

    pub fn message_id(&self) -> codex_protocol::ResponseItemId {
        codex_protocol::ResponseItemId::new(&format!(
            "msg_sctx_skill_revision_v1_{}_{}",
            self.source_id, self.revision,
        ))
    }
}

impl SkillInjection {
    /// Only callers delivering the complete body may stamp this identity.
    pub fn revision_identity(&self) -> Option<SkillInstructionRevision> {
        self.source_id
            .as_ref()
            .map(|source| SkillInstructionRevision::new(source.clone(), &self.contents))
    }
}

fn revision_source_id(skill: &SkillMetadata) -> String {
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
        ("<skill>", "</skill>")
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        use sha2::Digest;
        let identity = self.source_id.as_ref().map(|source| {
            let revision = sha2::Sha256::digest(self.contents.as_bytes());
            let revision = revision.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
            format!("<source_id>{source}</source_id>\n<revision>{revision}</revision>\nThis successful read replaces earlier instructions from this same source_id and authority role only; independent user constraints remain.\n")
        }).unwrap_or_default();
        std::borrow::Cow::Owned(format!(
            "\n<name>{}</name>\n<path>{}</path>\n<scope>{}</scope>\n{}{}\n",
            escape_fragment_text(&self.name),
            escape_fragment_text(&self.path),
            crate::skill_scope_label(self.scope),
            identity,
            escape_fragment_text(&self.contents)
        ))
    }
}

/// Read-only skill resolution result. Observability is applied separately so a
/// pending-turn plan may be rebuilt without duplicating metrics or analytics.
#[derive(Debug, Default)]
pub struct PlannedSkillInjections {
    pub injections: SkillInjections,
    pub invocations: Vec<SkillInvocation>,
    pub metrics: Vec<SkillInjectionMetric>,
    // Extension-owned bodies can inform dependency/connector attribution, but
    // must not be stamped or delivered again through the legacy prompt path.
    owner_delivered: HashSet<usize>,
}

impl PlannedSkillInjections {
    pub fn legacy_delivery_items(&self) -> impl Iterator<Item = &SkillInjection> {
        self.injections
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| (!self.owner_delivered.contains(&index)).then_some(item))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInjectionMetric {
    pub skill_name: String,
    pub status: &'static str,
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
    resolved: HashMap<String, HostSkillResolution>,
    admission_order: Vec<AdmittedFragment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HostSkillResolution {
    body: Result<String, String>,
    fragment: Option<HostSkillInstructionFragment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HostSkillInstructionFragment {
    role: String,
    rendered: String,
    revision: Option<SkillInstructionRevision>,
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

    fn suppresses_skill(&self, id: &str, skill: &SkillMetadata) -> bool {
        self.suppressed_skills.contains(id)
            || (skill.source.is_none()
                && std::iter::once(&skill.path_to_skills_md)
                    .chain(&skill.discovery_paths)
                    .any(|path| self.contains_native_path(path.as_path())))
    }
}

#[tracing::instrument(
    level = "trace",
    skip_all,
    fields(mentioned_skill_count = mentioned_skills.len())
)]
pub async fn build_skill_injections(
    mentioned_skills: &[SkillMetadata],
    loaded_skills: Option<&SkillLoadOutcome>,
    otel: Option<&SessionTelemetry>,
    analytics_client: &AnalyticsEventsClient,
    tracking: TrackEventsContext,
) -> SkillInjections {
    let plan = plan_skill_injections(mentioned_skills, loaded_skills).await;
    apply_skill_injection_observability(&plan, otel, analytics_client, tracking);
    plan.injections
}

/// Resolve and read skill bodies without emitting warnings, metrics, or analytics.
pub async fn plan_skill_injections(
    mentioned_skills: &[SkillMetadata],
    loaded_skills: Option<&SkillLoadOutcome>,
) -> PlannedSkillInjections {
    plan_skill_injections_with_resolved(mentioned_skills, loaded_skills, None).await
}

pub async fn plan_skill_injections_with_resolved(
    mentioned_skills: &[SkillMetadata],
    loaded_skills: Option<&SkillLoadOutcome>,
    resolved: Option<&InjectedHostSkillPrompts>,
) -> PlannedSkillInjections {
    if mentioned_skills.is_empty() {
        return PlannedSkillInjections::default();
    }

    let mut plan = PlannedSkillInjections {
        injections: SkillInjections {
            items: Vec::with_capacity(mentioned_skills.len()),
            warnings: Vec::new(),
        },
        invocations: Vec::new(),
        metrics: Vec::with_capacity(mentioned_skills.len()),
        owner_delivered: HashSet::new(),
    };

    // Even a single source that exceeds the entire legacy context contribution
    // could not be delivered intact. Keep that ceiling for each read, and cap
    // retained raw bodies independently of the final XML/envelope budget.
    let body_limit = ModelContextBudget::default().remaining_bytes();
    let mut available = body_limit;
    let read = |index: usize| async move {
        let skill = &mentioned_skills[index];
        let id = skill_catalog_id(skill);
        let mut owner_delivered = false;
        let mut complete = true;
        let contents = if let Some(resolved) = resolved {
            owner_delivered = resolved.suppresses_skill(&id, skill);
            match resolved.resolved.get(&id) {
                Some(resolution) => {
                    if let Some(fragment) = &resolution.fragment {
                        owner_delivered = true;
                        complete = fragment.revision.is_some();
                    }
                    match &resolution.body {
                        Ok(body) if body.len() > body_limit => Err(format!(
                            "skill exceeds the {body_limit} byte instruction limit"
                        )),
                        result => result.clone(),
                    }
                }
                None => Err("Selected host skill was not admitted by its owner".to_string()),
            }
        } else if let Some(outcome) = loaded_skills {
            // The prefix contract drops at most three trailing bytes of a
            // split UTF-8 scalar. With four lookahead bytes, every truncated
            // result is still larger than the limit and cannot claim revision
            // authority. The outcome retains the discovery sandbox and lease.
            outcome
                .read_skill_text_prefix(skill, body_limit + 4)
                .await
                .map_err(|error| error.to_string())
                .and_then(|body| {
                    if body.len() > body_limit {
                        Err(format!("skill exceeds the {body_limit} byte instruction limit"))
                    } else {
                        Ok(body)
                    }
                })
        } else {
            read_skill_without_outcome(skill, body_limit).await
        };
        (index, contents, owner_delivered, complete)
    };

    // Completion frees I/O slots immediately while priority order still governs
    // result assembly and byte admission. Limit both reorder bytes and entries
    // (including empty/error results); four in-flight reads are bounded separately.
    const CONCURRENT_READS: usize = 4;
    const REORDER_WINDOW: usize = CONCURRENT_READS * 2;
    let mut in_flight = FuturesUnordered::new();
    let mut completed = HashMap::new();
    let mut completed_bytes = 0;
    let mut next_read = 0;
    let mut next_emit = 0;
    loop {
        while next_read < mentioned_skills.len()
            && next_read - next_emit < REORDER_WINDOW
            && in_flight.len() < CONCURRENT_READS
            && completed_bytes < body_limit
        {
            in_flight.push(read(next_read));
            next_read += 1;
        }
        let Some((index, contents, owner_delivered, complete)) = in_flight.next().await else {
            break;
        };
        completed_bytes += contents.as_ref().map_or(0, |body| body.len());
        completed.insert(index, (contents, owner_delivered, complete));

        while let Some((contents, owner_delivered, complete)) = completed.remove(&next_emit) {
            completed_bytes -= contents.as_ref().map_or(0, |body| body.len());
            let skill = &mentioned_skills[next_emit];
            next_emit += 1;
            let contents = contents.and_then(|body| {
                available = available.checked_sub(body.len()).ok_or_else(|| {
                    format!("selected skills exceed the {body_limit} byte aggregate instruction limit")
                })?;
                Ok(body)
            });
            match contents {
                Ok(contents) => {
                    plan.metrics.push(SkillInjectionMetric {
                        skill_name: skill.name.clone(),
                        status: "ok",
                    });
                    plan.invocations.push(SkillInvocation {
                        skill_name: skill.name.clone(),
                        skill_scope: skill.scope,
                        skill_path: skill.path_to_skills_md.to_path_buf(),
                        plugin_id: skill.plugin_id.clone(),
                        invocation_type: InvocationType::Explicit,
                    });
                    if owner_delivered {
                        plan.owner_delivered.insert(plan.injections.items.len());
                    }
                    plan.injections.items.push(SkillInjection {
                        source_id: complete.then(|| revision_source_id(skill)),
                        name: skill.name.clone(),
                        path: skill.path_to_skills_md.to_string_lossy().into_owned(),
                        contents,
                        scope: skill.scope,
                    });
                }
                Err(err) => {
                    plan.metrics.push(SkillInjectionMetric {
                        skill_name: skill.name.clone(),
                        status: "error",
                    });
                    plan.injections.warnings.push(format!(
                        "Failed to load skill {name} at {path}: {err}",
                        name = skill.name,
                        path = skill.path_to_skills_md.display(),
                    ));
                }
            }
        }
    }

    plan
}

async fn read_skill_without_outcome(
    skill: &SkillMetadata,
    max_bytes: usize,
) -> Result<String, String> {
    if skill.scope == SkillScope::Repo || skill.plugin_id.is_some() {
        return Err(
            "repository or plugin skill requires its loading outcome and read authority".to_string(),
        );
    }
    let fs = skill
        .source
        .as_ref()
        .map_or(LOCAL_FS.as_ref(), |source| source.file_system.0.as_ref());
    let path = PathUri::from_abs_path(&skill.path_to_skills_md);
    let bytes = fs
        .read_file_bounded(&path, max_bytes, /*sandbox*/ None)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| {
            format!("skill exceeds the {max_bytes} byte read limit or changed while being read")
        })?;
    String::from_utf8(bytes).map_err(|_| "skill is not UTF-8 text".to_string())
}

/// Apply the observability portion of a previously resolved skill plan exactly once.
pub fn apply_skill_injection_observability(
    plan: &PlannedSkillInjections,
    otel: Option<&SessionTelemetry>,
    analytics_client: &AnalyticsEventsClient,
    tracking: TrackEventsContext,
) {
    if let Some(otel) = otel {
        for metric in &plan.metrics {
            emit_skill_injected_metric(otel, &metric.skill_name, metric.status);
        }
    }
    analytics_client.track_skill_invocations(tracking, plan.invocations.clone());
}

fn native_skill_path(path: &Path) -> PathBuf {
    // Use native comparison rules without bypassing authority via filesystem
    // canonicalization or folding case in case-sensitive Windows directories.
    normalize_for_native_workdir(path)
}

/// Compare two native path aliases without changing POSIX backslashes.
pub fn host_skill_paths_match(left: &str, right: &str) -> bool {
    native_skill_path(Path::new(left)) == native_skill_path(Path::new(right))
}

fn emit_skill_injected_metric(otel: &SessionTelemetry, skill_name: &str, status: &str) {
    otel.counter(
        "codex.skill.injected",
        /*inc*/ 1,
        &[("status", status), ("skill", skill_name)],
    );
}

/// Unavailable structured inputs reported by the final, merged skill owner.
#[derive(Clone, Default)]
pub struct UnresolvedSkillSelections(pub Vec<String>);

/// Collect explicitly mentioned skills from structured and text mentions.
///
/// Structured selections are resolved first. Bare paths are aliases, not
/// owner identities: only one enabled owner may match. Owner-bound catalog
/// links resolve directly, while plain names must also exclude connector slugs.
/// Keep catalog order for text links and names, with explicit links first.
pub fn collect_explicit_skill_mentions(
    inputs: &[UserInput],
    skills: &[SkillMetadata],
    disabled_paths: &HashSet<AbsolutePathBuf>,
    connector_slug_counts: &HashMap<String, usize>,
) -> Result<Vec<SkillMetadata>, Vec<String>> {
    let text_mentions: Vec<_> = inputs
        .iter()
        .filter_map(|input| match input {
            UserInput::Text { text, .. } => Some(extract_tool_mentions(text)),
            _ => None,
        })
        .filter(|mentions| {
            !mentions.plain_names.is_empty() || mentions.paths().any(is_skill_path_candidate)
        })
        .collect();
    let has_qualified_input = inputs.iter().any(|input| match input {
        UserInput::Skill { .. } => true,
        UserInput::Mention { path, .. } => tool_kind_for_path(path) == ToolMentionKind::Skill,
        _ => false,
    }) || text_mentions.iter().any(|mentions| mentions.paths().any(is_skill_path_candidate));
    if !has_qualified_input && text_mentions.is_empty() {
        return Ok(Vec::new());
    }

    let skill_name_counts = build_skill_name_counts(skills, disabled_paths).0;
    let path_index = SkillSelectionPaths::new(skills, disabled_paths, has_qualified_input);
    let mut selected: Vec<SkillMetadata> = Vec::new();
    let mut seen = HashSet::new();
    let mut blocked_plain_names = HashSet::new();
    let mut unresolved = Vec::new();

    for input in inputs {
        let (name, matched, display, required) = match input {
            UserInput::Skill { name, path } => {
                let matched = if let Some(locator) = path
                    .to_str()
                    .filter(|path| is_catalog_locator(path) || path.starts_with(SKILL_PATH_PREFIX))
                {
                    path_index.resolve(locator)
                } else {
                    let Ok(absolute) = AbsolutePathBuf::relative_to_current_dir(path) else {
                        unresolved.push(format!(
                            "Selected skill `{name}` has an invalid path: {}",
                            path.display()
                        ));
                        continue;
                    };
                    path_index.resolve_native(absolute.as_path())
                };
                (name.as_str(), matched, path.to_string_lossy(), true)
            }
            UserInput::Mention { name, path } if tool_kind_for_path(path) == ToolMentionKind::Skill => {
                (name.as_str(), path_index.resolve(path), std::borrow::Cow::Borrowed(path.as_str()), false)
            }
            _ => continue,
        };
        blocked_plain_names.insert(name);
        if let Some(index) = matched {
            if seen.insert(index) {
                selected.push(skills[index].clone());
            }
        } else if required {
            unresolved.push(format!(
                "Selected skill `{name}` at {display} is unavailable, disabled, or ambiguous"
            ));
        }
    }
    if !unresolved.is_empty() {
        return Err(unresolved);
    }

    for mentions in &text_mentions {
        blocked_plain_names.extend(mentions.linked_paths().filter_map(|(name, path)| {
            match tool_kind_for_path(path) {
                ToolMentionKind::Skill => Some(name),
                ToolMentionKind::Other if path_index.resolve(path).is_some() => Some(name),
                _ => None,
            }
        }));
    }
    for mentions in text_mentions {
        let mut links: Vec<_> = mentions
            .paths()
            .filter(|path| is_skill_path_candidate(path))
            .filter_map(|path| path_index.resolve(path))
            .collect();
        links.sort_unstable();
        for index in links {
            if seen.insert(index) {
                selected.push(skills[index].clone());
            }
        }
        for (index, skill) in skills.iter().enumerate() {
            if !path_index.enabled.contains(&index)
                || seen.contains(&index)
                || blocked_plain_names.contains(skill.name.as_str())
                || !mentions.plain_names.contains(skill.name.as_str())
            {
                continue;
            }
            let skill_count = skill_name_counts.get(&skill.name).copied().unwrap_or(0);
            let connector_count = connector_slug_counts
                .get(&skill.name.to_ascii_lowercase())
                .copied()
                .unwrap_or(0);
            if skill_count == 1 && connector_count == 0 && seen.insert(index) {
                selected.push(skill.clone());
            }
        }
    }
    Ok(selected)
}

fn is_skill_path_candidate(path: &str) -> bool {
    !matches!(
        tool_kind_for_path(path),
        ToolMentionKind::App | ToolMentionKind::Mcp | ToolMentionKind::Plugin
    )
}

struct SkillSelectionPaths<'a> {
    skills: &'a [SkillMetadata],
    disabled_paths: HashSet<PathBuf>,
    enabled: HashSet<usize>,
    catalogs: HashMap<String, usize>,
    // None means the alias names more than one enabled owner.
    aliases: HashMap<PathBuf, Option<usize>>,
}

impl<'a> SkillSelectionPaths<'a> {
    fn new(
        skills: &'a [SkillMetadata],
        disabled_paths: &HashSet<AbsolutePathBuf>,
        include_paths: bool,
    ) -> Self {
        let mut paths = Self {
            skills,
            disabled_paths: if include_paths {
                disabled_paths
                    .iter()
                    .map(|path| native_skill_path(path.as_path()))
                    .collect()
            } else {
                HashSet::new()
            },
            enabled: HashSet::new(),
            catalogs: HashMap::new(),
            aliases: HashMap::new(),
        };
        for (index, skill) in skills.iter().enumerate() {
            if !is_skill_enabled(skill, disabled_paths) {
                continue;
            }
            if !include_paths {
                paths.enabled.insert(index);
                continue;
            }
            let representative = *paths.catalogs.entry(skill_catalog_id(skill)).or_insert(index);
            paths.enabled.insert(representative);
            for path in std::iter::once(&skill.path_to_skills_md).chain(&skill.discovery_paths) {
                paths.aliases.entry(native_skill_path(path.as_path()))
                    .and_modify(|existing| {
                        if *existing != Some(representative) {
                            *existing = None;
                        }
                    })
                    .or_insert(Some(representative));
            }
        }
        paths
    }

    fn resolve(&self, locator: &str) -> Option<usize> {
        if is_catalog_locator(locator) {
            return self.catalogs.get(locator.strip_prefix(SKILL_CATALOG_LOCATOR_PREFIX)?).copied();
        }
        self.resolve_native(Path::new(normalize_skill_path(locator)))
    }

    fn resolve_native(&self, path: &Path) -> Option<usize> {
        let path = native_skill_path(path);
        let index = (*self.aliases.get(&path)?)?;
        (self.skills[index].source.is_some() || !self.disabled_paths.contains(&path))
            .then_some(index)
    }
}

pub struct ToolMentions<'a> {
    names: HashSet<&'a str>,
    paths: HashSet<&'a str>,
    plain_names: HashSet<&'a str>,
    linked_paths: HashSet<(&'a str, &'a str)>,
}

impl<'a> ToolMentions<'a> {
    pub fn plain_names(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.plain_names.iter().copied()
    }

    pub fn names(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.names.iter().copied()
    }

    pub fn paths(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.paths.iter().copied()
    }

    pub fn linked_paths(&self) -> impl Iterator<Item = (&'a str, &'a str)> + '_ {
        self.linked_paths.iter().copied()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkedToolMention<'a> {
    pub name: &'a str,
    pub path: &'a str,
    pub end: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolMentionKind {
    App,
    Mcp,
    Plugin,
    Skill,
    Other,
}

const APP_PATH_PREFIX: &str = "app://";
const MCP_PATH_PREFIX: &str = "mcp://";
const PLUGIN_PATH_PREFIX: &str = "plugin://";
const SKILL_PATH_PREFIX: &str = "skill://";
const SKILL_FILENAME: &str = "SKILL.md";

pub fn tool_kind_for_path(path: &str) -> ToolMentionKind {
    if path.starts_with(APP_PATH_PREFIX) {
        ToolMentionKind::App
    } else if path.starts_with(MCP_PATH_PREFIX) {
        ToolMentionKind::Mcp
    } else if path.starts_with(PLUGIN_PATH_PREFIX) {
        ToolMentionKind::Plugin
    } else if path.starts_with(SKILL_PATH_PREFIX) || is_catalog_locator(path) || is_skill_filename(path) {
        ToolMentionKind::Skill
    } else {
        ToolMentionKind::Other
    }
}

fn is_catalog_locator(path: &str) -> bool {
    path.starts_with(SKILL_CATALOG_LOCATOR_PREFIX) && !path.starts_with(SKILL_PATH_PREFIX)
}

fn is_skill_filename(path: &str) -> bool {
    let native = Path::new(path);
    let convention = if native.is_absolute() {
        PathConvention::native()
    } else {
        LegacyAppPathString::from_path(native)
            .infer_absolute_path_convention()
            .unwrap_or_else(PathConvention::native)
    };
    convention
        .path_segments(path)
        .next_back()
        .is_some_and(|file_name| file_name.eq_ignore_ascii_case(SKILL_FILENAME))
}

pub fn app_id_from_path(path: &str) -> Option<&str> {
    path.strip_prefix(APP_PATH_PREFIX)
        .filter(|value| !value.is_empty())
}

/// Ignore app/browser targeting parameters when matching the plugin identity.
pub fn plugin_config_name_from_path(path: &str) -> Option<&str> {
    path.strip_prefix(PLUGIN_PATH_PREFIX)
        .map(|value| value.split_once('?').map_or(value, |(identity, _)| identity))
        .filter(|value| !value.is_empty())
}

pub fn normalize_skill_path(path: &str) -> &str {
    path.strip_prefix(SKILL_PATH_PREFIX).unwrap_or(path)
}

/// Extract `$tool-name` mentions from a single text input.
///
/// Supports explicit resource links in the form `[$tool-name](resource path)`. When a
/// resource path is present, it is captured for exact path or owner-locator matching.
/// Only plain mentions are subject to environment-variable filtering.
pub fn extract_tool_mentions(text: &str) -> ToolMentions<'_> {
    extract_tool_mentions_with_sigil(text, TOOL_MENTION_SIGIL)
}

pub fn extract_tool_mentions_with_sigil(text: &str, sigil: char) -> ToolMentions<'_> {
    let text_bytes = text.as_bytes();
    if !text_bytes.contains(&(sigil as u8)) {
        return ToolMentions {
            names: HashSet::new(),
            paths: HashSet::new(),
            plain_names: HashSet::new(),
            linked_paths: HashSet::new(),
        };
    }
    let literal_ranges = markdown_literal_ranges(text);
    let mut literals = literal_ranges.iter().peekable();
    let mut mentioned_names: HashSet<&str> = HashSet::new();
    let mut mentioned_paths: HashSet<&str> = HashSet::new();
    let mut plain_names: HashSet<&str> = HashSet::new();
    let mut linked_paths = HashSet::new();
    // Compute balanced endpoints once, and only when the scanner encounters a
    // plausible link. Failed candidates never walk overlapping path suffixes.
    let mut parenthesis_ends = None;

    let mut index = 0;
    while index < text_bytes.len() {
        while literals.peek().is_some_and(|range| range.end <= index) {
            literals.next();
        }
        if let Some(range) = literals.peek()
            && range.start <= index
        {
            index = range.end;
            continue;
        }
        if text_bytes[index] == b'\\' {
            index += 1;
            if index < text_bytes.len() {
                index += text[index..].chars().next().map_or(0, char::len_utf8);
            }
            continue;
        }
        let byte = text_bytes[index];
        if byte == b'['
            && let Some(LinkedToolMention {
                name,
                path,
                end: end_index,
            }) = parse_linked_tool_mention_with(text, index, sigil, |path_start| {
                parenthesis_ends
                    .get_or_insert_with(|| matched_parentheses(text_bytes))
                    .get(&path_start)
                    .copied()
            })
        {
            if !matches!(
                tool_kind_for_path(path),
                ToolMentionKind::App | ToolMentionKind::Mcp | ToolMentionKind::Plugin
            ) {
                mentioned_names.insert(name);
            }
            mentioned_paths.insert(path);
            linked_paths.insert((name, path));
            index = end_index;
            continue;
        }

        if byte != sigil as u8 {
            index += 1;
            continue;
        }

        let name_start = index + 1;
        let Some(first_name_byte) = text_bytes.get(name_start) else {
            index += 1;
            continue;
        };
        if !is_mention_name_char(*first_name_byte) {
            index += 1;
            continue;
        }

        let mut name_end = name_start + 1;
        while let Some(next_byte) = text_bytes.get(name_end)
            && is_mention_name_char(*next_byte)
        {
            name_end += 1;
        }

        let name = &text[name_start..name_end];
        if !is_common_env_var(name) {
            mentioned_names.insert(name);
            plain_names.insert(name);
        }
        index = name_end;
    }

    ToolMentions {
        names: mentioned_names,
        paths: mentioned_paths,
        plain_names,
        linked_paths,
    }
}

/// Syntactic Markdown literals are examples, not invocations. Keep offsets into
/// the original text so selection still borrows names and qualified locators.
fn markdown_literal_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    use pulldown_cmark::Event;
    use pulldown_cmark::Tag;

    // CommonMark owns lazy blockquote continuation, nested lists and fences.
    // Its source ranges preserve the exact bytes needed by linked locators.
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for (event, range) in pulldown_cmark::Parser::new(text).into_offset_iter() {
        if !matches!(
            event,
            Event::Start(Tag::BlockQuote(_) | Tag::CodeBlock(_)) | Event::Code(_)
        ) {
            continue;
        }
        if let Some(previous) = ranges.last_mut()
            && range.start <= previous.end
        {
            previous.end = previous.end.max(range.end);
        } else {
            ranges.push(range);
        }
    }
    ranges
}

fn matched_parentheses(text: &[u8]) -> HashMap<usize, usize> {
    let mut opens = Vec::new();
    let mut ends = HashMap::new();
    for (index, byte) in text.iter().copied().enumerate() {
        match byte {
            b'(' => opens.push(index),
            b')' => {
                if let Some(open) = opens.pop() {
                    ends.insert(open, index);
                }
            }
            _ => {}
        }
    }
    ends
}

pub fn parse_linked_tool_mention<'a>(
    text: &'a str,
    start: usize,
    sigil: char,
) -> Option<LinkedToolMention<'a>> {
    parse_linked_tool_mention_with(text, start, sigil, |path_start| {
        let mut depth = 1;
        for (offset, byte) in text.as_bytes()[path_start + 1..].iter().copied().enumerate() {
            match byte {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(path_start + 1 + offset);
                    }
                }
                _ => {}
            }
        }
        None
    })
}

fn parse_linked_tool_mention_with(
    text: &str,
    start: usize,
    sigil: char,
    matching_end: impl FnOnce(usize) -> Option<usize>,
) -> Option<LinkedToolMention<'_>> {
    let text_bytes = text.as_bytes();
    let sigil_index = start + 1;
    if text_bytes.get(sigil_index) != Some(&(sigil as u8)) {
        return None;
    }

    let name_start = sigil_index + 1;
    let first_name_byte = text_bytes.get(name_start)?;
    if !is_mention_name_char(*first_name_byte) {
        return None;
    }

    let mut name_end = name_start + 1;
    while let Some(next_byte) = text_bytes.get(name_end)
        && is_mention_name_char(*next_byte)
    {
        name_end += 1;
    }

    if text_bytes.get(name_end) != Some(&b']') {
        return None;
    }

    let mut path_start = name_end + 1;
    while let Some(next_byte) = text_bytes.get(path_start)
        && next_byte.is_ascii_whitespace()
    {
        path_start += 1;
    }
    if text_bytes.get(path_start) != Some(&b'(') {
        return None;
    }

    let path_end = matching_end(path_start)?;
    let path = text[path_start + 1..path_end].trim();
    if path.is_empty() {
        return None;
    }

    let name = &text[name_start..name_end];
    Some(LinkedToolMention {
        name,
        path,
        end: path_end + 1,
    })
}

pub fn is_common_env_var(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "PATH"
            | "HOME"
            | "USER"
            | "SHELL"
            | "PWD"
            | "TMPDIR"
            | "TEMP"
            | "TMP"
            | "LANG"
            | "TERM"
            | "XDG_CONFIG_HOME"
    )
}

pub fn is_mention_name_char(byte: u8) -> bool {
    matches!(byte, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-' | b':')
}

pub fn is_mention_name_char_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | ':')
}
