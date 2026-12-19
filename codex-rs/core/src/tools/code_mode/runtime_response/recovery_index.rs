//! Lossless display index for failed batches of retained native reads.
//! The canonical directory and per-call authority never change.
use serde_json::{Value, json};

/// Only abbreviate the exact whole-packet recipe. In particular, an original
/// file selector, a cross-thread locator or a partial page must stay verbatim.
fn packed_read(entry: &Value, prefix: &str) -> Option<Value> {
    let tool = entry["tool_name"].as_str()?;
    if !matches!(tool, "read_file" | "read_tool_output")
        || entry["failed"] != false
        || entry.as_object()?.len() != 4
    {
        return None;
    }
    let suffix = entry["call_id"].as_str()?.strip_prefix(prefix)?;
    let outcome = &entry["outcome"];
    let id = outcome["artifact_id"].as_str()?;
    let digest = outcome["canonical_sha256"].as_str()?;
    let bytes = outcome["canonical_bytes"].as_u64()?;
    let summary = outcome.get("summary");
    if id.is_empty() || digest.len() != 64 || bytes == 0
        || outcome.as_object()?.len() != 4 + usize::from(summary.is_some())
        || summary.is_some_and(|s| !s.is_object())
        || outcome["recovery"] != json!({"tool":"read_tool_output","arguments":{
            "artifact_id":id,"selectors":[{"kind":"bytes","start":0,"end":bytes}]
        }})
    {
        return None;
    }
    Some(json!([suffix, tool, id, bytes, digest, summary]))
}

pub(super) fn compact(directory: &mut Value) -> bool {
    let Some(entries) = directory["nested_result_recovery_directory"].as_array() else {
        return false;
    };
    if entries.len() < 4 {
        return false;
    }
    let Some((parent, _)) = entries[0]["call_id"].as_str().and_then(|s| s.rsplit_once(":tool-")) else {
        return false;
    };
    let prefix = format!("{parent}:tool-");
    let packed = entries.iter().enumerate().filter_map(|(i, entry)| {
        packed_read(entry, &prefix).map(|row| (i, row))
    }).collect::<Vec<_>>();
    if packed.len() < 4 {
        return false;
    }
    let header = json!({
        "call_id_prefix":prefix,
        "columns":["call_id_suffix","tool_name","artifact_id","canonical_bytes","canonical_sha256","summary_or_null"],
        "failed":false,
        "recovery":"Array entries are successful historical receipts. Join prefix + suffix for call_id. Use read_tool_output with that artifact_id and bytes [0,canonical_bytes); follow continuations. A recovered result packet is not necessarily the entire file."
    });
    for (index, row) in packed {
        directory["nested_result_recovery_directory"][index] = row;
    }
    // Put the decoding key before the rows even if the packet is clipped.
    let entries = directory["nested_result_recovery_directory"].take();
    if let Some(fields) = directory.as_object_mut() {
        fields.shift_remove("nested_result_recovery_directory");
        fields.insert("read_rows".into(), header);
        fields.insert("nested_result_recovery_directory".into(), entries);
    }
    true
}
