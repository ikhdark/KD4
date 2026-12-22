use codex_protocol::models::DEFAULT_IMAGE_DETAIL;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_utils_output_truncation::OutputOutcome;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::sync::Arc;

use crate::ToolPayload;

mod canonical;
mod control_projection;
mod json;
mod telemetry;

pub use canonical::CanonicalByteRange;
pub use canonical::CanonicalJsonIndex;
pub use canonical::CanonicalJsonPointer;
pub use canonical::CanonicalToolResult;
pub use canonical::CanonicalToolResultKind;
pub use canonical::ToolProjectionInclusion;
pub use canonical::ToolProjectionSection;
pub use canonical::ToolProjectionV1;
use control_projection::essential_projection_fields;
use control_projection::merge_projection_values;
pub use json::JsonToolOutput;
pub use telemetry::telemetry_preview;
pub use telemetry::telemetry_preview_body;
pub use telemetry::telemetry_preview_json;
pub use telemetry::telemetry_preview_text_parts;
use telemetry::telemetry_preview_joined_parts;

/// Typed result state used by model-output projection.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutputOutcome {
    Success,
    Failure,
    TimedOut,
    /// Execution is still live and can be resumed by the host.
    Yielded,
    Skipped,
}

impl ToolOutputOutcome {
    pub const fn from_success(success: bool) -> Self {
        if success { Self::Success } else { Self::Failure }
    }

    /// Live executions use the success budget, not a terminal success verdict.
    pub const fn for_output_limit(self) -> OutputOutcome {
        match self {
            Self::Success | Self::Yielded => OutputOutcome::Success,
            Self::Failure => OutputOutcome::Failure,
            Self::TimedOut => OutputOutcome::TimedOut,
            Self::Skipped => OutputOutcome::Skipped,
        }
    }

    /// The projection envelope uses "timeout"; durable logging uses "timed_out".
    pub const fn projection_label(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::TimedOut => "timeout",
            Self::Yielded => "yielded",
            Self::Skipped => "skipped",
        }
    }
}

/// Why a tool result could not exercise the requested capability.
///
/// A skipped result is non-success, but only `BlockingRequiredOperation`
/// constitutes failure evidence for the sampling governor.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutputSkipDisposition {
    Deferred,
    Suppressed,
    NotApplicable,
    BlockingRequiredOperation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ToolOutputOutcomeContext {
    pub outcome: ToolOutputOutcome,
    pub skip_disposition: Option<ToolOutputSkipDisposition>,
}

impl ToolOutputOutcomeContext {
    pub const fn new(outcome: ToolOutputOutcome) -> Self {
        Self {
            outcome,
            skip_disposition: None,
        }
    }

    pub const fn skipped(disposition: Option<ToolOutputSkipDisposition>) -> Self {
        Self {
            outcome: ToolOutputOutcome::Skipped,
            skip_disposition: disposition,
        }
    }
}

/// Producer-supplied diagnostic classification used by model-output projection.
pub use codex_utils_output_truncation::OutputDiagnosticClass as ToolOutputDiagnosticClass;

/// Producer-owned category for a structured model-projection fragment.
///
/// Categories describe semantics only. They are not serialized into the public
/// protocol and producers remain free to omit fragments entirely.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ToolOutputProjectionFragmentKind {
    ErrorOrDiagnostic,
    ValidationFailureOrFinalSummary,
    ProcessFinalStatus,
    ContextualSpillableText,
}

/// A typed, handler-supplied fragment eligible for the bounded model projection.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ShellOutputProjectionSource {
    pub exit_code: i32,
    pub command_text: Option<String>,
    /// Exact producer streams, only when they cover the same aggregate chunk.
    pub streams: Option<(String, String)>,
}

/// A typed, handler-supplied fragment eligible for the bounded model projection.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ToolOutputProjectionFragment {
    /// Stable producer-owned identity for exact selection and recovery accounting.
    pub id: Option<String>,
    pub kind: ToolOutputProjectionFragmentKind,
    pub text: Arc<str>,
    /// Defer diagnostic selection until envelope/section overhead is known.
    /// `text` remains canonical input, not an already-budgeted summary.
    pub shell_output: Option<ShellOutputProjectionSource>,
}

