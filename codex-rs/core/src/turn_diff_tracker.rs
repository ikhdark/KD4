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
use std::time::Duration;

use sha1::digest::Output;

use codex_apply_patch::AppliedPatchChange;
use codex_apply_patch::AppliedPatchDelta;
use codex_apply_patch::AppliedPatchFileChange;
use codex_conversation::context::WorkflowCheckpointActivity;
use codex_utils_absolute_path::AbsolutePathBuf;

const ZERO_OID: &str = "0000000000000000000000000000000000000000";
const DEV_NULL: &str = "/dev/null";
// Normal edits finish well within 100 ms; pathological inputs fall back to a coarse,
// content-exact diff without stalling tool completion.
const DIFF_TIMEOUT: Duration = Duration::from_millis(100);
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

struct OwnedPatchOperation {
    sequence: u64,
    environment_id: String,
    call_id: Option<String>,
    agent_id: Option<String>,
    delta: AppliedPatchDelta,
    retained_bytes: usize,
}

/// Tracks the net text diff for the current turn from committed apply_patch
/// mutations. Unattributed changes recheck only these tracked paths.
pub struct TurnDiffTracker {
    pub(crate) workspace_bridges: Vec<crate::tools::handlers::workspace::Bridge>,
    valid: bool,
    invalidation_reported: bool,
    /// The latest reported invalidation warning, held for the next model request:
    /// the warning addresses the model, not only the UI event stream.
    pending_model_warning: Option<String>,
    first_invalidation_cause: Option<serde_json::Value>,
    invalidation_causes: Vec<serde_json::Value>,
    owned_operations: VecDeque<OwnedPatchOperation>,
    observed_patch_paths: BTreeSet<PathBuf>,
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
    /// Command executions without admission proof that they were read-only.
    unproven_command_revision: u64,
    /// Commands classified as mutating from argv, for reporting only.
    command_mutation_intent_revision: u64,
    read_only_command_calls: HashSet<String>,
    /// Exact patch effects since each validation baseline, in validation
    /// revisions. Unknown effects invalidate the proof without discarding the
    /// ordinary net diff.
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
            workspace_bridges: Vec::new(),
            valid: true,
            invalidation_reported: false,
            pending_model_warning: None,
            first_invalidation_cause: None,
            invalidation_causes: Vec::new(),
            owned_operations: VecDeque::new(),
            observed_patch_paths: BTreeSet::new(),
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

