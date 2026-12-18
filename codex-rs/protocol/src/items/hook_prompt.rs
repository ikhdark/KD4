//! Hook prompt XML for durable history and its model-only projection. The public
//! turn-item types stay in `items`; only host-issued IDs qualify for projection.

use std::sync::Arc;

use quick_xml::se::to_string as to_xml_string;
use serde::Deserialize;
use serde::Serialize;

use super::{HookPromptFragment, HookPromptItem};
use crate::ResponseItemId;
use crate::models::ContentItem;
use crate::models::ResponseItem;

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename = "hook_prompt", deny_unknown_fields)]
pub(super) struct HookPromptXml {
    #[serde(rename = "@hook_run_id")]
    pub(super) hook_run_id: String,
    #[serde(rename = "$text")]
    pub(super) text: String,
}

#[derive(Deserialize)]
pub(super) enum HookPromptRoot {
    #[serde(rename = "hook_prompt")]
    HookPrompt(HookPromptXml),
}

pub(super) const HOOK_PROMPT_ITEM_ID_BASE: &str = "msg_hook_prompt";
pub(super) const HOOK_PROMPT_ITEM_ID_PREFIX: &str = "msg_hook_prompt_";

/// Recognize the durable namespace reserved for host-emitted hook messages.
/// A user-supplied XML snippet alone is not hook provenance.
pub fn is_hook_prompt_message_id(id: &str) -> bool {
    id.starts_with(HOOK_PROMPT_ITEM_ID_PREFIX)
}

pub fn build_hook_prompt_message(fragments: &[HookPromptFragment]) -> Option<ResponseItem> {
    let content = fragments
        .iter()
        .filter(|fragment| !fragment.text.trim().is_empty())
        .filter_map(|fragment| {
            serialize_hook_prompt_fragment(&fragment.text, &fragment.hook_run_id)
                .map(|text| ContentItem::InputText { text })
        })
        .collect::<Vec<_>>();

    if content.is_empty() {
        return None;
    }

    Some(ResponseItem::Message {
        id: Some(ResponseItemId::new(HOOK_PROMPT_ITEM_ID_BASE)),
        role: "user".to_string(),
        content,
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    })
}

/// Remove execution IDs from newly emitted hook messages only in a model
/// request. The durable inputs keep their original XML and provenance for
/// event mapping and history reconstruction.
pub fn project_hook_prompt_messages_for_model(
    mut input: Arc<[ResponseItem]>,
) -> Arc<[ResponseItem]> {
    fn is_host_hook_prompt(item: &ResponseItem) -> bool {
        matches!(item, ResponseItem::Message { id: Some(id), role, .. }
            if role == "user" && is_hook_prompt_message_id(id))
    }

    let Some(first_change) = input.iter().position(|item| {
        is_host_hook_prompt(item)
            && matches!(item, ResponseItem::Message { content, .. } if content.iter().any(
                |part| matches!(part, ContentItem::InputText { text } if hook_run_id_attribute(text).is_some())
            ))
    }) else {
        return input;
    };
    for item in Arc::make_mut(&mut input)[first_change..]
        .iter_mut()
        .filter(|item| is_host_hook_prompt(item))
    {
        let ResponseItem::Message { content, .. } = item else {
            continue;
        };
        for part in content {
            if let ContentItem::InputText { text } = part
                && let Some(attribute) = hook_run_id_attribute(text)
            {
                text.replace_range(attribute, "");
            }
        }
    }
    input
}

pub(super) fn hook_run_id_attribute(text: &str) -> Option<std::ops::Range<usize>> {
    // Match the serializer's opening tag without re-decoding or otherwise
    // rewriting the escaped prompt content.
    const OPEN: &str = "<hook_prompt";
    const ATTR: &str = "<hook_prompt hook_run_id=\"";
    let (value, _) = text.strip_prefix(ATTR)?.split_once("\">")?;
    Some(OPEN.len()..ATTR.len() + value.len() + 1)
}

pub fn parse_hook_prompt_message(
    id: Option<&str>,
    content: &[ContentItem],
) -> Option<HookPromptItem> {
    let fragments = content
        .iter()
        .map(|content_item| {
            let ContentItem::InputText { text } = content_item else {
                return None;
            };
            parse_hook_prompt_fragment(text)
        })
        .collect::<Option<Vec<_>>>()?;

    if fragments.is_empty() {
        return None;
    }

    Some(HookPromptItem::from_fragments(id, fragments))
}

pub fn parse_hook_prompt_fragment(text: &str) -> Option<HookPromptFragment> {
    let trimmed = text.trim();
    let mut deserializer = quick_xml::de::Deserializer::from_str(trimmed);
    let HookPromptRoot::HookPrompt(HookPromptXml { text, hook_run_id }) =
        HookPromptRoot::deserialize(&mut deserializer).ok()?;
    if !deserializer.is_empty() || hook_run_id.trim().is_empty() {
        return None;
    }

    Some(HookPromptFragment { text, hook_run_id })
}

pub(super) fn serialize_hook_prompt_fragment(text: &str, hook_run_id: &str) -> Option<String> {
    if hook_run_id.trim().is_empty() {
        return None;
    }
    to_xml_string(&HookPromptXml {
        text: text.to_string(),
        hook_run_id: hook_run_id.to_string(),
    })
    .ok()
}
