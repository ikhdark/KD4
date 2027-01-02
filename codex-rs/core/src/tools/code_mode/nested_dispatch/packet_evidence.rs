//! Owns what the packet remembers about a settled nested call.

use codex_code_mode::NestedCancellation;
use serde_json::Value as JsonValue;

use crate::tools::code_mode::command_state::nested_command_state;
use crate::tools::code_mode::delivery::DeliveryObservation;
use crate::tools::code_mode::delivery::collected_delivery_streams;
use crate::tools::code_mode::nested_results::nested_output_fingerprints;
use crate::tools::code_mode::nested_results::script::FailureDelivery;
use crate::tools::code_mode::operation_evidence::CallIdentity;
use crate::tools::code_mode::packet::CodeModeNestedResultEvidence;
use crate::tools::code_mode::patch_review::patch_review_notice;
use crate::tools::code_mode::runtime_response::plan_notes::PlanNotes;
use crate::tools::code_mode::runtime_response::silent_failures::ReturnedFailure;
use crate::tools::context::ToolPayload;
use codex_tools::builtin_specs::UPDATE_PLAN_TOOL_NAME;

use super::AdmittedCall;
use super::SelectedTool;

/// The settled call as its owner, storage and the script left it.
pub(super) struct SettledCall<'a> {
    pub(super) payload: &'a ToolPayload,
    pub(super) result_value: &'a JsonValue,
    pub(super) script_result: &'a JsonValue,
    pub(super) nested_failed: bool,
    pub(super) failure_delivery: Option<FailureDelivery>,
    pub(super) cancelled_wait: Option<DeliveryObservation>,
    pub(super) scoped_artifact_recovery: bool,
}

pub(super) fn describe(
    call: AdmittedCall<'_>,
    tool: SelectedTool,
    settled: SettledCall<'_>,
    retained_output: String,
    output_truncated: bool,
) -> CodeModeNestedResultEvidence {
    let AdmittedCall { identity, packet_ordinal, cancellation, .. } = call;
    let CallIdentity {
        cell_id, call_id: nested_call_id, parent_call_id: parent_tool_call_id,
        runtime_tool_call_id, tool_name, native_name, ..
    } = identity;
    let SelectedTool { no_dispatch_hooks, native_command, native_read, .. } = tool;
    let SettledCall {
        payload, result_value, script_result, nested_failed, failure_delivery, cancelled_wait,
        scoped_artifact_recovery,
    } = settled;
    CodeModeNestedResultEvidence {
        patch_advisory: (native_name == Some("apply_patch"))
            .then(|| patch_review_notice(result_value))
            .flatten(),
        returned_failure: (failure_delivery == Some(FailureDelivery::Returned) && !native_command && !native_read)
            .then(|| ReturnedFailure::new(nested_call_id, tool_name, result_value)),
        plan_notes: (native_name == Some(UPDATE_PLAN_TOOL_NAME)).then(|| PlanNotes::of(result_value)).flatten(),
        failed: nested_failed,
        command_state: nested_command_state(
            native_command.then_some(tool_name),
            nested_call_id,
            payload,
            result_value,
        ),
        output_fingerprints: nested_output_fingerprints(native_command, result_value),
        printed_read_projection: (!nested_failed
            && native_read
            && script_result["results"].as_array().is_some_and(|rows| rows.iter().any(|row|
                row["selector"]["kind"] == "section" && row["selector"]["id"] == "outline")))
            .then(|| codex_code_mode::printed_tool_result(tool_name, script_result))
            .flatten()
            .map(|projection| projection.to_string()),
        failure_identity: None,
        delivery_observation: if cancelled_wait.is_some() {
            cancelled_wait
        } else if scoped_artifact_recovery && !cancellation.token().is_cancelled() {
            Some(DeliveryObservation::ScopedArtifactRecovery)
        } else {
            (no_dispatch_hooks && native_name == Some("write_stdin")
                && !nested_failed && !cancellation.token().is_cancelled())
                .then(|| collected_delivery_streams(tool_name, payload, script_result))
                .flatten()
        },
        ordinal: packet_ordinal,
        call_id: nested_call_id.to_owned(),
        parent_call_id: parent_tool_call_id.map(str::to_owned),
        parent_cell_id: cell_id.to_string(),
        runtime_tool_call_id: runtime_tool_call_id.to_owned(),
        tool_name: tool_name.to_string(),
        output: retained_output,
        output_truncated,
    }
}

const UNOBSERVED_SETTLEMENT: &str = "The script's wait for this call was cancelled, so it saw only an error. This is the call's settled outcome.";

pub(super) fn unobserved_settlement(
    cancellation: &NestedCancellation,
    nested_result: &CodeModeNestedResultEvidence,
    overflow_controls: Option<JsonValue>,
) -> Option<String> {
    cancellation.token().is_cancelled().then(|| {
        // The script's wait for this call ended first (wrapper deadline, cell
        // end or termination), so it observed only an error. Keep the owner's
        // settled outcome model-visible even when the script completes.
        let mut settlement = serde_json::json!({"unobserved_nested_settlement": {
            "call_id": nested_result.call_id,
            "tool_name": nested_result.tool_name,
            "failed": nested_result.failed,
            "output": nested_result.output,
            "output_truncated": nested_result.output_truncated,
            "notice": UNOBSERVED_SETTLEMENT,
        }});
        if let Some(controls) = overflow_controls {
            settlement["unobserved_nested_settlement"]["controls"] = controls;
        }
        settlement.to_string()
    })
}
