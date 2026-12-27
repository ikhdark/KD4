pub(crate) mod analytics;
mod behavior;
mod export;
mod render;
mod patch;
mod rework;
pub(crate) use rework::ProposedEndpoint;

use export::OwnedPatchOperation;
pub(crate) use rework::history::SessionEditHistory;

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::hash::Hash;
use std::hash::Hasher;
use std::path::Path;
use std::path::PathBuf;

use codex_utils_absolute_path::AbsolutePathBuf;

pub(crate) use codex_conversation::TURN_DIFF_LOCATOR;
struct TrackedContent {
    content: String,
    mode: Option<String>,
    blob_oid: OnceCell<String>,
}

#[derive(Clone, Debug)]
struct TrackedPath {
    environment_id: String,
    path: PathBuf,
}

impl TrackedPath {
    fn new(environment_id: &str, path: &Path) -> Self {
        // Preserve exact endpoint spelling for continuity and retarget detection.
        let path = path.to_path_buf();
        Self {
            environment_id: environment_id.to_string(),
            path,
        }
    }
}

impl PartialEq for TrackedPath {
    fn eq(&self, other: &Self) -> bool {
        self.environment_id == other.environment_id
            && self.path.as_os_str().as_encoded_bytes()
                == other.path.as_os_str().as_encoded_bytes()
    }
}

impl Eq for TrackedPath {}

impl Hash for TrackedPath {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.environment_id.hash(state);
        self.path.as_os_str().as_encoded_bytes().hash(state);
    }
}

impl PartialOrd for TrackedPath {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TrackedPath {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (&self.environment_id, self.path.as_os_str().as_encoded_bytes())
            .cmp(&(&other.environment_id, other.path.as_os_str().as_encoded_bytes()))
    }
}

/// Only native endpoint custody crosses an unfinished plan's turn boundary.
/// Neither file bodies nor a delivery snapshot are retained.
#[derive(Clone, Default)]
pub(crate) struct PlanEndpoints(std::sync::Arc<std::sync::Mutex<EndpointSet>>);

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct EndpointSet {
    paths: BTreeSet<PathBuf>,
    behavior: behavior::BehaviorEdits,
    incomplete: bool,
}

impl PlanEndpoints {
    /// The inventory in a form that a later process can restore.
    pub(crate) fn saved(&self) -> Option<serde_json::Value> {
        let endpoints = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        serde_json::to_value(&*endpoints).ok()
    }

    /// Someone else may have changed the files since, so this reads each of them.
    pub(crate) fn restored(saved: serde_json::Value) -> Option<Self> {
        let mut endpoints = serde_json::from_value::<EndpointSet>(saved).ok()?;
        endpoints.behavior.read_current();
        Some(Self(std::sync::Arc::new(std::sync::Mutex::new(endpoints))))
    }

    fn record(&self, path: Option<&AbsolutePathBuf>) {
        let mut endpoints = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match path {
            Some(path) => { endpoints.paths.insert(path.to_path_buf()); }
            None => endpoints.incomplete = true,
        }
    }
}

/// Tracks the net text diff for the current turn from committed apply_patch
/// mutations. Unattributed changes recheck only these tracked paths.
pub struct TurnDiffTracker {
    valid: bool,
    invalidation_reported: bool,
    /// The latest reported invalidation warning, held for the next model request:
    /// the warning addresses the model, not only the UI event stream.
    pending_model_warning: Option<String>,
    edit_audit: rework::EditAudit,
    edit_history: rework::history::EditHistory,
    first_invalidation_cause: Option<serde_json::Value>,
    invalidation_causes: Vec<serde_json::Value>,
    owned_operations: VecDeque<OwnedPatchOperation>,
    next_owned_operation: u64,
    owned_operation_bytes: usize,
    owned_operations_complete: bool,
    display_roots_by_environment: HashMap<String, PathBuf>,
    baseline_by_path: HashMap<TrackedPath, TrackedContent>,
    current_by_path: HashMap<TrackedPath, TrackedContent>,
    origin_by_current_path: HashMap<TrackedPath, TrackedPath>,
    mutation_revision: u64,
    attributed_mutation_revision: u64,
    observed_patch_mutation: bool,
    plan_endpoints: PlanEndpoints,
    /// Command executions without admission proof that they were read-only.
    unproven_command_revision: u64,
    /// Commands classified as mutating from argv, for reporting only.
    command_mutation_intent_revision: u64,
    read_only_command_calls: HashSet<String>,
    /// Cached UI fragments by display order and exact environment/endpoint identity.
    rendered_diffs: BTreeMap<(String, TrackedPath), String>,
    unavailable_paths: BTreeSet<TrackedPath>,
    /// Observed workspace changes that no command declared and no tracked path
    /// explains: another writer's, or an undeclared command effect. They are
    /// reported, never charged to this turn's change set.
    unattributed_paths: BTreeSet<TrackedPath>,
    display_keys: HashMap<TrackedPath, String>,
    endpoint_by_spelling: HashMap<TrackedPath, TrackedPath>,
    native_patch_paths: HashMap<TrackedPath, Option<AbsolutePathBuf>>,
    native_patch_cwds: HashMap<String, AbsolutePathBuf>,
    destination_by_origin: HashMap<TrackedPath, TrackedPath>,
    aggregate_dirty: bool,
    patch_modes: HashMap<TrackedPath, String>,
    last_emitted_unified_diff: Option<String>,
}

