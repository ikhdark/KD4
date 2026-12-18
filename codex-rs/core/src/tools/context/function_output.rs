use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::function_call_output_content_items_to_text;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_protocol::tool_failure::ToolFailure;
use codex_tools::CanonicalToolResult;
use codex_tools::CodeModeToolSearchStatus;
use codex_tools::ToolOutputDiagnosticClass;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputOutcomeContext;
use codex_tools::ToolOutputProjectionMetadata;
use codex_tools::ToolOutputSkipDisposition;
use codex_tools::code_mode_tool_search_result;
use codex_tools::telemetry_preview_json;
use codex_tools::telemetry_preview_text_parts;
use serde_json::Value as JsonValue;
use codex_tools::ToolOutput;
use codex_tools::ToolPayload;

use super::function_tool_response;

#[derive(Clone)]
pub struct ToolSearchOutput {
    pub search_complete: bool,
    pub tools: Vec<JsonValue>,
    pub omitted_result_count: usize,
    pub activated_omitted_tools: Vec<String>,
    pub unactivated_matches: Vec<String>,
    pub unmatched_identifiers: Vec<String>,
    pub exact_name_ambiguity: Option<JsonValue>,
}

impl ToolOutput for ToolSearchOutput {
    fn log_preview(&self) -> String {
        telemetry_preview_json(&self.tools)
            .unwrap_or_else(|err| format!("failed to serialize tool_search output: {err}"))
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        ResponseInputItem::ToolSearchOutput {
            call_id: call_id.to_string(),
            status: if self.search_complete {
                "completed".to_string()
            } else {
                "incomplete".to_string()
            },
            execution: "client".to_string(),
            tools: self.tools.clone(),
            omitted_result_count: Some(self.omitted_result_count),
        }
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        let status = if self.search_complete {
            CodeModeToolSearchStatus::Completed
        } else {
            CodeModeToolSearchStatus::Incomplete
        };
        let mut result = code_mode_tool_search_result(
            status,
            self.tools.clone(),
            Some(self.omitted_result_count),
        );
        if !self.activated_omitted_tools.is_empty() {
            result["activated_omitted_tools"] = serde_json::json!(self.activated_omitted_tools);
            result["resolution"] = serde_json::json!({"helper":"resolve_tool", "argument":"exact activated_omitted_tools name"});
        }
        if !self.unactivated_matches.is_empty() {
            result["unactivated_matches"] = serde_json::json!(self.unactivated_matches);
        }
        if !self.unmatched_identifiers.is_empty() {
            result["unmatched_identifiers"] = serde_json::json!(self.unmatched_identifiers);
        }
        if let Some(ambiguity) = &self.exact_name_ambiguity {
            result["exact_name_ambiguity"] = ambiguity.clone();
        }
        result
    }
}

pub struct FunctionToolOutput {
    /// Control and recovery information that must survive output projection.
    pub essential_inline: serde_json::Map<String, JsonValue>,
    pub body: Vec<FunctionCallOutputContentItem>,
    /// Complete provider result used only for canonical artifact admission when
    /// `body` is a bounded model-facing projection.
    pub canonical_body: Option<Vec<FunctionCallOutputContentItem>>,
    pub success: Option<bool>,
    pub outcome: Option<ToolOutputOutcome>,
    pub post_tool_use_response: Option<JsonValue>,
    /// Private signal consumed by the request-local turn execution control. This is
    /// never included in the model-facing tool result or public protocol.
    pub sampling_request_signal: Option<JsonValue>,
    pub deterministic_continuation_receipts: Vec<TurnTimingDeterministicContinuationReceipt>,
    pub deterministic_continuation_owner_key: Option<String>,
    pub skip_disposition: Option<ToolOutputSkipDisposition>,
}


impl FunctionToolOutput {
    pub fn from_text(text: String, success: Option<bool>) -> Self {
        Self {
            essential_inline: Default::default(),
            body: vec![FunctionCallOutputContentItem::InputText { text }],
            canonical_body: None,
            success,
            outcome: None,
            post_tool_use_response: None,
            sampling_request_signal: None,
            deterministic_continuation_receipts: Vec::new(),
            deterministic_continuation_owner_key: None,
            skip_disposition: None,
        }
    }

