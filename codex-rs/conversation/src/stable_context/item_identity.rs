//! Owns the item-ID namespaces reserved for host-written context.

use codex_context_fragments::is_trusted_stable_context_id;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ResponseItem;

use crate::context_manager::TURN_ADVICE_ITEM_ID_PREFIX;

const PROVIDER_ITEM_ID_BASE: &str = "msg_provider";
const PROVIDER_ITEM_ID_PREFIX: &str = "msg_provider_";
/// Identifies a notice of tool calls that have no durable result.
pub const UNSETTLED_TOOLS_ITEM_ID_BASE: &str = "msg_sctx_unsettled_tools";
const UNSETTLED_TOOLS_ITEM_ID_PREFIX: &str = "msg_sctx_unsettled_tools_";

const TRUSTED_STABLE_CONTEXT_ITEM_ID_BASE: &str = "msg_sctx";

/// Marks a message as stable context emitted by a trusted core producer.
///
/// The marker uses the existing durable response-item ID field so it survives
/// rollout persistence and compaction without extending strongly typed
/// Responses metadata. Ordinary user messages receive `msg_<item-id>` IDs at
/// ingestion and therefore cannot acquire this core-owned prefix from text.
/// Provider output is normalized at the response-stream boundary to reserve it.
pub fn mark_trusted_stable_context_item(item: &mut ResponseItem) {
    let ResponseItem::Message { id, .. } = item else {
        return;
    };
    if id.as_ref().is_some_and(is_trusted_stable_context_id) {
        return;
    }
    *id = Some(ResponseItemId::new(TRUSTED_STABLE_CONTEXT_ITEM_ID_BASE));
}

/// Keep provider IDs outside the namespaces reserved for local context, user input,
/// and loader-owned integrity diagnostics.
/// The deterministic replacement keeps added/done events and response history
/// aligned without changing ordinary provider IDs or durable local context IDs.
pub fn normalize_provider_context_item_id(item: &mut ResponseItem) {
    if !provider_context_item_id_needs_normalization(item) {
        return;
    }
    if let ResponseItem::Message { id: Some(id), .. } = item {
        *id = ResponseItemId::with_suffix(PROVIDER_ITEM_ID_BASE, id.as_str());
    }
}

pub fn provider_context_item_id_needs_normalization(item: &ResponseItem) -> bool {
    if let ResponseItem::Message { id: Some(id), .. } = item
        && (is_trusted_stable_context_id(id)
            || codex_context_fragments::is_code_mode_notification_id(id)
            || crate::event_mapping::is_user_input_item_id(id)
            || codex_rollout::is_rollout_reconstruction_notice_id(id)
            || id.as_str().starts_with(TURN_ADVICE_ITEM_ID_PREFIX)
            || id.as_str().starts_with(PROVIDER_ITEM_ID_PREFIX))
    {
        true
    } else {
        false
    }
}

pub fn is_trusted_stable_context_item(item: &ResponseItem) -> bool {
    item.id().is_some_and(is_trusted_stable_context_id)
}

/// Resume-owned uncertainty, not a quoted warning or a provider-created message.
/// The enclosing stable-context namespace is already reserved at provider ingress.
pub fn is_unsettled_tool_recovery_notice(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { id: Some(id), role, .. }
        if role == "developer" && id.as_str().starts_with(UNSETTLED_TOOLS_ITEM_ID_PREFIX))
}
