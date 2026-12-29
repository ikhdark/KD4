//! Owns adding the retry advice to a tool response.

use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseInputItem;
use serde_json::Value;

pub(in crate::tools::registry) fn with_retry_advice(
    mut response: ResponseInputItem,
    record: Option<&Value>,
) -> ResponseInputItem {
    let Some(advice) = record.and_then(crate::tools::operation_history::retry_advice) else {
        return response;
    };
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
                entry.insert(advice);
            }
            serde_json::map::Entry::Occupied(entry) if *entry.get() == advice => {}
            serde_json::map::Entry::Occupied(_) => {
                // Keep the producer's JSON intact and add the advice separately.
                return with_separate_advice(response, &advice);
            }
        }
        *text = value.to_string();
        return response;
    }
    with_separate_advice(response, &advice)
}

fn with_separate_advice(mut response: ResponseInputItem, advice: &Value) -> ResponseInputItem {
    let notice = serde_json::json!({"operation_history": advice}).to_string();
    match &mut response {
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => match &mut output.body {
            FunctionCallOutputBody::Text(text) => {
                text.push_str("\n\nHost settlement: ");
                text.push_str(&notice);
            }
            FunctionCallOutputBody::ContentItems(items) => {
                items.push(FunctionCallOutputContentItem::InputText { text: notice })
            }
        },
        ResponseInputItem::McpToolCallOutput { output, .. } => output
            .content
            .push(serde_json::json!({"type":"text", "text":notice})),
        _ => {}
    }
    response
}
