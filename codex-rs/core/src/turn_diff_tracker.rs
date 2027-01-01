//! Track the turn's committed changes, net diff and inherited endpoints.

pub(crate) mod analytics;
mod behavior;
mod export;
mod render;
mod patch;
mod rework;
pub(crate) use behavior::CommandEdit;
pub(crate) use behavior::LastEdit;
pub(crate) use behavior::MovedFile;
pub(crate) use behavior::EditSource;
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

use crate::bounded_path_list::bounded_path_list;
pub(crate) use codex_conversation::TURN_DIFF_LOCATOR;

struct TrackedContent {
    content: String,
    mode: Option<String>,
    blob_oid: OnceCell<String>,
}

#[derive(Clone, Debug)]
struct TrackedPath {
    path: PathBuf,
}

impl TrackedPath {
    fn new(path: &Path) -> Self {
        // Preserve exact endpoint spelling for continuity and retarget detection.
        Self { path: path.to_path_buf() }
    }
}

impl PartialEq for TrackedPath {
    fn eq(&self, other: &Self) -> bool {
        self.path.as_os_str().as_encoded_bytes() == other.path.as_os_str().as_encoded_bytes()
    }
}

impl Eq for TrackedPath {}

impl Hash for TrackedPath {
    fn hash<H: Hasher>(&self, state: &mut H) {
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
        self.path.as_os_str().as_encoded_bytes().cmp(other.path.as_os_str().as_encoded_bytes())
    }
}

/// Only native endpoint custody crosses the turn boundary of unfinished work.
/// Neither file bodies nor a delivery snapshot are retained.
#[derive(Clone, Default)]
pub(crate) struct PlanEndpoints(std::sync::Arc<std::sync::Mutex<EndpointSet>>);

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct EndpointSet {
    paths: BTreeSet<PathBuf>,
    behavior: behavior::BehaviorEdits,
}

impl PlanEndpoints {
    /// The inventory in a form that a later process can restore.
    pub(crate) fn saved(&self) -> Option<serde_json::Value> {
        let endpoints = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        serde_json::to_value(&*endpoints).ok()
    }

    pub(crate) fn is_empty(&self) -> bool {
        let endpoints = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        endpoints.paths.is_empty() && endpoints.behavior.is_empty()
    }

    pub(crate) fn restored(saved: serde_json::Value) -> Option<Self> {
        let endpoints = serde_json::from_value::<EndpointSet>(saved).ok()?;
        Some(Self(std::sync::Arc::new(std::sync::Mutex::new(endpoints))))
    }

    /// Read the files once, after replaying any interrupted edits over the saved baseline.
    pub(crate) fn refresh(&self) {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).behavior.read_current();
    }

    fn record(&self, path: &AbsolutePathBuf) {
        let mut endpoints = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        endpoints.paths.insert(path.to_path_buf());
    }
}