    pub fn from_content(
        content: Vec<FunctionCallOutputContentItem>,
        success: Option<bool>,
    ) -> Self {
        Self {
            essential_inline: Default::default(),
            body: content,
            canonical_body: None,
            success,
            outcome: None,
            post_tool_use_response: None,
            sampling_request_signal: None,
            deterministic_continuation_receipts: Vec::new(),
            deterministic_continuation_owner_key: None,
            skip_disposition: None,
        }
    }

    pub(crate) fn with_sampling_request_signal(mut self, signal: JsonValue) -> Self {
        self.sampling_request_signal = Some(signal);
        self
    }

    pub(crate) fn with_canonical_body(
        mut self,
        content: Vec<FunctionCallOutputContentItem>,
    ) -> Self {
        self.canonical_body = Some(content);
        self
    }

    pub(crate) fn with_deterministic_continuation_receipt(
        mut self,
        receipt: TurnTimingDeterministicContinuationReceipt,
    ) -> Self {
        self.deterministic_continuation_receipts.push(receipt);
        self
    }

    pub(crate) fn with_deterministic_continuation_owner_key(mut self, owner_key: String) -> Self {
        self.deterministic_continuation_owner_key = Some(owner_key);
        self
    }

    pub(crate) fn with_skip_disposition(mut self, disposition: ToolOutputSkipDisposition) -> Self {
        self.outcome = Some(ToolOutputOutcome::Skipped);
        self.success = None;
        self.skip_disposition = Some(disposition);
        self
    }

    pub(crate) fn with_outcome(mut self, outcome: ToolOutputOutcome) -> Self {
        self.outcome = Some(outcome);
        self.success = match outcome {
            ToolOutputOutcome::Success => Some(true),
            ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut => Some(false),
            ToolOutputOutcome::Yielded | ToolOutputOutcome::Skipped => None,
        };
        self
    }

    pub fn into_text(self) -> String {
        function_call_output_content_items_to_text(&self.body).unwrap_or_default()
    }
}

impl ToolOutput for FunctionToolOutput {

    fn log_preview(&self) -> String {
        telemetry_preview_text_parts(self.body.iter().filter_map(|item| match item {
            FunctionCallOutputContentItem::InputText { text } => Some(text.as_str()),
            _ => None,
        }))
        .unwrap_or_default()
    }

    fn success_for_logging(&self) -> bool {
        matches!(
            self.outcome_for_logging(),
            ToolOutputOutcome::Success | ToolOutputOutcome::Yielded
        )
    }

    fn outcome_for_logging(&self) -> ToolOutputOutcome {
        if self.skip_disposition.is_some() {
            ToolOutputOutcome::Skipped
        } else if let Some(outcome) = self.outcome {
            outcome
        } else if self.success.unwrap_or(false) {
            ToolOutputOutcome::Success
        } else {
            ToolOutputOutcome::Failure
        }
    }

    fn outcome_context(&self) -> ToolOutputOutcomeContext {
        if self.outcome_for_logging() == ToolOutputOutcome::Skipped {
            ToolOutputOutcomeContext::skipped(self.skip_disposition)
        } else {
            ToolOutputOutcomeContext::new(self.outcome_for_logging())
        }
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        self.sampling_request_signal.clone()
    }

    fn deterministic_continuation_receipts(
        &self,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        self.deterministic_continuation_receipts.clone()
    }

