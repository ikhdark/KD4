use super::QueueKick;
use super::QueueOrigin;
use super::QueueOrigins;
use super::QueueRetirement;
use super::ThreadQueueRequestProcessor;
use crate::request_processors::Arc;
use crate::request_processors::ConnectionId;
use crate::request_processors::ThreadId;
use indexmap::IndexSet;
use tokio_util::sync::CancellationToken;

impl QueueOrigins {
    pub(super) fn begin_kick_wait(&mut self, id: ThreadId) -> Option<Arc<CancellationToken>> {
        if !self.submissions.contains_key(&id) || self.pause_fences.contains_key(&id) {
            return None;
        }
        if let Some(kick) = self.kick_waiters.get_mut(&id) {
            kick.requested = true;
            return None;
        }
        let cancel = Arc::new(CancellationToken::new());
        self.kick_waiters.insert(id, QueueKick { cancel: Arc::clone(&cancel), requested: false });
        Some(cancel)
    }

    pub(super) fn finish_kick_attempt(&mut self, id: ThreadId, cancel: &Arc<CancellationToken>) -> bool {
        if let Some(kick) = self.kick_waiters.get_mut(&id)
            && Arc::ptr_eq(&kick.cancel, cancel)
        {
            if std::mem::take(&mut kick.requested) {
                return true;
            }
            self.kick_waiters.remove(&id);
        }
        false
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

    pub(super) fn clear_thread(&mut self, id: ThreadId) {
        self.cancel_kick_wait(id);
        if let Some(submissions) = self.submissions.remove(&id) {
            for (submission_id, origin) in submissions {
                self.unindex(origin.request_id.connection_id, id, &submission_id);
            }
        }
    }

    pub(super) fn finish_retirement(&mut self, id: ThreadId) {
        if let Some(retirement) = self.retiring.remove(&id) {
            self.clear_thread(id);
            if retirement == QueueRetirement::Deleted {
                self.refused_starts.remove(&id);
            }
        }
    }

    fn retire_thread_connection(&mut self, id: ThreadId, connection_id: ConnectionId) {
        let Some(threads) = self.by_connection.get_mut(&connection_id) else {
            return;
        };
        let Some(submission_ids) = threads.swap_remove(&id) else {
            return;
        };
        if threads.is_empty() {
            self.by_connection.remove(&connection_id);
        }
        self.remove_indexed_submissions(id, submission_ids);
    }

    fn retire_connection(&mut self, connection_id: ConnectionId) {
        if let Some(threads) = self.by_connection.remove(&connection_id) {
            for (id, submission_ids) in threads {
                self.remove_indexed_submissions(id, submission_ids);
            }
        }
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

impl ThreadQueueRequestProcessor {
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

    pub(in crate::request_processors) async fn retire_thread_connection(&self, id: ThreadId, connection_id: ConnectionId) {
        let _guard = self.lock(id).await.ok();
        self.origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retire_thread_connection(id, connection_id);
    }

    pub(in crate::request_processors) async fn retire_connection(&self, connection_id: ConnectionId) {
        self.origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retire_connection(connection_id);
    }
}