impl ToolOutputProjectionFragment {
    pub fn new(kind: ToolOutputProjectionFragmentKind, text: impl Into<Arc<str>>) -> Self {
        Self {
            id: None,
            kind,
            text: text.into(),
            shell_output: None,
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }
}

/// Typed inputs for reducing a textual model projection.
///
/// `spillable_text` is producer text that may be represented by an opaque
/// artifact. `essential_inline` contains control/state data that must remain
/// visible. The dispatcher must consume these fields directly and never infer
/// them by parsing a rendered response.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolOutputProjectionMetadata {
    pub outcome: ToolOutputOutcome,
    pub diagnostic_class: ToolOutputDiagnosticClass,
    /// Optional structured high-signal content. An empty collection preserves
    /// the generic spillable-text projection used by existing producers.
    pub fragments: Vec<ToolOutputProjectionFragment>,
    pub spillable_text: Vec<Arc<str>>,
    pub essential_inline: JsonValue,
    pub requested_limit: Option<usize>,
    /// Producer-owned exact line ranges that are safe to drain from the raw
    /// artifact without another model decision. Empty means fail open to the
    /// existing model-driven `read_tool_output` path.
    pub predetermined_ranges: Vec<ToolOutputProjectionRange>,
    /// Producer-owned exact JSON Pointer selectors that are safe to drain from
    /// the canonical JSON artifact without another model decision. Empty means
    /// fail open to the existing model-driven `read_tool_output` path.
    pub predetermined_json_pointers: Vec<ToolOutputProjectionJsonPointer>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize)]
pub struct ToolOutputProjectionRange {
    /// Stable producer-owned range identity; never inferred from rendered text.
    pub id: String,
    /// Inclusive one-based line bounds in the canonical raw artifact.
    pub start_line: usize,
    pub end_line: usize,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize)]
pub struct ToolOutputProjectionJsonPointer {
    /// Stable producer-owned selector identity; never inferred from rendered text.
    pub id: String,
    /// RFC 6901 pointer into the canonical JSON artifact.
    pub pointer: String,
}


/// Model-facing output contract returned by executable tool runtimes.
pub trait ToolOutput: Send {

    fn log_preview(&self) -> String;

    /// Exact UTF-8 byte and line counts for `log_preview`, when already known.
    /// Returning `None` preserves the existing preview-based logging path.
    fn log_output_stats(&self) -> Option<(usize, usize)> {
        None
    }

    fn success_for_logging(&self) -> bool;

    fn outcome_for_logging(&self) -> ToolOutputOutcome {
        ToolOutputOutcome::from_success(self.success_for_logging())
    }

    fn outcome_context(&self) -> ToolOutputOutcomeContext {
        ToolOutputOutcomeContext::new(self.outcome_for_logging())
    }

    /// Content-free edit receipt for rollout diagnostics, never a sampling signal.
    fn patch_measurement(&self) -> Option<JsonValue> {
        None
    }

    /// Internal, request-local signal consumed by the normal sampling loop.
    /// This is never serialized into the public protocol.
    fn sampling_request_signal(&self) -> Option<JsonValue> {
        None
    }

    /// Owner-issued proof that deterministic continuations were completed by
    /// the host before this result was returned to the model.
    fn deterministic_continuation_receipts(
        &self,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        Vec::new()
    }

    /// Request-local owner key used to carry deterministic nested-tool evidence
    /// to the model-facing result that owns the next sampling boundary.
    fn deterministic_continuation_owner_key(&self) -> Option<String> {
        None
    }

    /// Exact model-facing values recovered by the tool owner. The runtime only
    /// accepts these when paired with one deterministic continuation receipt.
    fn deterministic_continuation_content(&self) -> Vec<JsonValue> {
        Vec::new()
    }

