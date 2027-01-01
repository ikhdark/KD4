//! Withdraws a still-queued snapshot once a newer one for the same subject is staged.

use codex_app_server_protocol_types::ServerNotification;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Weak;

use super::OutgoingMessage;
use super::QueuedOutgoingMessage;
use super::QueuedNode;

/// A backed-up connection only needs the newest of these. Thread status is not
/// one of them: every status change, including each wait for the user, is sent.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum SnapshotKey {
    TokenUsage { thread_id: String },
    TurnDiff { thread_id: String, turn_id: String },
    FileChange { thread_id: String, item_id: String },
}

#[derive(Default)]
pub(super) struct QueuedSnapshots {
    newest: HashMap<SnapshotKey, Weak<QueuedNode>>,
}

fn snapshot_key(message: &QueuedOutgoingMessage) -> Option<SnapshotKey> {
    if message.write_complete_tx.is_some() {
        return None;
    }
    let OutgoingMessage::AppServerNotification(notification) = &message.message else {
        return None;
    };
    match notification {
        ServerNotification::ThreadTokenUsageUpdated(notice) => Some(SnapshotKey::TokenUsage {
            thread_id: notice.thread_id.clone(),
        }),
        ServerNotification::TurnDiffUpdated(notice) => Some(SnapshotKey::TurnDiff {
            thread_id: notice.thread_id.clone(),
            turn_id: notice.turn_id.clone(),
        }),
        ServerNotification::FileChangePatchUpdated(notice) => Some(SnapshotKey::FileChange {
            thread_id: notice.thread_id.clone(),
            item_id: notice.item_id.clone(),
        }),
        _ => None,
    }
}

impl QueuedSnapshots {
    /// Empties the older node, which frees its credit before the newer snapshot
    /// asks for its own. The newer one takes its own later place in the queue.
    pub(super) fn withdraw_older(&mut self, message: &QueuedOutgoingMessage) -> Option<SnapshotKey> {
        let key = snapshot_key(message)?;
        if let Some(older) = self.newest.remove(&key).and_then(|older| older.upgrade())
            && let Ok(mut older) = older.lock()
        {
            *older = None;
        }
        Some(key)
    }

    pub(super) fn note_queued(&mut self, key: SnapshotKey, node: &Arc<QueuedNode>) {
        self.newest.retain(|_, node| node.strong_count() > 0);
        self.newest.insert(key, Arc::downgrade(node));
    }
}