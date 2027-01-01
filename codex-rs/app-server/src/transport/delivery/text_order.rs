//! Decides which streamed text may still grow once another message follows it.

use codex_app_server_protocol_types::ServerNotification;

use super::OutgoingMessage;

/// One item whose text arrives in pieces that a client appends.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct TextItem {
    pub(super) thread_id: String,
    pub(super) item_id: String,
    pub(super) source: TextSource,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum TextSource {
    /// Assistant text and reasoning, read in order within their thread.
    Reply,
    /// Output of one command. Parallel commands do not depend on each other.
    Command,
}

/// The text item a message appends to, and the appended text.
pub(super) fn streamed_text(message: &OutgoingMessage) -> Option<(TextItem, &str)> {
    let OutgoingMessage::AppServerNotification(notification) = message else {
        return None;
    };
    macro_rules! text {
        ($notice:ident, $source:ident) => {
            Some((
                TextItem {
                    thread_id: $notice.thread_id.clone(),
                    item_id: $notice.item_id.clone(),
                    source: TextSource::$source,
                },
                $notice.delta.as_str(),
            ))
        };
    }
    match notification {
        ServerNotification::AgentMessageDelta(notice) => text!(notice, Reply),
        ServerNotification::ReasoningSummaryTextDelta(notice) => text!(notice, Reply),
        ServerNotification::ReasoningTextDelta(notice) => text!(notice, Reply),
        ServerNotification::CommandExecutionOutputDelta(notice) => text!(notice, Command),
        _ => None,
    }
}

/// The text a message must not be overtaken by.
pub(super) enum Follows<'a> {
    /// An item's own text, and its thread's replies.
    Item { thread_id: &'a str, item_id: &'a str },
    /// Its thread's other replies.
    OtherReplies { thread_id: &'a str, item_id: &'a str },
    Thread(&'a str),
    Everything,
}

impl<'a> Follows<'a> {
    pub(super) fn of(message: &'a OutgoingMessage) -> Self {
        let OutgoingMessage::AppServerNotification(notification) = message else {
            return Self::Everything;
        };
        macro_rules! item {
            ($notice:ident, $item_id:expr, $variant:ident) => {
                Self::$variant { thread_id: &$notice.thread_id, item_id: $item_id }
            };
        }
        match notification {
            ServerNotification::ItemStarted(notice) => item!(notice, notice.item.id(), Item),
            ServerNotification::ItemCompleted(notice) => item!(notice, notice.item.id(), Item),
            ServerNotification::AgentMessageDelta(notice) => {
                item!(notice, &notice.item_id, OtherReplies)
            }
            ServerNotification::ReasoningSummaryTextDelta(notice) => {
                item!(notice, &notice.item_id, OtherReplies)
            }
            ServerNotification::ReasoningTextDelta(notice) => {
                item!(notice, &notice.item_id, OtherReplies)
            }
            ServerNotification::CommandExecutionOutputDelta(notice) => {
                item!(notice, &notice.item_id, OtherReplies)
            }
            ServerNotification::ThreadStatusChanged(notice) => Self::Thread(&notice.thread_id),
            ServerNotification::ThreadTokenUsageUpdated(notice) => Self::Thread(&notice.thread_id),
            ServerNotification::TurnModerationMetadata(notice) => Self::Thread(&notice.thread_id),
            ServerNotification::TurnStarted(notice) => Self::Thread(&notice.thread_id),
            ServerNotification::TurnCompleted(notice) => Self::Thread(&notice.thread_id),
            ServerNotification::TurnDiffUpdated(notice) => Self::Thread(&notice.thread_id),
            ServerNotification::FileChangePatchUpdated(notice) => Self::Thread(&notice.thread_id),
            _ => Self::Everything,
        }
    }

    pub(super) fn closes(&self, text: &TextItem) -> bool {
        let reply = text.source == TextSource::Reply;
        match self {
            Self::Item { thread_id, item_id } => {
                text.thread_id == *thread_id && (reply || text.item_id == *item_id)
            }
            Self::OtherReplies { thread_id, item_id } => {
                reply && text.thread_id == *thread_id && text.item_id != *item_id
            }
            Self::Thread(thread_id) => text.thread_id == *thread_id,
            Self::Everything => true,
        }
    }
}