    pub(crate) fn track_delta_for_call(
        &mut self,
        environment_id: &str,
        delta: &AppliedPatchDelta,
        call_id: Option<&str>,
        agent_id: Option<&str>,
    ) {
        for original in delta.changes() {
            let change = delta.endpoint_change(original);
            self.observed_patch_paths.insert(change.path.clone());
            if let AppliedPatchFileChange::Update { move_path: Some(path), .. } = &change.change {
                self.observed_patch_paths.insert(path.clone());
            }
        }
        let workspace_bridges = std::mem::take(&mut self.workspace_bridges);
        self.retain_owned_operation(environment_id, delta, call_id, agent_id);
        if !delta.is_empty() {
            self.observed_patch_mutation = true;
            self.record_mutation();
        } else if !delta.is_exact() {
            self.mutation_revision = self.mutation_revision.saturating_add(1);
        }

        if !self.valid {
            // The exact diff is gone, but changed-path consumers (completion
            // attribution, live-session publication) still need this edit.
            self.record_unavailable_delta_paths(environment_id, delta);
            return;
        }

        if !delta.is_exact() {
            self.record_invalidation_cause(serde_json::json!({
                "tool": "apply_patch", "mutation_class": "inexact_patch_delta",
                "environment_id": environment_id, "call_id": call_id,
            }));
            self.record_unavailable_delta_paths(environment_id, delta);
            self.invalidate();
            return;
        }

        self.set_patch_modes(environment_id, delta.preimage_modes().clone());

        let mut changed = HashSet::new();
        for original in delta.changes() {
            let change = delta.endpoint_change(original);
            let spelling = TrackedPath::new(environment_id, &original.path);
            let endpoint = TrackedPath::new(environment_id, &change.path);
            // Check against previously observed endpoints before registering
            // this operation, including known absence after add/delete cycles.
            let continuous = self.patch_preimages_match(environment_id, &change);
            // A proven sibling bridge explains the gap, but never makes those
            // bytes ours. Exclude the path from the owned diff as before.
            let bridge = if !continuous && environment_id == "local" {
                let proof = self.patch_preimage_fingerprints(environment_id, &change);
                workspace_bridges.iter().find(|(path,pre,post,_)|
                    path == &change.path && proof.as_array().is_some_and(|a|a.len()==1)
                    && proof[0]["expected_sha256"].as_str()==Some(pre.as_str())
                    && proof[0]["observed_sha256"].as_str()==Some(post.as_str()))
                    .map(|(_,_,_,owners)|owners.clone())
            } else { None };
            self.native_patch_paths
                .insert(endpoint.clone(), change.path_uri().to_abs_path().ok());
            if let AppliedPatchFileChange::Update {
                move_path: Some(path),
                ..
            } = &change.change
            {
                self.native_patch_paths.insert(
                    TrackedPath::new(environment_id, path),
                    change.move_path_uri().and_then(|uri| uri.to_abs_path().ok()),
                );
            }
            if let Some(previous) = self.endpoint_by_spelling.insert(spelling.clone(), endpoint.clone())
                && previous != endpoint
            {
                let mut previous_partners = HashSet::new();
                self.collect_diff_partners(&previous, &mut previous_partners);
                changed.extend(previous_partners.iter().cloned());
                self.unavailable_paths.extend(previous_partners);
                self.unavailable_paths.insert(endpoint.clone());
                self.record_invalidation_cause(serde_json::json!({
                    "tool": "apply_patch", "mutation_class": "patch_endpoint_retargeted",
                    "environment_id": environment_id, "call_id": call_id,
                    "paths": [self.display_path(&previous), self.display_path(&endpoint)],
                }));
                self.unattributed_paths.extend([previous, endpoint.clone()]);
            }
            if let Some(mode) = self.patch_modes.remove(&spelling) {
                self.patch_modes.insert(endpoint, mode);
            }
            let change = &change;
            let mut paths = vec![TrackedPath::new(environment_id, &change.path)];
            if let AppliedPatchFileChange::Update {
                move_path: Some(path),
                ..
            } = &change.change
            {
                paths.push(TrackedPath::new(environment_id, path));
            }
            // An earlier recorded effect that made these paths unavailable left
            // stale expected content and recorded its own attribution (declared
            // command paths stay owned). Do not relabel them as another writer's.
            let already_unavailable = paths
                .iter()
                .all(|path| self.unavailable_paths.contains(path));
            let mut partners = HashSet::new();
            for path in &paths {
                self.collect_diff_partners(path, &mut changed);
                self.collect_diff_partners(path, &mut partners);
            }
            if !continuous
                || partners
                    .iter()
                    .any(|path| self.unavailable_paths.contains(path))
            {
                self.unavailable_paths.extend(partners);
                if let Some(owners) = bridge {
                    self.record_invalidation_cause(serde_json::json!({
                        "tool":"apply_patch","mutation_class":"workspace_ledger_bridge",
                        "call_id":call_id,"sessions_newest_first":owners,"path":change.path,
                    }));
                } else if !continuous && !already_unavailable {
                    self.unattributed_paths.extend(paths.iter().cloned());
                    self.record_invalidation_cause(serde_json::json!({
                        "tool": "apply_patch", "mutation_class": "patch_preimage_discontinuity",
                        "environment_id": environment_id, "call_id": call_id,
                        "paths": paths.iter().map(|path| self.display_path(path)).collect::<Vec<_>>(),
                        "preimages": self.patch_preimage_fingerprints(environment_id, change),
                    }));
                }
            }
            self.apply_change(environment_id, change);
            for path in &paths {
                self.collect_diff_partners(path, &mut changed);
            }
        }
        self.refresh_unified_diff(changed);
        self.patch_modes.clear();
    }

    /// Keeps the known endpoints of a patch that cannot join the exact diff,
    /// so unavailable paths still qualify later diff recovery. Nothing is rendered.
    fn record_unavailable_delta_paths(&mut self, environment_id: &str, delta: &AppliedPatchDelta) {
        for original in delta.changes() {
            let change = delta.endpoint_change(original);
            self.unavailable_paths
                .insert(TrackedPath::new(environment_id, &change.path));
            if let AppliedPatchFileChange::Update {
                move_path: Some(path),
                ..
            } = &change.change
            {
                self.unavailable_paths
                    .insert(TrackedPath::new(environment_id, path));
            }
        }
    }

