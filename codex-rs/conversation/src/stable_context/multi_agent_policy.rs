//! Owns the projection that keeps one current multi-agent policy body.

use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::MULTI_AGENT_MODE_OPEN_TAG;

use crate::context::MultiAgentModeInstructions;
use crate::stable_context::classification::following_text_slot;
use crate::stable_context::is_trusted_stable_context_item;

/// Only the canonical body is valid in the trusted delegation-policy slot.
/// This is a model-input projection, not a rewrite of saved conversation data.
pub(crate) fn retain_current_multi_agent_policy(items: &mut Vec<ResponseItem>) {
    let mut retained_policy = false;
    items.retain_mut(|item| {
        if !is_trusted_stable_context_item(item) {
            return true;
        }
        let ResponseItem::Message { role, content, .. } = item else {
            return true;
        };
        if role != "developer" {
            return true;
        }
        let had_content = !content.is_empty();
        let mut following_payload = false;
        content.retain(|part| {
            if std::mem::take(&mut following_payload) {
                return true;
            }
            let ContentItem::InputText { text } = part else {
                return true;
            };
            following_payload = following_text_slot(text).is_some();
            if !text.trim_start().starts_with(MULTI_AGENT_MODE_OPEN_TAG) {
                return true;
            }
            if retained_policy || !MultiAgentModeInstructions::is_current_text(text) {
                return false;
            }
            retained_policy = true;
            true
        });
        !had_content || !content.is_empty()
    });
}
