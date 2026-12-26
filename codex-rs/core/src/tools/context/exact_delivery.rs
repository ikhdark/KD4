//! Owns delivering an exact read either whole or as a retained artifact.

use std::sync::Arc;

use codex_protocol::models::ResponseInputItem;
use codex_tools::CanonicalToolResult;
use codex_tools::ToolOutput;
use serde_json::Value as JsonValue;

use crate::context_manager::truncate_function_output_payload;
use super::ToolCallSource;
use super::ToolInvocation;
use super::boxed_tool_output;

const SELECTION_EXCEEDS_BUDGET: &str =
    "Exact result exceeds the current model delivery budget; no complete result was delivered. When the producer supports partitioning, cover the original request with bounded calls and verify coverage. When no authorized recovery route exists, report the undelivered evidence.";
const EXACT_RETENTION_UNAVAILABLE: &str =
    "The read completed, but its result did not fit and exact retention was unavailable. No recovery artifact was published.";

/// Exact-result owners opt into this check after choosing their final model
/// representation. Never publish ranges/completeness for a packet history
/// would subsequently cut; JS still owns its independent native/display budget.
pub(crate) fn ensure_exact_model_delivery(
    output: &dyn ToolOutput,
    invocation: &ToolInvocation,
) -> Result<(), codex_tools::FunctionCallError> {
    if matches!(invocation.source, ToolCallSource::CodeMode { .. }) {
        return Ok(());
    }
    let item = output.to_response_item(&invocation.call_id, &invocation.payload);
    let payload = match &item {
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => output,
        _ => return Ok(()),
    };
    if truncate_function_output_payload(
        payload,
        invocation
            .step_context
            .turn
            .model_info
            .truncation_policy
            .into(),
    ) != *payload
    {
        return Err(codex_tools::FunctionCallError::RespondToModel(
            SELECTION_EXCEEDS_BUDGET.into(),
        ));
    }
    Ok(())
}

/// Advertise both shapes without changing the exact observation schema.
pub(crate) fn exact_or_retained_output_schema(observation: JsonValue) -> JsonValue {
    serde_json::json!({"anyOf":[observation,{
        "type":"object","additionalProperties":false,
        "properties":{
            "retained_result":{"const":true},
            "artifact_id":{"type":"string"},
            "canonical_sha256":{"type":"string"},
            "canonical_bytes":{"type":"integer","minimum":1},
            "recovery":{"type":"object"}
        },
        "required":["retained_result","artifact_id","canonical_sha256","canonical_bytes","recovery"]
    }]})
}

/// Preserve an oversized, already completed read rather than recapturing a
/// mutable source. Code Mode still receives the full native JSON and owns its
/// own delivery budget and recovery. A direct receipt is emitted only after
/// exact thread-owned retention succeeds.
pub(crate) async fn deliver_exact_or_retain(
    output: codex_tools::JsonToolOutput,
    invocation: &ToolInvocation,
) -> Result<Box<dyn ToolOutput>, codex_tools::FunctionCallError> {
    if ensure_exact_model_delivery(&output, invocation).is_ok() {
        return Ok(boxed_tool_output(output));
    }
    let canonical = Arc::new(CanonicalToolResult::json(output.value().clone()));
    let artifact = invocation.session
        .create_source_snapshot_artifact(invocation.call_id.clone(), Arc::clone(&canonical), None)
        .await;
    let Some(artifact_id) = artifact.artifact_id().filter(|_| {
        artifact.complete
            && artifact.retained_bytes == canonical.exact_bytes
            && artifact.unavailable_ranges.is_empty()
    }) else {
        tracing::warn!(target: super::LOG_TARGET, error = ?artifact.error, "could not retain an oversized exact tool result");
        return Err(codex_tools::FunctionCallError::RespondToModel(
            EXACT_RETENTION_UNAVAILABLE.into(),
        ));
    };
    let mut recovery = crate::tools::command_output_artifact::byte_recovery_recipe(
        &artifact_id, canonical.exact_bytes,
    );
    recovery["arguments"]["max_bytes"] = 2048.into();
    let receipt = codex_tools::JsonToolOutput::new(serde_json::json!({
        "retained_result": true,
        "artifact_id": artifact_id,
        "canonical_sha256": canonical.sha256,
        "canonical_bytes": canonical.exact_bytes,
        "recovery": recovery,
    }));
    ensure_exact_model_delivery(&receipt, invocation)?;
    Ok(boxed_tool_output(receipt))
}
