//! Owns the diff preview shown for approval of a file update.

use std::sync::Arc;

use similar::TextDiff;

use super::error::ApplyPatchError;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct AppliedPatch {
    pub(crate) original_contents: Arc<str>,
    pub(crate) new_contents: Arc<str>,
    /// What had changed since the revision that the patch names, if the two were merged.
    pub(crate) merged_with: Option<Arc<str>>,
}

/// Intended result of a file update for apply_patch.
#[derive(Debug, Eq, PartialEq)]
pub struct ApplyPatchFileUpdate {
    pub(crate) unified_diff: String,
    pub(crate) content: Arc<str>,
}

fn large_approval_diff(before: &str, after: &str) -> bool {
    before.len().saturating_add(after.len()) >= 256 * 1024
}

/// Render the one-line-context preview for approval, not committed-line diagnostics.
pub fn approval_diff(before: &str, after: &str) -> String {
    let mut config = TextDiff::configure();
    if large_approval_diff(before, after) {
        // Bound search, not formatting: a timeout produces a coarser but
        // complete edit script retaining every displaced and new byte.
        config.timeout(std::time::Duration::from_millis(100));
    }
    config.diff_lines(before, after).unified_diff().context_radius(1).to_string()
}

impl AppliedPatch {
    /// Renders an already derived update without reading its source again.
    pub(super) async fn into_file_update(self) -> std::result::Result<ApplyPatchFileUpdate, ApplyPatchError> {
        // Small previews retain their existing algorithm and avoid a worker
        // handoff. Large comparisons must not monopolize an async polling
        // thread or multiply CPU/memory pressure across concurrent patches.
        static RENDER_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        if !large_approval_diff(&self.original_contents, &self.new_contents) {
            return Ok(self.render_file_update());
        }
        let permit = RENDER_SLOTS.acquire().await.map_err(|error| {
            ApplyPatchError::ComputeReplacements(format!("patch preview unavailable: {error}"))
        })?;
        tokio::task::spawn_blocking(move || {
            // Cancellation of the waiter must not free a CPU slot while its
            // read-only renderer is still running. No filesystem work is done
            // here; all source identity checks and mutation stay with callers.
            let _permit = permit;
            self.render_file_update()
        })
        .await
        .map_err(|error| {
            ApplyPatchError::ComputeReplacements(format!("patch preview failed: {error}"))
        })
    }

    fn render_file_update(self) -> ApplyPatchFileUpdate {
        ApplyPatchFileUpdate {
            unified_diff: approval_diff(&self.original_contents, &self.new_contents),
            content: self.new_contents,
        }
    }
}
