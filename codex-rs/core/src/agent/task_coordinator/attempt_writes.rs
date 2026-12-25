//! Owns the complete list of paths an attempt's own patches wrote.

use codex_agent_task_store::AttemptId;

use super::AgentTaskCoordinator;

impl AgentTaskCoordinator {
    /// Start only for a newly committed local attempt, before publishing its binding.
    pub(super) fn start_attempt_writes(&self, attempt_id: AttemptId) {
        self.bindings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .attempt_writes
            .entry(attempt_id)
            .or_default();
    }

    /// Record paths a patch of this attempt wrote. Ignored for an attempt this
    /// process did not admit: a partial ledger must not look complete.
    pub(crate) fn record_attempt_writes(&self, attempt_id: AttemptId, paths: Vec<String>) {
        if let Some(written) = self
            .bindings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .attempt_writes
            .get_mut(&attempt_id)
        {
            written.extend(paths);
        }
    }

    /// The attempt's own patched paths, or `None` when they are not fully known.
    pub(crate) fn attempt_written_paths(&self, attempt_id: AttemptId) -> Option<Vec<String>> {
        self.bindings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .attempt_writes
            .get(&attempt_id)
            .map(|written| written.iter().cloned().collect())
    }

    pub(crate) fn forget_attempt_writes(&self, attempt_id: AttemptId) {
        self.bindings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .attempt_writes
            .remove(&attempt_id);
    }
}
