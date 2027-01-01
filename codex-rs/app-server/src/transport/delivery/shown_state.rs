//! Remembers what a remote connection already shows, so an exact repeat is not sent again.

use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ThreadStatus;
use std::collections::HashMap;

use super::OutgoingMessage;
use super::QueuedOutgoingMessage;

/// Status and moderation metadata are current state, not a log. Every change is
/// sent in order; only a value equal to the last one sent is dropped.
#[derive(Default)]
pub(super) struct ShownState {
    threads: HashMap<String, ShownThread>,
}

#[derive(Default)]
struct ShownThread {
    status: Option<ThreadStatus>,
    moderation: Option<(String, serde_json::Value)>,
}

impl ShownState {
    /// Records the message and returns whether it tells this connection nothing new.
    pub(super) fn is_repeat(&mut self, message: &QueuedOutgoingMessage) -> bool {
        let notification = match &message.message {
            OutgoingMessage::AppServerNotification(notification) => notification,
            OutgoingMessage::Response(_) => {
                // A reply can carry an older snapshot of any thread. Let the
                // next notice through so it settles what the client shows.
                self.threads.clear();
                return false;
            }
            OutgoingMessage::Error(_) | OutgoingMessage::Request(_) => return false,
        };
        let repeat = match notification {
            ServerNotification::ThreadStatusChanged(notice) => {
                if notice.status == ThreadStatus::NotLoaded {
                    self.threads.remove(&notice.thread_id);
                    return false;
                }
                let shown = self.threads.entry(notice.thread_id.clone()).or_default();
                let repeat = shown.status.as_ref() == Some(&notice.status);
                if !repeat {
                    shown.status = Some(notice.status.clone());
                }
                repeat
            }
            ServerNotification::TurnModerationMetadata(notice) => {
                let shown = self.threads.entry(notice.thread_id.clone()).or_default();
                let repeat = shown.moderation.as_ref().is_some_and(|(turn_id, metadata)| {
                    *turn_id == notice.turn_id && *metadata == notice.metadata
                });
                if !repeat {
                    shown.moderation = Some((notice.turn_id.clone(), notice.metadata.clone()));
                }
                repeat
            }
            _ => false,
        };
        // A caller waiting for this write still needs the physical frame.
        repeat && message.write_complete_tx.is_none()
    }
}
