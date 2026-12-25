//! Owns the conversion of a provider response into a Code Mode value.

use codex_protocol::models::DEFAULT_IMAGE_DETAIL;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseInputItem;
use serde_json::Value as JsonValue;

use super::mcp::mcp_code_mode_result;

pub(super) fn response_input_to_code_mode_result(response: ResponseInputItem) -> JsonValue {
    match response {
        ResponseInputItem::Message { content, .. } => content_items_to_code_mode_result(
            content
                .into_iter()
                .map(|item| match item {
                    codex_protocol::models::ContentItem::InputText { text }
                    | codex_protocol::models::ContentItem::OutputText { text }
                    | codex_protocol::models::ContentItem::Refusal { refusal: text } => {
                        FunctionCallOutputContentItem::InputText { text }
                    }
                    codex_protocol::models::ContentItem::InputImage { image_url, detail, .. } => {
                        FunctionCallOutputContentItem::InputImage {
                            image_url,
                            detail: detail.or(Some(DEFAULT_IMAGE_DETAIL)),
                        }
                    }
                })
                .collect::<Vec<_>>(),
        ),
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => match output.body {
            FunctionCallOutputBody::Text(text) => JsonValue::String(text),
            FunctionCallOutputBody::ContentItems(items) => {
                content_items_to_code_mode_result(items)
            }
        },
        ResponseInputItem::ToolSearchOutput {
            status,
            execution,
            tools,
            omitted_result_count,
            ..
        } => serde_json::json!({
            "status": status,
            "execution": execution,
            "tools": tools,
            "omitted_result_count": omitted_result_count,
        }),
        ResponseInputItem::McpToolCallOutput { output, .. } => mcp_code_mode_result(&output),
    }
}

fn content_items_to_code_mode_result(items: Vec<FunctionCallOutputContentItem>) -> JsonValue {
    if items.iter().any(|item| {
        matches!(item, FunctionCallOutputContentItem::InputImage { image_url, .. }
            if !image_url.trim().is_empty())
    }) {
        // Keep media typed and ordered for the JS caller. The caller chooses
        // whether to emit the image; converting to text here loses that choice.
        let content = items
            .into_iter()
            .filter_map(|item| {
                let mut fields = serde_json::Map::new();
                match item {
                    FunctionCallOutputContentItem::InputText { text } if !text.trim().is_empty() => {
                        fields.insert("type".into(), JsonValue::String("input_text".into()));
                        fields.insert("text".into(), JsonValue::String(text));
                    }
                    FunctionCallOutputContentItem::InputImage { image_url, detail }
                        if !image_url.trim().is_empty() =>
                    {
                        fields.insert("type".into(), JsonValue::String("input_image".into()));
                        fields.insert("image_url".into(), JsonValue::String(image_url));
                        if let Some(detail) = detail {
                            fields.insert("detail".into(), serde_json::json!(detail));
                        }
                    }
                    _ => return None, // Includes opaque encrypted content.
                }
                Some(JsonValue::Object(fields))
            })
            .collect();
        let mut result = serde_json::Map::new();
        result.insert("content".into(), JsonValue::Array(content));
        return JsonValue::Object(result);
    }

    let mut output = String::new();
    for text in items.iter().filter_map(|item| match item {
        FunctionCallOutputContentItem::InputText { text } if !text.trim().is_empty() => {
            Some(text.as_str())
        }
        _ => None,
    }) {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(text);
    }
    JsonValue::String(output)
}
