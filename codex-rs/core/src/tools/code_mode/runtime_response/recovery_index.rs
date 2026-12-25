//! Lossless display index for failed batches of retained native reads.
//! The canonical directory and per-call authority never change.
use codex_protocol::models::FunctionCallOutputContentItem;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const DIRECTORY_VERSION: u8 = 1;

/// Resolve the host directory after status, diagnostic and helper insertion.
/// Neither the compact display nor a script-emitted lookalike owns its offsets.
pub(super) struct DirectoryIdentity {
    bytes: usize,
    digest: [u8; 32],
}

impl DirectoryIdentity {
    pub(super) fn new(text: &str) -> Self {
        Self { bytes: text.len(), digest: Sha256::digest(text).into() }
    }

    pub(super) fn locator(&self, items: &[FunctionCallOutputContentItem]) -> Option<Value> {
        use FunctionCallOutputContentItem::InputText;
        let index = items.iter().rposition(|item| matches!(item,
            InputText { text } if text.len() == self.bytes
                && <[u8; 32]>::from(Sha256::digest(text)) == self.digest
        ))?;
        // FunctionToolOutput::canonical_result joins all-text items with LF;
        // mixed output is an indexed JSON array instead.
        let selector = if items.iter().all(|item| matches!(item, InputText { .. })) {
            let start = items[..index].iter().try_fold(0usize, |offset, item| {
                let InputText { text } = item else { return None };
                offset.checked_add(text.len())?.checked_add(1)
            })?;
            json!({"kind":"bytes", "start":start, "end":start.checked_add(self.bytes)?})
        } else {
            json!({"kind":"json_pointer", "pointer":format!("/{index}/text")})
        };
        Some(json!({
            "version": DIRECTORY_VERSION,
            "selector": selector,
            "decoder": "await recovery_directory(notice) returns historical rows, not fresh execution",
        }))
    }
}

/// Only abbreviate the exact whole-packet recipe. In particular, an original
/// file selector, a cross-thread locator or a partial page must stay verbatim.
fn packed_read(entry: &Value, prefix: &str) -> Option<Value> {
    let tool = entry["tool_name"].as_str()?;
    if !codex_code_mode::is_read_name(tool)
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
        || outcome["recovery"] != crate::tools::command_output_artifact::byte_recovery_recipe(id, bytes)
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
        "version": DIRECTORY_VERSION,
        "decoder": "await recovery_directory(directory)",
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
