//! Owns the rule for when two requests are identical on the wire.

use std::sync::Arc;

use codex_api::ResponsesApiRequest;
use codex_api::TextControls;
use codex_protocol::models::ResponseItem;
use sha2::Digest;
use sha2::Sha256;

use super::WEBSOCKET_HISTORY_NORMALIZATION_POLICY_VERSION;
use super::WEBSOCKET_REQUEST_FINGERPRINT_DOMAIN;

pub(crate) fn omit_response_item_id_from_wire(item: &ResponseItem) -> bool {
    item.id().is_some_and(|id| {
        !id.is_prefixed()
            || (id.len() > 64 && id.chars().take(65).count() > 64)
    })
}

/// The Responses API rejects the harness's omitted-result count on a client
/// tool search result, failing every direct-mode turn that searched. Durable
/// history keeps the count; `status` still reports an incomplete search.
pub(super) fn omit_tool_search_count_from_wire(item: &ResponseItem) -> bool {
    matches!(
        item,
        ResponseItem::ToolSearchOutput { omitted_result_count: Some(_), .. }
    )
}

pub(super) fn clear_tool_search_count(item: &mut ResponseItem) {
    if let ResponseItem::ToolSearchOutput { omitted_result_count, .. } = item {
        *omitted_result_count = None;
    }
}

pub(super) fn normalized_websocket_history_item(
    item: &ResponseItem,
) -> std::borrow::Cow<'_, ResponseItem> {
    // Normal and rebuilt requests can reach prefix comparison before or after
    // wire preparation. An ID or count neither path can send is not a prefix change.
    let strip_id = omit_response_item_id_from_wire(item);
    if !strip_id
        && item.internal_chat_message_metadata_passthrough().is_none()
        && !omit_tool_search_count_from_wire(item)
    {
        return std::borrow::Cow::Borrowed(item);
    }
    let mut normalized = item.clone();
    normalized.clear_internal_chat_message_metadata_passthrough();
    clear_tool_search_count(&mut normalized);
    if strip_id {
        normalized.set_id(/*new_id*/ None);
    }
    std::borrow::Cow::Owned(normalized)
}

// Input is compared through the normalized prefix chain. Per-request service tier,
// delivery-only stream options, diagnostic comparisons and client metadata do not
// affect previous_response_id reuse. Keep this destructuring exhaustive so new
// fields require an explicit reuse decision.
// Both equality and fingerprinting use this same ordered projection. Tool
// choice is checked separately for generation-local changes on OpenAI Responses Lite.
fn responses_request_reuse_properties(
    request: &ResponsesApiRequest,
) -> impl serde::Serialize + PartialEq + '_ {
    let ResponsesApiRequest {
        model,
        input: _,
        tool_choice: _,
        parallel_tool_calls,
        reasoning,
        store,
        stream,
        include,
        service_tier: _,
        prompt_cache_key,
        prompt_cache_options: _,
        text,
        client_metadata: _,
    } = request;
    (
        model,
        parallel_tool_calls,
        reasoning,
        store,
        stream,
        include,
        prompt_cache_key,
        text,
    )
}

pub(super) fn responses_request_properties_fingerprint(
    request: &ResponsesApiRequest,
) -> serde_json::Result<[u8; 32]> {
    let serialized = serde_json::to_vec(&responses_request_reuse_properties(request))?;
    let mut hasher = Sha256::new();
    hasher.update(WEBSOCKET_REQUEST_FINGERPRINT_DOMAIN);
    hasher.update(WEBSOCKET_HISTORY_NORMALIZATION_POLICY_VERSION.to_be_bytes());
    hasher.update((serialized.len() as u64).to_be_bytes());
    hasher.update(serialized);
    Ok(hasher.finalize().into())
}

// This is intentionally not a `PartialEq` implementation: request equality includes `input` and
// `client_metadata`, while websocket reuse compares the input separately and ignores metadata.
pub(super) fn responses_request_properties_match(
    previous: &ResponsesApiRequest,
    current: &ResponsesApiRequest,
) -> bool {
    responses_request_reuse_properties(previous) == responses_request_reuse_properties(current)
        && responses_request_json_serialization_matches(previous, current)
}

// Value equality ignores object insertion order, while the reuse fingerprint
// includes it. Check the JSON-bearing properties before inheriting that digest.
fn responses_request_json_serialization_matches(
    previous: &ResponsesApiRequest,
    current: &ResponsesApiRequest,
) -> bool {
    fn schema(text: &Option<TextControls>) -> Option<&Arc<serde_json::Value>> {
        text.as_ref()
            .and_then(|text| text.format.as_ref())
            .map(|format| &format.schema)
    }
    match (schema(&previous.text), schema(&current.text)) {
        (Some(previous), Some(current)) => {
            Arc::ptr_eq(previous, current) || ordered_json_values_match(previous, current)
        }
        (None, None) => true,
        _ => false,
    }
}

pub(in crate::client) fn ordered_json_values_match(previous: &serde_json::Value, current: &serde_json::Value) -> bool {
    if std::ptr::eq(previous, current) {
        return true;
    }
    match (previous, current) {
        (serde_json::Value::Object(previous), serde_json::Value::Object(current)) => {
            previous.len() == current.len()
                && previous.iter().zip(current.iter()).all(|((previous_key, previous), (current_key, current))| {
                    previous_key == current_key && ordered_json_values_match(previous, current)
                })
        }
        (serde_json::Value::Array(previous), serde_json::Value::Array(current)) => {
            ordered_json_slices_match(previous, current)
        }
        // The workspace enables arbitrary_precision, retaining the exact lexeme.
        (serde_json::Value::Number(previous), serde_json::Value::Number(current)) => {
            previous.as_str() == current.as_str()
        }
        _ => previous == current,
    }
}

fn ordered_json_slices_match(previous: &[serde_json::Value], current: &[serde_json::Value]) -> bool {
    previous.len() == current.len()
        && previous
            .iter()
            .zip(current)
            .all(|(previous, current)| ordered_json_values_match(previous, current))
}

// Keep opaque history unchanged on the wire. Value equality alone does not
// prove that the provider saw the same declaration, arguments or error.
fn response_item_json_matches(previous: &ResponseItem, current: &ResponseItem) -> bool {
    match (previous, current) {
        (
            ResponseItem::AdditionalTools { tools: previous, .. },
            ResponseItem::AdditionalTools { tools: current, .. },
        ) => Arc::ptr_eq(previous, current) || ordered_json_slices_match(previous, current),
        (
            ResponseItem::ToolSearchOutput { tools: previous, .. },
            ResponseItem::ToolSearchOutput { tools: current, .. },
        ) => ordered_json_slices_match(previous, current),
        (
            ResponseItem::ToolSearchCall { arguments: previous, .. },
            ResponseItem::ToolSearchCall { arguments: current, .. },
        ) => ordered_json_values_match(previous, current),
        (
            ResponseItem::ImageGenerationCall { error: previous, .. },
            ResponseItem::ImageGenerationCall { error: current, .. },
        ) => match (previous, current) {
            (Some(previous), Some(current)) => ordered_json_values_match(previous, current),
            (None, None) => true,
            _ => false,
        },
        // The caller has already checked the item variant and non-JSON fields.
        _ => true,
    }
}

/// The exact prefix rule: equal after wire normalization, and opaque JSON
/// unchanged in key order and numeric lexeme.
pub(crate) fn websocket_history_items_match(
    previous: &ResponseItem,
    current: &ResponseItem,
) -> bool {
    (previous == current
        || normalized_websocket_history_item(previous)
            == normalized_websocket_history_item(current))
        && response_item_json_matches(previous, current)
}
