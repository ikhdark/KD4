//! Owns replacing the text of a response item without losing its other content.

use codex_protocol::artifact::script_pages::serialized_len as serialized_json_byte_cost;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use serde_json::Value;

pub(in crate::tools::registry::output_projection) fn project_borrowed_response_item(
    original: &ResponseInputItem,
    rendered: String,
    preserve_non_text_content: bool,
) -> ResponseInputItem {
    let project_function = |output: &FunctionCallOutputPayload, rendered| {
        let body = match &output.body {
            FunctionCallOutputBody::ContentItems(items) if preserve_non_text_content => {
                FunctionCallOutputBody::ContentItems(
                    std::iter::once(FunctionCallOutputContentItem::InputText { text: rendered })
                        .chain(items.iter().filter(|item| {
                            !matches!(item, FunctionCallOutputContentItem::InputText { .. })
                        }).cloned())
                        .collect(),
                )
            }
            _ => FunctionCallOutputBody::Text(rendered),
        };
        FunctionCallOutputPayload { body, success: output.success }
    };
    match original {
        ResponseInputItem::FunctionCallOutput { call_id, output } => {
            ResponseInputItem::FunctionCallOutput {
                call_id: call_id.clone(),
                output: project_function(output, rendered),
            }
        }
        ResponseInputItem::CustomToolCallOutput { call_id, name, output } => {
            ResponseInputItem::CustomToolCallOutput {
                call_id: call_id.clone(),
                name: name.clone(),
                output: project_function(output, rendered),
            }
        }
        ResponseInputItem::McpToolCallOutput { call_id, output } => {
            let mut content = vec![serde_json::json!({ "type": "text", "text": rendered })];
            if preserve_non_text_content {
                content.extend(output.content.iter().filter(|item| {
                    item.get("type").and_then(Value::as_str) != Some("text")
                }).cloned());
            }
            ResponseInputItem::McpToolCallOutput {
                call_id: call_id.clone(),
                output: CallToolResult {
                    content,
                    structured_content: None,
                    is_error: output.is_error,
                    meta: output.meta.clone(),
                },
            }
        }
        other => other.clone(),
    }
}

pub(in crate::tools::registry::output_projection) fn projected_response_item(
    original: ResponseInputItem,
    rendered: String,
    preserve_non_text_content: bool,
) -> ResponseInputItem {
    match original {
        ResponseInputItem::FunctionCallOutput {
            call_id,
            mut output,
        } => {
            output.body =
                projected_function_output_body(output.body, rendered, preserve_non_text_content);
            ResponseInputItem::FunctionCallOutput { call_id, output }
        }
        ResponseInputItem::CustomToolCallOutput {
            call_id,
            name,
            mut output,
        } => {
            output.body =
                projected_function_output_body(output.body, rendered, preserve_non_text_content);
            ResponseInputItem::CustomToolCallOutput {
                call_id,
                name,
                output,
            }
        }
        ResponseInputItem::McpToolCallOutput {
            call_id,
            mut output,
        } => {
            if preserve_non_text_content {
                output
                    .content
                    .retain(|item| item.get("type").and_then(Value::as_str) != Some("text"));
            } else {
                output.content.clear();
            }
            output.content.insert(
                0,
                serde_json::json!({
                    "type": "text",
                    "text": rendered,
                }),
            );
            output.structured_content = None;
            ResponseInputItem::McpToolCallOutput { call_id, output }
        }
        original => original,
    }
}

fn projected_function_output_body(
    original: FunctionCallOutputBody,
    rendered: String,
    preserve_non_text_content: bool,
) -> FunctionCallOutputBody {
    if !preserve_non_text_content {
        return FunctionCallOutputBody::Text(rendered);
    }
    let FunctionCallOutputBody::ContentItems(items) = original else {
        return FunctionCallOutputBody::Text(rendered);
    };
    FunctionCallOutputBody::ContentItems(
        std::iter::once(FunctionCallOutputContentItem::InputText { text: rendered })
            .chain(
                items.into_iter().filter(|item| {
                    !matches!(item, FunctionCallOutputContentItem::InputText { .. })
                }),
            )
            .collect(),
    )
}

pub(in crate::tools::registry) fn preserved_non_text_content(response: &ResponseInputItem) -> Vec<Value> {
    let output = match response {
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => output,
        ResponseInputItem::McpToolCallOutput { output, .. } => {
            return output
                .content
                .iter()
                .filter(|item| item.get("type").and_then(Value::as_str) != Some("text"))
                .cloned()
                .collect();
        }
        _ => return Vec::new(),
    };
    let FunctionCallOutputBody::ContentItems(items) = &output.body else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|item| !matches!(item, FunctionCallOutputContentItem::InputText { .. }))
        .filter_map(|item| serde_json::to_value(item).ok())
        .collect()
}

pub(in crate::tools::registry::output_projection) fn non_text_projection_token_cost(content: &[Value]) -> usize {
    // Typed images are charged and validated by image_preparation, not by
    // serializing their base64 as text. MCP's native content remains separate.
    let text_budgeted = content
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) != Some("input_image"))
        .collect::<Vec<_>>();
    if text_budgeted.is_empty() {
        return 0;
    }
    serialized_json_byte_cost(&text_budgeted)
        .map(|bytes| codex_utils_string::TokenCountEstimate::from_byte_count(bytes).tokens())
        .unwrap_or(usize::MAX)
}

pub(in crate::tools::registry::output_projection) fn non_text_projection_byte_cost(content: &[Value]) -> usize {
    if content.is_empty() {
        return 0;
    }
    serialized_json_byte_cost(content).unwrap_or(usize::MAX)
}