    /// Returns typed projection inputs for textual output, if this output may
    /// be reduced for a direct or code-mode model consumer.
    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        None
    }

    /// Whether the dispatcher must materialize the canonical result even when
    /// the already-bounded model projection would otherwise fit inline.
    ///
    /// Producers use this when their visible response is intentionally only a
    /// projection of a larger authoritative result.
    fn requires_canonical_artifact(&self) -> bool {
        false
    }

    /// Whether generic recovery storage may retain this producer's evidence.
    /// Model-only/private outputs must opt out until typed recovery enforces
    /// their access boundary. Fitting outputs stay native; oversized delivery
    /// is explicitly unavailable rather than spilling into ordinary artifacts.
    fn allows_generic_artifact_retention(&self) -> bool {
        true
    }

    /// Host delivery status, distinct from execution success and output text.
    fn model_delivery_unavailable(&self) -> bool {
        false
    }

    /// Bounded host settlement notice that must survive an already-built model
    /// projection. This does not replace the producer's canonical result.
    fn model_delivery_notice(&self) -> Option<&str> {
        None
    }

    /// Returns the exact producer result before any model-facing rendering.
    fn canonical_result(&self, payload: &ToolPayload) -> Option<CanonicalToolResult> {
        let metadata = self.projection_metadata()?;
        if metadata.spillable_text.len() == 1 {
            Some(CanonicalToolResult::text(
                metadata
                    .spillable_text
                    .into_iter()
                    .next()
                    .map(|text| text.to_string())
                    .unwrap_or_default(),
            ))
        } else {
            Some(CanonicalToolResult::json(self.code_mode_result(payload)))
        }
    }

    /// Owner-supplied failure without rendering/cloning the full result. None
    /// means unclassified; diagnostic text must not be used to infer a cause.
    fn tool_failure(&self) -> Option<codex_protocol::tool_failure::ToolFailure> {
        None
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem;

    /// Materializes the provider response and projection metadata together.
    ///
    /// Producers whose response and metadata share an expensive source buffer
    /// can override this to decode or classify that buffer once.
    fn to_response_item_with_projection_metadata(
        &self,
        call_id: &str,
        payload: &ToolPayload,
    ) -> (ResponseInputItem, Option<ToolOutputProjectionMetadata>) {
        (
            self.to_response_item(call_id, payload),
            self.projection_metadata(),
        )
    }

    /// Returns the tool call id exposed to `PostToolUse` hooks for this output.
    fn post_tool_use_id(&self, call_id: &str) -> String {
        call_id.to_string()
    }

    /// Returns the tool input exposed to `PostToolUse` hooks for this output.
    fn post_tool_use_input(&self, _payload: &ToolPayload) -> Option<JsonValue> {
        None
    }

    /// Returns the original local execution cwd reported as `PostToolUse` hook
    /// `cwd`, including results collected after the turn cwd changed. `None`
    /// (remote commands and tools without a per-call cwd) keeps the host cwd;
    /// this never changes where the hook process is launched.
    fn post_tool_use_cwd(&self) -> Option<codex_utils_path_uri::PathUri> {
        None
    }

    /// Returns the stable value exposed to `PostToolUse` hooks for this tool output.
    ///
    /// Tool handlers decide whether a tool participates in `PostToolUse`, but
    /// this method lets the output type own any conversion from model-facing
    /// response content to hook-facing data. Returning `None` means the output
    /// should not produce a post-use hook payload, not merely that the tool had
    /// empty output.
    fn post_tool_use_response(&self, _call_id: &str, _payload: &ToolPayload) -> Option<JsonValue> {
        None
    }

    fn code_mode_result(&self, payload: &ToolPayload) -> JsonValue {
        response_input_to_code_mode_result(self.to_response_item("", payload))
    }

    /// Display room left in the owning cell. Exact programmatic data remains
    /// independent of this budget unless the output owner explicitly projects it.
    fn code_mode_result_with_budget(&self, payload: &ToolPayload, _budget: usize) -> JsonValue {
        self.code_mode_result(payload)
    }

    /// Whether a Failure/TimedOut result rejects the JavaScript promise.
    /// A process exit status is returned data, even when it records failure;
    /// logging and continuation classification must still see that failure.
    fn code_mode_failure_is_error(&self) -> bool {
        true
    }
}

impl<T> ToolOutput for Box<T>
where
    T: ToolOutput + ?Sized,
{
    fn tool_failure(&self) -> Option<codex_protocol::tool_failure::ToolFailure> {
        (**self).tool_failure()
    }

    fn log_preview(&self) -> String {
        (**self).log_preview()
    }

    fn log_output_stats(&self) -> Option<(usize, usize)> {
        (**self).log_output_stats()
    }

    fn success_for_logging(&self) -> bool {
        (**self).success_for_logging()
    }

    fn outcome_for_logging(&self) -> ToolOutputOutcome {
        (**self).outcome_for_logging()
    }

    fn outcome_context(&self) -> ToolOutputOutcomeContext {
        (**self).outcome_context()
    }

    fn patch_measurement(&self) -> Option<JsonValue> {
        (**self).patch_measurement()
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        (**self).sampling_request_signal()
    }

    fn deterministic_continuation_receipts(
        &self,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        (**self).deterministic_continuation_receipts()
    }

    fn deterministic_continuation_owner_key(&self) -> Option<String> {
        (**self).deterministic_continuation_owner_key()
    }

    fn deterministic_continuation_content(&self) -> Vec<JsonValue> {
        (**self).deterministic_continuation_content()
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        (**self).projection_metadata()
    }

    fn requires_canonical_artifact(&self) -> bool {
        (**self).requires_canonical_artifact()
    }

    fn allows_generic_artifact_retention(&self) -> bool {
        (**self).allows_generic_artifact_retention()
    }

    fn model_delivery_unavailable(&self) -> bool {
        (**self).model_delivery_unavailable()
    }

    fn model_delivery_notice(&self) -> Option<&str> {
        (**self).model_delivery_notice()
    }

    fn canonical_result(&self, payload: &ToolPayload) -> Option<CanonicalToolResult> {
        (**self).canonical_result(payload)
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        (**self).to_response_item(call_id, payload)
    }

    fn to_response_item_with_projection_metadata(
        &self,
        call_id: &str,
        payload: &ToolPayload,
    ) -> (ResponseInputItem, Option<ToolOutputProjectionMetadata>) {
        (**self).to_response_item_with_projection_metadata(call_id, payload)
    }

    fn post_tool_use_id(&self, call_id: &str) -> String {
        (**self).post_tool_use_id(call_id)
    }

    fn post_tool_use_input(&self, payload: &ToolPayload) -> Option<JsonValue> {
        (**self).post_tool_use_input(payload)
    }

    fn post_tool_use_cwd(&self) -> Option<codex_utils_path_uri::PathUri> {
        (**self).post_tool_use_cwd()
    }

    fn post_tool_use_response(&self, call_id: &str, payload: &ToolPayload) -> Option<JsonValue> {
        (**self).post_tool_use_response(call_id, payload)
    }

    fn code_mode_result(&self, payload: &ToolPayload) -> JsonValue {
        (**self).code_mode_result(payload)
    }

    fn code_mode_result_with_budget(&self, payload: &ToolPayload, budget: usize) -> JsonValue {
        (**self).code_mode_result_with_budget(payload, budget)
    }

    fn code_mode_failure_is_error(&self) -> bool {
        (**self).code_mode_failure_is_error()
    }
}

