use codex_tool_artifacts::ToolOutputSelectorResult;
use codex_tool_artifacts::ToolOutputSelectorStatus;
use codex_tool_artifacts::source::UNCHANGED_SELECTION_STATUS;
use serde_json::json;

use crate::tools::context::ToolInvocation;

use super::current_file_fingerprint;
use super::file_projection_fits;

// Bounds and evidence policy depend on the consumer. Only decode an ordered
// interval here; coordinates alone never establish delivery.
pub(in super::super) fn canonical_range(row: &serde_json::Value) -> Option<(u64, u64)> {
    let range = &row["canonical_range"];
    let start = range["start"].as_u64()?;
    let end = range["end"].as_u64()?;
    (start <= end).then_some((start, end))
}

// Compare literal source lengths, not escaped JSON sizes. Direct projection
// omits exact_bytes only when it is reconstructible from canonical_range.
fn delivered_span(row: &serde_json::Value, size: u64) -> Option<(u64, u64)> {
    let (start, end) = canonical_range(row)?;
    let len = end - start;
    if end > size || row.get("exact_bytes").is_some_and(|bytes| bytes.as_u64() != Some(len)) {
        return None;
    }
    let delivered = match (row["text"].as_str(), row["data_base64"].as_str(), row["data_hex"].as_str()) {
        (Some(text), None, None) => text.len(),
        (None, Some(encoded), None) if encoded.len() % 4 == 0 => {
            let padding = encoded.bytes().rev().take_while(|&byte| byte == b'=').count();
            if padding > 2 { return None; }
            (encoded.len() / 4 * 3).checked_sub(padding)?
        }
        (None, None, Some(hex)) if hex.len() % 2 == 0 => hex.len() / 2,
        _ => return None,
    };
    (delivered as u64 == len).then_some((start, end))
}

/// Metadata only; never clone the file body or promote parsed/structured
/// selections to exact delivered source-byte extents.
pub(in super::super) fn native_read_measurement(packet: &serde_json::Value, scope: &serde_json::Value) -> Option<serde_json::Value> {
    use sha2::Digest;
    let hash = packet.get("canonical_sha256").or_else(|| packet.get("source_sha256"))?.as_str()?;
    let bytes = packet["canonical_bytes"].as_u64()?;
    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) { return None; }
    let results = packet["results"].as_array()?;
    // A matched freshness guard returns no selection, not a missing receipt.
    // Its empty delivery must never confer inspection or semantic evidence.
    let unchanged = packet["unchanged"] == true && packet["selection_status"] == UNCHANGED_SELECTION_STATUS;
    if results.len() > 2048 || (results.is_empty() && !unchanged) { return None; }
    let snapshot_id = packet["artifact_id"].as_str()
        .filter(|_| scope["path"].is_string() && packet["retained_artifact_complete"] == true);
    let mut known_empty = unchanged;
    let mut ranges = Vec::new();
    for result in results {
        // A continuation can carry a literal prefix or suffix. Never count
        // requested bounds, subdivision plans or missing sibling selections.
        let status = ToolOutputSelectorResult::row_status(result)?;
        if status != ToolOutputSelectorStatus::Ok {
            // Even a wholly omitted first page can bind a retained file to
            // later recovery. Its requested coordinates are not coverage.
            known_empty |= status.is_resumable() && snapshot_id.is_some() && packet["complete"] == false;
            continue;
        }
        if result["selector"]["kind"] == "search" {
            // Count the actual delivered source bodies, not match coordinates,
            // missing context, or aliases of earlier windows in this packet.
            let parts = result["value"]["hydrated_ranges"].as_array()?;
            if parts.is_empty() {
                let value = &result["value"];
                // A page with unhydrated matches contributes no literal
                // extents; don't erase a sibling's delivered bytes.
                known_empty |= ToolOutputSelectorResult::is_complete_row(result)
                    && value["coverage_complete"] == true && value["search_exhausted"] == true
                    && value["matches_returned"] == 0 && value["total_matches"] == 0;
                known_empty |= snapshot_id.is_some() && result["complete"] == false
                    && value["missing_context"].as_array().is_some_and(|missing| !missing.is_empty());
                continue;
            }
            for part in parts {
                if part["shared"] == true { continue; }
                if ranges.len() >= 2048 { return None; }
                ranges.push(delivered_span(part, bytes)?);
            }
            continue;
        }
        // A parsed JSON value (including null), outline or structured page
        // has no literal extent. A tail can have both metadata and a body.
        if result.get("value").is_some() && !result["text"].is_string()
            && !result["data_base64"].is_string() && !result["data_hex"].is_string()
        {
            continue;
        }
        if ranges.len() >= 2048 { return None; }
        ranges.push(delivered_span(result, bytes)?);
    }
    if ranges.is_empty() && !known_empty { return None; }
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut() && start <= last.1 { last.1 = last.1.max(end); }
        else { merged.push((start, end)); }
    }
    let resource = hex::encode(sha2::Sha256::digest(serde_json::to_vec(scope).ok()?));
    let mut receipt = json!({"resourceId":resource, "contentSha256":hash, "contentBytes":bytes,
        "selectionComplete":packet["complete"], "ranges":merged,
        "basis":"exact_immutable_delivered_snapshot_ranges"});
    if let Some(id) = snapshot_id {
        receipt["snapshotArtifactId"] = json!(id);
    }
    Some(receipt)
}