    fn deterministic_continuation_owner_key(&self) -> Option<String> {
        self.deterministic_continuation_owner_key.clone()
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {

        let model_success = if self.outcome.is_some() || self.skip_disposition.is_some() {
            Some(self.outcome_for_logging() == ToolOutputOutcome::Success)
        } else {
            self.success
        };
        Some(ToolOutputProjectionMetadata {
            outcome: self.outcome_for_logging(),
            diagnostic_class: ToolOutputDiagnosticClass::Normal,
            fragments: Vec::new(),
            spillable_text: self
                .canonical_body
                .as_ref()
                .unwrap_or(&self.body)
                .iter()
                .filter_map(|item| match item {
                    FunctionCallOutputContentItem::InputText { text } => Some(text.as_str().into()),
                    FunctionCallOutputContentItem::InputImage { .. }
                    | FunctionCallOutputContentItem::EncryptedContent { .. } => None,
                })
                .collect(),
            essential_inline: {
                let mut essential = self.essential_inline.clone();
                essential.insert("success".to_string(), serde_json::json!(model_success));
                JsonValue::Object(essential)
            },
            requested_limit: None,
            predetermined_ranges: Vec::new(),
            predetermined_json_pointers: Vec::new(),
        })
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<CanonicalToolResult> {
        let canonical_body = self.canonical_body.as_ref().unwrap_or(&self.body);
        match canonical_body.as_slice() {
            items
                if items.iter().all(|item| {
                    matches!(item, FunctionCallOutputContentItem::InputText { .. })
                }) =>
            {
                // Keep real line boundaries when command-state receipts or hook
                // feedback add text items. JSON-encoding the combined string
                // makes line/search recovery see an escaped one-line wrapper.
                Some(CanonicalToolResult::text(
                    items
                        .iter()
                        .filter_map(|item| match item {
                            FunctionCallOutputContentItem::InputText { text } => {
                                Some(text.as_str())
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                ))
            }
            // Display conversion intentionally flattens modalities. Recovery
            // must retain item boundaries, image detail and opaque content.
            _ => Some(CanonicalToolResult::json(serde_json::json!(canonical_body))),
        }
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        let success = if self.outcome.is_some() || self.skip_disposition.is_some() {
            Some(self.outcome_for_logging() == ToolOutputOutcome::Success)
        } else {
            self.success
        };
        let body = if !self.essential_inline.is_empty()
            && self
                .body
                .iter()
                .all(|item| matches!(item, FunctionCallOutputContentItem::InputText { .. }))
        {
            vec![FunctionCallOutputContentItem::InputText {
                text: function_call_output_content_items_to_text(&self.body).unwrap_or_default(),
            }]
        } else {
            self.body.clone()
        };
        function_tool_response(call_id, payload, body, success)
    }

    fn post_tool_use_response(&self, _call_id: &str, _payload: &ToolPayload) -> Option<JsonValue> {
        self.post_tool_use_response.clone()
    }
}

/// Adds host-owned provenance without changing the produced content, model
/// response, or canonical artifact for a failed function tool.
pub(crate) struct FunctionToolFailureOutput {
    pub(crate) output: FunctionToolOutput,
    pub(crate) failure: ToolFailure,
}

impl ToolOutput for FunctionToolFailureOutput {
    fn tool_failure(&self) -> Option<ToolFailure> {
        Some(self.failure.clone())
    }

    fn log_preview(&self) -> String {
        self.output.log_preview()
    }

    fn success_for_logging(&self) -> bool {
        self.output.success_for_logging()
    }

    fn outcome_for_logging(&self) -> ToolOutputOutcome {
        self.output.outcome_for_logging()
    }

    fn outcome_context(&self) -> ToolOutputOutcomeContext {
        self.output.outcome_context()
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        self.output.sampling_request_signal()
    }

    fn deterministic_continuation_receipts(&self) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        self.output.deterministic_continuation_receipts()
    }

    fn deterministic_continuation_owner_key(&self) -> Option<String> {
        self.output.deterministic_continuation_owner_key()
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        self.output.projection_metadata()
    }

    fn canonical_result(&self, payload: &ToolPayload) -> Option<CanonicalToolResult> {
        self.output.canonical_result(payload)
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        self.output.to_response_item(call_id, payload)
    }

    fn post_tool_use_response(&self, call_id: &str, payload: &ToolPayload) -> Option<JsonValue> {
        self.output.post_tool_use_response(call_id, payload)
    }

    fn code_mode_result(&self, payload: &ToolPayload) -> JsonValue {
        serde_json::json!({
            "output": self.output.code_mode_result(payload),
            "tool_failure": self.failure,
        })
    }
}