/// Tracks the net text diff for the current turn from committed apply_patch
/// mutations. Unattributed changes recheck only these tracked paths.
pub struct TurnDiffTracker {
    valid: bool,
    gap_reported: bool,
    /// The latest reported invalidation warning, held for the next model request:
    /// the warning addresses the model, not only the UI event stream.
    pending_model_warning: Option<String>,
    edit_audit: rework::EditAudit,
    edit_history: rework::history::EditHistory,
    /// Display paths that changed outside tracked edits.
    untracked_paths: BTreeSet<String>,
    owned_operations: VecDeque<OwnedPatchOperation>,
    next_owned_operation: u64,
    owned_operation_bytes: usize,
    display_root: Option<PathBuf>,
    baseline_by_path: HashMap<TrackedPath, TrackedContent>,
    current_by_path: HashMap<TrackedPath, TrackedContent>,
    origin_by_current_path: HashMap<TrackedPath, TrackedPath>,
    mutation_revision: u64,
    attributed_mutation_revision: u64,
    plan_endpoints: PlanEndpoints,
    /// Command executions without admission proof that they were read-only.
    unproven_command_revision: u64,
    /// Commands classified as mutating from argv, for reporting only.
    command_mutation_intent_revision: u64,
    read_only_command_calls: HashSet<String>,
    /// By call.
    pub(crate) running_commands: HashMap<String, crate::tools::command_edits::NamedFiles>,
    /// Cached UI fragments by display order and exact endpoint identity.
    rendered_diffs: BTreeMap<(String, TrackedPath), String>,
    unavailable_paths: BTreeSet<TrackedPath>,
    display_keys: HashMap<TrackedPath, String>,
    endpoint_by_spelling: HashMap<TrackedPath, TrackedPath>,
    native_patch_paths: HashMap<TrackedPath, Option<AbsolutePathBuf>>,
    native_patch_cwd: Option<AbsolutePathBuf>,
    destination_by_origin: HashMap<TrackedPath, TrackedPath>,
    aggregate_dirty: bool,
    patch_modes: HashMap<TrackedPath, String>,
    last_emitted_unified_diff: Option<String>,
}

impl Default for TurnDiffTracker {
    fn default() -> Self {
        Self {
            valid: true,
            gap_reported: false,
            pending_model_warning: None,
            edit_audit: rework::EditAudit::default(),
            edit_history: rework::history::EditHistory::default(),
            untracked_paths: BTreeSet::new(),
            owned_operations: VecDeque::new(),
            next_owned_operation: 0,
            owned_operation_bytes: 0,
            display_root: None,
            baseline_by_path: HashMap::new(),
            current_by_path: HashMap::new(),
            origin_by_current_path: HashMap::new(),
            mutation_revision: 0,
            attributed_mutation_revision: 0,
            plan_endpoints: PlanEndpoints::default(),
            unproven_command_revision: 0,
            command_mutation_intent_revision: 0,
            read_only_command_calls: HashSet::new(),
            running_commands: HashMap::new(),
            rendered_diffs: BTreeMap::new(),
            unavailable_paths: BTreeSet::new(),
            display_keys: HashMap::new(),
            endpoint_by_spelling: HashMap::new(),
            native_patch_paths: HashMap::new(),
            native_patch_cwd: None,
            destination_by_origin: HashMap::new(),
            aggregate_dirty: false,
            patch_modes: HashMap::new(),
            last_emitted_unified_diff: None,
        }
    }
}

const UNTRACKED_CHANGES: &str = "Check before saying that other files did not change.";
const UNKNOWN_PATCH_CHANGES: &str = "a patch left changes that its record does not name exactly";

/// One file of the turn's own diff. A binary file counts no lines.
#[derive(Debug, serde::Serialize)]
pub(crate) struct ChangedLines {
    path: String,
    added: usize,
    removed: usize,
}