    fn set_patch_modes(
        &mut self,
        environment_id: &str,
        modes: HashMap<PathBuf, String>,
    ) {
        self.patch_modes = modes
            .into_iter()
            .map(|(path, mode)| (TrackedPath::new(environment_id, &path), mode))
            .collect();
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


    fn retain_owned_operation(
        &mut self,
        environment_id: &str,
        delta: &AppliedPatchDelta,
        call_id: Option<&str>,
        agent_id: Option<&str>,
    ) {
        const MAX_BYTES: usize = 8 * 1024 * 1024;
        const MAX_OPERATIONS: usize = 64;
        if !delta.is_exact() || delta.is_empty() {
            return;
        }
        self.next_owned_operation = self.next_owned_operation.saturating_add(1);
        let bytes = delta
            .changes()
            .iter()
            .map(|change| {
                let contents = match &change.change {
                    AppliedPatchFileChange::Add {
                        content,
                        overwritten_content,
                    } => content
                        .len()
                        .saturating_add(overwritten_content.as_ref().map_or(0, String::len)),
                    AppliedPatchFileChange::Delete { content } => content.len(),
                    AppliedPatchFileChange::Update {
                        old_content,
                        new_content,
                        overwritten_move_content,
                        ..
                    } => old_content
                        .len()
                        .saturating_add(new_content.len())
                        .saturating_add(overwritten_move_content.as_ref().map_or(0, String::len)),
                };
                contents
                    .saturating_add(change.path.as_os_str().len())
                    .saturating_add(256)
            })
            .fold(0usize, usize::saturating_add)
            .saturating_add(delta.retained_endpoint_bytes());
        if delta.changes().len() > 256 || bytes > MAX_BYTES {
            self.owned_operations_complete = false;
            return;
        }
        while self.owned_operations.len() >= MAX_OPERATIONS
            || self.owned_operation_bytes.saturating_add(bytes) > MAX_BYTES
        {
            let Some(oldest) = self.owned_operations.pop_front() else {
                break;
            };
            self.owned_operation_bytes -= oldest.retained_bytes;
            self.owned_operations_complete = false;
        }
        self.owned_operation_bytes += bytes;
        self.owned_operations.push_back(OwnedPatchOperation {
            sequence: self.next_owned_operation,
            environment_id: environment_id.into(),
            call_id: call_id.map(str::to_owned),
            agent_id: agent_id.map(str::to_owned),
            delta: delta.clone(),
            retained_bytes: bytes,
        });
    }

    pub(crate) fn owned_operation_summary(&self) -> serde_json::Value {
        serde_json::json!({
            "available_operations": self.owned_operations.iter().map(|operation| operation.sequence).collect::<Vec<_>>(),
            "exact_operation_history_complete": self.owned_operations_complete,
            "retained_bytes": self.owned_operation_bytes,
            "integrated_net_diff": false,
        })
    }

    /// A committed operation is historical evidence, never a repaired net diff
    /// or a claim that a fresh read can reconstruct another writer's ownership.
    pub(crate) fn owned_operation_receipt(&self, sequence: u64) -> Option<serde_json::Value> {
        let operation = self
            .owned_operations
            .iter()
            .find(|operation| operation.sequence == sequence)?;
        let changes = operation
            .delta
            .changes()
            .iter()
            .map(|applied| {
                let (before, after, move_path, displaced_destination) = match &applied.change {
                    AppliedPatchFileChange::Add {
                        content,
                        overwritten_content,
                    } => (
                        overwritten_content.as_deref(),
                        Some(content.as_str()),
                        None,
                        None,
                    ),
                    AppliedPatchFileChange::Delete { content } => {
                        (Some(content.as_str()), None, None, None)
                    }
                    AppliedPatchFileChange::Update {
                        old_content,
                        new_content,
                        move_path,
                        overwritten_move_content,
                    } => (
                        Some(old_content.as_str()),
                        Some(new_content.as_str()),
                        move_path.as_ref(),
                        overwritten_move_content.as_deref(),
                    ),
                };
                serde_json::json!({ "path": applied.path, "before": before, "after": after,
                "move_path": move_path, "displaced_destination": displaced_destination,
                "write_receipt": applied.write_receipt })
            })
            .collect::<Vec<_>>();
        Some(serde_json::json!({
            "version": 1, "scope": "historical_committed_operation", "sequence": sequence,
            "environment_id": operation.environment_id, "call_id": operation.call_id,
            "operation_id": operation.call_id,
            "agent_id": operation.agent_id, "ownership_advisory_only": true,
            "changes_exact_at_commit": true, "integrated_net_diff": false,
            "current_source_verified": false, "coherent_snapshot_verified": false,
            "changes": changes,
        }))
    }

    /// Errs with the display paths whose changes it cannot diff. An empty list
    /// means command effects invalidated the whole diff.
    fn ensure_exact_diff(&self, selected: Option<&str>) -> Result<(), Vec<String>> {
        if !self.valid {
            return Err(Vec::new());
        }
        let unavailable: Vec<_> = self.unavailable_paths.iter()
            .filter(|path| selected.is_none_or(|environment| environment == path.environment_id))
            .map(|path| self.display_path(path)).collect();
        if !unavailable.is_empty() {
            return Err(unavailable);
        }
        // Creation/deletion needs a mode to be an exact patch. Unknown
        // metadata is an export limitation, never permission to query a host namesake.
        let unknown_modes = self
            .baseline_by_path
            .iter()
            .chain(self.current_by_path.iter())
            .filter(|(path, content)| {
                selected.is_none_or(|environment| environment == path.environment_id)
                    && content.mode.is_none()
                    && (self.baseline_by_path.contains_key(*path)
                        != self.current_by_path.contains_key(*path))
            })
            .map(|(path, _)| self.display_path(path))
            .collect::<BTreeSet<_>>();
        if !unknown_modes.is_empty() {
            return Err(unknown_modes.into_iter().collect());
        }
        Ok(())
    }

    /// A lock-consistent historical view for review, not a live filesystem
    /// snapshot. Never drain UI deltas or silently drop a different environment.
    pub(crate) fn review_snapshot(&self, environment: &str, max_bytes: usize) -> Result<String, String> {
        self.ensure_exact_diff(None).map_err(|_| {
            "Tracked diff is partial or unavailable; review individual patch receipts and current files.".to_owned()
        })?;
        let too_large = || "Tracked diff exceeds the snapshot limit; review individual patch receipts.".to_owned();
        let mut files = Vec::new();
        let mut remaining = max_bytes;
        for ((_, left), diff) in &self.rendered_diffs {
            let right = self.rename_destination(left).unwrap_or(left);
            if left.environment_id != environment || right.environment_id != environment {
                return Err("Tracked diff spans another execution environment.".into());
            }
            // This reports patches already applied, so name a file outside the
            // workspace by its absolute path. Replay exports still refuse it.
            let name = |path| self.relative_workspace_path(path)
                .or_else(|| self.absolute_review_path(path))
                .ok_or_else(|| "Tracked diff includes an endpoint outside the workspace.".to_owned());
            let before = name(left)?;
            let after = name(right)?;
            remaining = remaining.checked_sub(diff.len()).and_then(|n| n.checked_sub(before.len()))
                .and_then(|n| n.checked_sub(after.len())).and_then(|n| n.checked_sub(32))
                .ok_or_else(too_large)?;
            files.push(serde_json::json!({"before":before, "after":after, "diff":diff}));
        }
        let snapshot = serde_json::json!({
            "scope":"tracked_patch_history", "current_source_verified":false,
            "environment_id":environment, "mutation_revision":self.mutation_revision,
            "unproven_command_revision":self.unproven_command_revision, "files":files,
        }).to_string();
        if snapshot.len() > max_bytes {
            return Err(too_large());
        }
        Ok(snapshot)
    }

    /// Machine replay is one executor-root-relative patch, never the UI's
    /// environment-prefixed aggregate. Selection of a partial environment set
    /// is explicit; omitted selection refuses rather than dropping edits.
    pub(crate) fn exact_export_diff(&self, selected: Option<&str>)
        -> Result<Option<(String, String)>, Vec<String>>
    {
        self.ensure_exact_diff(selected)?;
        let environments = self.rendered_diffs.keys().map(|(_, path)| path.environment_id.clone())
            .collect::<BTreeSet<_>>();
        let environment = match selected {
            Some(id) => id.to_string(),
            None if environments.len() > 1 => return Err(environments.into_iter()
                .map(|id| format!("environment {id}: select environment_id and save each environment separately")).collect()),
            None => match environments.into_iter().next() { Some(id) => id, None => return Ok(None) },
        };
        let mut diff = String::new();
        for (_, left) in self.rendered_diffs.keys().filter(|(_, path)| path.environment_id == environment) {
            let right = self.rename_destination(left).unwrap_or(left);
            let left_name = self.relative_workspace_path(left).ok_or_else(|| vec![self.display_path(left)])?;
            let right_name = self.relative_workspace_path(right).ok_or_else(|| vec![self.display_path(right)])?;
            if let Some(fragment) = self.render_diff_named(left, self.baseline_by_path.get(left),
                right, self.current_by_path.get(right), &left_name, &right_name) {
                diff.push_str(&fragment);
            }
        }
        Ok((!diff.is_empty()).then_some((environment, diff)))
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
        if (self.valid && self.unavailable_paths.is_empty()) || self.invalidation_reported {
            return None;
        }
        self.invalidation_reported = true;
        let status = if self.valid { "partial" } else { "unavailable" };
        let message = format!(
            "The turn diff is {status} because command effects or workspace changes could not be tracked exactly. First cause: {}. Recent causes (bounded): {}. Do not claim that no files changed without fresh workspace verification.",
            self.first_invalidation_cause
                .as_ref()
                .unwrap_or(&serde_json::Value::Null),
            serde_json::Value::Array(self.invalidation_causes.clone()),
        );
        self.pending_model_warning = Some(message.clone());
        Some(message)
    }

    /// Conservative preservation reminders without treating uncertainty as an edit.
    pub(crate) fn workflow_checkpoint_activity(&self) -> WorkflowCheckpointActivity {
        WorkflowCheckpointActivity {
            file_edits_observed: self.observed_patch_mutation,
            guidance_edits_observed: self
                .baseline_by_path
                .keys()
                .chain(self.current_by_path.keys())
                .any(|path| {
                    path.path.components().any(|component| {
                        component.as_os_str().to_str().is_some_and(|name| {
                            ["prompts", "templates"].iter()
                                .any(|candidate| name.eq_ignore_ascii_case(candidate))
                        })
                    }) || path.path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| {
                            ["md", "mdx", "rst", "txt"]
                                .iter()
                                .any(|candidate| extension.eq_ignore_ascii_case(candidate))
                        })
                }),
            effects_unverified: !self.valid
                || self.unproven_command_revision != 0
                || !self.unavailable_paths.is_empty(),
        }
    }

