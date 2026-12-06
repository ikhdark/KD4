//! Recognition of persisted compaction summaries; scheduling stays in core.
use codex_protocol::models::{ContentItem, ResponseItem};
use codex_prompts::SUMMARY_PREFIX;
pub const COMPACTION_SUMMARY_ITEM_ID_PREFIX: &str = "msg_compaction_summary_";

pub fn is_summary_message(message: &str) -> bool {
    message
        .strip_prefix(SUMMARY_PREFIX)
        .is_some_and(|suffix| suffix.starts_with('\n'))
}

pub fn compaction_summary_text(item: &ResponseItem) -> Option<&str> {
    let ResponseItem::Message {
        id: Some(id),
        role,
        content,
        ..
    } = item
    else {
        return None;
    };
    if role != "user" || !id.as_str().starts_with(COMPACTION_SUMMARY_ITEM_ID_PREFIX) {
        return None;
    }
    content.iter().find_map(|content| match content {
        ContentItem::InputText { text } if is_summary_message(text) => Some(text.as_str()),
        _ => None,
    })
}

pub fn is_compaction_summary_item(item: &ResponseItem) -> bool {
    compaction_summary_text(item).is_some()
}

#[cfg(test)]
mod tests {
    use super::SUMMARY_PREFIX;
    use super::is_summary_message;

    #[test]
    fn summary_prefix_requires_the_literal_lf_separator() {
        assert!(is_summary_message(&format!("{SUMMARY_PREFIX}\n")));
        assert!(is_summary_message(&format!("{SUMMARY_PREFIX}\ncheckpoint")));
        assert!(!is_summary_message(SUMMARY_PREFIX));
        assert!(!is_summary_message(&format!("{SUMMARY_PREFIX}\r\n")));
        assert!(!is_summary_message(&format!("{SUMMARY_PREFIX}suffix")));
        assert!(!is_summary_message(&format!("other\n{SUMMARY_PREFIX}\n")));
    }
}
