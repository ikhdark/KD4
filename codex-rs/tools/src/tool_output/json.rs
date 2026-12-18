use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use serde_json::Value as JsonValue;
use std::sync::Arc;
use std::sync::OnceLock;

use super::CanonicalToolResult;
use super::ToolOutput;
use super::ToolOutputDiagnosticClass;
use super::ToolOutputOutcome;
use super::ToolOutputOutcomeContext;
use super::ToolOutputProjectionMetadata;
use super::ToolOutputSkipDisposition;
use super::control_projection::essential_projection_fields;
use super::control_projection::merge_projection_values;
use super::telemetry_preview;
use super::telemetry_preview_json;
use crate::ToolPayload;

#[derive(Clone)]
pub struct JsonToolOutput {
    value: JsonValue,
    model_value: Option<JsonValue>,
    canonical_artifact_required: bool,
    sampling_signal: Option<JsonValue>,
    success: Option<bool>,
    outcome: Option<ToolOutputOutcome>,
    skip_disposition: Option<ToolOutputSkipDisposition>,
    serialized: Arc<OnceLock<Arc<str>>>,
    code_mode_failure_as_data: bool,
}

impl std::fmt::Debug for JsonToolOutput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JsonToolOutput")
            .field("value", &self.value)
            .field("model_value", &self.model_value)
            .field(
                "canonical_artifact_required",
                &self.canonical_artifact_required,
            )
            .field("sampling_signal", &self.sampling_signal)
            .field("success", &self.success)
            .field("outcome", &self.outcome)
            .field("skip_disposition", &self.skip_disposition)
            .field("code_mode_failure_as_data", &self.code_mode_failure_as_data)
            .finish()
    }
}

impl PartialEq for JsonToolOutput {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
            && self.model_value == other.model_value
            && self.canonical_artifact_required == other.canonical_artifact_required
            && self.sampling_signal == other.sampling_signal
            && self.success == other.success
            && self.outcome == other.outcome
            && self.skip_disposition == other.skip_disposition
            && self.code_mode_failure_as_data == other.code_mode_failure_as_data
    }
}

impl JsonToolOutput {
    /// Borrow the canonical JSON without creating another retained copy.
    pub fn value(&self) -> &JsonValue {
        &self.value
    }

    pub fn new(value: JsonValue) -> Self {
        Self {
            value,
            model_value: None,
            canonical_artifact_required: false,
            sampling_signal: None,
            success: Some(true),
            outcome: None,
            skip_disposition: None,
            serialized: Arc::new(OnceLock::new()),
            code_mode_failure_as_data: false,
        }
    }

    pub fn with_success(value: JsonValue, success: Option<bool>) -> Self {
        Self {
            value,
            model_value: None,
            canonical_artifact_required: false,
            sampling_signal: None,
            success,
            outcome: None,
            skip_disposition: None,
            serialized: Arc::new(OnceLock::new()),
            code_mode_failure_as_data: false,
        }
    }

    pub fn skipped(value: JsonValue) -> Self {
        Self {
            value,
            model_value: None,
            canonical_artifact_required: false,
            sampling_signal: None,
            success: Some(false),
            outcome: Some(ToolOutputOutcome::Skipped),
            skip_disposition: None,
            serialized: Arc::new(OnceLock::new()),
            code_mode_failure_as_data: false,
        }
    }

    pub fn skipped_with_disposition(
        value: JsonValue,
        disposition: ToolOutputSkipDisposition,
    ) -> Self {
        Self {
            value,
            model_value: None,
            canonical_artifact_required: false,
            sampling_signal: None,
            success: Some(false),
            outcome: Some(ToolOutputOutcome::Skipped),
            skip_disposition: Some(disposition),
            serialized: Arc::new(OnceLock::new()),
            code_mode_failure_as_data: false,
        }
    }

    /// Return structured partial/failure data to JS without changing the logged
    /// outcome or allowing it to certify successful final delivery.
    pub fn with_code_mode_failure_as_data(mut self) -> Self {
        self.code_mode_failure_as_data = true;
        self
    }

    /// Override only model presentation; JS, hooks and canonical retention stay raw.
    pub fn with_model_value(mut self, value: JsonValue) -> Self {
        self.model_value = Some(value);
        self.serialized = Arc::new(OnceLock::new());
        self
    }

    /// Keep omitted producer content recoverable even when its preview fits inline.
    pub fn with_recoverable_model_value(mut self, value: JsonValue) -> Self {
        self.canonical_artifact_required = value != self.value;
        self.with_model_value(value)
    }

    /// Private evidence metadata, independent of presentation and artifact IDs.
    pub fn with_sampling_request_signal(mut self, signal: JsonValue) -> Self {
        self.sampling_signal = Some(signal);
        self
    }

