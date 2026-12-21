//! Shared rollback eligibility for model reconstruction and client history.
use crate::is_code_mode_notification_id;
use crate::user_context::is_contextual_user_message_content;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ResponseItem;

pub fn is_trusted_stable_context_id(id: &ResponseItemId) -> bool {
    id.as_str().starts_with("msg_sctx_")
}

pub fn is_user_input_item_id(id: &str) -> bool {
    id.starts_with("msg_user_")
}

pub fn is_user_turn_boundary(item: &ResponseItem) -> bool {
    match item {
        // This durable namespace is reserved at provider ingress and assigned
        // only by trusted context producers. Text alone is not provenance.
        ResponseItem::Message { id: Some(id), .. }
            if is_trusted_stable_context_id(id) => false,
        ResponseItem::Message { id: Some(id), role, .. }
            if role == "user" && is_code_mode_notification_id(id) => false,
        ResponseItem::AgentMessage { .. } => true,
        ResponseItem::Message {
            id, role, content, ..
        } if role == "user" => {
            id.as_ref().is_some_and(|id| is_user_input_item_id(id))
                || !is_contextual_user_message_content(content)
        }
        _ => false,
    }
}
