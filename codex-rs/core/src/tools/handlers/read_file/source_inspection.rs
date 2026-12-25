//! Owns proving that a bound worker inspected an assigned source.

use codex_tool_artifacts::ToolOutputSelectorResult;
use codex_tool_artifacts::ToolOutputSelectorStatus;
use serde_json::json;

use crate::tool_history::SourceInspectionOrigin;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::read_file::current_file_fingerprint;
use crate::tools::handlers::read_file::native_read::canonical_range;
use crate::tools::handlers::read_file::packet::ReadPacket;
use crate::tools::handlers::read_file::projection::file_projection_fits;
use crate::tools::handlers::read_file::selection::SourceRead;

const SOURCE_CHANGED_BEFORE_INSPECTION: &str =
    "Source snapshot no longer matches the authorized current file; no source_inspection receipt was recorded.";

/// Only exact source selections acquire inspection coverage. Search hydration,
/// parsed JSON, outline listings and failed batches retain their ordinary read
/// history without being promoted to a typed acquisition receipt.
/// An eligible packet with no literal ranges still binds its origin for
/// future recovery. A rejected batch must not bind an origin at all.
pub(in crate::tools::handlers) fn source_inspection_selectors(packet: &serde_json::Value) -> Option<Vec<serde_json::Value>> {
    let rows = packet["results"].as_array()?;
    if rows.is_empty()
        || packet["selector_errors"].as_array().is_some_and(|errors| !errors.is_empty())
        || packet["selector_errors_omitted"].as_u64().unwrap_or(0) != 0
    {
        return None;
    }
    let mut acquired = Vec::new();
    for row in rows {
        let status = ToolOutputSelectorResult::row_status(row)?;
        if !status.is_resumable() {
            return None;
        }
        // A bounded tail delivers only its exact suffix; neither the
        // requested line count nor its prefix child acquires any bytes.
        if status == ToolOutputSelectorStatus::Ok
            && matches!(row["selector"]["kind"].as_str(), Some("bytes" | "lines" | "tail" | "section"))
            && (row["text"].is_string() || row["data_base64"].is_string())
            && let Some((start, end)) = canonical_range(row)
        {
            acquired.push(json!({"kind":"bytes", "start":start, "end":end}));
        }
    }
    Some(acquired)
}

pub(in crate::tools::handlers) async fn completed_source_inspection_evidence(
    invocation: &ToolInvocation,
    artifact_id: &str,
    bytes: u64,
    sha256: &str,
) -> Result<Option<codex_agent_task_store::CriterionEvidenceRef>, String> {
    if invocation.cancellation_token.is_cancelled() { return Ok(None); }
    let coordinator = invocation.session.services.agent_control.task_coordinator();
    let Some(binding) = coordinator.binding_for_turn(&invocation.step_context.turn)
        .filter(|binding| binding.thread_id.as_deref() == Some(invocation.session.thread_id.to_string().as_str()))
    else { return Ok(None); };
    let Some((call_id, source)) = invocation.session.completed_source_inspection(
        artifact_id, bytes, sha256, binding.attempt_id,
    ).await else { return Ok(None); };
    let Some(store) = coordinator.store() else { return Ok(None); };
    let authorization = store.get_agent_task_authorization(binding.assignment_id).await
        .map_err(|error| error.to_string())?;
    if authorization.current_attempt.attempt_id != binding.attempt_id
        || authorization.current_attempt.state != codex_agent_task_store::AttemptState::Active
        || authorization.current_attempt.sealed_at.is_some()
    {
        return Ok(None);
    }
    let Some(path) = source.start.canonical_path() else { return Ok(None); };
    // A retained snapshot is historical. Reuse the authorized filesystem owner
    // only once full acquisition is possible, never once per partial page.
    let arguments = json!({"path":path}).to_string();
    if invocation.step_context.environments.primary()
        .is_none_or(|environment| environment.environment_id != source.environment_id)
        || !current_file_fingerprint(&invocation.step_context, &arguments, Some(path)).await
        .is_some_and(|(hash, size)| hash == sha256 && size == bytes)
    {
        return Err(SOURCE_CHANGED_BEFORE_INSPECTION.into());
    }
    if invocation.cancellation_token.is_cancelled() { return Ok(None); }
    store.record_source_inspection(source.start, call_id, sha256.to_string(), bytes).await
        .map(Some).map_err(|error| error.to_string())
}

pub(in crate::tools::handlers) fn attach_source_inspection_evidence(
    output: &mut serde_json::Value,
    projected: &mut serde_json::Value,
    proof: Result<Option<codex_agent_task_store::CriterionEvidenceRef>, String>,
    invocation: &ToolInvocation,
) {
    let (field, value) = match proof {
        Ok(Some(reference)) => ("criterion_evidence", json!(reference)),
        Err(error) => ("inspection_proof_error", json!(error)),
        Ok(None) => return,
    };
    output[field] = value.clone();
    // The durable record is also discoverable through get_agent_task when a
    // tiny direct envelope cannot fit this optional presentation metadata.
    add_file_projection_metadata(projected, field, &value, invocation);
}

// Proof metadata is optional presentation, not source coverage. Never displace
// exact delivered bytes after recording that coverage merely to display it.
fn add_file_projection_metadata(
    projected: &mut serde_json::Value,
    field: &str,
    value: &serde_json::Value,
    invocation: &ToolInvocation,
) {
    let previous = projected.get(field).cloned();
    projected[field] = value.clone();
    if !file_projection_fits(projected, invocation) {
        if let Some(previous) = previous {
            projected[field] = previous;
        } else if let Some(fields) = projected.as_object_mut() {
            fields.remove(field);
        }
    }
}

/// Binds the retained snapshot to the assignment it was read for and reports
/// the receipt, or why there is none, in the packet.
pub(in crate::tools::handlers::read_file) async fn record_source_inspection(
    packet: &mut ReadPacket,
    source: &SourceRead,
    source_inspection: Option<SourceInspectionOrigin>,
    invocation: &ToolInvocation,
) {
    let ReadPacket { output, projected, retained, .. } = packet;
    let canonical = &source.canonical;
    if let (Some(origin), Some(id)) = (source_inspection, retained.artifact_id.as_ref())
        && !invocation.cancellation_token.is_cancelled()
        && let Some(acquired) = source_inspection_selectors(
            if source.budget.script_consumer { output } else { projected },
        )
    {
        let proof = async {
            invocation.session.bind_source_inspection_origin(
                id.clone(), invocation.call_id.clone(), canonical.exact_bytes,
                canonical.sha256.clone(), origin,
            ).await.map_err(|error| error.to_string())?;
            if acquired.is_empty() {
                return Ok(None);
            }
            invocation.session.record_tool_history_recovery(
                id.clone(), invocation.call_id.clone(), acquired,
            ).await;
            completed_source_inspection_evidence(invocation, id, canonical.exact_bytes, &canonical.sha256).await
        }.await;
        attach_source_inspection_evidence(output, projected, proof, invocation);
    }
}