    /// The reported warning not yet delivered to the model, taken once.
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

    fn remove_origin(&mut self, path: &TrackedPath) -> Option<TrackedPath> {
        let origin = self.origin_by_current_path.remove(path)?;
        self.destination_by_origin.remove(&origin);
        Some(origin)
    }

    fn patch_preimage_fingerprints(
        &self,
        environment_id: &str,
        change: &AppliedPatchChange,
    ) -> serde_json::Value {
        use sha2::Digest;
        let describe = |path: &Path, incoming: Option<&str>| {
            let tracked = TrackedPath::new(environment_id, path);
            let expected = self
                .current_by_path
                .get(&tracked)
                .map(|value| value.content.as_str());
            let hash = |value: Option<&str>| {
                value.map(|text| hex::encode(sha2::Sha256::digest(text.as_bytes())))
            };
            serde_json::json!({
                "path": self.display_path(&tracked),
                "expected_sha256": hash(expected), "observed_sha256": hash(incoming),
            })
        };
        match &change.change {
            AppliedPatchFileChange::Add {
                overwritten_content,
                ..
            } => serde_json::json!([describe(&change.path, overwritten_content.as_deref())]),
            AppliedPatchFileChange::Delete { content } => {
                serde_json::json!([describe(&change.path, Some(content))])
            }
            AppliedPatchFileChange::Update {
                old_content,
                move_path,
                overwritten_move_content,
                ..
            } => {
                let mut paths = vec![describe(&change.path, Some(old_content))];
                if let Some(destination) = move_path {
                    paths.push(describe(destination, overwritten_move_content.as_deref()));
                }
                serde_json::Value::Array(paths)
            }
        }
    }

