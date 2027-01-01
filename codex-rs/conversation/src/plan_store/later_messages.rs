//! Owns the user messages that came in while a plan was open, until its last step is completed.

use codex_protocol::protocol::strip_user_message_prefix;

/// Enough to recognize a request; the message itself is in the history.
const MAX_MESSAGE_CHARS: usize = 200;
const MAX_MESSAGES: usize = 20;

/// In order of arrival. Kept in memory only, so a restarted session begins without them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaterMessages {
    pub texts: Vec<String>,
    /// How many older ones are not among the texts.
    pub omitted: usize,
}

impl LaterMessages {
    pub(super) fn add(&mut self, message: &str) {
        let request = strip_user_message_prefix(message);
        if request.is_empty() {
            return;
        }
        if self.texts.len() == MAX_MESSAGES {
            self.texts.remove(0);
            self.omitted += 1;
        }
        self.texts.push(match request.char_indices().nth(MAX_MESSAGE_CHARS) {
            Some((end, _)) => format!("{}…", request[..end].trim_end()),
            None => request.to_owned(),
        });
    }

    /// Hands them over once, so that no later update repeats them.
    pub(super) fn take(&mut self) -> Option<Self> {
        let taken = std::mem::take(self);
        (!taken.texts.is_empty()).then_some(taken)
    }
}
