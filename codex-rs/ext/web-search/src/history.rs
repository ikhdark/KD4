use codex_api::SearchInput;
use codex_conversation::event_mapping::is_contextual_user_message;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ContentItem;
use codex_protocol::models::InternalChatMessageMetadataPassthrough;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;

const CONTEXT_BYTES: usize = 16_000;
const ASSISTANT_BYTES: usize = 4_000;
const OMITTED: &str = "\n[search context omitted]";
const ASSISTANT_ROLE: &str = "assistant";
const USER_ROLE: &str = "user";

/// Builds the conversation tail for standalone web search.
///
/// Select newest text first, then emit it chronologically. The serialized
/// projection is bounded across roles; executable commands remain independent.
pub(crate) fn recent_input(items: &[ResponseItem]) -> Option<SearchInput> {
    let mut users = items
        .iter()
        .enumerate()
        .rev()
        .filter_map(|(index, item)| is_visible_user_text(item).then_some(index));
    let latest = users.next()?;
    let earliest = users.next().unwrap_or(latest);
    let mut messages = Vec::new();
    let mut remaining = CONTEXT_BYTES - 2;
    let mut assistant_remaining = ASSISTANT_BYTES;
    for index in (earliest..=latest).rev() {
        if remaining <= OMITTED.len() {
            break;
        }
        let item = &items[index];
        let assistant = matches!(item, ResponseItem::AgentMessage { .. })
            || matches!(item, ResponseItem::Message { role, .. } if role == ASSISTANT_ROLE);
        let allowance = if assistant {
            remaining.min(assistant_remaining)
        } else {
            remaining
        };
        if allowance <= OMITTED.len() {
            continue;
        }
        // The two anchors are adjacent visible user messages by construction.
        let visible_user = index == latest || index == earliest;
        if let Some((message, size)) = bounded_message(item, visible_user, allowance) {
            remaining -= size;
            if assistant {
                assistant_remaining = assistant_remaining.saturating_sub(size);
            }
            messages.push(message);
        }
    }
    messages.reverse();
    (!messages.is_empty()).then_some(SearchInput::Items(messages))
}

fn is_visible_user_text(item: &ResponseItem) -> bool {
    // Non-input user items parsed as hook prompts consist only of contextual
    // fragments too. Classify without constructing the UI turn item.
    matches!(item, ResponseItem::Message { role, content, .. }
        if role == USER_ROLE
            && content.iter().any(|item| matches!(item, ContentItem::InputText { .. }))
            && content.iter().any(|item| {
                matches!(item, ContentItem::InputText { text } | ContentItem::OutputText { text }
                    if !text.is_empty())
            })
            && !is_contextual_user_message(item))
}

fn bounded_message(
    item: &ResponseItem,
    visible_user: bool,
    budget: usize,
) -> Option<(ResponseItem, usize)> {
    match item {
        ResponseItem::Message {
            role,
            content,
            phase,
            internal_chat_message_metadata_passthrough,
            ..
        } if role == ASSISTANT_ROLE || visible_user => bounded_text_message(
            role,
            phase.as_ref(),
            internal_chat_message_metadata_passthrough,
            content.iter().filter_map(|part| match part {
                ContentItem::InputText { text } | ContentItem::OutputText { text } => {
                    Some(text.as_str())
                }
                _ => None,
            }),
            budget,
            /* coalesce */ false,
        ),
        ResponseItem::AgentMessage {
            author,
            content,
            internal_chat_message_metadata_passthrough,
            ..
        } => {
            if content
                .iter()
                .any(|part| matches!(part, AgentMessageInputContent::EncryptedContent { .. }))
            {
                return None;
            }
            let parts = ["Agent message from ", author.as_str(), ":\n"]
                .into_iter()
                .chain(
                    content
                        .iter()
                        .filter_map(|part| match part {
                            AgentMessageInputContent::InputText { text } => {
                                Some([text.as_str(), "\n"])
                            }
                            AgentMessageInputContent::EncryptedContent { .. } => None,
                        })
                        .flatten(),
                );
            bounded_text_message(
                ASSISTANT_ROLE,
                None,
                internal_chat_message_metadata_passthrough,
                parts,
                budget,
                /* coalesce */ true,
            )
        }
        _ => None,
    }
}

fn bounded_text_message<'a>(
    role: &str,
    phase: Option<&MessagePhase>,
    metadata: &Option<InternalChatMessageMetadataPassthrough>,
    parts: impl Iterator<Item = &'a str>,
    budget: usize,
    coalesce: bool,
) -> Option<(ResponseItem, usize)> {
    if metadata
        .as_ref()
        .and_then(|metadata| metadata.turn_id.as_ref())
        .is_some_and(|turn_id| turn_id.len() > budget)
        || serde_json::to_vec(metadata).ok()?.len() > budget
    {
        return None;
    }
    let make_message = |content| ResponseItem::Message {
        id: None,
        role: role.to_string(),
        content,
        phase: phase.cloned(),
        internal_chat_message_metadata_passthrough: metadata.clone(),
    };
    let make_part = |text| {
        if role == USER_ROLE {
            ContentItem::InputText { text }
        } else {
            ContentItem::OutputText { text }
        }
    };

    // Reserve one byte for the separator accounted for by recent_input.
    let envelope = serde_json::to_vec(&make_message(Vec::new())).ok()?.len();
    let content_budget = budget.checked_sub(envelope + 1)?;
    let empty_part_size = serde_json::to_vec(&make_part(String::new())).ok()?.len();
    let marker_size = serde_json::to_vec(OMITTED).ok()?.len() - 2;

    let mut slices = Vec::new();
    let mut size = 0;
    // Fit the full prefix and remember the last character boundary that also
    // leaves room for the marker. Complete messages need not reserve it.
    let mut marked_cutoff = None;
    let mut omitted = false;
    for part in parts.filter(|part| !part.is_empty()) {
        let overhead = if coalesce && !slices.is_empty() {
            0
        } else {
            empty_part_size + usize::from(!slices.is_empty())
        };
        let mut end = 0;
        let mut part_size = size + overhead;
        for ch in part.chars() {
            let next_size = part_size + json_string_char_bytes(ch);
            if next_size > content_budget {
                omitted = true;
                break;
            }
            end += ch.len_utf8();
            part_size = next_size;
            if part_size + marker_size <= content_budget {
                marked_cutoff = Some((slices.len(), end, part_size + marker_size));
            }
        }
        if end != 0 {
            slices.push(&part[..end]);
            size = part_size;
        }
        if omitted {
            break;
        }
    }

    if omitted {
        let (last, end, marked_size) = marked_cutoff?;
        slices.truncate(last + 1);
        slices[last] = &slices[last][..end];
        size = marked_size;
    }
    if slices.is_empty() {
        return None;
    }
    let content = if coalesce {
        let mut text = slices.concat();
        if omitted {
            text.push_str(OMITTED);
        }
        vec![make_part(text)]
    } else {
        let last = slices.len() - 1;
        slices
            .into_iter()
            .enumerate()
            .map(|(index, part)| {
                let mut text = part.to_string();
                if omitted && index == last {
                    text.push_str(OMITTED);
                }
                make_part(text)
            })
            .collect()
    };
    Some((make_message(content), envelope + size + 1))
}

// serde_json's compact string encoding leaves ordinary UTF-8 intact. Its
// short escapes use two bytes; the rest of ASCII C0 uses six-byte \u00XX.
fn json_string_char_bytes(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\u{8}' | '\t' | '\n' | '\u{c}' | '\r' => 2,
        '\0'..='\u{1f}' => 6,
        _ => ch.len_utf8(),
    }
}
