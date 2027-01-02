//! Owns settling a nested call that never reached dispatch.

use std::sync::Arc;
use std::time::Instant;

use codex_code_mode::CodeModeToolKind;

use crate::FunctionCallError;
use crate::tools::code_mode::PUBLIC_TOOL_NAME;
use crate::tools::code_mode::nested_results::bounded_failed_nested_text;
use crate::tools::code_mode::nested_results::retain_failed_dispatch_result;
use crate::tools::code_mode::operation_evidence;
use crate::tools::code_mode::operation_evidence::CallIdentity;
use crate::tools::code_mode::packet::CodeModeNestedResultEvidence;
use crate::tools::parallel::required_terminal::RequiredToolTerminalCause;

use super::AdmittedCall;

/// Runs under the user-intent fence: nothing may be awaited before this.
pub(super) async fn refuse_recursion(
    call: AdmittedCall<'_>,
    tool_kind: CodeModeToolKind,
    request_started_at: Instant,
) -> FunctionCallError {
    let AdmittedCall { identity, packet_ordinal, cancellation, .. } = call;
    let CallIdentity { exec, cell_id, .. } = identity;
    let message = format!("{PUBLIC_TOOL_NAME} cannot invoke itself");
    let failure = crate::tools::handlers::argument_refusal(message.clone(), "nested_recursion");
    let previous = operation_evidence::publish_rejection(
        identity, tool_kind, failure.failure(), request_started_at.elapsed(), None,
    );
    operation_evidence::wait_for_previous(previous, cancellation).await;
    exec.session
        .services
        .code_mode_service
        .complete_packet_call(
            cell_id,
            packet_ordinal,
            true,
            Vec::new(),
            None,
            Some((RequiredToolTerminalCause::Failure, message.clone())),
        );
    failure
}

pub(super) async fn refuse_payload(
    call: AdmittedCall<'_>,
    tool_kind: CodeModeToolKind,
    request_started_at: Instant,
    error: String,
) -> FunctionCallError {
    let AdmittedCall { identity, packet_ordinal, dispatch_state, tool_runtime, cancellation, .. } = call;
    let CallIdentity {
        exec, cell_id, call_id: nested_call_id, parent_call_id: parent_tool_call_id,
        runtime_tool_call_id, tool_name, ..
    } = identity;
    let failure = crate::tools::handlers::argument_refusal(error.clone(), "nested_payload");
    exec.turn.turn_timing_state.record_native_nested_result(
        nested_call_id, cell_id.as_str(), runtime_tool_call_id,
        parent_tool_call_id, failure.model_message().len(),
    );
    let retention = retain_failed_dispatch_result(identity, packet_ordinal, dispatch_state,
        Arc::new(serde_json::json!({"tool_failure":failure.failure(),
            "payload_authority":"requested"})), &error);
    let previous = operation_evidence::publish_rejection(
        identity, tool_kind, failure.failure(), request_started_at.elapsed(), retention.map(|retention| retention.work),
    );
    operation_evidence::wait_for_previous(previous, cancellation).await;
    let (retained_output, output_truncated, _) = bounded_failed_nested_text(&error);
    tool_runtime
        .record_code_mode_failure(
            (cell_id.as_str(), nested_call_id, false),
            tool_name,
            None,
            None,
            &error,
            None,
        )
        .await;
    exec.session
        .services
        .code_mode_service
        .complete_packet_call(
            cell_id,
            packet_ordinal,
            true,
            Vec::new(),
            Some((CodeModeNestedResultEvidence {
                failed: true,
                patch_advisory: None,
                returned_failure: None,
                plan_notes: None,
                command_state: None,
                output_fingerprints: Vec::new(),
                printed_read_projection: None,
                failure_identity: None,
                delivery_observation: None,
                ordinal: packet_ordinal,
                call_id: nested_call_id.to_owned(),
                parent_call_id: parent_tool_call_id.map(str::to_owned),
                parent_cell_id: cell_id.to_string(),
                runtime_tool_call_id: runtime_tool_call_id.to_owned(),
                tool_name: tool_name.to_string(),
                output: retained_output,
                output_truncated,
            }, None)),
            None,
        );
    failure
}
