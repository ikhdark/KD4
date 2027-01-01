//! Owns recognizing a passive command wait that still owes evidence.

use codex_code_mode::command_outcome::CommandOutcome;
use codex_tools::ToolName;
use serde_json::Value as JsonValue;

use crate::tools::context::ToolPayload;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::tools::code_mode) enum DeliveryObservation {
    CancelledPassiveWait((u32, uuid::Uuid)),
    CollectedTerminalStreams((u32, uuid::Uuid)),
    ScopedArtifactRecovery,
}

// These checks apply only to native write_stdin, never to a script-provided
// status object, another tool's success, or a replay of stdin.
fn passive_delivery_args(
    tool: &ToolName,
    payload: &ToolPayload,
) -> Option<(JsonValue, codex_code_mode::interaction::InteractionIntent)> {
    if tool != &ToolName::plain("write_stdin") {
        return None;
    }
    let ToolPayload::Function { arguments } = payload else { return None };
    let args: JsonValue = serde_json::from_str(arguments).ok()?;
    let intent = codex_code_mode::interaction::ordinary_interaction(&args)?;
    intent.passive.then_some((args, intent))
}

pub(in crate::tools::code_mode) fn cancelled_passive_delivery_wait(
    tool: &ToolName,
    payload: &ToolPayload,
    failure: &codex_protocol::tool_failure::ToolFailure,
) -> Option<DeliveryObservation> {
    use codex_protocol::tool_failure::{ToolEffectsState, ToolFailureCode, ToolOperationHandle};
    let (args, intent) = passive_delivery_args(tool, payload)?;
    if failure.code != ToolFailureCode::Cancelled
        || failure.effects == ToolEffectsState::Reported
        || !intent.waits_for_output()
    {
        return None;
    }
    // A cancelled wait still owes a receipt even when the owner retired
    // during handback. The passive lookup binds the same debt without
    // asserting liveness. An owner that is still there names a live handle.
    let passive_poll;
    let operation = match failure.live_operations.as_slice() {
        [operation] => operation,
        [] => {
            passive_poll = serde_json::from_value::<ToolOperationHandle>(
                failure.details.as_ref()?.get("passive_poll")?.clone()
            ).ok()?;
            &passive_poll
        }
        _ => return None,
    };
    let interaction = operation.process_interaction_arguments()?;
    if interaction["chars"] != "" {
        return None;
    }
    let handle = crate::tools::operation_history::process_handle(&args)?;
    (crate::tools::operation_history::process_handle(interaction) == Some(handle))
        .then_some(DeliveryObservation::CancelledPassiveWait(handle))
}

pub(in crate::tools::code_mode) fn collected_delivery_streams(
    tool: &ToolName,
    payload: &ToolPayload,
    result: &JsonValue,
) -> Option<DeliveryObservation> {
    let (args, _) = passive_delivery_args(tool, payload)?;
    let handle = crate::tools::operation_history::process_handle(&args)?;
    // A retired owner always omits the combined display. Only the native
    // ledger can instead supply exact cumulative streams for this incarnation.
    let ledger_streams = result["completion_recovered"] == true
        && result["completion_provenance"]["source"] == "command_execution_ledger"
        && result["polled_session_id"] == handle.0
        && result["incarnation"].as_str().and_then(|id| uuid::Uuid::parse_str(id).ok()) == Some(handle.1)
        && result["output_drained"] == true
        && result["stream_chunks_complete"] == true;
    if (args["recover_streams"] != true && !ledger_streams)
        || !CommandOutcome::from_receipt(result).settled_success()
        || result["exit_code"] != 0
        || (result["output_reduced"] == true && !ledger_streams)
        || result["streams_complete"] != true
        || !result["stdout"].is_string()
        || !result["stderr"].is_string()
    {
        return None;
    }
    Some(DeliveryObservation::CollectedTerminalStreams(handle))
}
