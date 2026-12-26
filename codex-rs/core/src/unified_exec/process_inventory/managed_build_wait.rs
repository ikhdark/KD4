//! Owns refusing a second managed build while the first one's wait has expired.

use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_protocol::tool_failure::ToolOperationHandle;
use super::super::UnifiedExecProcessManager;

const BUILD_WAIT_EXPIRED: &str =
    "This request already owns a matching managed build whose collection wait expired. No replacement was started; collect the original handle.";
const RESUME_BUILD_WAIT: &str =
    "Pass the matching live_operations entry's arguments unchanged to manage_process. Keep the original await_command observations; do not restart the build.";

// The process manager supplies thread ownership; the turn's request id
// remains stable across its Code Mode cells without joining unrelated turns.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ManagedBuildWaitKey {
    pub request_id: String,
    pub environment_owner: String,
    pub fingerprint: String,
}

impl UnifiedExecProcessManager {
    /// Arm only a handle issued to this request by its thread's process
    /// manager. A later cell can arm it without polling or draining it.
    pub(crate) async fn record_managed_build_wait_timeout(
        &self,
        request_id: &str,
        process_id: u32,
        incarnation: uuid::Uuid,
    ) -> bool {
        let mut store = self.process_store.lock().await;
        let Some(entry) = store.processes.get_mut(&process_id) else {
            return false;
        };
        if entry.process.incarnation() != incarnation || entry.initial_exec_command_active.load(
            std::sync::atomic::Ordering::Acquire,
        ) {
            return false;
        }
        match &mut entry.managed_build_wait {
            Some((key, timed_out)) if key.request_id == request_id => {
                *timed_out = true;
                true
            }
            _ => false,
        }
    }

    pub(crate) async fn managed_build_wait_refusal(
        &self,
        key: &ManagedBuildWaitKey,
    ) -> Option<ToolFailure> {
        let store = self.process_store.lock().await;
        let mut handles = store.processes.values().filter_map(|entry| {
            let (owner_key, timed_out) = entry.managed_build_wait.as_ref()?;
            // The store retains the handle after OS exit until the ordinary
            // collector has consumed the unread output. Never use exit alone.
            (*timed_out && owner_key == key)
                .then(|| (entry.process_id, entry.process.incarnation()))
        }).collect::<Vec<_>>();
        drop(store);
        if handles.is_empty() {
            return None;
        }
        handles.sort_unstable_by_key(|(id, _)| *id);
        let mut failure = ToolFailure::no_effects(
            ToolFailureCode::RequiredOperationBlocked,
            BUILD_WAIT_EXPIRED,
        );
        failure.live_operations = handles.into_iter().map(|(session_id, incarnation)| {
            ToolOperationHandle::process_collection(session_id, incarnation)
        }).collect();
        failure.safe_next_actions = vec![
            RESUME_BUILD_WAIT.into(),
        ];
        Some(failure)
    }
}
