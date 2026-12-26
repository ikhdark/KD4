//! Owns measuring which literal source bytes a result actually delivered.

use codex_tool_artifacts::HistoricalAuthenticity;
use codex_tool_artifacts::ToolOutputSelectorResult;
use codex_tool_artifacts::ToolOutputSelectorStatus;
use codex_tool_artifacts::source::UNCHANGED_SELECTION_STATUS;
use serde_json::json;

// Bounds and evidence policy depend on the consumer. Only decode an ordered
// interval here; coordinates alone never establish delivery.
pub(in crate::tools::handlers) fn canonical_range(row: &serde_json::Value) -> Option<(u64, u64)> {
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
pub(in crate::tools::handlers) fn native_read_measurement(packet: &serde_json::Value, scope: &serde_json::Value) -> Option<serde_json::Value> {
    use sha2::Digest;
    // A persisted checksum claim is not a hash-bound read. Live file
    // snapshots compute their own digest and do not carry this field.
    if packet.get("historical_authenticity").is_some_and(|authenticity|
        authenticity.as_str() != Some(HistoricalAuthenticity::Authenticated.as_str()))
    {
        return None;
    }
    let hash = packet.get("canonical_sha256").or_else(|| packet.get("source_sha256"))?.as_str()?;
    let bytes = packet["canonical_bytes"].as_u64()?;
    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) { return None; }
    let snapshot_id = packet["artifact_id"].as_str()
        .filter(|_| scope["path"].is_string() && packet["retained_artifact_complete"] == true);
    let ranges = literal_read_ranges(packet, snapshot_id.is_some())?;
    let resource = hex::encode(sha2::Sha256::digest(serde_json::to_vec(scope).ok()?));
    let mut receipt = json!({"resourceId":resource, "contentSha256":hash, "contentBytes":bytes,
        "selectionComplete":packet["complete"], "ranges":ranges,
        "basis":"exact_immutable_delivered_snapshot_ranges"});
    if let Some(id) = snapshot_id {
        receipt["snapshotArtifactId"] = json!(id);
    }
    Some(receipt)
}

/// Coordinates bound to the actual delivered bodies, not authentication of
/// the underlying capture. Command recovery uses these only for its observation.
pub(in crate::tools::handlers) fn literal_read_ranges(
    packet: &serde_json::Value,
    recoverable_file_snapshot: bool,
) -> Option<Vec<(u64, u64)>> {
    let bytes = packet["canonical_bytes"].as_u64()?;
    let results = packet["results"].as_array()?;
    // A matched freshness guard returns no selection, not a missing receipt.
    // Its empty delivery must never confer inspection or semantic evidence.
    let unchanged = packet["unchanged"] == true && packet["selection_status"] == UNCHANGED_SELECTION_STATUS;
    if results.len() > 2048 || (results.is_empty() && !unchanged) { return None; }
    let mut known_empty = unchanged;
    let mut ranges = Vec::new();
    for result in results {
        // A continuation can carry a literal prefix or suffix. Never count
        // requested bounds, subdivision plans or missing sibling selections.
        let status = ToolOutputSelectorResult::row_status(result)?;
        if status != ToolOutputSelectorStatus::Ok {
            // Even a wholly omitted first page can bind a retained file to
            // later recovery. Its requested coordinates are not coverage.
            known_empty |= status.is_resumable() && recoverable_file_snapshot && packet["complete"] == false;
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
                known_empty |= recoverable_file_snapshot && result["complete"] == false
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
    Some(merged)
}
