//! Nested tool payload construction.

use codex_code_mode::CodeModeToolKind;
use codex_tools::ToolName;
use serde_json::Value as JsonValue;

use crate::tools::context::ToolPayload;

pub(super) fn build_nested_tool_payload(
    tool_kind: CodeModeToolKind,
    tool_name: &ToolName,
    native_name: Option<&str>,
    input: Option<JsonValue>,
) -> Result<ToolPayload, String> {
    match tool_kind {
        CodeModeToolKind::Function if native_name == Some(codex_tools::TOOL_SEARCH_TOOL_NAME) => {
            build_tool_search_payload(tool_name, input)
        }
        CodeModeToolKind::Function => build_function_tool_payload(tool_name, input),
        CodeModeToolKind::Freeform => build_freeform_tool_payload(tool_name, input),
    }
}

fn expected_object(tool_name: &ToolName) -> String {
    format!("tool `{tool_name}` expects a JSON object for arguments")
}

fn build_tool_search_payload(
    tool_name: &ToolName,
    input: Option<JsonValue>,
) -> Result<ToolPayload, String> {
    let input = match input {
        None => serde_json::json!({}),
        Some(input @ JsonValue::Object(_)) => input,
        Some(_) => return Err(expected_object(tool_name)),
    };
    let arguments = serde_json::from_value(input)
        .map_err(|err| format!("failed to parse tool `{tool_name}` arguments: {err}"))?;
    Ok(ToolPayload::ToolSearch { arguments })
}

fn build_function_tool_payload(
    tool_name: &ToolName,
    input: Option<JsonValue>,
) -> Result<ToolPayload, String> {
    let arguments = serialize_function_tool_arguments(tool_name, input)?;
    Ok(ToolPayload::Function { arguments })
}

fn serialize_function_tool_arguments(
    tool_name: &ToolName,
    input: Option<JsonValue>,
) -> Result<String, String> {
    match input {
        None => Ok("{}".to_string()),
        Some(JsonValue::Object(map)) => serde_json::to_string(&JsonValue::Object(map))
            .map_err(|err| format!("failed to serialize tool `{tool_name}` arguments: {err}")),
        Some(_) => Err(expected_object(tool_name)),
    }
}

fn build_freeform_tool_payload(
    tool_name: &ToolName,
    input: Option<JsonValue>,
) -> Result<ToolPayload, String> {
    match input {
        Some(JsonValue::String(input)) => Ok(ToolPayload::Custom { input }),
        Some(JsonValue::Object(fields)) => match sole_text(fields) {
            Some(input) => Ok(ToolPayload::Custom { input }),
            None => Err(format!("tool `{tool_name}` expects a string input")),
        },
        _ => Err(format!("tool `{tool_name}` expects a string input")),
    }
}

/// `{input: "..."}` can only mean its text.
fn sole_text(fields: serde_json::Map<String, JsonValue>) -> Option<String> {
    let mut values = fields.into_values();
    match (values.next(), values.next()) {
        (Some(JsonValue::String(text)), None) => Some(text),
        _ => None,
    }
}
