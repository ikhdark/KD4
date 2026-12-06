use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::AgentMessageItem;
use codex_protocol::items::ReasoningItem;
use codex_protocol::items::TurnItem;
use codex_protocol::items::UserMessageItem;
use codex_protocol::items::WebSearchItem;
use codex_protocol::models::ContentItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ReasoningItemContent;
use codex_protocol::models::ReasoningItemReasoningSummary;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::WebSearchAction;
use codex_protocol::models::is_image_close_tag_text;
use codex_protocol::models::is_image_open_tag_text;
use codex_protocol::models::is_local_image_close_tag_text;
use codex_protocol::models::is_local_image_open_tag_text;
use codex_protocol::models::web_search_action_detail;
use codex_protocol::protocol::APPS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::COLLABORATION_MODE_OPEN_TAG;
use codex_protocol::protocol::MULTI_AGENT_MODE_OPEN_TAG;
use codex_protocol::protocol::PLUGINS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::SKILLS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::user_input::UserInput;
use tracing::warn;
use uuid::Uuid;

use crate::context::SKILLS_USAGE_INSTRUCTIONS_OPEN_TAG;
use crate::context::is_contextual_user_fragment;
use crate::context::parse_visible_hook_prompt_message;

// Only accepted user-input ingestion assigns this durable origin marker.
// Generic legacy `msg_` IDs also belong to host context (including hooks), so
// their content-based classification must remain unchanged.
pub const USER_INPUT_ITEM_ID_BASE: &str = "msg_user";

pub fn is_user_input_item_id(id: &str) -> bool {
    id.starts_with("msg_user_")
}

const CONTEXTUAL_DEVELOPER_PREFIXES: &[&str] = &[
    "<permissions instructions>",
    "<model_switch>",
    APPS_INSTRUCTIONS_OPEN_TAG,
    COLLABORATION_MODE_OPEN_TAG,
    MULTI_AGENT_MODE_OPEN_TAG,
    PLUGINS_INSTRUCTIONS_OPEN_TAG,
    SKILLS_INSTRUCTIONS_OPEN_TAG,
    SKILLS_USAGE_INSTRUCTIONS_OPEN_TAG,
    "<personality_spec>",
];

pub(crate) fn is_contextual_user_message_content(message: &[ContentItem]) -> bool {
    // A contextual fragment must not hide ordinary text or images in the same message.
    !message.is_empty() && message.iter().all(is_contextual_user_fragment)
}

pub fn is_contextual_user_message(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { id, role, content, .. }
        if role == "user"
            && !id.as_ref().is_some_and(|id| is_user_input_item_id(id))
            && (id.as_ref().is_some_and(|id|
                    codex_context_fragments::is_code_mode_notification_id(id))
                || is_contextual_user_message_content(content)))
}

/// Returns true when a developer message contains any rollback-trimmable contextual fragment.
///
/// `build_initial_context` can bundle these fragments together with persistent developer text in a
/// single developer message, so callers that care about invalidating a stored reference baseline
/// should pair this with `has_non_contextual_dev_message_content`.
pub(crate) fn is_contextual_dev_message_content(message: &[ContentItem]) -> bool {
    message.iter().any(is_contextual_dev_fragment)
}

/// Returns true when a developer message contains any fragment that is not part of the
/// rollback-trimmable contextual prefix set.
pub(crate) fn has_non_contextual_dev_message_content(message: &[ContentItem]) -> bool {
    message
        .iter()
        .any(|content_item| !is_contextual_dev_fragment(content_item))
}

fn is_contextual_dev_fragment(content_item: &ContentItem) -> bool {
    let ContentItem::InputText { text } = content_item else {
        return false;
    };

    let trimmed = text.trim_start();
    CONTEXTUAL_DEVELOPER_PREFIXES.iter().any(|prefix| {
        trimmed
            .get(..prefix.len())
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(prefix))
    })
}

fn parse_user_message(message: &[ContentItem]) -> Option<UserMessageItem> {
    if is_contextual_user_message_content(message) {
        return None;
    }

    Some(parse_user_message_content(message))
}

/// Presentation delimiters are wrappers only when adjacent to their image.
pub(crate) fn is_image_presentation_wrapper(message: &[ContentItem], index: usize) -> bool {
    let Some(ContentItem::InputText { text }) = message.get(index) else {
        return false;
    };
    (is_local_image_open_tag_text(text) || is_image_open_tag_text(text))
        && matches!(message.get(index + 1), Some(ContentItem::InputImage { .. }))
        || (index > 0
            && (is_local_image_close_tag_text(text) || is_image_close_tag_text(text))
            && matches!(message.get(index - 1), Some(ContentItem::InputImage { .. })))
}

