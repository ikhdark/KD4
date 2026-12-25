//! The ToolOutput contract with its Box forwarding.

use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use serde_json::Value as JsonValue;

use crate::ToolPayload;

mod canonical;
mod code_mode_value;
mod control_projection;
mod json;
mod mcp;
mod outcome;
mod projection_metadata;
mod telemetry;

pub use canonical::CanonicalByteRange;
pub use canonical::CanonicalJsonIndex;
pub use canonical::CanonicalJsonPointer;
pub use canonical::CanonicalToolResult;
pub use canonical::CanonicalToolResultKind;
pub use canonical::ToolProjectionInclusion;
pub use canonical::ToolProjectionSection;
pub use canonical::ToolProjectionV1;
pub use json::JsonToolOutput;
pub use telemetry::telemetry_preview;
pub use telemetry::telemetry_preview_body;
pub use telemetry::telemetry_preview_json;
pub use telemetry::telemetry_preview_text_parts;

/// Producer-supplied diagnostic classification used by model-output projection.
pub use codex_utils_output_truncation::OutputDiagnosticClass as ToolOutputDiagnosticClass;
pub use mcp::mcp_serialization_error;
pub use outcome::ToolOutputOutcome;
pub use outcome::ToolOutputOutcomeContext;
pub use outcome::ToolOutputSkipDisposition;
pub use projection_metadata::ShellOutputProjectionSource;
pub use projection_metadata::ToolOutputProjectionFragment;
pub use projection_metadata::ToolOutputProjectionFragmentKind;
pub use projection_metadata::ToolOutputProjectionJsonPointer;
pub use projection_metadata::ToolOutputProjectionMetadata;
pub use projection_metadata::ToolOutputProjectionRange;
use code_mode_value::response_input_to_code_mode_result;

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
