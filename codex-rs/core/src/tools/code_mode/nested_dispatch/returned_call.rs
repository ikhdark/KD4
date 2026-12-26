//! Owns settling a nested call whose owner returned a result.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

use codex_tools::ToolOutputOutcome;
use serde_json::Value as JsonValue;

use crate::FunctionCallError;
use crate::session::turn_execution::CodeModeToolResult;
use crate::tools::code_mode::delivery::DeliveryObservation;
use crate::tools::code_mode::delivery::cancelled_passive_delivery_wait;
use crate::tools::code_mode::delivery_recovery;
use crate::tools::code_mode::nested_results;
use crate::tools::code_mode::nested_results::retained_nested_output;
use crate::tools::code_mode::operation_evidence;
use crate::tools::code_mode::operation_evidence::CallIdentity;
use crate::tools::context::ToolPayload;
use crate::tools::registry::AnyToolResult;

use super::AdmittedCall;
use super::NESTED_DISPATCH_TARGET;
use super::SelectedTool;
use super::packet_evidence;
use super::packet_evidence::SettledCall;
use super::required_outcome;

pub(super) async fn settle_returned_call(
    call: AdmittedCall<'_>,
    tool: SelectedTool,
    payload: ToolPayload,
    admitted_revision: &Mutex<Option<u64>>,
    dispatch_started_at: Instant,
    mut result: AnyToolResult,
) -> Result<JsonValue, FunctionCallError> {
    let AdmittedCall { identity, packet_ordinal, recovery_only, dispatch_state, tool_runtime, cancellation } = call;
    let CallIdentity {
        exec, cell_id, call_id: nested_call_id, parent_call_id: parent_tool_call_id,
        runtime_tool_call_id, tool_name, native_name,
    } = identity;
    let SelectedTool { no_dispatch_hooks, native_command, native_read_without_hooks, .. } = tool;
    // Dispatch applies pre-tool hooks. All settled evidence must describe the
    // invocation the owner actually executed, not the pre-hook request.
    // Draft hunk ordinals belong to the submitted string, not to a
    // replacement supplied by a pre-tool hook.
    let patch_input_unchanged = native_name == Some("apply_patch")
        && matches!(&payload, ToolPayload::Custom { .. })
        && payload == result.payload;
    let payload = result.payload.clone();
    let outcome_context = result.outcome_context();
    let mut signal = result.sampling_request_signal();
    if let Some(revision) = *admitted_revision
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        signal.get_or_insert_with(|| serde_json::json!({}))["validation_mutation_revision"] =
            serde_json::json!(revision);
    }
    let canonical_artifact_required = result.requires_canonical_artifact();
    let retained_artifact = result.canonical_delivery_artifact();
    let delivery_artifact = canonical_artifact_required
        .then(|| retained_artifact.clone())
        .flatten();
    let receipts = result.intrinsic_deterministic_continuation_receipts();
    let source_dependencies = result.source_dependencies.clone();
    if let Some(continuation) = result.owner_drained_continuation() {
        exec.turn
            .turn_timing_state
            .record_owner_drained_continuation();
        exec.session
            .services
            .code_mode_service
            .record_owner_drained_continuation(cell_id, packet_ordinal, continuation);
    }
    let post_tool_use_feedback = result.take_code_mode_feedback();
    let failure_is_error = result.code_mode_failure_is_error();
    // Aborted reads may still carry an unresolved handler settlement. That is
    // missing evidence, not an unfinished external effect.
    let native_read_without_effects = native_read_without_hooks
        && result.result.tool_failure().is_none_or(|failure| {
            failure.live_operations.is_empty()
                && failure.effects != codex_protocol::tool_failure::ToolEffectsState::Reported
        });
    let budget = exec.session.services.code_mode_service.nested_result_budget(cell_id.as_str());

    // Wrapper cancellation is an ordinary response carrying the same
    // native live-operation identity as the structured error path.
    let command_failure = native_command.then(|| result.result.tool_failure()).flatten();
    if let Some(failure) = &command_failure {
        exec.session.services.code_mode_service.record_process_handles(cell_id, failure);
    }
    let cancelled_wait = command_failure.as_ref()
        .filter(|_| no_dispatch_hooks && native_name == Some("write_stdin"))
        .and_then(|failure| cancelled_passive_delivery_wait(tool_name, &payload, failure));
    let (result_value, operation_history) = result.code_mode_result_with_budget(budget);
    tracing::info!(target: NESTED_DISPATCH_TARGET, { event.name = "codex.code_mode_nested_tool.semantic_result",
        turn_id = %exec.turn.sub_id, runtime_cell_id = %cell_id,
        runtime_tool_call_id = %runtime_tool_call_id,
        parent_tool_call_id = ?parent_tool_call_id,
        tool_name = %tool_name,
        semantic_outcome = ?outcome_context.outcome,
        exit_code = result_value.get("exit_code").and_then(JsonValue::as_i64),
    }, "owning tool classified nested result independently of transport completion");
    let scoped_artifact_recovery = native_read_without_effects
        && outcome_context.outcome == ToolOutputOutcome::Failure
        && !recovery_only
        && !failure_is_error
        && !cancellation.token().is_cancelled()
        && native_name == Some("read_tool_output")
        && delivery_recovery::recoverable_command_log_byte_omissions(&result_value).is_some();
    let recovery = exec
        .session
        .services
        .code_mode_service
        .record_delivery_evidence(
            cell_id,
            exec.session.thread_id,
            native_name,
            (canonical_artifact_required, delivery_artifact),
            signal.as_ref(),
            &result_value,
            recovery_only,
        );
    let nested_results::script::NestedScriptPacket {
        result_value,
        producer_result,
        nested_failed,
        retained_output,
        output_truncated,
        result_bytes,
    } = nested_results::script::prepare_packet(
        &exec.turn.turn_timing_state,
        tool_name,
        native_name,
        result_value,
        operation_history,
        recovery,
        outcome_context.outcome,
    );
    exec.turn.turn_timing_state.record_native_nested_result(
        nested_call_id, cell_id.as_str(), runtime_tool_call_id,
        parent_tool_call_id, result_bytes,
    );
    let nested_results::StoredResult {
        result_value,
        large_result_receipt,
        oversized,
        exact_operation_result,
        preceding,
    } = nested_results::retain_settled_result(
        identity,
        packet_ordinal,
        dispatch_state,
        nested_results::SettledResult {
            result_value,
            result_bytes,
            nested_failed,
            retained_output: &retained_output,
            output_truncated,
            outcome: outcome_context.outcome,
            retained_artifact,
            source_dependencies: source_dependencies.as_ref(),
            native_read_without_hooks,
        },
    )
    .await;
    let previous_publication = operation_evidence::publish(
        identity,
        &payload,
        Arc::clone(&result_value),
        outcome_context.outcome,
        dispatch_started_at.elapsed(),
        exact_operation_result,
        preceding,
    );
    operation_evidence::wait_for_previous(previous_publication, cancellation).await;
    let script_result = nested_results::script::settled_script_value(
        large_result_receipt,
        &result_value,
        nested_call_id,
        packet_ordinal,
        native_name,
        patch_input_unchanged,
    );
    let (retained_output, preview_truncated, overflow_controls) =
        retained_nested_output(native_command, &result_value, retained_output);
    let cancelled_wait = cancelled_wait.filter(|_| nested_failed);
    let nested_result = packet_evidence::describe(
        call,
        tool,
        SettledCall {
            payload: &payload,
            result_value: &result_value,
            script_result: &script_result,
            nested_failed,
            cancelled_wait,
            scoped_artifact_recovery,
        },
        retained_output,
        output_truncated || preview_truncated,
    );
    let scoped_artifact_recovery = nested_result.delivery_observation
        == Some(DeliveryObservation::ScopedArtifactRecovery);
    let required_terminal =
        required_outcome::required_terminal(identity, outcome_context, signal.as_ref(), failure_is_error);
    let unobserved = packet_evidence::unobserved_settlement(cancellation, &nested_result, overflow_controls);
    exec.session
        .services
        .code_mode_service
        .complete_packet_call(
            cell_id,
            packet_ordinal,
            native_read_without_effects,
            post_tool_use_feedback,
            Some((nested_result, unobserved)),
            required_terminal,
        );

    tool_runtime.record_code_mode_result(
        nested_call_id,
        CodeModeToolResult {
            cell_id: cell_id.as_str(),
            tool_name,
            payload: &payload,
            source_dependencies,
            outcome_context,
            signal: signal.as_ref(),
            result: producer_result.as_ref().unwrap_or(&result_value),
            settlement: dispatch_state.result_settlement(),
            canonical_artifact_required,
            scoped_artifact_recovery,
            scoped_wait_recovery: cancelled_wait.is_some(),
        },
        &receipts,
    );

    nested_results::script::deliver_result(
        tool_name,
        outcome_context.outcome,
        failure_is_error,
        oversized,
        &result_value,
        script_result,
    )
}
