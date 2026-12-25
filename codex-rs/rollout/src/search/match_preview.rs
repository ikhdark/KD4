//! Owns the excerpt shown for a record that matches a search.

use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::RolloutLine;
use codex_protocol::protocol::strip_user_message_prefix;
use codex_protocol::user_input::UserInput;
use regex::Regex;

const MATCH_CONTEXT_BEFORE_CHARS: usize = 48;

const MATCH_CONTEXT_AFTER_CHARS: usize = 96;

pub(super) fn content_match_preview(
    jsonl_line: &str,
    search_term: &Regex,
) -> Option<String> {
    let rollout_line = serde_json::from_str::<RolloutLine>(jsonl_line.trim()).ok()?;
    let preview = |text: &str| excerpt_around_match(text, search_term);
    match &rollout_line.item {
        RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) => match &event.item {
            TurnItem::UserMessage(user) => {
                let mut segments = user.content.iter().filter_map(|input| match input {
                    UserInput::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                });
                let first = segments.next()?;
                if segments.next().is_none() {
                    preview(strip_user_message_prefix(first))
                } else {
                    preview(strip_user_message_prefix(&user.message()))
                }
            }
            TurnItem::AgentMessage(agent) => {
                let mut segments = agent.content.iter().map(|content| match content {
                    AgentMessageContent::Text { text } => text.as_str(),
                });
                let first = segments.next()?;
                let Some(second) = segments.next() else {
                    return preview(first.trim());
                };
                let text = std::iter::once(first)
                    .chain(std::iter::once(second))
                    .chain(segments)
                    .collect::<String>();
                preview(text.trim())
            }
            _ => None,
        },
        RolloutItem::ResponseItem(ResponseItem::Message { role, content, .. }) => {
            if role != "user" && role != "assistant" {
                return None;
            }
            let mut segments = content.iter().filter_map(content_item_text);
            let first = segments.next()?;
            let Some(second) = segments.next() else {
                return preview(first);
            };
            let text = std::iter::once(first)
                .chain(std::iter::once(second))
                .chain(segments)
                .collect::<Vec<_>>()
                .join(" ");
            preview(&text)
        }
        RolloutItem::SessionMeta(_)
        | RolloutItem::ToolManifest(_)
        | RolloutItem::ContextReplay { .. }
        | RolloutItem::SamplingBoundary(_)
        | RolloutItem::ReasoningGeneration(_)
        | RolloutItem::SessionDiagnostics(_)
        | RolloutItem::TurnContext(_)
        | RolloutItem::EventMsg(_)
        | RolloutItem::ResponseItem(_)
        | RolloutItem::InterAgentCommunicationMetadata { .. }
        | RolloutItem::Compacted(_)
        | RolloutItem::WorldState(_)
        | RolloutItem::AdditionalContextState { .. } => None,
    }
}

fn content_item_text(item: &ContentItem) -> Option<&str> {
    match item {
        ContentItem::InputText { text }
        | ContentItem::OutputText { text }
        | ContentItem::Refusal { refusal: text } => Some(text.as_str()),
        ContentItem::InputImage { .. } => None,
    }
}

fn excerpt_around_match(text: &str, search_term: &Regex) -> Option<String> {
    let matched = search_term.find(text)?;
    let match_start = matched.start();
    let match_end = matched.end();
    let excerpt_start = char_start_before(text, match_start, MATCH_CONTEXT_BEFORE_CHARS);
    let excerpt_end = char_end_after(text, match_end, MATCH_CONTEXT_AFTER_CHARS);
    let excerpt = &text[excerpt_start..excerpt_end];
    let excerpt = normalize_preview_text(excerpt);
    if excerpt.is_empty() {
        return None;
    }

    let mut snippet = String::new();
    if excerpt_start > 0 {
        snippet.push_str("... ");
    }
    snippet.push_str(&excerpt);
    if excerpt_end < text.len() {
        snippet.push_str(" ...");
    }
    Some(snippet)
}

fn normalize_preview_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn char_start_before(text: &str, byte_index: usize, chars_before: usize) -> usize {
    text[..byte_index]
        .char_indices()
        .rev()
        .take(chars_before)
        .last()
        .map_or(byte_index, |(idx, _)| idx)
}

fn char_end_after(text: &str, byte_index: usize, chars_after: usize) -> usize {
    text[byte_index..]
        .char_indices()
        .nth(chars_after)
        .map(|(offset, _)| byte_index.saturating_add(offset))
        .unwrap_or(text.len())
}