pub(crate) fn parse_user_message_content(message: &[ContentItem]) -> UserMessageItem {
    let mut content: Vec<UserInput> = Vec::new();

    for (idx, content_item) in message.iter().enumerate() {
        match content_item {
            ContentItem::InputText { text } => {
                if is_image_presentation_wrapper(message, idx) {
                    continue;
                }
                content.push(UserInput::Text {
                    text: text.clone(),
                    // Model input content does not carry UI element ranges.
                    text_elements: Vec::new(),
                });
            }
            ContentItem::InputImage { image_url, detail, .. } => {
                content.push(UserInput::Image {
                    image_url: image_url.clone(),
                    detail: *detail,
                });
            }
            ContentItem::OutputText { text } | ContentItem::Refusal { refusal: text } => {
                warn!(target: "codex_core::event_mapping",
                    payload_bytes = text.len(),
                    "Unexpected output content in user message",
                );
            }
        }
    }

    UserMessageItem::new(&content)
}

fn parse_agent_message(
    id: Option<&str>,
    message: &[ContentItem],
    phase: Option<MessagePhase>,
) -> AgentMessageItem {
    let mut content: Vec<AgentMessageContent> = Vec::new();
    for content_item in message.iter() {
        match content_item {
            ContentItem::InputText { text }
            | ContentItem::OutputText { text }
            | ContentItem::Refusal { refusal: text } => {
                content.push(AgentMessageContent::Text { text: text.clone() });
            }
            ContentItem::InputImage { image_url, .. } => {
                warn!(target: "codex_core::event_mapping",
                    payload_bytes = image_url.len(),
                    "Unexpected input image in agent message",
                );
            }
        }
    }
    let id = id
        .map(str::to_string)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    AgentMessageItem { id, content, phase, interruption: None }
}

pub fn parse_turn_item(item: &ResponseItem) -> Option<TurnItem> {
    match item {
        ResponseItem::Message {
            role,
            content,
            id,
            phase,
            ..
        } => match role.as_str() {
            "user" if id.as_ref().is_some_and(|id|
                codex_context_fragments::is_code_mode_notification_id(id)) => None,
            "user" if id.as_ref().is_some_and(|id| is_user_input_item_id(id)) => {
                Some(TurnItem::UserMessage(parse_user_message_content(content)))
            }
            "user" => parse_visible_hook_prompt_message(id.as_deref(), content)
                .map(TurnItem::HookPrompt)
                .or_else(|| parse_user_message(content).map(TurnItem::UserMessage)),
            "assistant" => Some(TurnItem::AgentMessage(parse_agent_message(
                id.as_deref(),
                content,
                phase.clone(),
            ))),
            "system" => None,
            _ => None,
        },
        ResponseItem::Reasoning {
            id,
            summary,
            content,
            ..
        } => {
            let summary_text = summary
                .iter()
                .map(|entry| match entry {
                    ReasoningItemReasoningSummary::SummaryText { text } => text.clone(),
                })
                .collect();
            let raw_content = content
                .clone()
                .unwrap_or_default()
                .into_iter()
                .map(|entry| match entry {
                    ReasoningItemContent::ReasoningText { text }
                    | ReasoningItemContent::Text { text } => text,
                })
                .collect();
            Some(TurnItem::Reasoning(ReasoningItem {
                id: id.as_deref().unwrap_or_default().to_string(),
                summary_text,
                raw_content,
            }))
        }
        ResponseItem::WebSearchCall {
            id, status, action, ..
        } => {
            let (action, query) = match action {
                Some(action) => (action.clone(), web_search_action_detail(action)),
                None => (WebSearchAction::Other, String::new()),
            };
            Some(TurnItem::WebSearch(WebSearchItem {
                id: id.as_deref().unwrap_or_default().to_string(),
                query,
                action,
                status: status.clone(),
            }))
        }
        ResponseItem::ImageGenerationCall {
            id,
            status,
            revised_prompt,
            result,
            error,
            ..
        } => Some(TurnItem::ImageGeneration(
            codex_protocol::items::ImageGenerationItem {
                id: id.as_deref()?.to_string(),
                status: status.clone(),
                revised_prompt: revised_prompt.clone(),
                result: result.clone(),
                error: error.clone(),
                saved_path: None,
                provider_usage: None,
            },
        )),
        _ => None,
    }
}
