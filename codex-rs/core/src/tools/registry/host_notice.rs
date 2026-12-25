//! Owns appending a host notice to a tool response.

use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseInputItem;
use serde_json::Value;

pub(in crate::tools::registry) fn with_operation_history_notice(
    mut response: ResponseInputItem,
    history: Option<&Value>,
) -> ResponseInputItem {
    let Some(history) = history else {
        return response;
    };
    let history = crate::tools::operation_history::retry_advice_for_delivery(history);
    let current = history.as_ref();
    // Preserve an existing JSON object as one parseable object, not JSON
    // followed by prose. Scalar/programmatic result shapes remain unchanged.
    if let ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } = &mut response
        && let FunctionCallOutputBody::Text(text) = &mut output.body
        && let Ok(mut value) = serde_json::from_str::<Value>(text)
        && let Some(fields) = value.as_object_mut()
    {
        match fields.entry("operation_history") {
            serde_json::map::Entry::Vacant(entry) => {
                entry.insert(current.clone());
            }
            serde_json::map::Entry::Occupied(entry) if entry.get() == current => {}
            serde_json::map::Entry::Occupied(_) => {
                // Keep the producer's JSON intact and add the current host notice separately.
                let notice = serde_json::json!({"operation_history": current}).to_string();
                return with_model_delivery_notice(response, Some(&notice));
            }
        }
        *text = value.to_string();
        return response;
    }
    // Appended notices are display. A first attempt without a fingerprint has
    // neither an earlier outcome nor a failure signature for this to carry.
    if current["previous_attempt_count"] == 0
        && current["last_unsuccessful_attempt"].is_null()
        && current["recovery_required"] != true
        && current["instance"]["fingerprint"].is_null()
    {
        return response;
    }
    let notice = serde_json::json!({"operation_history": current}).to_string();
    with_model_delivery_notice(response, Some(&notice))
}

pub(in crate::tools::registry) fn with_model_delivery_notice(
    mut response: ResponseInputItem,
    notice: Option<&str>,
) -> ResponseInputItem {
    let Some(notice) = notice else {
        return response;
    };
    match &mut response {
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => match &mut output.body {
            FunctionCallOutputBody::Text(text) => {
                text.push_str("\n\nHost settlement: ");
                text.push_str(notice);
            }
            FunctionCallOutputBody::ContentItems(items) => {
                items.push(FunctionCallOutputContentItem::InputText {
                    text: notice.to_string(),
                })
            }
        },
        ResponseInputItem::McpToolCallOutput { output, .. } => output
            .content
            .push(serde_json::json!({"type":"text", "text":notice})),
        _ => {}
    }
    response
}