    fn patch_preimages_match(&self, environment_id: &str, change: &AppliedPatchChange) -> bool {
        let matches = |path: &Path, incoming: Option<&str>| {
            let path = TrackedPath::new(environment_id, path);
            // Endpoint metadata outlives a net-zero owned add/delete cycle.
            let known = self.native_patch_paths.contains_key(&path)
                || self.baseline_by_path.contains_key(&path)
                || self.current_by_path.contains_key(&path);
            !known
                || self
                    .current_by_path
                    .get(&path)
                    .map(|value| value.content.as_str())
                    == incoming
        };
        match &change.change {
            AppliedPatchFileChange::Add {
                overwritten_content,
                ..
            } => matches(&change.path, overwritten_content.as_deref()),
            AppliedPatchFileChange::Delete { content } => matches(&change.path, Some(content)),
            AppliedPatchFileChange::Update {
                old_content,
                move_path,
                overwritten_move_content,
                ..
            } => {
                matches(&change.path, Some(old_content))
                    && move_path
                        .as_ref()
                        .is_none_or(|path| matches(path, overwritten_move_content.as_deref()))
            }
        }
    }

    fn apply_change(&mut self, environment_id: &str, change: &AppliedPatchChange) {
        let source_path = TrackedPath::new(environment_id, change.path.as_path());
        match &change.change {
            AppliedPatchFileChange::Add {
                content,
                overwritten_content,
            } => self.apply_add(source_path, content, overwritten_content.as_deref()),
            AppliedPatchFileChange::Delete { content } => self.apply_delete(source_path, content),
            AppliedPatchFileChange::Update {
                move_path,
                old_content,
                overwritten_move_content,
                new_content,
            } => {
                let move_path = move_path
                    .as_deref()
                    .map(|path| TrackedPath::new(environment_id, path));
                self.apply_update(
                    source_path,
                    move_path,
                    old_content,
                    overwritten_move_content.as_deref(),
                    new_content,
                )
            }
        }
    }

