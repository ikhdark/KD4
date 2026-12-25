//! Owns execute-result claims in submission order.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use codex_code_mode_protocol::host::RequestId;
use tokio::sync::Notify;

/// Execute-result claims in caller submission order. Only IDs backed by a
/// tracker obligation can enter the queue; tracker retirement revokes even a
/// claim that is already queued. Each eligible ID is charged to a tracker
/// operation, and stale submissions never consume capacity.
#[derive(Default)]
pub(in crate::remote_session::connection) struct ExecuteClaims {
    state: Mutex<ExecuteClaimState>,
    ready: Notify,
}

#[derive(Default)]
pub(super) struct ExecuteClaimState {
    closed: bool,
    // Whether each eligible request ID has already been queued.
    live: HashMap<RequestId, bool>,
    queued: VecDeque<RequestId>,
}

impl ExecuteClaims {
    pub(super) fn state(&self) -> MutexGuard<'_, ExecuteClaimState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn register(&self, id: RequestId) {
        let replaced = self.state().live.insert(id, false);
        debug_assert!(replaced.is_none());
    }

    pub(in crate::remote_session::connection) fn submit(&self, id: RequestId) -> bool {
        let mut state = self.state();
        if state.closed {
            return false;
        }
        let Some(queued) = state.live.get_mut(&id) else {
            // Shutdown can retire the row before the caller sees the result.
            // Such a claim was already a no-op in the driver.
            return true;
        };
        if !*queued {
            *queued = true;
            state.queued.push_back(id);
            drop(state);
            self.ready.notify_one();
        }
        true
    }

    pub(super) fn retire(&self, id: RequestId) {
        let mut state = self.state();
        if state.live.remove(&id) == Some(true) {
            state.queued.retain(|queued| *queued != id);
        }
    }

    pub(super) fn retire_many(&self, ids: impl IntoIterator<Item = RequestId>) {
        let mut state = self.state();
        let mut queued_removed = false;
        for id in ids {
            queued_removed |= state.live.remove(&id) == Some(true);
        }
        if queued_removed {
            let ExecuteClaimState { queued, live, .. } = &mut *state;
            queued.retain(|id| live.contains_key(id));
        }
    }

    pub(super) async fn recv(&self) -> RequestId {
        loop {
            {
                let mut state = self.state();
                if let Some(id) = state.queued.pop_front() {
                    state.live.remove(&id);
                    return id;
                }
            }
            // The single receiver rechecks the queue after a wake; notify_one
            // also keeps a permit for a submission before it starts waiting.
            self.ready.notified().await;
        }
    }

    pub(super) fn close(&self) {
        let mut state = self.state();
        state.closed = true;
        state.live.clear();
        state.queued.clear();
    }
}
