use codex_protocol::models::DEFAULT_IMAGE_DETAIL;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_utils_string::approx_tokens_from_byte_count;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::OnceLock;

use crate::ToolPayload;

const TELEMETRY_PREVIEW_MAX_BYTES: usize = 2 * 1024;
const TELEMETRY_PREVIEW_MAX_LINES: usize = 64;
const TELEMETRY_PREVIEW_TRUNCATION_NOTICE: &str = "[... telemetry preview truncated ...]";

/// A zero-based, end-exclusive range in the canonical artifact byte stream.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CanonicalByteRange {
    pub start: u64,
    pub end: u64,
}

impl CanonicalByteRange {
    pub fn new(start: u64, end: u64) -> Self {
        Self { start, end }
    }

    pub fn len(self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    pub fn is_empty(self) -> bool {
        self.start == self.end
    }
}

/// Offset entry produced while canonical JSON is serialized. Ranges cover the
/// lexical JSON value itself (including string quotes and escapes).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CanonicalJsonPointer {
    pub range: CanonicalByteRange,
    pub exact_bytes: u64,
    pub direct_children: Vec<String>,
    /// Largest byte-selector payload proven to fit the recovery response
    /// ceiling. Filled by the artifact owner because it owns that envelope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_chunk_bytes: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CanonicalToolResultKind {
    Text,
    Bytes,
    Json,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolProjectionInclusion {
    Included,
    Omitted,
    Directory,
}

/// A stable semantic address into a canonical result. Atomic sections own one
/// contiguous byte range; directory sections own children and no range.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolProjectionSection {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<JsonValue>,
    pub exact_bytes: u64,
    pub inclusion: ToolProjectionInclusion,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_range: Option<CanonicalByteRange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_chunk_bytes: Option<u64>,
}

/// Exact payload and identity from which every model projection and recovery
/// selector is derived.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CanonicalToolResult {
    pub kind: CanonicalToolResultKind,
    #[serde(skip)]
    pub bytes: Vec<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<JsonValue>,
    pub sha256: String,
    pub exact_bytes: u64,
    pub approximate_tokens: u64,
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable_ranges: Vec<CanonicalByteRange>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub json_pointers: BTreeMap<String, CanonicalJsonPointer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<ToolProjectionSection>,
}

impl CanonicalToolResult {
    pub fn text(text: impl Into<String>) -> Self {
        let text = text.into();
        Self::from_bytes(
            CanonicalToolResultKind::Text,
            text.into_bytes(),
            None,
            BTreeMap::new(),
        )
    }

    pub fn bytes(bytes: Vec<u8>) -> Self {
        Self::from_bytes(CanonicalToolResultKind::Bytes, bytes, None, BTreeMap::new())
    }

    pub fn json(value: JsonValue) -> Self {
        let mut bytes = Vec::new();
        let mut pointers = BTreeMap::new();
        serialize_canonical_json(&value, String::new(), &mut bytes, &mut pointers);
        Self::from_bytes(CanonicalToolResultKind::Json, bytes, Some(value), pointers)
    }

    fn from_bytes(
        kind: CanonicalToolResultKind,
        bytes: Vec<u8>,
        value: Option<JsonValue>,
        json_pointers: BTreeMap<String, CanonicalJsonPointer>,
    ) -> Self {
        let exact_bytes = bytes.len() as u64;
        Self {
            kind,
            sha256: hex::encode(Sha256::digest(&bytes)),
            approximate_tokens: approx_tokens_from_byte_count(bytes.len()),
            exact_bytes,
            bytes,
            value,
            complete: true,
            unavailable_ranges: Vec::new(),
            json_pointers,
            sections: Vec::new(),
        }
    }
}

/// The single model-facing projection envelope. `result` remains native JSON
/// internally and is serialized only by the direct Responses API boundary.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolProjectionV1 {
    pub version: u8,
    pub tool: String,
    pub outcome: String,
    pub canonical_sha256: String,
    pub canonical_bytes: u64,
    pub canonical_approximate_tokens: u64,
    pub canonical_complete: bool,
    pub model_bytes: u64,
    pub model_approximate_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<ToolProjectionSection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted_sections: Vec<String>,
    pub result: JsonValue,
}