    fn apply_add(&mut self, path: TrackedPath, content: &str, overwritten_content: Option<&str>) {
        self.remove_origin(&path);
        if !self.current_by_path.contains_key(&path)
            && !self.baseline_by_path.contains_key(&path)
            && let Some(overwritten_content) = overwritten_content
        {
            let overwritten_content = self.tracked_content(&path, overwritten_content);
            self.baseline_by_path
                .insert(path.clone(), overwritten_content);
        }
        let content = self.tracked_content(&path, content);
        self.current_by_path.insert(path, content);
    }

    fn apply_delete(&mut self, path: TrackedPath, content: &str) {
        if self.current_by_path.remove(&path).is_none()
            && !self.baseline_by_path.contains_key(&path)
        {
            let content = self.tracked_content(&path, content);
            self.baseline_by_path.insert(path.clone(), content);
        }
        self.remove_origin(&path);
    }

    fn apply_update(
        &mut self,
        source_path: TrackedPath,
        move_path: Option<TrackedPath>,
        old_content: &str,
        overwritten_move_content: Option<&str>,
        new_content: &str,
    ) {
        if !self.current_by_path.contains_key(&source_path)
            && !self.baseline_by_path.contains_key(&source_path)
        {
            let old_content = self.tracked_content(&source_path, old_content);
            self.baseline_by_path
                .insert(source_path.clone(), old_content);
        }

        match move_path {
            Some(dest_path) => {
                if !self.current_by_path.contains_key(&dest_path)
                    && !self.baseline_by_path.contains_key(&dest_path)
                    && let Some(overwritten_move_content) = overwritten_move_content
                {
                    let overwritten_move_content =
                        self.tracked_content(&dest_path, overwritten_move_content);
                    self.baseline_by_path
                        .insert(dest_path.clone(), overwritten_move_content);
                }
                let origin = self
                    .remove_origin(&source_path)
                    .unwrap_or_else(|| source_path.clone());
                self.current_by_path.remove(&source_path);
                let new_content = self.tracked_content(&dest_path, new_content);
                self.current_by_path.insert(dest_path.clone(), new_content);
                self.remove_origin(&dest_path);
                if dest_path != origin {
                    self.destination_by_origin
                        .insert(origin.clone(), dest_path.clone());
                    self.origin_by_current_path.insert(dest_path, origin);
                }
            }
            None => {
                let new_content = self.tracked_content(&source_path, new_content);
                self.current_by_path.insert(source_path, new_content);
            }
        }
    }

