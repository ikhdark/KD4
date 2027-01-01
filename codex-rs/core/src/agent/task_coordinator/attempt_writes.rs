//! Map native patch outcomes to the exact endpoints admitted for one attempt.

use codex_agent_task_store::AttemptId;
use codex_agent_task_store::MutationEventId;
use codex_agent_task_store::StoreResult;
use codex_apply_patch::AppliedPatchDelta;
use codex_utils_path_uri::PathUri;
use std::collections::BTreeMap;
use std::collections::HashMap;

use super::AgentTaskCoordinator;

impl AgentTaskCoordinator {
    pub(crate) async fn begin_attempt_patch(&self, attempt_id: AttemptId) -> StoreResult<MutationEventId> {
        self.required_store()?.begin_attempt_patch(attempt_id).await
    }

    pub(crate) async fn record_attempt_writes(
        &self,
        attempt_id: AttemptId,
        patch_id: MutationEventId,
        admitted: HashMap<PathUri, String>,
        delta: &AppliedPatchDelta,
    ) -> StoreResult<()> {
        let mut exact = delta.is_exact() && !delta.has_cleanup();
        let mut written = BTreeMap::new();
        for change in delta.changes() {
            for endpoint in change.endpoints().source_first() {
                // An occupied move destination already containing identical
                // bytes was not written. The source deletion still counts.
                let hash = if endpoint.after.is_some() {
                    let Some(receipt) = &change.write_receipt else { continue };
                    Some(receipt.sha256.clone())
                } else {
                    None
                };
                match endpoint.uri.and_then(|uri| admitted.get(uri)) {
                    Some(path) => { written.insert(path.clone(), hash); }
                    None => exact = false,
                }
            }
        }
        self.required_store()?.settle_attempt_patch(attempt_id, patch_id, written, exact).await
    }
}
