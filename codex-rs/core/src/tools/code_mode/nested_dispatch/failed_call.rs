//! Owns settling a nested call whose dispatch returned an error.

use std::sync::Arc;
use std::time::Instant;

use codex_tools::ToolOutputOutcome;

use crate::FunctionCallError;
use crate::tools::code_mode::delivery::cancelled_passive_delivery_wait;
use crate::tools::code_mode::nested_results::bounded_failed_nested_text;
use crate::tools::code_mode::nested_results::nested_failure_delivery_identity;
use crate::tools::code_mode::nested_results::retain_failed_dispatch_result;
use crate::tools::code_mode::operation_evidence;
use crate::tools::code_mode::operation_evidence::CallIdentity;
use crate::tools::code_mode::packet::CodeModeNestedResultEvidence;
use crate::tools::context::ToolPayload;
use crate::tools::parallel::required_tool_error_terminal_cause;

use super::AdmittedCall;
use super::SelectedTool;

pub(super) async fn settle_failed_call(
    call: AdmittedCall<'_>,
    tool: SelectedTool,
    payload: &ToolPayload,
    dispatch_started_at: Instant,
    error: FunctionCallError,
) -> FunctionCallError {
    let AdmittedCall { identity, packet_ordinal, dispatch_state, tool_runtime, cancellation, .. } = call;
    let CallIdentity {
        exec, cell_id, call_id: nested_call_id, parent_call_id: parent_tool_call_id,
        runtime_tool_call_id, tool_name, native_name,
    } = identity;
    let SelectedTool { no_dispatch_hooks, native_command, native_read_without_hooks, .. } = tool;
    use codex_protocol::tool_failure::{ToolEffectsState, ToolExecutionState};
    let owner_failure = error.failure();
    if native_command {
        exec.session.services.code_mode_service.record_process_handles(cell_id, &owner_failure);
    }
    let settled_without_effects = no_dispatch_hooks
        && owner_failure.live_operations.is_empty()
        && ((native_read_without_hooks && owner_failure.effects != ToolEffectsState::Reported)
            || (owner_failure.effects == ToolEffectsState::None
                && matches!(owner_failure.execution_state, ToolExecutionState::Completed | ToolExecutionState::NotStarted)));
    let message = owner_failure.model_message();
    // The error channel uses this serialized failure envelope, not
    // the recovery-only result with its payload-authority metadata.
    exec.turn.turn_timing_state.record_native_nested_result(
        nested_call_id, cell_id.as_str(), runtime_tool_call_id,
        parent_tool_call_id, message.len(),
    );
    // No post-hook payload was returned on this path. Name the
    // attempted payload as such instead of asserting it executed.
    let failure_result = serde_json::json!({
        "tool_failure": owner_failure, "payload_authority": "requested",
    });
    let failure_result = Arc::new(failure_result);
    let (retention, exact, transport_receipt) = retain_failed_dispatch_result(
        identity, packet_ordinal, dispatch_state, Arc::clone(&failure_result), &message,
    ).map_or((None, None, None), |retention| {
        (Some(retention.work), retention.exact, retention.transport_receipt)
    });
    let previous = operation_evidence::publish(
        identity,
        payload,
        failure_result,
        ToolOutputOutcome::Failure,
        dispatch_started_at.elapsed(),
        exact,
        retention,
    );
    operation_evidence::wait_for_previous(previous, cancellation).await;
    let (retained_output, output_truncated, _) = bounded_failed_nested_text(&message);
    let failure_identity = nested_failure_delivery_identity(&error, message.len());
    let terminal_cause = required_tool_error_terminal_cause(&error);
    // The attempted payload is authoritative when no pre-tool hook
    // could replace it. Retain that action for repeated-failure
    // detection; hook-rewritten failures still have unknown arguments.
    let failure_payload = (!exec.session.hooks().has_handler_for(
        codex_protocol::protocol::HookEventName::PreToolUse,
    )).then_some(payload);
    let delivery_observation = (no_dispatch_hooks && native_name == Some("write_stdin"))
        .then(|| cancelled_passive_delivery_wait(tool_name, payload, &owner_failure))
        .flatten();
    tool_runtime
        .record_code_mode_failure(
            (cell_id.as_str(), nested_call_id, delivery_observation.is_some()),
            tool_name,
            failure_payload,
            dispatch_state.error_settlement(),
            &message,
            Some(&owner_failure),
        )
        .await;
    exec.session
        .services
        .code_mode_service
        .complete_packet_call(
            cell_id,
            packet_ordinal,
            settled_without_effects,
            Vec::new(),
            Some((CodeModeNestedResultEvidence {
                failed: true,
                patch_advisory: None,
                command_state: None,
                output_fingerprints: Vec::new(),
                printed_read_projection: None,
                failure_identity,
                delivery_observation,
                ordinal: packet_ordinal,
                call_id: nested_call_id.to_owned(),
                parent_call_id: parent_tool_call_id.map(str::to_owned),
                parent_cell_id: cell_id.to_string(),
                runtime_tool_call_id: runtime_tool_call_id.to_owned(),
                tool_name: tool_name.to_string(),
                output: retained_output,
                output_truncated,
            }, None)),
            terminal_cause.map(|cause| (cause, message)),
        );
    if let Some(receipt) = transport_receipt {
        let mut failure = owner_failure;
        failure.details = Some(receipt);
        return FunctionCallError::structured(failure);
    }
    error
}
