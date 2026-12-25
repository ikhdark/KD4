use std::collections::BTreeSet;

use codex_apply_patch::AppliedPatchDelta;
use codex_apply_patch::AppliedPatchFileChange;

use super::TurnDiffTracker;

const DIFF_PARTIAL: &str =
    "Tracked diff is partial or unavailable; review individual patch receipts and current files.";
const DIFF_TOO_LARGE: &str =
    "Tracked diff exceeds the snapshot limit; review individual patch receipts.";

pub(super) struct OwnedPatchOperation {
    sequence: u64,
    environment_id: String,
    call_id: Option<String>,
    agent_id: Option<String>,
    delta: AppliedPatchDelta,
    retained_bytes: usize,
}

impl TurnDiffTracker {
    pub(super) fn retain_owned_operation(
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

    /// The first preimage of this endpoint in a retained operation. Distinguish
    /// eviction or an unknown alias from a known file creation.
    pub(super) fn prior_patch_input(
        &self,
        sequence: u64,
        path: &super::TrackedPath,
    ) -> Option<Option<&str>> {
        let operation = self.owned_operations.iter().rev().find(|op| {
            op.sequence == sequence && op.environment_id == path.environment_id
        })?;
        let applied = operation.delta.changes().iter().find(|entry| {
            let spelling = super::TrackedPath::new(&operation.environment_id, &entry.path);
            self.endpoint_by_spelling.get(&spelling).unwrap_or(&spelling) == path
        })?;
        match &applied.change {
            AppliedPatchFileChange::Add { overwritten_content, .. } => Some(overwritten_content.as_deref()),
            AppliedPatchFileChange::Update { old_content, move_path: None, .. } => Some(Some(old_content)),
            _ => None,
        }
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
            DIFF_PARTIAL.to_owned()
        })?;
        let too_large = || DIFF_TOO_LARGE.to_owned();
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
                .map(|id| format!("environment {id}: a single replay patch cannot span execution environments")).collect()),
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
}
