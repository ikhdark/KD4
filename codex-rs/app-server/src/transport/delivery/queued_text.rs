//! Keeps streamed text from filling a backed-up remote connection's staging.

use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ThreadItem;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Weak;

use super::OutgoingMessage;
use super::QueuedNode;
use super::text_order::Follows;
use super::text_order::TextItem;
use super::text_order::TextSource;
use super::text_order::streamed_text;

#[derive(Default)]
pub(super) struct QueuedText {
    /// The last queued node of each item, while later text may still join it.
    open: HashMap<TextItem, Weak<QueuedNode>>,
    /// Queued pieces of assistant messages that have not completed yet.
    messages: HashMap<TextItem, Vec<Weak<QueuedNode>>>,
    /// Queued pieces whose completed message, queued after them, repeats them.
    repeated: Vec<Weak<QueuedNode>>,
    /// Assistant messages whose remaining pieces are left to their completion.
    cut: HashSet<TextItem>,
}

pub(super) enum TextAdmission {
    Queue { join: Option<Arc<QueuedNode>> },
    /// The message's completion will deliver this piece.
    LeaveToCompletion,
    /// A turn ended without completing a message that was cut short. Only a
    /// reconnecting client, which reads history again, gets the missing text.
    Unrecoverable,
}

fn message_piece(message: &OutgoingMessage) -> Option<TextItem> {
    match message {
        OutgoingMessage::AppServerNotification(ServerNotification::AgentMessageDelta(_)) => {
            streamed_text(message).map(|(item, _)| item)
        }
        _ => None,
    }
}

impl QueuedText {
    pub(super) fn admit(&mut self, message: &OutgoingMessage) -> TextAdmission {
        let follows = Follows::of(message);
        self.open.retain(|item, _| !follows.closes(item));
        if let OutgoingMessage::AppServerNotification(notification) = message {
            match notification {
                ServerNotification::ItemCompleted(notice) => {
                    if let ThreadItem::AgentMessage { id, .. } = &notice.item {
                        let item = TextItem {
                            thread_id: notice.thread_id.clone(),
                            item_id: id.clone(),
                            source: TextSource::Reply,
                        };
                        self.cut.remove(&item);
                        self.repeated.retain(|node| node.strong_count() > 0);
                        self.repeated.extend(self.messages.remove(&item).unwrap_or_default());
                    }
                }
                ServerNotification::TurnCompleted(notice) => {
                    self.messages.retain(|item, _| item.thread_id != notice.thread_id);
                    if self.cut.iter().any(|item| item.thread_id == notice.thread_id) {
                        return TextAdmission::Unrecoverable;
                    }
                }
                _ => {}
            }
        }
        let Some((item, _)) = streamed_text(message) else {
            return TextAdmission::Queue { join: None };
        };
        if self.cut.contains(&item) {
            return TextAdmission::LeaveToCompletion;
        }
        TextAdmission::Queue { join: self.open.get(&item).and_then(Weak::upgrade) }
    }

    pub(super) fn note_queued(&mut self, item: TextItem, message_piece: bool, node: &Arc<QueuedNode>) {
        if message_piece {
            let pieces = self.messages.entry(item.clone()).or_default();
            pieces.retain(|piece| piece.strong_count() > 0);
            pieces.push(Arc::downgrade(node));
        }
        self.open.insert(item, Arc::downgrade(node));
    }

    /// Frees the staging held by pieces that a queued completion repeats in full.
    pub(super) fn withdraw_repeated(&mut self) {
        for node in self.repeated.drain(..) {
            if let Some(node) = node.upgrade()
                && let Ok(mut node) = node.lock()
            {
                *node = None;
            }
        }
    }

    /// Ends the live text of this piece's message. What was already queued stays
    /// a correct beginning; the completed message replaces it with the full text.
    pub(super) fn cut_short(&mut self, message: &OutgoingMessage) -> bool {
        let Some(item) = message_piece(message) else {
            return false;
        };
        self.cut.insert(item);
        true
    }
}

/// The item to note once a message is queued, and whether it is a message piece.
pub(super) fn queued_item(message: &OutgoingMessage) -> Option<(TextItem, bool)> {
    streamed_text(message).map(|(item, _)| (item, message_piece(message).is_some()))
}
