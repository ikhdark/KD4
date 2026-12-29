//! What the tracked patches of a turn were: retained operations and the review snapshot.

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
    delta: AppliedPatchDelta,
    retained_bytes: usize,
}

impl TurnDiffTracker {
    pub(super) fn retain_owned_operation(&mut self, delta: &AppliedPatchDelta) {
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
            return;
        }
        while self.owned_operations.len() >= MAX_OPERATIONS
            || self.owned_operation_bytes.saturating_add(bytes) > MAX_BYTES
        {
            let Some(oldest) = self.owned_operations.pop_front() else {
                break;
            };
            self.owned_operation_bytes -= oldest.retained_bytes;
        }
        self.owned_operation_bytes += bytes;
        self.owned_operations.push_back(OwnedPatchOperation {
            sequence: self.next_owned_operation,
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
        let operation = self.owned_operations.iter().rev().find(|op| op.sequence == sequence)?;
        let applied = operation.delta.changes().iter().find(|entry| {
            let spelling = super::TrackedPath::new(&entry.path);
            self.endpoint_by_spelling.get(&spelling).unwrap_or(&spelling) == path
        })?;
        match &applied.change {
            AppliedPatchFileChange::Add { overwritten_content, .. } => Some(overwritten_content.as_deref()),
            AppliedPatchFileChange::Update { old_content, move_path: None, .. } => Some(Some(old_content)),
            _ => None,
        }
    }

    /// Errs with the display paths whose changes it cannot diff. An empty list
    /// means command effects invalidated the whole diff.
    fn ensure_exact_diff(&self) -> Result<(), Vec<String>> {
        if !self.valid {
            return Err(Vec::new());
        }
        let unavailable: Vec<_> = self.unavailable_paths.iter()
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
                content.mode.is_none()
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
    /// snapshot. Never drain UI deltas.
    pub(crate) fn review_snapshot(&self, max_bytes: usize) -> Result<String, String> {
        self.ensure_exact_diff().map_err(|_| {
            DIFF_PARTIAL.to_owned()
        })?;
        let too_large = || DIFF_TOO_LARGE.to_owned();
        let mut files = Vec::new();
        let mut remaining = max_bytes;
        for ((_, left), diff) in &self.rendered_diffs {
            let right = self.rename_destination(left).unwrap_or(left);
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
            "mutation_revision":self.mutation_revision,
            "unproven_command_revision":self.unproven_command_revision, "files":files,
        }).to_string();
        if snapshot.len() > max_bytes {
            return Err(too_large());
        }
        Ok(snapshot)
    }
}