    fn serialized(&self) -> &Arc<str> {
        self.serialized
            .get_or_init(|| Arc::from(self.model_value.as_ref().unwrap_or(&self.value).to_string()))
    }
}

impl ToolOutputProjectionMetadata {
    pub fn from_json(value: &JsonValue, success: bool, requested_limit: Option<usize>) -> Self {
        Self::from_json_with_serialized(value, success, requested_limit, Arc::from(value.to_string()))
    }

    fn from_json_with_serialized(
        value: &JsonValue,
        success: bool,
        requested_limit: Option<usize>,
        serialized: Arc<str>,
    ) -> Self {
        Self {
            outcome: if success {
                ToolOutputOutcome::Success
            } else {
                ToolOutputOutcome::Failure
            },
            diagnostic_class: ToolOutputDiagnosticClass::Normal,
            fragments: Vec::new(),
            spillable_text: vec![serialized],
            essential_inline: essential_projection_fields(value),
            requested_limit,
            predetermined_ranges: Vec::new(),
            predetermined_json_pointers: Vec::new(),
        }
    }

    /// Merges control-plane fields from a canonical JSON result into the
    /// bounded inline projection without copying its spillable payload.
    /// Existing and incoming array entries must identify the same source indexes.
    pub fn merge_essential_from_json(&mut self, value: &JsonValue) {
        self.merge_essential_fields(essential_projection_fields(value));
    }

    /// Array entries in both projections must identify the same source indexes.
    pub fn merge_essential_fields(&mut self, fields: JsonValue) {
        merge_projection_values(&mut self.essential_inline, fields);
    }
}

impl ToolOutput for JsonToolOutput {
    fn tool_failure(&self) -> Option<codex_protocol::tool_failure::ToolFailure> {
        self.value.get("tool_failure")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
    }


    fn code_mode_failure_is_error(&self) -> bool {
        !self.code_mode_failure_as_data
    }

    fn requires_canonical_artifact(&self) -> bool {
        self.canonical_artifact_required
    }

    fn log_preview(&self) -> String {
        if let Some(serialized) = self.serialized.get() {
            return telemetry_preview(serialized);
        }
        telemetry_preview_json(self.model_value.as_ref().unwrap_or(&self.value))
            .unwrap_or_else(|error| error.to_string())
    }

    fn success_for_logging(&self) -> bool {
        self.success.unwrap_or(true)
    }

    fn outcome_for_logging(&self) -> ToolOutputOutcome {
        self.outcome.unwrap_or_else(|| {
            if self.success.unwrap_or(true) {
                ToolOutputOutcome::Success
            } else {
                ToolOutputOutcome::Failure
            }
        })
    }

    fn outcome_context(&self) -> ToolOutputOutcomeContext {
        match self.outcome_for_logging() {
            ToolOutputOutcome::Skipped => ToolOutputOutcomeContext::skipped(self.skip_disposition),
            outcome => ToolOutputOutcomeContext::new(outcome),
        }
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        if let Some(signal) = &self.sampling_signal {
            return Some(signal.clone());
        }
        let context = self.outcome_context();
        let failure_evidence = match context.outcome {
            ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut => true,
            ToolOutputOutcome::Skipped => {
                context.skip_disposition
                    == Some(ToolOutputSkipDisposition::BlockingRequiredOperation)
            }
            ToolOutputOutcome::Success | ToolOutputOutcome::Yielded => false,
        };
        if !failure_evidence {
            return None;
        }
        self.value
            .get("failure_signature")
            .and_then(JsonValue::as_str)
            .filter(|fingerprint| !fingerprint.is_empty())
            .map(|fingerprint| {
                serde_json::json!({
                    "failure": { "fingerprint": fingerprint },
                })
            })
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        let mut metadata = ToolOutputProjectionMetadata::from_json_with_serialized(
            &self.value,
            self.success.unwrap_or(true),
            None,
            Arc::clone(self.serialized()),
        );
        metadata.outcome = self.outcome_for_logging();
        Some(metadata)
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<CanonicalToolResult> {
        Some(CanonicalToolResult::json(self.value.clone()))
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        let output = FunctionCallOutputPayload {
            body: FunctionCallOutputBody::Text(self.serialized().to_string()),
            success: self.success,
        };

        if matches!(payload, ToolPayload::Custom { .. }) {
            return ResponseInputItem::CustomToolCallOutput {
                call_id: call_id.to_string(),
                name: None,
                output,
            };
        }

        ResponseInputItem::FunctionCallOutput {
            call_id: call_id.to_string(),
            output,
        }
    }

    fn post_tool_use_response(&self, _call_id: &str, _payload: &ToolPayload) -> Option<JsonValue> {
        Some(self.value.clone())
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        self.value.clone()
    }
}