fn serialize_canonical_json(
    value: &JsonValue,
    pointer: String,
    output: &mut Vec<u8>,
    pointers: &mut BTreeMap<String, CanonicalJsonPointer>,
) {
    let start = output.len() as u64;
    let mut direct_children = Vec::new();
    match value {
        JsonValue::Null => output.extend_from_slice(b"null"),
        JsonValue::Bool(value) => output.extend_from_slice(if *value { b"true" } else { b"false" }),
        JsonValue::Number(value) => output.extend_from_slice(value.to_string().as_bytes()),
        JsonValue::String(value) => append_json_string(value, output),
        JsonValue::Array(values) => {
            output.push(b'[');
            for (index, value) in values.iter().enumerate() {
                if index != 0 {
                    output.push(b',');
                }
                let child = format!("{pointer}/{index}");
                direct_children.push(child.clone());
                serialize_canonical_json(value, child, output, pointers);
            }
            output.push(b']');
        }
        JsonValue::Object(values) => {
            output.push(b'{');
            let mut entries = values.iter().collect::<Vec<_>>();
            entries.sort_unstable_by_key(|(key, _)| *key);
            for (index, (key, value)) in entries.into_iter().enumerate() {
                if index != 0 {
                    output.push(b',');
                }
                append_json_string(key, output);
                output.push(b':');
                let escaped = codex_utils_string::json_pointer_segment(key);
                let child = format!("{pointer}/{escaped}");
                direct_children.push(child.clone());
                serialize_canonical_json(value, child, output, pointers);
            }
            output.push(b'}');
        }
    }
    let end = output.len() as u64;
    pointers.insert(
        pointer,
        CanonicalJsonPointer {
            range: CanonicalByteRange::new(start, end),
            exact_bytes: end.saturating_sub(start),
            direct_children,
            recovery_chunk_bytes: None,
        },
    );
}

fn append_json_string(value: &str, output: &mut Vec<u8>) {
    let start = output.len();
    if serde_json::to_writer(&mut *output, value).is_err() {
        // `str` serialization is infallible for serde_json today. Preserve a
        // valid canonical JSON stream if that contract ever changes.
        output.truncate(start);
        output.extend_from_slice(b"null");
    }
}

/// Typed result state used by model-output projection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolOutputOutcome {
    Success,
    Failure,
    TimedOut,
    /// Execution is still live and can be resumed by the host.
    Yielded,
    Skipped,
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
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolOutputDiagnosticClass {
    Normal,
    HighSignal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodeModeToolSearchStatus {
    Completed,
    Incomplete,
    Aborted,
}

impl CodeModeToolSearchStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Incomplete => "incomplete",
            Self::Aborted => "aborted",
        }
    }
}

pub fn code_mode_tool_search_result(
    status: CodeModeToolSearchStatus,
    tools: Vec<JsonValue>,
    omitted_result_count: Option<usize>,
) -> JsonValue {
    serde_json::json!({
        "status": status.as_str(),
        "execution": "client",
        "tools": tools,
        "omitted_result_count": omitted_result_count,
    })
}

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
    pub text: String,
    /// Defer diagnostic selection until envelope/section overhead is known.
    /// `text` remains canonical input, not an already-budgeted summary.
    pub shell_output: Option<ShellOutputProjectionSource>,
}

impl ToolOutputProjectionFragment {
    pub fn new(kind: ToolOutputProjectionFragmentKind, text: impl Into<String>) -> Self {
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
    pub spillable_text: Vec<String>,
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
        if self.success_for_logging() {
            ToolOutputOutcome::Success
        } else {
            ToolOutputOutcome::Failure
        }
    }

