//! Owns local queue capabilities, retirement and wake coordination.

use super::ThreadQueueRequestProcessor;
use crate::request_processors::Arc;
use crate::request_processors::ConnectionId;
use crate::request_processors::ThreadId;
use indexmap::IndexSet;
use tokio_util::sync::CancellationToken;
use indexmap::IndexMap;
use super::super::ConnectionRequestId;
use super::super::HashMap;

impl QueueOrigins {
    pub(super) fn begin_kick_wait(
        &mut self,
        id: ThreadId,
        target: QueueKickTarget,
    ) -> Option<(Arc<CancellationToken>, QueueKickTarget)> {
        if !self.submissions.contains_key(&id) || self.pause_fences.contains_key(&id) {
            return None;
        }
        if let Some(kick) = self.kick_waiters.get_mut(&id) {
            // Head changes are registered in admission order. Keep the latest
            // one, but never narrow a pending add or completion wake.
            if !matches!(kick.requested, Some(QueueKickTarget::Current)) {
                kick.requested = Some(target);
            }
            return None;
        }
        let cancel = Arc::new(CancellationToken::new());
        self.kick_waiters.insert(id, QueueKick { cancel: Arc::clone(&cancel), requested: None });
        Some((cancel, target))
    }

    pub(super) fn finish_kick_attempt(
        &mut self,
        id: ThreadId,
        cancel: &Arc<CancellationToken>,
    ) -> Option<QueueKickTarget> {
        if let Some(kick) = self.kick_waiters.get_mut(&id)
            && Arc::ptr_eq(&kick.cancel, cancel)
        {
            if let Some(target) = kick.requested.take() {
                return Some(target);
            }
            self.kick_waiters.remove(&id);
        }
        None
    }

    pub(super) fn cancel_kick_wait(&mut self, id: ThreadId) {
        if let Some(kick) = self.kick_waiters.remove(&id) {
            kick.cancel.cancel();
        }
    }

    fn insert(&mut self, id: ThreadId, submission_id: String, origin: QueueOrigin) -> bool {
        if self.retiring.contains_key(&id) {
            return false;
        }
        let connection_id = origin.request_id.connection_id;
        let previous = self
            .submissions
            .entry(id)
            .or_default()
            .insert(submission_id.clone(), origin);
        if let Some(previous) = previous {
            let previous_connection_id = previous.request_id.connection_id;
            if previous_connection_id == connection_id {
                // The capability was refreshed, but its membership did not move.
                return true;
            }
            self.unindex(previous_connection_id, id, &submission_id);
        }
        self.by_connection
            .entry(connection_id)
            .or_default()
            .entry(id)
            .or_default()
            .insert(submission_id);
        true
    }

    fn unindex(&mut self, connection_id: ConnectionId, id: ThreadId, submission_id: &str) {
        let Some(threads) = self.by_connection.get_mut(&connection_id) else {
            return;
        };
        if let Some(submission_ids) = threads.get_mut(&id) {
            submission_ids.swap_remove(submission_id);
            if submission_ids.is_empty() {
                threads.swap_remove(&id);
            }
        }
        if threads.is_empty() {
            self.by_connection.remove(&connection_id);
        }
    }

    fn remove(&mut self, id: ThreadId, submission_id: &str) {
        let Some(submissions) = self.submissions.get_mut(&id) else {
            return;
        };
        let Some(origin) = submissions.remove(submission_id) else {
            return;
        };
        if submissions.is_empty() {
            self.submissions.remove(&id);
            self.cancel_kick_wait(id);
        }
        self.unindex(origin.request_id.connection_id, id, submission_id);
    }

    pub(super) fn clear_thread(&mut self, id: ThreadId) -> bool {
        self.cancel_kick_wait(id);
        let Some(submissions) = self.submissions.remove(&id) else {
            return false;
        };
        for (submission_id, origin) in submissions {
            self.unindex(origin.request_id.connection_id, id, &submission_id);
        }
        true
    }

    pub(super) fn finish_retirement(&mut self, id: ThreadId) {
        if let Some(retirement) = self.retiring.remove(&id) {
            self.clear_thread(id);
            if retirement == QueueRetirement::Deleted {
                self.refused_starts.remove(&id);
            }
        }
    }

    fn retire_thread_connection(&mut self, id: ThreadId, connection_id: ConnectionId) -> bool {
        let Some(threads) = self.by_connection.get_mut(&connection_id) else {
            return false;
        };
        let Some(submission_ids) = threads.swap_remove(&id) else {
            return false;
        };
        if threads.is_empty() {
            self.by_connection.remove(&connection_id);
        }
        self.remove_indexed_submissions(id, submission_ids);
        true
    }

    fn retire_connection(&mut self, connection_id: ConnectionId) -> Vec<ThreadId> {
        let mut changed = Vec::new();
        if let Some(threads) = self.by_connection.remove(&connection_id) {
            for (id, submission_ids) in threads {
                self.remove_indexed_submissions(id, submission_ids);
                changed.push(id);
            }
        }
        changed
    }

    // The corresponding reverse bucket has already been detached.
    fn remove_indexed_submissions(&mut self, id: ThreadId, submission_ids: IndexSet<String>) {
        if let Some(submissions) = self.submissions.get_mut(&id) {
            for submission_id in submission_ids {
                submissions.remove(&submission_id);
            }
            if submissions.is_empty() {
                self.submissions.remove(&id);
                self.cancel_kick_wait(id);
            }
        }
    }
}

