//! Owns counting history commits that must finish before a turn can end.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::session::Session;

pub(crate) struct DurableHistoryCommitInFlight {
    session: Arc<Session>,
}

impl DurableHistoryCommitInFlight {
    pub(crate) fn begin(session: &Arc<Session>) -> Self {
        session
            .durable_history_commits_in_flight
            .fetch_add(1, Ordering::AcqRel);
        Self {
            session: Arc::clone(session),
        }
    }
}

impl Drop for DurableHistoryCommitInFlight {
    fn drop(&mut self) {
        self.session
            .durable_history_commits_in_flight
            .fetch_sub(1, Ordering::AcqRel);
        self.session
            .durable_history_commits_changed
            .notify_waiters();
    }
}