    fn outcome_context(&self) -> ToolOutputOutcomeContext {
        ToolOutputOutcomeContext::new(self.outcome_for_logging())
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

#[derive(Clone)]
pub struct JsonToolOutput {
    value: JsonValue,
    model_value: Option<JsonValue>,
    canonical_artifact_required: bool,
    sampling_signal: Option<JsonValue>,
    success: Option<bool>,
    outcome: Option<ToolOutputOutcome>,
    skip_disposition: Option<ToolOutputSkipDisposition>,
    serialized: Arc<OnceLock<String>>,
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

    fn serialized(&self) -> &str {
        self.serialized
            .get_or_init(|| self.model_value.as_ref().unwrap_or(&self.value).to_string())
            .as_str()
    }
}

impl ToolOutputProjectionMetadata {
    pub fn from_json(value: &JsonValue, success: bool, requested_limit: Option<usize>) -> Self {
        Self::from_json_with_serialized(value, success, requested_limit, value.to_string())
    }

    fn from_json_with_serialized(
        value: &JsonValue,
        success: bool,
        requested_limit: Option<usize>,
        serialized: String,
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
    pub fn merge_essential_from_json(&mut self, value: &JsonValue) {
        self.merge_essential_fields(essential_projection_fields(value));
    }

    pub fn merge_essential_fields(&mut self, fields: JsonValue) {
        merge_projection_values(&mut self.essential_inline, fields);
    }
}

/// Returns the small control-plane subset that must survive model projection
/// and wrapper conversion. Payload arrays and text remain spillable unless the
/// producer gives them one of these explicit semantic identities.
pub fn essential_projection_fields(value: &JsonValue) -> JsonValue {
    // Producer-owned metadata is merged separately. Bound both the bytes we
    // retain and the nodes we inspect; discarded payload spends only work.
    let mut budget = ControlProjectionBudget {
        bytes: 8192,
        work: 8192,
    };
    essential_projection_fields_bounded(value, 0, &mut budget)
}

const CONTROL_VALUE_MAX_BYTES: usize = 2048;
// A single wide payload cannot monopolize traversal of its sibling envelopes.
const CONTROL_PROJECTION_MAX_OBJECT_FIELDS: usize = 1024;

struct ControlProjectionBudget {
    bytes: usize,
    work: usize,
}

impl ControlProjectionBudget {
    fn visit(&mut self) -> bool {
        if self.work == 0 || self.bytes < 2 {
            return false;
        }
        self.work -= 1;
        true
    }
}

fn charge_control_bytes(remaining: &mut usize, bytes: usize) -> Option<()> {
    *remaining = remaining.checked_sub(bytes)?;
    Some(())
}

fn control_json_string_bytes(text: &str, limit: usize) -> Option<usize> {
    if text.len().saturating_add(2) > limit {
        return None;
    }
    let mut bytes = text.len() + 2;
    for byte in text.bytes() {
        bytes += match byte {
            b'"' | b'\\' | b'\x08' | b'\t' | b'\n' | b'\x0c' | b'\r' => 1,
            0..=31 => 5,
            _ => 0,
        };
        if bytes > limit {
            return None;
        }
    }
    Some(bytes)
}

fn charge_small_control_value(value: &JsonValue, depth: usize, remaining: &mut usize) -> Option<()> {
    if depth > 4 {
        return None;
    }
    match value {
        JsonValue::String(text) => {
            let bytes = control_json_string_bytes(text, *remaining)?;
            charge_control_bytes(remaining, bytes)
        }
        JsonValue::Array(values) if values.len() <= 16 => {
            charge_control_bytes(remaining, 2 + values.len().saturating_sub(1))?;
            for value in values {
                charge_small_control_value(value, depth + 1, remaining)?;
            }
            Some(())
        }
        JsonValue::Object(fields) if fields.len() <= 16 => {
            charge_control_bytes(remaining, 2 + fields.len().saturating_sub(1))?;
            for (key, value) in fields {
                charge_control_bytes(remaining, 1)?;
                let bytes = control_json_string_bytes(key, *remaining)?;
                charge_control_bytes(remaining, bytes)?;
                charge_small_control_value(value, depth + 1, remaining)?;
            }
            Some(())
        }
        JsonValue::Array(_) | JsonValue::Object(_) => None,
        JsonValue::Null | JsonValue::Bool(true) => charge_control_bytes(remaining, 4),
        JsonValue::Bool(false) => charge_control_bytes(remaining, 5),
        JsonValue::Number(number) => charge_control_bytes(remaining, number.as_str().len()),
    }
}

fn insert_projected_control(
    projected: &mut serde_json::Map<String, JsonValue>,
    key: &str,
    value: &JsonValue,
    essential: bool,
    depth: usize,
    budget: &mut ControlProjectionBudget,
) {
    // Reserve a colon and a separator (even for the first retained field).
    let Some(key_bytes) = control_json_string_bytes(key, budget.bytes.saturating_sub(2)) else {
        return;
    };
    let available = budget.bytes - key_bytes - 2;
    if essential {
        let limit = CONTROL_VALUE_MAX_BYTES.min(available);
        let mut remaining = limit;
        if charge_small_control_value(value, 0, &mut remaining).is_some() {
            budget.bytes = available - (limit - remaining);
            projected.insert(key.to_owned(), value.clone());
            return;
        }
    }
    if !value.is_object() && !value.is_array() {
        return;
    }
    let before = budget.bytes;
    budget.bytes = available;
    let nested = essential_projection_fields_bounded(value, depth + 1, budget);
    if is_empty_projection(&nested) {
        budget.bytes = before;
    } else {
        projected.insert(key.to_owned(), nested);
    }
}

fn essential_projection_fields_bounded(
    value: &JsonValue,
    depth: usize,
    budget: &mut ControlProjectionBudget,
) -> JsonValue {
    if !budget.visit() || depth > 16 {
        return JsonValue::Null;
    }
    match value {
        JsonValue::Object(object) => {
            let before = budget.bytes;
            budget.bytes -= 2;
            let mut projected = serde_json::Map::new();
            // Known control keys beyond a wide object's scan window still get
            // priority, independently of the position of unrelated payload.
            let mut ordinary = Vec::new();
            for (key, value) in object.iter().take(CONTROL_PROJECTION_MAX_OBJECT_FIELDS) {
                if !budget.visit() {
                    break;
                }
                if is_essential_key(key) {
                    insert_projected_control(&mut projected, key, value, true, depth, budget);
                } else if key != "structuredContent" && (value.is_object() || value.is_array()) {
                    ordinary.push((key, value));
                }
            }
            if object.len() > CONTROL_PROJECTION_MAX_OBJECT_FIELDS {
                for &key in std::iter::once(&"id").chain(ESSENTIAL_CONTROL_KEYS) {
                    if !budget.visit() {
                        break;
                    }
                    if !projected.contains_key(key)
                        && let Some(value) = object.get(key)
                    {
                        insert_projected_control(&mut projected, key, value, true, depth, budget);
                    }
                }
            }
            if let Some(structured) = object.get("structuredContent") {
                insert_projected_control(
                    &mut projected, "structuredContent", structured, false, depth, budget,
                );
            }
            for (key, value) in ordinary {
                if budget.bytes < 2 || budget.work == 0 {
                    break;
                }
                insert_projected_control(&mut projected, key, value, false, depth, budget);
            }
            if projected.is_empty() {
                budget.bytes = before;
            }
            JsonValue::Object(projected)
        }
        JsonValue::Array(values) => {
            // Null placeholders retain source indexes. Reserve their space
            // before walking children and refund it when the array is omitted.
            let before = budget.bytes;
            let placeholders = values.len().saturating_mul(5).saturating_add(2);
            if placeholders > budget.bytes {
                return JsonValue::Null;
            }
            budget.bytes -= placeholders;
            let mut projected = Vec::new();
            for (index, value) in values.iter().enumerate() {
                if budget.bytes < 2 || budget.work == 0 {
                    break;
                }
                if value.is_object() || value.is_array() {
                    let nested = essential_projection_fields_bounded(value, depth + 1, budget);
                    if !is_empty_projection(&nested) {
                        projected.resize(index, JsonValue::Null);
                        projected.push(nested);
                    }
                } else {
                    budget.work -= 1;
                }
            }
            if projected.is_empty() {
                budget.bytes = before;
                JsonValue::Null
            } else {
                projected.resize(values.len(), JsonValue::Null);
                JsonValue::Array(projected)
            }
        }
        _ => JsonValue::Null,
    }
}

fn merge_projection_values(target: &mut JsonValue, incoming: JsonValue) {
    match (target, incoming) {
        (JsonValue::Object(target), JsonValue::Object(incoming)) => {
            for (key, value) in incoming {
                match target.get_mut(&key) {
                    Some(existing) => merge_projection_values(existing, value),
                    None => {
                        target.insert(key, value);
                    }
                }
            }
        }
        (target, incoming) if is_empty_projection(target) => *target = incoming,
        _ => {}
    }
}

fn is_empty_projection(value: &JsonValue) -> bool {
    matches!(value, JsonValue::Null)
        || matches!(value, JsonValue::Object(object) if object.is_empty())
        || matches!(value, JsonValue::Array(values) if values.is_empty())
}

const ESSENTIAL_CONTROL_KEYS: &[&str] = &[
    "abort_reason",
    "aborted",
    "abortreason",
    "action",
    "agent_status",
    "attempt_state",
    "command_was_executed",
    "complete",
    "content_identity",
    "coverage_status",
    "cursor",
    "effective_walk_options",
    "error",
    "failure_signature",
    "gate",
    "gates",
    "index_status",
    "lease_state",
    "limits_clamped",
    "matched_tests",
    "next_action",
    "next_cursor",
    "next_cursors",
    "next_required_action",
    "nextcursor",
    "nextcursors",
    "nextrequiredaction",
    "not_exercised",
    "omitted_count",
    "omitted_error_count",
    "omitted_item_counts",
    "omitted_result_count",
    "omittedcount",
    "omittederrorcount",
    "omittedresultcount",
    "outcome",
    "pending_gates",
    "previous_cursor",
    "previous_status",
    "previouscursor",
    "process_status",
    "raw_output_artifact_retention_limit_hit",
    "raw_output_artifact_retention_limit_reason",
    "remaining_count",
    "remaining_match_count",
    "remaining_result_count",
    "remainingcount",
    "remainingmatchcount",
    "remainingresultcount",
    "retention_limit_hit",
    "retention_limit_reason",
    "retentionlimithit",
    "retentionlimitreason",
    "selected_test_count",
    "search_complete",
    "state",
    "state_revision",
    "status",
    "truncated",
    "truncated_count",
    "truncatedcount",
    "unchanged",
    "unresolved_gates",
];

fn is_essential_key(key: &str) -> bool {
    key == "id"
        || key.ends_with("_id")
        || key.ends_with("Id")
        || ESSENTIAL_CONTROL_KEYS
            .iter()
            .any(|candidate| key.eq_ignore_ascii_case(candidate))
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
            self.serialized().to_owned(),
        );
        metadata.outcome = self.outcome_for_logging();
        Some(metadata)
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<CanonicalToolResult> {
        Some(CanonicalToolResult::json(self.value.clone()))
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        let output = FunctionCallOutputPayload {
            body: FunctionCallOutputBody::Text(self.serialized().to_owned()),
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

impl ToolOutputProjectionMetadata {
    /// Build metadata from the immutable native MCP result and its raw JSON.
    pub fn from_mcp_json(result: &codex_protocol::mcp::CallToolResult, value: &JsonValue) -> Self {
        let serialized = value.to_string();
        let mut fragments = Vec::new();
        if result.is_error == Some(true) {
            fragments.push(ToolOutputProjectionFragment::new(
                ToolOutputProjectionFragmentKind::ErrorOrDiagnostic,
                "MCP tool result reported is_error=true",
            ));
        }
        fragments.push(ToolOutputProjectionFragment::new(
            ToolOutputProjectionFragmentKind::ContextualSpillableText,
            serialized.clone(),
        ));
        Self {
            outcome: if result.success() {
                ToolOutputOutcome::Success
            } else {
                ToolOutputOutcome::Failure
            },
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
        if self.structured_content.as_ref().is_none_or(JsonValue::is_null)
            && self.content.iter().all(|item| item["type"] == "text"
                && item["text"].is_string()
                && item.get("_meta").and_then(|meta| meta.get("codex/encryptedContent"))
                    .and_then(JsonValue::as_bool) != Some(true))
        {
            // This provider shape is just a newline join. Borrow text directly
            // instead of constructing and flattening a full provider payload.
            let error = (!self.success()).then_some("MCP tool reported an error.");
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
        serde_json::to_value(self).unwrap_or_else(|err| {
            JsonValue::String(format!("failed to serialize mcp result: {err}"))
        })
    }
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
        ResponseInputItem::McpToolCallOutput { output, .. } => serde_json::to_value(output)
            .unwrap_or_else(|err| {
                JsonValue::String(format!("failed to serialize mcp result: {err}"))
            }),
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

/// Render only the prefix telemetry can retain, without flattening the body.
pub fn telemetry_preview_body(body: &FunctionCallOutputBody) -> Option<String> {
    match body {
        FunctionCallOutputBody::Text(text) => Some(telemetry_preview(text)),
        FunctionCallOutputBody::ContentItems(items) => telemetry_preview_text_parts(
            items.iter().filter_map(|item| match item {
                FunctionCallOutputContentItem::InputText { text } => Some(text.as_str()),
                _ => None,
            }),
        ),
    }
}

pub fn telemetry_preview_text_parts<'a>(
    parts: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    telemetry_preview_joined_parts(parts.into_iter().filter(|part| !part.trim().is_empty()))
}

fn telemetry_preview_joined_parts<'a>(
    parts: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    // Four extra bytes admit any UTF-8 character straddling the preview limit
    // and let the existing formatter distinguish a truncated prefix exactly.
    let limit = TELEMETRY_PREVIEW_MAX_BYTES + 4;
    let mut prefix = String::with_capacity(limit);
    let mut found = false;
    for part in parts {
        if found {
            prefix.push('\n');
        }
        found = true;
        let available = limit.saturating_sub(prefix.len());
        prefix.push_str(&part[..part.floor_char_boundary(available.min(part.len()))]);
        if prefix.len() > TELEMETRY_PREVIEW_MAX_BYTES {
            break;
        }
    }
    found.then(|| telemetry_preview(&prefix))
}

/// Stop JSON serialization once enough bytes exist to reproduce the preview.
pub fn telemetry_preview_json(value: &impl Serialize) -> Result<String, serde_json::Error> {
    struct PrefixWriter {
        bytes: Vec<u8>,
        overflowed: bool,
    }
    impl std::io::Write for PrefixWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let available = (TELEMETRY_PREVIEW_MAX_BYTES + 4).saturating_sub(self.bytes.len());
            self.bytes.extend_from_slice(&bytes[..bytes.len().min(available)]);
            if bytes.len() > available {
                self.overflowed = true;
                return Err(std::io::Error::other("telemetry prefix complete"));
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = PrefixWriter {
        bytes: Vec::with_capacity(TELEMETRY_PREVIEW_MAX_BYTES + 4),
        overflowed: false,
    };
    let result = serde_json::to_writer(&mut writer, value);
    if !writer.overflowed {
        result?;
    }
    // A partial final code point is beyond the retained preview boundary.
    let prefix = String::from_utf8_lossy(&writer.bytes);
    Ok(telemetry_preview(&prefix))
}

pub fn telemetry_preview(content: &str) -> String {
    let truncated_slice = &content[..content.floor_char_boundary(TELEMETRY_PREVIEW_MAX_BYTES)];
    let truncated_by_bytes = truncated_slice.len() < content.len();
    if !truncated_by_bytes
        && content
            .lines()
            .take(TELEMETRY_PREVIEW_MAX_LINES + 1)
            .count()
            <= TELEMETRY_PREVIEW_MAX_LINES
    {
        return content.to_string();
    }

    let mut preview = String::new();
    let mut lines_iter = truncated_slice.lines();
    for idx in 0..TELEMETRY_PREVIEW_MAX_LINES {
        match lines_iter.next() {
            Some(line) => {
                if idx > 0 {
                    preview.push('\n');
                }
                preview.push_str(line);
            }
            None => break,
        }
    }
    if preview.len() < truncated_slice.len()
        && truncated_slice
            .as_bytes()
            .get(preview.len())
            .is_some_and(|byte| *byte == b'\n')
    {
        preview.push('\n');
    }

    if !preview.is_empty() && !preview.ends_with('\n') {
        preview.push('\n');
    }
    preview.push_str(TELEMETRY_PREVIEW_TRUNCATION_NOTICE);

    preview
}
