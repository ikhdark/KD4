//! Owns the warnings a start collects before clients can receive them.

use std::sync::Arc;

use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;

use super::INITIAL_SUBMIT_ID;
use super::session::Session;

#[derive(Default)]
pub(super) struct StartupWarnings {
    pub(super) post_session_configured_events: Vec<Event>,
    // Warnings about this thread's own durable state belong in its rollout.
    thread_state_warning_events: Vec<Event>,
}

impl StartupWarnings {
    pub(super) fn push(&mut self, message: String) {
        self.post_session_configured_events.push(warning(message));
    }

    pub(super) fn push_for_thread_state(&mut self, message: String) {
        self.thread_state_warning_events.push(warning(message));
    }

    /// Runs after `SessionConfigured` was sent.
    pub(super) async fn send(self, sess: &Arc<Session>) {
        // A completed-tool history ledger this load checkpointed or quarantined is a
        // one-time change to this thread, so it keeps the existing persist-in-place path.
        // Ledger states that every load reports again are delivered live only below.
        for event in self.thread_state_warning_events {
            sess.send_event_raw_without_materializing_rollout(event).await;
        }
        // Keep the process configuration observations without forcing a
        // new rollout to materialize before its normal persistence boundary.
        for event in self.post_session_configured_events {
            sess.send_event_raw(event).await;
        }
    }
}

fn warning(message: String) -> Event {
    Event {
        id: INITIAL_SUBMIT_ID.to_owned(),
        msg: EventMsg::Warning(WarningEvent { message }),
    }
}