impl Default for TurnDiffTracker {
    fn default() -> Self {
        Self {
            valid: true,
            invalidation_reported: false,
            pending_model_warning: None,
            edit_audit: rework::EditAudit::default(),
            edit_history: rework::history::EditHistory::default(),
            first_invalidation_cause: None,
            invalidation_causes: Vec::new(),
            owned_operations: VecDeque::new(),
            next_owned_operation: 0,
            owned_operation_bytes: 0,
            owned_operations_complete: true,
            display_roots_by_environment: HashMap::new(),
            baseline_by_path: HashMap::new(),
            current_by_path: HashMap::new(),
            origin_by_current_path: HashMap::new(),
            mutation_revision: 0,
            attributed_mutation_revision: 0,
            observed_patch_mutation: false,
            plan_endpoints: PlanEndpoints::default(),
            unproven_command_revision: 0,
            command_mutation_intent_revision: 0,
            read_only_command_calls: HashSet::new(),
            rendered_diffs: BTreeMap::new(),
            unavailable_paths: BTreeSet::new(),
            unattributed_paths: BTreeSet::new(),
            display_keys: HashMap::new(),
            endpoint_by_spelling: HashMap::new(),
            native_patch_paths: HashMap::new(),
            native_patch_cwds: HashMap::new(),
            destination_by_origin: HashMap::new(),
            aggregate_dirty: false,
            patch_modes: HashMap::new(),
            last_emitted_unified_diff: None,
        }
    }
}

const UNTRACKED_CHANGES: &str = "Check before saying that other files did not change.";

