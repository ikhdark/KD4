//! Session totals are evidence of prior publications, not continuity,
//! ownership, or a reason to discount a new turn's progress.
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use codex_apply_patch::AppliedPatchDelta;

use super::TrackedPath;
use super::TurnDiffTracker;

#[derive(Clone, Default)]
pub(crate) struct SessionEditHistory(Arc<Mutex<HashMap<TrackedPath, Publication>>>);

#[derive(Default, serde::Serialize)]
pub(super) struct Publication {
    session_writes: usize,
    operation_id: Option<String>,
    sha256: Option<String>,
    #[serde(skip)]
    warned: bool,
}

#[derive(Default)]
pub(in crate::turn_diff_tracker) struct EditHistory {
    session: SessionEditHistory,
    last_this_turn: HashMap<TrackedPath, u64>,
}

impl EditHistory {
    pub(super) fn files(&self) -> std::sync::MutexGuard<'_, HashMap<TrackedPath, Publication>> {
        self.session.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn warned(&self, pending: &[(TrackedPath, String)]) {
        let mut files = self.files();
        for (path, _) in pending {
            if let Some(file) = files.get_mut(path) {
                file.warned = true;
            }
        }
    }
}

impl TurnDiffTracker {
    pub(crate) fn with_edit_history(mut self, session: SessionEditHistory) -> Self {
        self.edit_history.session = session;
        self
    }

    /// Count exact publications even after an unrelated diff invalidation.
    /// Each changed endpoint counts once, including moves and known deletions.
    pub(in crate::turn_diff_tracker) fn record_edit_history(
        &mut self,
        environment: &str,
        delta: &AppliedPatchDelta,
        call_id: Option<&str>,
    ) {
        if !delta.is_exact() || delta.is_empty() {
            return;
        }
        let history = &mut self.edit_history;
        for change in delta.changes() {
            for endpoint in change.endpoints().source_first() {
                if endpoint.before == endpoint.after {
                    continue;
                }
                let uri = delta.endpoint_uri(endpoint.path).map(|uri| uri.to_path_buf());
                let path = TrackedPath::new(environment, uri.as_deref().unwrap_or(endpoint.path));
                let previous = history.last_this_turn.insert(path.clone(), self.next_owned_operation);
                let mut files = history.files();
                let file = files.entry(path).or_default();
                if previous != Some(self.next_owned_operation) {
                    file.session_writes = file.session_writes.saturating_add(1);
                }
                file.operation_id = call_id.map(str::to_owned);
                file.sha256 = endpoint.after.and_then(|_| {
                    change.write_receipt.as_ref().map(|receipt| receipt.sha256.clone())
                });
            }
        }
    }

    /// Report only warned paths touched this turn, retaining their session
    /// totals across changes in instructions and overlap-streak resets.
    pub(crate) fn review_notices(&self) -> Vec<String> {
        let files = self.edit_history.files();
        let mut notices = self.edit_history.last_this_turn.keys().filter_map(|path| {
            let file = files.get(path).filter(|file| file.warned)?;
            let name = self.display_path(path);
            Some(format!("Repeated-edit warning: {name:?} ({} committed writes this session).", file.session_writes))
        }).collect::<Vec<_>>();
        notices.sort_unstable();
        notices
    }
}
