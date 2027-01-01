use crate::context_manager::truncate_function_output_payload;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::tool_failure::ToolFailure;
use codex_tools::CanonicalToolResult;
use codex_tools::ToolOutputProjectionMetadata;
use codex_tools::sanitize_original_image_detail;
use codex_tools::telemetry_preview_body;
use codex_tools::telemetry_preview_json;
use codex_utils_output_truncation::TruncationPolicy;
use serde_json::Value as JsonValue;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use codex_tools::ToolOutput;
use codex_tools::ToolPayload;

use super::semantic_evidence_sampling_signal;
use super::semantic_failure_sampling_signal;

const IMAGE_INPUT_UNSUPPORTED: &str =
    "<image content omitted because you do not support image input>";

#[derive(Clone, Debug)]
pub struct McpToolOutput {
    result: CallToolResult,
    tool_input: JsonValue,
    failure: Option<ToolFailure>,
    wall_time: Duration,
    supports_image_input: bool,
    original_image_detail_supported: bool,
    truncation_policy: TruncationPolicy,
    projections: Arc<McpToolOutputProjections>,
}

#[derive(Debug, Default)]
struct McpToolOutputProjections {
    raw_json: OnceLock<Result<JsonValue, String>>,
    provider_payload: OnceLock<FunctionCallOutputPayload>,
}

impl ToolOutput for McpToolOutput {
    fn tool_failure(&self) -> Option<ToolFailure> {
        self.failure.clone()
    }

    fn log_preview(&self) -> String {
        let payload = self.provider_payload();
        telemetry_preview_body(&payload.body).unwrap_or_else(|| {
            telemetry_preview_json(&self.result.content)
                .unwrap_or_else(codex_tools::mcp_serialization_error)
        })
    }

    fn success_for_logging(&self) -> bool {
        self.result.success()
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        self.raw_json_projection()
            .ok()
            .cloned()
            .map(|semantic_evidence| {
                if self.result.success() {
                    semantic_evidence_sampling_signal(semantic_evidence)
                } else {
                    semantic_failure_sampling_signal(semantic_evidence)
                }
            })
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        let value = self.raw_json_projection().ok()?;
        Some(ToolOutputProjectionMetadata::from_mcp_json(&self.result, value))
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<CanonicalToolResult> {
        self.raw_json_projection()
            .ok()
            .cloned()
            .map(CanonicalToolResult::json)
    }

    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        ResponseInputItem::FunctionCallOutput {
            call_id: call_id.to_string(),
            output: self.provider_payload().clone(),
        }
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        let mut value = self.raw_json_projection().map_or_else(
            |err| JsonValue::String(codex_tools::mcp_serialization_error(err)),
            Clone::clone,
        );
        if let Some(failure) = &self.failure {
            if let Some(fields) = value.as_object_mut() {
                fields.insert("tool_failure".into(), serde_json::json!(failure));
            } else {
                return serde_json::json!({"output": value, "tool_failure": failure});
            }
        }
        value
    }

    fn post_tool_use_input(&self, _payload: &ToolPayload) -> Option<JsonValue> {
        Some(self.tool_input.clone())
    }

    fn post_tool_use_response(&self, _call_id: &str, _payload: &ToolPayload) -> Option<JsonValue> {
        self.raw_json_projection().ok().cloned()
    }
}

impl McpToolOutput {
    pub(crate) fn new(
        result: CallToolResult,
        tool_input: JsonValue,
        wall_time: Duration,
        supports_image_input: bool,
        original_image_detail_supported: bool,
        truncation_policy: TruncationPolicy,
    ) -> Self {
        Self {
            result,
            tool_input,
            wall_time,
            supports_image_input,
            original_image_detail_supported,
            truncation_policy,
            failure: None,
            projections: Arc::new(McpToolOutputProjections::default()),
        }
    }

    pub(crate) fn with_owner_failure(mut self, failure: Option<ToolFailure>) -> Self {
        self.failure = failure;
        self
    }

    fn raw_json_projection(&self) -> Result<&JsonValue, &str> {
        match self
            .projections
            .raw_json
            .get_or_init(|| serde_json::to_value(&self.result).map_err(|err| err.to_string()))
        {
            Ok(value) => Ok(value),
            Err(error) => Err(error),
        }
    }

    fn provider_payload(&self) -> &FunctionCallOutputPayload {
        self.projections
            .provider_payload
            .get_or_init(|| self.build_provider_payload())
    }

    fn build_provider_payload(&self) -> FunctionCallOutputPayload {
        let mut payload = self.result.as_function_call_output_payload();
        if let Some(items) = payload.content_items_mut() {
            // Images and opaque blocks are indivisible and are not counted by
            // the text truncator. Bound their count and encoded transport
            // footprint separately so usable images aren't charged as text.
            const MAX_NON_TEXT_ITEMS: usize = 16;
            const MAX_NON_TEXT_BYTES: usize = 16 * 1024 * 1024;
            let mut items_left = MAX_NON_TEXT_ITEMS;
            let mut bytes_left = MAX_NON_TEXT_BYTES;
            let mut told_about_image_support = false;
            items.retain_mut(|item| {
                let bytes = match item {
                    FunctionCallOutputContentItem::InputText { .. } => return true,
                    FunctionCallOutputContentItem::InputImage { image_url, .. } => {
                        if !self.supports_image_input {
                            if told_about_image_support {
                                return false;
                            }
                            told_about_image_support = true;
                            *item = FunctionCallOutputContentItem::InputText {
                                text: IMAGE_INPUT_UNSUPPORTED
                                    .into(),
                            };
                            return true;
                        }
                        image_url.len()
                    }
                    FunctionCallOutputContentItem::EncryptedContent { encrypted_content } => {
                        encrypted_content.len()
                    }
                };
                if items_left == 0 || bytes > bytes_left {
                    return false;
                }
                items_left -= 1;
                bytes_left -= bytes;
                true
            });
            sanitize_original_image_detail(self.original_image_detail_supported, items);
        }

        let wall_time_seconds = self.wall_time.as_secs_f64();
        let header = format!("Wall time: {wall_time_seconds:.4} seconds\nOutput:");

        match &mut payload.body {
            FunctionCallOutputBody::Text(text) => {
                if text.is_empty() {
                    *text = header;
                } else {
                    *text = format!("{header}\n{text}");
                }
            }
            FunctionCallOutputBody::ContentItems(items) => {
                items.insert(0, FunctionCallOutputContentItem::InputText { text: header });
            }
        }

        // This is the context-injection form, so keep it aligned with the
        // function-call output truncation that conversation history already
        // applies. Code-mode consumers still get the raw `CallToolResult`.
        //
        // The text is serialized again inside the Responses payload, so allow
        // a small buffer for JSON escaping and wrapper overhead.
        truncate_function_output_payload(&payload, self.truncation_policy * 1.2)
    }
}
