//! Allocate bounded compaction space to requests, images, context and agent messages.

use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_output_truncation::truncate_text_to_token_ceiling;

use super::COMPACT_AGENT_MESSAGE_MAX_TOKENS;
use super::COMPACT_USER_MESSAGE_MAX_TOKENS;
use super::CompactedUserMessage;
use super::MAX_RETAINED_USER_IMAGE_BYTES;
use super::MAX_RETAINED_USER_IMAGES;
use crate::agent::attempt_result::AgentAttemptResult;
use crate::agent::control::completion::COMPLETE_ATTEMPT;
use crate::agent::control::completion::PARTIAL_ATTEMPT;
use crate::agent_communication::completion::RESULT_RECOVERY_LABEL;
use crate::agent_communication::completion::TYPED_RECEIPT_LABEL;
use crate::context::{AdditionalContextUserFragment, ContextualUserFragment};
use crate::context::InterAgentCompletionMessage;
use codex_conversation::context::FINAL_ANSWER_HEADER;

const PARTIAL_HANDOFF: &str =
    "Partial handoff; recover the complete report and diagnostics before integration.";

/// Never feed an automatic handoff through line outlining: that can leave
/// the exact-snapshot header above an incomplete seal. Keep recovery atomic.
/// If even the locator cannot fit, history's omission receipt owns recovery.
/// Also returns what is left for older messages: a projection can be much
/// smaller than the budget, and an older result may still fit behind it.
fn bounded_agent_text(text: &str, remaining: usize) -> (String, usize) {
    let Some((header, body)) = text.split_once(RESULT_RECOVERY_LABEL)
        .filter(|(header, _)| header.starts_with(FINAL_ANSWER_HEADER))
    else {
        return (truncate_text_to_token_ceiling(text, remaining), 0);
    };
    let Some((locator, report)) = body.split_once('\n') else {
        return (String::new(), 0);
    };
    let mut partial = format!(
        "{header}{RESULT_RECOVERY_LABEL}{locator}\n{PARTIAL_HANDOFF}"
    );
    if header.lines().skip(1).any(|line| line.starts_with(TYPED_RECEIPT_LABEL)) {
        partial.push('\n');
        partial.push_str(PARTIAL_ATTEMPT);
        // Independent terminal warnings can precede the seal. Do not
        // interpret any authored payload as a host snapshot.
        let mut lines = report.lines().take_while(|line| !InterAgentCompletionMessage::is_worker_output_notice(line));
        let label = lines.find(|line| matches!(*line, COMPLETE_ATTEMPT | PARTIAL_ATTEMPT));
        let verdict = match (label, lines.next()) {
            (Some(COMPLETE_ATTEMPT), Some(line)) => serde_json::from_str::<AgentAttemptResult>(line)
                .ok().and_then(|snapshot| snapshot.verdict()),
            (Some(PARTIAL_ATTEMPT), Some(line)) => serde_json::from_str(line).ok(),
            _ => None,
        };
        if let Some(verdict) = verdict {
            let projected = format!("{partial}\n{verdict}");
            if let Some(left) = remaining.checked_sub(approx_token_count(&projected)) {
                return (projected, left);
            }
        }
    }
    match remaining.checked_sub(approx_token_count(&partial)) {
        Some(left) => (partial, left),
        None => (String::new(), 0),
    }
}

pub(super) fn append_bounded_agent_messages(
    indexed_items: &mut Vec<(usize, ResponseItem)>,
    items: &[ResponseItem],
) {
    let mut remaining = COMPACT_AGENT_MESSAGE_MAX_TOKENS;
    for (index, item) in items.iter().enumerate().rev() {
        let ResponseItem::AgentMessage {
            id,
            author,
            recipient,
            content,
            internal_chat_message_metadata_passthrough,
        } = item
        else {
            continue;
        };
        let mut bounded_content = Vec::new();
        for part in content {
            match part {
                AgentMessageInputContent::InputText { text }
                    if remaining > 0 && !text.is_empty() =>
                {
                    let tokens = approx_token_count(text);
                    let text = if tokens <= remaining {
                        remaining = remaining.saturating_sub(tokens);
                        text.clone()
                    } else {
                        let (text, left) = bounded_agent_text(text, remaining);
                        remaining = left;
                        text
                    };
                    if !text.is_empty() {
                        bounded_content.push(AgentMessageInputContent::InputText { text });
                    }
                }
                AgentMessageInputContent::EncryptedContent { encrypted_content }
                    if remaining > 0 && !encrypted_content.is_empty() =>
                {
                    let tokens = approx_token_count(encrypted_content);
                    if tokens <= remaining {
                        remaining = remaining.saturating_sub(tokens);
                        bounded_content.push(AgentMessageInputContent::EncryptedContent {
                            encrypted_content: encrypted_content.clone(),
                        });
                    }
                }
                _ => {}
            }
        }
        if !bounded_content.is_empty() {
            indexed_items.push((
                index,
                ResponseItem::AgentMessage {
                    id: id.clone(),
                    author: author.clone(),
                    recipient: recipient.clone(),
                    content: bounded_content,
                    internal_chat_message_metadata_passthrough:
                        internal_chat_message_metadata_passthrough.clone(),
                },
            ));
        }
        if remaining == 0 {
            break;
        }
    }
}

