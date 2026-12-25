//! Owns choosing the final message of a turn from streamed and recovered evidence.

use codex_app_server_protocol_types::ThreadItem;

/// Bounded selector for streamed and recovered items. Only the best eligible
/// message is retained; narration and interrupted prefixes are not answers.
#[derive(Default)]
pub(crate) struct FinalMessageSelection {
    message: Option<(String, String)>,
    rank: u8,
}

impl FinalMessageSelection {
    /// Returns whether this is the selected item. Do not recopy an equivalent
    /// snapshot on replay or when recovering a previously delivered item.
    pub(crate) fn observe(&mut self, item: &ThreadItem) -> bool {
        let Some((text, rank)) = final_message_candidate(item) else {
            return false;
        };
        if rank < self.rank {
            return false;
        }
        if !self.matches(item) {
            self.message = Some((item.id().to_owned(), text.to_owned()));
        }
        self.rank = rank;
        true
    }

    pub(crate) fn message(&self) -> Option<&str> {
        self.message.as_ref().map(|(_, text)| text.as_str())
    }

    pub(crate) fn take_message(&mut self) -> Option<String> {
        self.rank = 0;
        self.message.take().map(|(_, text)| text)
    }

    pub(crate) fn matches(&self, item: &ThreadItem) -> bool {
        self.message.as_ref().is_some_and(|(id, text)| {
            final_message_candidate(item)
                .is_some_and(|(candidate, _)| id == item.id() && text == candidate)
        })
    }

    pub(crate) fn accept_receipt(&mut self, message: Option<&str>) -> Option<String> {
        if self.message() == message {
            self.take_message()
        } else {
            self.take_message();
            message.map(str::to_owned)
        }
    }
}

pub(crate) fn final_message_candidate(item: &ThreadItem) -> Option<(&str, u8)> {
    use codex_protocol::models::MessagePhase;
    match item {
        ThreadItem::AgentMessage {
            text,
            phase: Some(MessagePhase::FinalAnswer),
            interruption: None,
            ..
        } => Some((text, 3)),
        ThreadItem::AgentMessage {
            text,
            phase: None,
            interruption: None,
            ..
        } => Some((text, 2)),
        _ => None,
    }
}

/// Some(None) is an authoritative no-final receipt, not missing evidence.
pub(crate) fn authoritative_final_message(
    notification: &codex_app_server_protocol_types::TurnCompletedNotification,
) -> Option<Option<&str>> {
    if let Some(result) = notification
        .surfaced_result
        .as_ref()
        .or(notification.turn.surfaced_result.as_ref())
    {
        return Some(result.canonical_message.as_deref());
    }
    notification
        .timing
        .as_ref()
        .or(notification.turn.timing.as_ref())
        .and_then(|timing| timing.final_answer.as_ref())
        .map(|answer| answer.message.as_ref().map(|message| message.text.as_str()))
}