/// Only exact source selections acquire inspection coverage. Search hydration,
/// parsed JSON, outline listings and failed batches retain their ordinary read
/// history without being promoted to a typed acquisition receipt.
/// An eligible packet with no literal ranges still binds its origin for
/// future recovery. A rejected batch must not bind an origin at all.
pub(in super::super) fn source_inspection_selectors(packet: &serde_json::Value) -> Option<Vec<serde_json::Value>> {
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

pub(in super::super) async fn completed_source_inspection_evidence(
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
        return Err("Source snapshot no longer matches the authorized current file; no source_inspection receipt was recorded.".into());
    }
    if invocation.cancellation_token.is_cancelled() { return Ok(None); }
    store.record_source_inspection(source.start, call_id, sha256.to_string(), bytes).await
        .map(Some).map_err(|error| error.to_string())
}

pub(in super::super) fn attach_source_inspection_evidence(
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

pub(super) fn compact_file_diagnostics(value: &mut serde_json::Value, invocation: &ToolInvocation) {
    if let Some(errors) = value.get_mut("selector_errors").and_then(serde_json::Value::as_array_mut) {
        for error in errors {
            let candidates = error["candidates"].as_array().map_or(0, Vec::len);
            if let Some(count) = error["omitted_candidates"].as_u64() {
                error["omitted_candidates"] = json!(count + candidates as u64);
            }
            error["candidates"] = json!([]);
            if let Some(message) = error["message"].as_str() {
                let end = message.floor_char_boundary(message.len().min(160));
                let bounded = format!("{}{}", &message[..end], if end < message.len() { "…" } else { "" });
                error["message"] = json!(bounded);
            }
        }
    }
    value["delivery_note"] = json!("Selector diagnostics were bounded for exact delivery. omitted_candidates and *_omitted count details not delivered; retry a smaller original-selector batch for complete diagnostics.");
    if let Some(fields) = value.as_object_mut() {
        fields.remove("page_selectors");
    }
    let mut fits = file_projection_fits(value, invocation);
    for (field, count) in [("selector_bindings", "selector_bindings_omitted"), ("selector_errors", "selector_errors_omitted")] {
        while !fits {
            let Some(rows) = value.get_mut(field).and_then(serde_json::Value::as_array_mut) else {
                break;
            };
            let old_len = rows.len();
            if old_len == 0 {
                break;
            }
            rows.truncate(old_len / 2);
            value[count] = json!(value[count].as_u64().unwrap_or(0) + (old_len - old_len / 2) as u64);
            fits = file_projection_fits(value, invocation);
        }
    }
}