const USER_TEXT_ANCHOR_TOKENS: usize = 512;

struct UserImageGroup {
    parts: std::ops::Range<usize>,
    binding_tokens: usize,
    bytes: usize,
    retained: bool,
}

struct UserMessageCosts {
    text: usize,
    short_text: usize,
    images: Vec<UserImageGroup>,
}

impl UserMessageCosts {
    fn from_parts(content: &[&ContentItem]) -> Self {
        let mut images = Vec::new();
        let mut text: usize = 0;
        let mut short_text: usize = 0;
        let mut ordinary_start = 0;
        for (index, part) in content.iter().enumerate() {
            if let ContentItem::InputImage { image_url, .. } = part {
                let wrapped = has_compacted_image_binding(content, index);
                let start = index - usize::from(wrapped);
                let notice_index = index + 1 + usize::from(wrapped);
                let end = notice_index + usize::from(matches!(
                    content.get(notice_index),
                    Some(ContentItem::InputText { text })
                        if crate::image_preparation::is_image_preparation_notice(text)
                ));
                let mut binding_tokens: usize = 0;
                let mut bytes = image_url.len();
                for part in &content[start..end] {
                    if let ContentItem::InputText { text } = part {
                        binding_tokens = binding_tokens.saturating_add(approx_token_count(text));
                        bytes = bytes.saturating_add(text.len());
                    }
                }
                images.push(UserImageGroup {
                    parts: start..end,
                    binding_tokens,
                    bytes,
                    retained: false,
                });
            }
        }
        // Count unbound text only. Image metadata is charged separately, and
        // only once the whole group has passed all three retention limits.
        for boundary in images
            .iter()
            .map(|image| image.parts.clone())
            .chain(std::iter::once(content.len()..content.len()))
        {
            for part in &content[ordinary_start..boundary.start] {
                if let ContentItem::InputText { text: part } = part {
                    let cost = approx_token_count(part);
                    text = text.saturating_add(cost);
                    if cost <= USER_TEXT_ANCHOR_TOKENS {
                        short_text = short_text.saturating_add(cost);
                    }
                }
            }
            ordinary_start = boundary.end;
        }
        Self {
            text,
            short_text,
            images,
        }
    }
}

// Never clip off a context envelope: replay could mistake the fragment for user input.
fn extra_text(message: &CompactedUserMessage<'_>, wanted: usize, remaining: usize) -> usize {
    if wanted > remaining && !message.is_request
        && message.content.iter().all(|part| matches!(part, ContentItem::InputText { text }
            if AdditionalContextUserFragment::matches_runtime_notice(text)
                || AdditionalContextUserFragment::matches_text(text)))
    {
        return 0;
    }
    wanted.min(remaining)
}

