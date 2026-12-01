use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use sha2::Digest;
use sha2::Sha256;

fn assistant_output_fragments(item: &ResponseItem) -> Option<impl Iterator<Item = &str>> {
    let ResponseItem::Message { role, content, .. } = item else {
        return None;
    };
    if role != "assistant" {
        return None;
    }
    Some(content.iter().filter_map(|item| match item {
        ContentItem::OutputText { text } | ContentItem::Refusal { refusal: text } => {
            Some(text.as_str())
        }
        _ => None,
    }))
}

pub fn raw_assistant_output_text_from_item(item: &ResponseItem) -> Option<String> {
    Some(assistant_output_fragments(item)?.collect())
}

pub(crate) fn has_assistant_output_text(item: &ResponseItem) -> bool {
    assistant_output_fragments(item)
        .is_some_and(|mut fragments| fragments.any(|fragment| !fragment.is_empty()))
}

/// Hash the same undelimited UTF-8 sequence as the owned text, without copying it.
pub(crate) fn assistant_output_text_digest(item: &ResponseItem) -> Option<(bool, String)> {
    let mut hasher = Sha256::new();
    let mut nonempty = false;
    for fragment in assistant_output_fragments(item)? {
        if !fragment.is_empty() {
            nonempty = true;
            hasher.update(fragment.as_bytes());
        }
    }
    Some((nonempty, hex::encode(hasher.finalize())))
}
