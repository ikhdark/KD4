//! Owns finding the managed build that a second, equal build call waits for instead of starting.

use super::super::UnifiedExecProcessManager;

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

    /// The uncollected build with the same command, inputs and environment.
    pub(crate) async fn equal_managed_build(
        &self,
        key: &ManagedBuildWaitKey,
    ) -> Option<(u32, uuid::Uuid)> {
        let store = self.process_store.lock().await;
        store.processes.values().filter_map(|entry| {
            let (owner_key, timed_out) = entry.managed_build_wait.as_ref()?;
            // The store retains the handle after OS exit until the ordinary
            // collector has consumed the unread output. Never use exit alone.
            (*timed_out && owner_key == key)
                .then(|| (entry.process_id, entry.process.incarnation()))
        }).min_by_key(|(id, _)| *id)
    }
}