    fn tracked_content(&mut self, path: &TrackedPath, content: &str) -> TrackedContent {
        let mode = self
            .current_by_path
            .get(path)
            .and_then(|tracked| tracked.mode.clone())
            .or_else(|| {
                self.baseline_by_path
                    .get(path)
                    .and_then(|tracked| tracked.mode.clone())
            })
            .or_else(|| self.file_mode(path).map(str::to_owned));
        TrackedContent {
            content: content.to_string(),
            mode,
            blob_oid: OnceCell::new(),
        }
    }

    fn rename_destination(&self, origin: &TrackedPath) -> Option<&TrackedPath> {
        let destination = self.destination_by_origin.get(origin)?;
        (!self.current_by_path.contains_key(origin)
            && self.current_by_path.contains_key(destination)
            && self.baseline_by_path.contains_key(origin)
            && !self.baseline_by_path.contains_key(destination))
        .then_some(destination)
    }

    fn render_diff(
        &self,
        left_path: &TrackedPath,
        left_content: Option<&TrackedContent>,
        right_path: &TrackedPath,
        right_content: Option<&TrackedContent>,
    ) -> Option<String> {
        self.render_diff_named(left_path, left_content, right_path, right_content,
            &self.display_path(left_path), &self.display_path(right_path))
    }

    fn render_diff_named(
        &self,
        left_path: &TrackedPath,
        left_content: Option<&TrackedContent>,
        right_path: &TrackedPath,
        right_content: Option<&TrackedContent>,
        left_display: &str,
        right_display: &str,
    ) -> Option<String> {
        let left_text = left_content.map(|content| content.content.as_str());
        let right_text = right_content.map(|content| content.content.as_str());
        if left_text == right_text && (left_path == right_path || left_text.is_none()) {
            return None;
        }

        let left_header = git_quote_path(&format!("a/{left_display}"));
        let right_header = git_quote_path(&format!("b/{right_display}"));
        if left_text == right_text {
            // A content-preserving move still changes the workspace. Include
            // Git's rename metadata so exact exports can replay it.
            return Some(format!(
                "diff --git {left_header} {right_header}\nsimilarity index 100%\nrename from {}\nrename to {}\n",
                git_quote_path(left_display), git_quote_path(right_display)
            ));
        }
        let left_oid = left_content.map_or(ZERO_OID, |content| {
            content
                .blob_oid
                .get_or_init(|| git_blob_oid(content.content.as_bytes()))
                .as_str()
        });
        let right_oid = right_content.map_or(ZERO_OID, |content| {
            content
                .blob_oid
                .get_or_init(|| git_blob_oid(content.content.as_bytes()))
                .as_str()
        });
        let mut diff = format!("diff --git {left_header} {right_header}\n");
        match (left_content, right_content) {
            (None, Some(_)) => {
                if let Some(mode) = right_content
                    .and_then(|content| content.mode.as_deref())
                    .or_else(|| self.file_mode(right_path))
                {
                    let _ = writeln!(diff, "new file mode {mode}");
                }
            }
            (Some(_), None) => {
                if let Some(mode) = left_content
                    .and_then(|content| content.mode.as_deref())
                    .or_else(|| self.file_mode(left_path))
                {
                    let _ = writeln!(diff, "deleted file mode {mode}");
                }
            }
            (Some(_), Some(_)) => {}
            (None, None) => return None,
        }

        let _ = writeln!(diff, "index {left_oid}..{right_oid}");

        let old_header = if left_text.is_some() {
            left_header
        } else {
            DEV_NULL.to_string()
        };
        let new_header = if right_text.is_some() {
            right_header
        } else {
            DEV_NULL.to_string()
        };

        let mut config = similar::TextDiff::configure();
        config.timeout(DIFF_TIMEOUT);
        // Git records are LF-framed. Bare CR is payload, not a line separator.
        let old_lines = left_text.unwrap_or("").split_inclusive('\n').collect::<Vec<_>>();
        let new_lines = right_text.unwrap_or("").split_inclusive('\n').collect::<Vec<_>>();
        let changes = config.diff_slices(&old_lines, &new_lines);
        let _ = writeln!(diff, "--- {old_header}\n+++ {new_header}");
        for group in changes.grouped_ops(3) {
            let first = group.first()?;
            let last = group.last()?;
            let old = first.old_range().start..last.old_range().end;
            let new = first.new_range().start..last.new_range().end;
            let _ = writeln!(diff, "@@ -{} +{} @@", git_hunk_range(old), git_hunk_range(new));
            for op in group {
                for change in changes.iter_changes(&op) {
                    diff.push(match change.tag() {
                        similar::ChangeTag::Equal => ' ',
                        similar::ChangeTag::Delete => '-',
                        similar::ChangeTag::Insert => '+',
                    });
                    let line = change.value();
                    diff.push_str(line);
                    if !line.ends_with('\n') {
                        diff.push_str("\n\\ No newline at end of file\n");
                    }
                }
            }
        }
        Some(diff)
    }

