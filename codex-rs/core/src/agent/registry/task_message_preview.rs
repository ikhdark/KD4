//! Owns the bounded preview of an agent's last task message.

// Display metadata is bounded independently of the authoritative delivered message.
const MAX_TASK_MESSAGE_BYTES: usize = 2_048;

#[derive(Default)]
pub(in crate::agent) struct TaskMessagePreview(String);

impl std::fmt::Write for TaskMessagePreview {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        // Four lookahead bytes prove overflow without splitting a UTF-8 scalar.
        let remaining = (MAX_TASK_MESSAGE_BYTES + 4).saturating_sub(self.0.len());
        let mut end = text.len().min(remaining);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.0.push_str(&text[..end]);
        if end < text.len() || self.0.len() > MAX_TASK_MESSAGE_BYTES {
            Err(std::fmt::Error)
        } else {
            Ok(())
        }
    }
}

impl TaskMessagePreview {
    pub(in crate::agent) fn finish(self) -> String {
        bounded_task_message(self.0)
    }
}

pub(in crate::agent) fn bounded_task_message_from_text(text: &str) -> String {
    let mut preview = TaskMessagePreview::default();
    let _ = std::fmt::Write::write_str(&mut preview, text);
    preview.finish()
}

pub(super) fn bounded_task_message(mut message: String) -> String {
    const SUFFIX: &str = "\n[truncated]";
    if message.len() > MAX_TASK_MESSAGE_BYTES {
        let mut end = MAX_TASK_MESSAGE_BYTES - SUFFIX.len();
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
        message.push_str(SUFFIX);
        message.shrink_to_fit();
    }
    message
}