impl ToolOutputProjectionMetadata {
    /// Build metadata from the immutable native MCP result and its raw JSON.
    pub fn from_mcp_json(result: &codex_protocol::mcp::CallToolResult, value: &JsonValue) -> Self {
        let serialized: Arc<str> = Arc::from(value.to_string());
        let mut fragments = Vec::new();
        if result.is_error == Some(true) {
            fragments.push(ToolOutputProjectionFragment::new(
                ToolOutputProjectionFragmentKind::ErrorOrDiagnostic,
                "MCP tool result reported is_error=true",
            ));
        }
        fragments.push(ToolOutputProjectionFragment::new(
            ToolOutputProjectionFragmentKind::ContextualSpillableText,
            Arc::clone(&serialized),
        ));
        Self {
            outcome: ToolOutputOutcome::from_success(result.success()),
            diagnostic_class: if result.is_error == Some(true) {
                ToolOutputDiagnosticClass::HighSignal
            } else {
                ToolOutputDiagnosticClass::Normal
            },
            fragments,
            spillable_text: vec![serialized],
            essential_inline: {
                let mut essential = serde_json::json!({
                    "is_error": result.is_error,
                    "content_items": result.content.len(),
                    "has_structured_content": result.structured_content.is_some(),
                    "has_meta": result.meta.is_some(),
                });
                merge_projection_values(&mut essential, essential_projection_fields(value));
                essential
            },
            requested_limit: None,
            predetermined_ranges: Vec::new(),
            predetermined_json_pointers: Vec::new(),
        }
    }
}

impl ToolOutput for codex_protocol::mcp::CallToolResult {
    fn log_preview(&self) -> String {
        if self.structured_content.is_none()
            && self.content.iter().all(|item| item["type"] == "text"
                && item["text"].is_string()
                && item.get("_meta").and_then(|meta| meta.get("codex/encryptedContent"))
                    .and_then(JsonValue::as_bool) != Some(true))
        {
            // This provider shape is just a newline join. Borrow text directly
            // instead of constructing and flattening a full provider payload.
            let error = (!self.success()).then_some(Self::ERROR_NOTICE);
            return telemetry_preview_joined_parts(error.into_iter().chain(
                self.content.iter().filter_map(|item| item["text"].as_str()),
            )).unwrap_or_default();
        }
        let output = self.as_function_call_output_payload();
        telemetry_preview_body(&output.body).unwrap_or_else(|| {
            telemetry_preview_json(&output).unwrap_or_else(|error| error.to_string())
        })
    }

    fn success_for_logging(&self) -> bool {
        self.success()
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        let value = serde_json::to_value(self).ok()?;
        Some(ToolOutputProjectionMetadata::from_mcp_json(self, &value))
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<CanonicalToolResult> {
        serde_json::to_value(self)
            .ok()
            .map(CanonicalToolResult::json)
    }

    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        ResponseInputItem::McpToolCallOutput {
            call_id: call_id.to_string(),
            output: self.clone(),
        }
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        mcp_code_mode_result(self)
    }
}

pub fn mcp_serialization_error(err: impl std::fmt::Display) -> String {
    format!("failed to serialize mcp result: {err}")
}

fn mcp_code_mode_result(output: &codex_protocol::mcp::CallToolResult) -> JsonValue {
    serde_json::to_value(output)
        .unwrap_or_else(|err| JsonValue::String(mcp_serialization_error(err)))
}

fn response_input_to_code_mode_result(response: ResponseInputItem) -> JsonValue {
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