impl TurnDiffTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_environment_display_roots(
        display_roots: impl IntoIterator<Item = (String, PathBuf)>,
    ) -> Self {
        let mut tracker = Self::new();
        tracker.set_environment_display_roots(display_roots);
        tracker
    }

    pub(crate) fn set_environment_display_roots(
        &mut self,
        display_roots: impl IntoIterator<Item = (String, PathBuf)>,
    ) {
        if self.update_environment_display_roots(display_roots) {
            self.rerender_display_scope();
        }
    }

    fn update_environment_display_roots(
        &mut self,
        display_roots: impl IntoIterator<Item = (String, PathBuf)>,
    ) -> bool {
        let roots = display_roots
            .into_iter()
            .map(|(environment_id, root)| (environment_id, normalize_tracked_path(&root)))
            .collect();
        if self.display_roots_by_environment != roots {
            self.display_roots_by_environment = roots;
            true
        } else {
            false
        }
    }

    fn rerender_display_scope(&mut self) {
        self.rendered_diffs.clear();
        self.display_keys.clear();
        let paths = self
            .baseline_by_path
            .keys()
            .chain(self.current_by_path.keys())
            .cloned()
            .collect();
        self.refresh_unified_diff(paths);
    }

    pub(crate) fn observe_environment_scope(
        &mut self,
        selected: &crate::session::turn_context::TurnEnvironment,
    ) {
        let previous = self.native_patch_cwds.insert(
            selected.environment_id.clone(),
            selected.native_cwd().clone(),
        );
        let cwd_changed = previous.as_ref() != Some(selected.native_cwd());
        let mut roots = self.display_roots_by_environment.clone();
        roots
            .entry(selected.environment_id.clone())
            .or_insert_with(|| selected.native_cwd().to_path_buf());
        let roots_changed = self.update_environment_display_roots(roots);
        if roots_changed || cwd_changed {
            self.rerender_display_scope();
        }
    }

    pub fn invalidate(&mut self) {
        if self.first_invalidation_cause.is_none() {
            self.record_invalidation_cause(serde_json::json!({
                "mutation_class": "unknown_mutation",
            }));
        }
        if self.valid {
            // A reported partial diff becoming unavailable is a new state even
            // without a new cause (for example a hook or finalizer mutation).
            self.invalidation_reported = false;
        }
        self.valid = false;
        self.plan_endpoints.record(None);
        self.rendered_diffs.clear();
        self.aggregate_dirty = true;
    }

    /// Commands invalidate cached observations, not the apply-patch-only diff.
    pub(crate) fn record_command_execution(&mut self, call_id: &str, classified_mutation: bool) {
        self.mutation_revision = self.mutation_revision.saturating_add(1);
        if !self.read_only_command_calls.contains(call_id) {
            codex_apply_patch::invalidate_change_ownership_hints();
            self.unproven_command_revision = self.unproven_command_revision.saturating_add(1);
            if classified_mutation {
                self.plan_endpoints.record(None);
                self.command_mutation_intent_revision =
                    self.command_mutation_intent_revision.saturating_add(1);
            }
        }
    }

    /// Records the dispatch-time read-only proof for a command call, so its
    /// execution does not count as a possible workspace change.
    pub(crate) fn record_read_only_command_call(&mut self, call_id: &str) {
        self.read_only_command_calls.insert(call_id.to_string());
    }

    pub(crate) fn record_unknown_mutation(&mut self) {
        codex_apply_patch::invalidate_change_ownership_hints();
        self.record_mutation();
        self.invalidate();
    }

    pub(crate) fn record_invalidation_cause(&mut self, cause: serde_json::Value) {
        self.first_invalidation_cause.get_or_insert_with(|| cause.clone());
        if !self.invalidation_causes.contains(&cause) {
            // Keep the first cause and a bounded rolling tail. New scopes can
            // warn again; rerecording the same cause cannot create UI spam.
            if self.invalidation_causes.len() == 16 {
                self.invalidation_causes.remove(1);
            }
            self.invalidation_causes.push(cause);
            self.invalidation_reported = false;
        }
    }

    /// Display paths of observed changes this turn neither made nor declared.
    pub(crate) fn unattributed_display_paths(&self) -> Vec<String> {
        self.unattributed_paths
            .iter()
            .map(|path| self.display_path(path))
            .collect()
    }

    /// Files that existed before this turn and that it modified or deleted,
    /// sorted by display path, with their text before the turn and after it
    /// (`None` once deleted), following a rename to its destination. Uncertain
    /// pairs must not be used to attribute existing-test edits to this turn.
    pub(crate) fn changed_existing_contents(&self) -> Vec<(String, String, Option<String>)> {
        if !self.valid {
            return Vec::new();
        }
        self.baseline_by_path
            .iter()
            .filter_map(|(path, before)| {
                if self.unavailable_paths.contains(path)
                    || self
                        .rename_destination(path)
                        .is_some_and(|destination| self.unavailable_paths.contains(destination))
                {
                    return None;
                }
                let after = self.current_by_path.get(path).or_else(|| {
                    self.rename_destination(path)
                        .and_then(|destination| self.current_by_path.get(destination))
                });
                after
                    .is_none_or(|after| after.content != before.content)
                    .then(|| {
                        (
                            self.display_path(path),
                            (
                                before.content.clone(),
                                after.map(|after| after.content.clone()),
                            ),
                        )
                    })
            })
            .collect::<BTreeMap<_, _>>()
            .into_iter()
            .map(|(path, (before, after))| (path, before, after))
            .collect()
    }

    pub(crate) fn uncertain_content_paths(&self) -> Vec<String> {
        self.unavailable_paths
            .iter()
            .chain(self.baseline_by_path.keys().filter(|_| !self.valid))
            .chain(self.current_by_path.keys().filter(|_| !self.valid))
            .map(|path| self.display_path(path))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Local files this turn is known to have patched. An incomplete diff still
    /// names them, unlike `plan_endpoints`.
    pub(crate) fn patched_paths(&self) -> BTreeSet<PathBuf> {
        let endpoints = self.plan_endpoints.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.baseline_by_path
            .keys()
            .chain(self.current_by_path.keys())
            .chain(&self.unavailable_paths)
            .filter(|path| path.environment_id == codex_exec_server::LOCAL_ENVIRONMENT_ID)
            .map(|path| path.path.clone())
            .chain(endpoints.paths.iter().cloned())
            .collect()
    }

    // A valid tracker can still render a partial diff. Unavailable paths
    // include unattributed endpoints and their affected move partners.
    fn patch_tracking_complete(&self) -> bool {
        self.valid && self.unavailable_paths.is_empty()
    }

    pub(crate) fn inherit_plan_endpoints(&mut self, previous: &PlanEndpoints) {
        if std::sync::Arc::ptr_eq(&self.plan_endpoints.0, &previous.0) {
            return;
        }
        // Hooks may already have run before plan restoration.
        {
            let early = self.plan_endpoints.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut retained = previous.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            retained.paths.extend(early.paths.iter().cloned());
            retained.behavior.inherit_early(&early.behavior);
            retained.incomplete |= early.incomplete;
        }
        self.plan_endpoints = previous.clone();
    }

    pub(crate) fn plan_endpoints(&self) -> Option<Vec<PathBuf>> {
        let endpoints = self.plan_endpoints.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        (self.patch_tracking_complete() && !endpoints.incomplete
            && (!self.observed_patch_mutation || !self.native_patch_paths.is_empty()))
            .then(|| endpoints.paths.iter().cloned().collect())
    }

    pub(crate) fn current_mutation_revision(&self) -> u64 {
        self.mutation_revision
    }

    pub(crate) fn attributed_mutation_revision(&self) -> u64 {
        self.attributed_mutation_revision
    }

    pub(crate) fn command_mutation_intent_revision(&self) -> u64 {
        self.command_mutation_intent_revision
    }

    pub(crate) fn unproven_command_revision(&self) -> u64 {
        self.unproven_command_revision
    }

    /// Returns the latest aggregate only when it differs from the last value
    /// returned by this method. An empty string represents a previously
    /// published diff being cleared. Publish `take_invalidation_warning` too:
    /// clearing an invalidated diff does not mean the workspace is unchanged.
    pub fn take_unified_diff_if_changed(&mut self) -> Option<String> {
        if !std::mem::take(&mut self.aggregate_dirty) {
            return None;
        }
        let unified_diff = if self.valid { self.flatten_diff() } else { None };
        if unified_diff == self.last_emitted_unified_diff {
            return None;
        }
        // Retain only one full aggregate. A withdrawal still emits an empty
        // diff, distinct from returning no update on an unchanged tracker.
        let event_diff = unified_diff.clone().unwrap_or_default();
        self.last_emitted_unified_diff = unified_diff;
        Some(event_diff)
    }

    pub(crate) fn take_invalidation_warning(&mut self) -> Option<String> {
        if self.patch_tracking_complete() || self.invalidation_reported {
            return None;
        }
        self.invalidation_reported = true;
        let status = if self.valid { "partial" } else { "unavailable" };
        self.pending_model_warning = Some(self.untracked_change_notice(status));
        Some(format!(
            "The turn diff is {status} because command effects or workspace changes could not be tracked exactly. First cause: {}. Recent causes (bounded): {}. Do not claim that no files changed without fresh workspace verification.",
            self.first_invalidation_cause
                .as_ref()
                .unwrap_or(&serde_json::Value::Null),
            serde_json::Value::Array(self.invalidation_causes.clone()),
        ))
    }

    /// What the model needs of an invalidation: where, and what it must not conclude.
    fn untracked_change_notice(&self, status: &str) -> String {
        let mut paths = self.invalidation_causes.iter()
            .flat_map(|cause| cause["paths"].as_array().into_iter().flatten().chain(cause.get("path")))
            .filter_map(serde_json::Value::as_str)
            .collect::<Vec<_>>();
        paths.sort_unstable();
        paths.dedup();
        let shown = paths.iter().take(8).map(|path| format!("{path:?}")).collect::<Vec<_>>().join(", ");
        let place = if paths.is_empty() {
            "some changes".to_string()
        } else if paths.len() > 8 {
            format!("{shown} and {} more", paths.len() - 8)
        } else {
            shown
        };
        format!("The turn diff is {status}: {place} changed outside tracked edits. {UNTRACKED_CHANGES}")
    }

    /// Deliver both notices once; an advisory must never hide an invalidation.
    pub(crate) fn take_pending_model_warning(&mut self) -> Option<String> {
        match (self.pending_model_warning.take(), self.take_edit_advice()) {
            (Some(warning), Some(advice)) => Some(format!("{warning}\n{advice}")),
            (warning, advice) => warning.or(advice),
        }
    }

    fn record_mutation(&mut self) {
        self.mutation_revision = self.mutation_revision.saturating_add(1);
        self.attributed_mutation_revision = self.attributed_mutation_revision.saturating_add(1);
    }

    fn collect_diff_partners(&self, path: &TrackedPath, changed: &mut HashSet<TrackedPath>) {
        changed.insert(path.clone());
        if let Some(origin) = self.origin_by_current_path.get(path) {
            changed.insert(origin.clone());
        }
        if let Some(destination) = self.destination_by_origin.get(path) {
            changed.insert(destination.clone());
        }
    }

    fn flatten_diff(&self) -> Option<String> {
        if self.rendered_diffs.is_empty() && self.unavailable_paths.is_empty() {
            return None;
        }
        let mut aggregate =
            String::with_capacity(self.rendered_diffs.values().map(String::len).sum());
        for fragment in self.rendered_diffs.values() {
            aggregate.push_str(fragment);
        }
        for path in &self.unavailable_paths {
            let _ = writeln!(
                aggregate,
                "# {}: changed, diff unavailable (untracked effects)",
                self.display_path(path)
            );
        }
        Some(aggregate)
    }

    fn refresh_unified_diff(&mut self, changed: HashSet<TrackedPath>) {
        // An invalidated diff stays withdrawn; a display-scope rerender must
        // not rebuild and republish it from stale tracked content.
        if changed.is_empty() || !self.valid {
            return;
        }
        for path in changed {
            if self.unavailable_paths.contains(&path) {
                self.rendered_diffs
                    .retain(|(_, rendered_path), _| rendered_path != &path);
                continue;
            }
            let display = match self.display_keys.get(&path) {
                Some(display) => display.clone(),
                None => {
                    let display = self.display_path(&path);
                    self.display_keys.insert(path.clone(), display.clone());
                    display
                }
            };
            let paired_destination = self
                .origin_by_current_path
                .get(&path)
                .and_then(|origin| self.rename_destination(origin))
                .is_some();
            if paired_destination {
                self.rendered_diffs.remove(&(display, path));
                continue;
            }
            let right_path = self.rename_destination(&path).unwrap_or(&path);
            let rendered = self.render_diff(
                &path,
                self.baseline_by_path.get(&path),
                right_path,
                self.current_by_path.get(right_path),
            );
            let key = (display, path);
            match rendered {
                Some(mut fragment) => {
                    if !fragment.ends_with('\n') {
                        fragment.push('\n');
                    }
                    self.rendered_diffs.insert(key, fragment);
                }
                None => {
                    self.rendered_diffs.remove(&key);
                }
            }
        }
        self.aggregate_dirty = true;
    }

    fn rename_destination(&self, origin: &TrackedPath) -> Option<&TrackedPath> {
        let destination = self.destination_by_origin.get(origin)?;
        (!self.current_by_path.contains_key(origin)
            && self.current_by_path.contains_key(destination)
            && self.baseline_by_path.contains_key(origin)
            && !self.baseline_by_path.contains_key(destination))
        .then_some(destination)
    }
}
fn normalize_tracked_path(path: &Path) -> PathBuf {
    lexically_normalize_path(dunce::simplified(path))
}

fn lexically_normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => match normalized.components().next_back() {
                Some(std::path::Component::Normal(_)) => {
                    normalized.pop();
                }
                Some(std::path::Component::Prefix(_) | std::path::Component::RootDir) => {}
                Some(std::path::Component::CurDir | std::path::Component::ParentDir) | None => {
                    if !path.is_absolute() {
                        normalized.push("..");
                    }
                }
            },
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}