impl TurnDiffTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_display_root(&mut self, root: Option<PathBuf>) {
        let root = root.map(|root| normalize_tracked_path(&root));
        if self.display_root != root {
            self.display_root = root;
            self.rerender_display_scope();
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

    /// Paths of this turn's patches are shown relative to the directory they were applied in.
    pub(crate) fn observe_patch_cwd(&mut self, cwd: &AbsolutePathBuf) {
        let cwd_changed = self.native_patch_cwd.as_ref() != Some(cwd);
        let root_missing = self.display_root.is_none();
        if root_missing {
            self.display_root = Some(normalize_tracked_path(cwd.as_path()));
        }
        if cwd_changed || root_missing {
            self.native_patch_cwd = Some(cwd.clone());
            self.rerender_display_scope();
        }
    }

    /// Withdraws the diff after a patch whose changes are not known exactly.
    fn invalidate(&mut self) {
        self.valid = false;
        self.rendered_diffs.clear();
        self.aggregate_dirty = true;
    }

    /// Commands invalidate cached observations, not the apply-patch-only diff.
    pub(crate) fn record_command_execution(&mut self, call_id: &str, classified_mutation: bool) {
        if self.is_read_only_command_call(call_id) {
            self.mutation_revision = self.mutation_revision.saturating_add(1);
            return;
        }
        self.record_unproven_command();
        if classified_mutation {
            self.command_mutation_intent_revision =
                self.command_mutation_intent_revision.saturating_add(1);
        }
    }

    /// A hook's command counts like any other whose effects are not known. If it changed a
    /// file that this turn edits, the next patch of that file finds the difference.
    pub(crate) fn record_hook_command(&mut self) {
        self.record_unproven_command();
    }

    fn record_unproven_command(&mut self) {
        self.mutation_revision = self.mutation_revision.saturating_add(1);
        self.unproven_command_revision = self.unproven_command_revision.saturating_add(1);
    }

    /// Records the dispatch-time read-only proof for a command call, so its
    /// execution does not count as a possible workspace change.
    pub(crate) fn record_read_only_command_call(&mut self, call_id: &str) {
        self.read_only_command_calls.insert(call_id.to_string());
    }

    pub(crate) fn is_read_only_command_call(&self, call_id: &str) -> bool {
        self.read_only_command_calls.contains(call_id)
    }

    /// The log keeps the whole cause. The user and the model are told its paths.
    pub(crate) fn record_invalidation_cause(&mut self, cause: serde_json::Value) {
        tracing::info!(target: "codex_core::turn_diff_tracker", %cause, "the turn diff has a gap");
        let paths = cause["paths"].as_array().into_iter().flatten();
        self.untracked_paths.extend(paths.filter_map(serde_json::Value::as_str).map(str::to_owned));
        self.gap_reported = false;
    }

    /// Files that existed before this turn and that it modified or deleted,
    /// sorted by display path, with their text before the turn and after it
    /// (`None` once deleted), following a rename to its destination. A file that also
    /// changed outside tracked edits is left out: the notice about the diff names it.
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

    /// Local files that this turn, or an earlier turn of its unfinished plan, is
    /// known to have patched. An incomplete diff still names them.
    pub(crate) fn patched_paths(&self) -> BTreeSet<PathBuf> {
        let endpoints = self.plan_endpoints.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.baseline_by_path
            .keys()
            .chain(self.current_by_path.keys())
            .chain(&self.unavailable_paths)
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
        }
        self.plan_endpoints = previous.clone();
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

    /// Tells the user once about each gap in the diff, and the model with its next request.
    pub(crate) fn take_invalidation_warning(&mut self) -> Option<String> {
        if self.patch_tracking_complete() || self.gap_reported {
            return None;
        }
        self.gap_reported = true;
        let status = if self.valid { "partial" } else { "unavailable" };
        let paths = self.untracked_paths.iter().cloned().collect::<Vec<_>>();
        let gap = if paths.is_empty() {
            UNKNOWN_PATCH_CHANGES.to_owned()
        } else {
            format!("{} changed outside tracked edits", bounded_path_list(&paths))
        };
        let notice = format!("The turn diff is {status}: {gap}.");
        self.pending_model_warning = Some(format!("{notice} {UNTRACKED_CHANGES}"));
        Some(notice)
    }

    pub(crate) fn take_pending_model_warning(&mut self) -> Option<String> {
        self.pending_model_warning.take()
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

    /// How many lines this turn added to and removed from each file, as its own patches show it.
    pub(crate) fn changed_lines(&self) -> Vec<ChangedLines> {
        self.rendered_diffs.iter().map(|((path, _), diff)| {
            // The header has lines that start like changed ones.
            let body = diff.lines().skip_while(|line| !line.starts_with("@@"));
            let (mut added, mut removed) = (0, 0);
            for line in body {
                added += usize::from(line.starts_with('+'));
                removed += usize::from(line.starts_with('-'));
            }
            ChangedLines { path: path.clone(), added, removed }
        }).collect()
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