    fn file_mode(&self, path: &TrackedPath) -> Option<&str> {
        // A recreated pathname or a later index entry cannot supply the mode
        // of historical content. Only mutation receipts own this metadata.
        self.patch_modes.get(path).map(String::as_str)
    }



    fn display_path(&self, path: &TrackedPath) -> String {
        let display = self.relative_workspace_path(path).unwrap_or_else(|| {
            self.native_patch_paths
                .get(path)
                .and_then(Option::as_ref)
                .map_or(path.path.as_path(), |native| native.as_path())
                .to_string_lossy()
                .into_owned()
        });
        if self.display_roots_by_environment.len() > 1 && !path.environment_id.is_empty() {
            format!("{}/{display}", path.environment_id)
        } else {
            display
        }
    }

    /// Review display only; never a replay target. None when no exact absolute
    /// text form is known.
    fn absolute_review_path(&self, path: &TrackedPath) -> Option<String> {
        let native = match self.native_patch_paths.get(path) {
            Some(native) => native.as_ref()?.as_path(),
            None if path.path.is_absolute() => path.path.as_path(),
            None => return None,
        };
        let text = native.to_str()?;
        Some(if cfg!(windows) { text.replace('\\', "/") } else { text.to_string() })
    }

    fn relative_workspace_path(&self, path: &TrackedPath) -> Option<String> {
        let relative = if let Some(native) = self.native_patch_paths.get(path)
            && let Some(cwd) = self.native_patch_cwds.get(&path.environment_id)
        {
            native.as_ref()?.as_path().strip_prefix(cwd.as_path()).ok()?
        } else {
            match self.display_roots_by_environment.get(&path.environment_id) {
                Some(root) => path.path.strip_prefix(root).ok()?,
                None if path.path.is_relative() => &path.path,
                None => return None,
            }
        };
        let text = relative.to_str()?;
        let relative = if cfg!(windows) {
            text.replace('\\', "/")
        } else {
            text.to_string()
        };
        // Never save an absolute or parent-traversing machine replay target.
        if relative.split('/').any(|part| part.is_empty() || part == "." || part == "..") {
            return None;
        }
        Some(relative)
    }
}

fn git_quote_path(path: &str) -> String {
    if !path.bytes().any(|byte| !(32..127).contains(&byte) || matches!(byte, b'"' | b'\\')) {
        return path.to_string();
    }
    let mut quoted = String::from("\"");
    for byte in path.bytes() {
        match byte {
            b'"' => quoted.push_str("\\\""),
            b'\\' => quoted.push_str("\\\\"),
            b'\t' => quoted.push_str("\\t"),
            b'\n' => quoted.push_str("\\n"),
            b'\r' => quoted.push_str("\\r"),
            32..=126 => quoted.push(char::from(byte)),
            _ => { let _ = write!(quoted, "\\{byte:03o}"); }
        }
    }
    quoted.push('"');
    quoted
}

fn git_hunk_range(range: std::ops::Range<usize>) -> String {
    match range.len() {
        0 => format!("{},0", range.start),
        1 => (range.start + 1).to_string(),
        len => format!("{},{}", range.start + 1, len),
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

fn git_blob_oid(data: &[u8]) -> String {
    hex::encode(git_blob_sha1_hex_bytes(data))
}

/// Compute the Git SHA-1 blob object ID for the given content (bytes).
fn git_blob_sha1_hex_bytes(data: &[u8]) -> Output<sha1::Sha1> {
    let header = format!("blob {}\0", data.len());
    use sha1::Digest;
    let mut hasher = sha1::Sha1::new();
    hasher.update(header.as_bytes());
    hasher.update(data);
    hasher.finalize()
}