// Keep the explicit starter indexed for disconnect, retirement and early
// input events, without lending its capability to an automatic start. The
// prior submission origin remains independently revocable until admission.
pub(super) struct ManualStartOrigin<'a> {
    processor: &'a ThreadQueueRequestProcessor,
    id: ThreadId,
    key: String,
}

impl ManualStartOrigin<'_> {
    pub(super) fn commit(self, submission_id: &str) {
        let mut origins = self.processor.origins.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let origin = origins.submissions.get(&self.id).and_then(|entries| entries.get(&self.key)).cloned();
        if let Some(origin) = origin {
            origins.insert(self.id, submission_id.to_owned(), origin);
        } else {
            // The explicit owner retired during submission. Recovery must
            // not resume the queue on the old owner's behalf.
            origins.remove(self.id, submission_id);
        }
    }
}

impl Drop for ManualStartOrigin<'_> {
    fn drop(&mut self) {
        self.processor.remove_origin(self.id, &self.key);
    }
}

impl ThreadQueueRequestProcessor {
    pub(super) async fn reserve_manual_origin(
        &self,
        id: ThreadId,
        submission_id: &str,
        origin: QueueOrigin,
    ) -> Option<ManualStartOrigin<'_>> {
        // Submission IDs are UUIDs; this key is never a runnable entry.
        let key = format!("start:{submission_id}");
        if !self.insert_origin(id, key.clone(), origin).await {
            return None;
        }
        Some(ManualStartOrigin { processor: self, id, key })
    }

    pub(super) fn origin(&self, id: ThreadId, submission_id: &str) -> Option<QueueOrigin> {
        self.origins.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .submissions.get(&id)?.get(submission_id).cloned()
    }

    pub(super) async fn insert_origin(&self, id: ThreadId, submission_id: String, origin: QueueOrigin) -> bool {
        self.thread_state_manager
            .with_live_connection(origin.request_id.connection_id, || {
                self.origins
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(id, submission_id, origin)
            })
            .await
            == Some(true)
    }

    pub(super) fn remove_origin(&self, id: ThreadId, submission_id: &str) {
        self.origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id, submission_id);
    }

    pub(super) fn has_origins(&self, id: ThreadId) -> bool {
        self.origins.lock().unwrap_or_else(std::sync::PoisonError::into_inner).submissions.contains_key(&id)
    }

    pub(super) async fn manual_only_submission_ids(&self, id: ThreadId, queue: &super::Queue) -> Vec<String> {
        let connections = self.thread_state_manager.subscribed_connection_ids(id).await;
        let origins = self.origins.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let submissions = origins.submissions.get(&id);
        queue.submissions.iter()
            .filter(|item| queue.manual_only.contains(&item.id)
                || submissions.and_then(|entries| entries.get(&item.id))
                .is_none_or(|origin| !connections.contains(&origin.request_id.connection_id)))
            .map(|item| item.id.clone())
            .collect()
    }

    pub(in crate::request_processors) async fn retire_thread_connection(&self, id: ThreadId, connection_id: ConnectionId) {
        let _guard = self.lock(id).await.ok();
        let changed = self.origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retire_thread_connection(id, connection_id);
        if changed {
            self.origins_changed(vec![id]);
        }
    }

    pub(in crate::request_processors) async fn retire_connection(&self, connection_id: ConnectionId) {
        let changed = self.origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retire_connection(connection_id);
        self.origins_changed(changed);
    }
}

#[derive(Clone)]
pub(crate) struct QueueOrigin {
    pub(crate) request_id: ConnectionRequestId,
    pub(crate) client_name: Option<String>,
    pub(crate) client_version: Option<String>,
    pub(crate) supports_openai_form_elicitation: bool,
}

#[derive(Default)]
pub(super) struct QueueOrigins {
    kick_waiters: HashMap<ThreadId, QueueKick>,
    pub(super) recovery_requests: HashMap<ThreadId, bool>,
    pub(super) pause_fences: HashMap<ThreadId, PauseFence>,
    pub(super) refused_starts: HashMap<ThreadId, RefusedQueueStart>,
    submissions: HashMap<ThreadId, HashMap<String, QueueOrigin>>,
    // Only keys live here; the capabilities themselves are owned by submissions.
    // Dense buckets make disconnect visit only live keys for that connection.
    by_connection: HashMap<ConnectionId, IndexMap<ThreadId, IndexSet<String>>>,
    // A failed storage retirement must still fence late capability admission.
    // The next successful queue-lock owner completes this in-memory retirement.
    pub(super) retiring: HashMap<ThreadId, QueueRetirement>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum QueueRetirement {
    Reversible,
    Deleted,
}

pub(super) enum QueueKickTarget {
    Current,
    Exposed(String),
}

pub(super) struct QueueKick {
    cancel: Arc<CancellationToken>,
    requested: Option<QueueKickTarget>,
}

#[derive(Clone)]
pub(super) struct PauseFence {
    pub(super) generation: Arc<()>,
    pub(super) failed: bool,
}

#[derive(Clone)]
pub(super) struct RefusedQueueStart {
    pub(super) submission_id: String,
    pub(super) turn_id: String,
    pub(super) paused_before_claim: bool,
    pub(super) execution_started_before_claim: Option<u64>,
}
