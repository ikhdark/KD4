//! Owns how collaboration results are serialized for each output surface.

use codex_protocol::models::ResponseInputItem;
use codex_tools::ToolOutputProjectionMetadata;
use serde::Serialize;
use serde_json::Value as JsonValue;

use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;

fn serialization_error(tool_name: &str, err: serde_json::Error) -> JsonValue {
    JsonValue::String(format!("failed to serialize {tool_name} result: {err}"))
}

pub(crate) fn tool_output_json_text<T>(value: &T, tool_name: &str) -> String
where
    T: Serialize,
{
    serde_json::to_string(value).unwrap_or_else(|err| serialization_error(tool_name, err).to_string())
}

pub(crate) fn tool_output_response_item<T>(
    call_id: &str,
    payload: &ToolPayload,
    value: &T,
    success: Option<bool>,
    tool_name: &str,
) -> ResponseInputItem
where
    T: Serialize,
{
    FunctionToolOutput::from_text(tool_output_json_text(value, tool_name), success)
        .to_response_item(call_id, payload)
}

pub(crate) fn tool_output_code_mode_result<T>(value: &T, tool_name: &str) -> JsonValue
where
    T: Serialize,
{
    serde_json::to_value(value).unwrap_or_else(|err| serialization_error(tool_name, err))
}

pub(crate) fn tool_output_projection_metadata<T>(
    value: &T,
    success: bool,
) -> Option<ToolOutputProjectionMetadata>
where
    T: Serialize,
{
    serde_json::to_value(value)
        .ok()
        .map(|value| ToolOutputProjectionMetadata::from_json(&value, success, None))
}

// Pass-through JSON only. Wait leaves response success unspecified; metadata
// and canonical recovery can differ by producer even with the same wire shape.
macro_rules! json_output_methods {
    ($tool_name:expr, $response_success:expr) => {
        fn log_preview(&self) -> String {
            tool_output_json_text(self, $tool_name)
        }

        fn success_for_logging(&self) -> bool {
            true
        }

        fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
            tool_output_response_item(call_id, payload, self, $response_success, $tool_name)
        }

        fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
            tool_output_code_mode_result(self, $tool_name)
        }
    };
}

macro_rules! impl_json_output {
    ($output:ty, $tool_name:expr) => {
        impl ToolOutput for $output {
            json_output_methods!($tool_name, Some(true));

            fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
                tool_output_projection_metadata(self, self.success_for_logging())
            }
        }
    };
}