pub(super) fn append_bounded_user_messages(
    indexed_items: &mut Vec<(usize, ResponseItem)>,
    user_messages: &[CompactedUserMessage<'_>],
) -> (usize, Vec<(usize, usize)>) {
    let mut costs: Vec<_> = user_messages
        .iter()
        .map(|message| UserMessageCosts::from_parts(&message.content))
        .collect();
    let mut budgets = vec![0; costs.len()];
    let mut remaining = COMPACT_USER_MESSAGE_MAX_TOKENS;
    // Keep the original request and latest actual text request ahead of
    // the other anchors, as before. Wrapped image-only input cannot take
    // their place, and a literal unbound tag is still ordinary text.
    let mut anchors = COMPACT_USER_MESSAGE_MAX_TOKENS / 2;
    // Notices still share the ordinary remainder and exact omission recovery.
    let indices = costs.iter().enumerate()
        .filter(|(index, cost)| user_messages[*index].is_request && cost.text > 0);
    let first = indices.clone().next().map(|(index, _)| index);
    let latest = indices.clone().next_back().map(|(index, _)| index);
    let anchor_order = first
        .into_iter()
        .chain(latest.filter(|latest| Some(*latest) != first))
        .chain(
            indices.clone()
                .filter(|(_, cost)| cost.text <= USER_TEXT_ANCHOR_TOKENS)
                .map(|(index, _)| index),
        )
        .chain(
            indices
                .filter(|(_, cost)| cost.text > USER_TEXT_ANCHOR_TOKENS)
                .map(|(index, _)| index),
        );
    for index in anchor_order {
        let budget = costs[index]
            .text
            .min(USER_TEXT_ANCHOR_TOKENS)
            .saturating_sub(budgets[index])
            .min(anchors);
        budgets[index] += budget;
        anchors -= budget;
        remaining -= budget;
    }
    for (index, cost) in costs.iter().enumerate().rev() {
        let extra = extra_text(&user_messages[index], cost.short_text.saturating_sub(budgets[index]), remaining);
        budgets[index] += extra;
        remaining -= extra;
    }

    // Admit atomic image groups newest-message first, in each message's
    // source order. A rejected group never ties up text quota or image bytes.
    let mut retained_image_count = 0;
    let mut retained_image_bytes: usize = 0;
    let mut omitted = Vec::new();
    for (message, cost) in user_messages.iter().zip(&mut costs).rev() {
        for (ordinal, image) in cost.images.iter_mut().enumerate() {
            let next_bytes = retained_image_bytes.saturating_add(image.bytes);
            if retained_image_count < MAX_RETAINED_USER_IMAGES
                && next_bytes <= MAX_RETAINED_USER_IMAGE_BYTES
                && image.binding_tokens <= remaining
            {
                image.retained = true;
                retained_image_count += 1;
                retained_image_bytes = next_bytes;
                remaining -= image.binding_tokens;
            } else {
                omitted.push((message.source_index, ordinal));
            }
        }
    }
    for (index, cost) in costs.iter().enumerate().rev() {
        let extra = extra_text(&user_messages[index], cost.text.saturating_sub(budgets[index]), remaining);
        budgets[index] += extra;
        remaining -= extra;
    }

    for (index, message) in user_messages.iter().enumerate() {
        let cost = &costs[index];
        let mut groups = cost.images.iter().peekable();
        let mut part_index = 0;
        let mut remaining = budgets[index];
        let mut short_remaining = cost.short_text;
        let mut content = Vec::new();
        while let Some(&part) = message.content.get(part_index) {
            if let Some(image) = groups.next_if(|group| group.parts.start == part_index) {
                if image.retained {
                    content.extend(message.content[image.parts.clone()].iter().map(|&part| part.clone()));
                }
                part_index = image.parts.end;
                continue;
            }
            part_index += 1;
            let ContentItem::InputText { text } = part else {
                continue;
            };
            if text.is_empty() || remaining == 0 {
                continue;
            }
            let tokens = approx_token_count(text);
            let allowance = if tokens <= USER_TEXT_ANCHOR_TOKENS {
                short_remaining = short_remaining.saturating_sub(tokens);
                remaining
            } else {
                remaining.saturating_sub(short_remaining)
            };
            if allowance == 0 {
                continue;
            }
            if tokens <= allowance {
                content.push(part.clone());
                remaining -= tokens;
            } else {
                let text = truncate_text_to_token_ceiling(text, allowance);
                if !text.is_empty() {
                    content.push(ContentItem::InputText { text });
                }
                remaining -= allowance;
            }
        }
        if !content.is_empty() {
            indexed_items.push((
                message.source_index,
                ResponseItem::Message {
                    id: message.source_item_id.cloned(),
                    role: "user".to_string(),
                    content,
                    phase: None,
                    internal_chat_message_metadata_passthrough: message
                        .internal_chat_message_metadata_passthrough.cloned(),
                },
            ));
        }
    }

    (retained_image_count, omitted)
}

fn has_compacted_image_binding(content: &[&ContentItem], index: usize) -> bool {
    use codex_protocol::models::is_image_close_tag_text;
    use codex_protocol::models::is_image_open_tag_text;
    use codex_protocol::models::is_local_image_open_tag_text;
    let Some(ContentItem::InputText { text: open }) =
        index.checked_sub(1).and_then(|index| content.get(index))
    else {
        return false;
    };
    let Some(ContentItem::InputText { text: close }) = content.get(index + 1) else {
        return false;
    };
    (is_local_image_open_tag_text(open) || is_image_open_tag_text(open))
        && is_image_close_tag_text(close)
}
