//! Owns the stored line that points at a payload object.

use std::io;

use super::replay_chunks;

pub(crate) const INLINE_BYTES: usize = 8 * 1024;

pub const KIND: &str = "rollout_payload_artifact";

pub(crate) const KIND_BYTES: &[u8] = KIND.as_bytes();

/// A reference is the small fixed-shape record `store_value` writes, always far
/// below the inline threshold. A longer line that only mentions the kind (tool
/// output quoting this source, for example) is ordinary history: classify it
/// without a JSON parse or a blocking-pool hop.
pub(crate) fn may_be_reference(line: &str) -> bool {
    line.len() < INLINE_BYTES && line.contains(KIND)
}

/// The parsed line, if it is a reference and not a record that only quotes one. Reading
/// the record it stands for still validates it.
pub fn parse_reference(line: &str) -> Option<serde_json::Value> {
    if !may_be_reference(line) {
        return None;
    }
    let reference = serde_json::from_str::<serde_json::Value>(line).ok()?;
    (reference["type"] == KIND && reference["payload"]["item_type"].is_string()).then_some(reference)
}

/// Operational history does not consume diagnostic request/context snapshots.
/// Recognize only a well-formed current reference; unknown formats and damaged
/// references still go through the canonical reader and its error handling.
/// Full diagnostic/export readers never use this exclusion.
pub(crate) fn is_context_replay_reference(line: &str) -> bool {
    if !may_be_reference(line) || !line.contains("context_replay") {
        return false;
    }
    #[derive(serde::Deserialize)]
    struct Reference<'a> {
        timestamp: &'a str,
        format_version: u32,
        #[serde(rename = "type")]
        kind: &'a str,
        #[serde(borrow)]
        payload: Payload<'a>,
    }
    #[derive(serde::Deserialize)]
    struct Payload<'a> {
        sha256: &'a str,
        bytes: u64,
        item_type: &'a str,
    }
    if line.contains(replay_chunks::KEY)
        && !serde_json::from_str::<serde_json::Value>(line)
            .is_ok_and(|r| replay_chunks::manifest(&r["payload"]).is_ok())
    {
        return false;
    }
    let Ok(reference) = serde_json::from_str::<Reference<'_>>(line) else {
        return false;
    };
    reference.kind == KIND
        && reference.format_version == codex_protocol::protocol::CURRENT_ROLLOUT_FORMAT_VERSION
        && !reference.timestamp.is_empty()
        && reference.payload.item_type == "context_replay"
        && (1..=super::MAX_PAYLOAD_BYTES).contains(&reference.payload.bytes)
        && reference.payload.sha256.len() == 64
        && reference.payload.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn payload_reference(
    sha256: String,
    bytes: u64,
    item_type: serde_json::Value,
    timestamp: Option<serde_json::Value>,
    format_version: Option<serde_json::Value>,
    review: Option<&serde_json::Value>,
) -> io::Result<Vec<u8>> {
    let mut reference = serde_json::json!({
        "timestamp": timestamp, "format_version": format_version,
        "type": KIND, "payload": {"sha256": sha256, "bytes": bytes}
    });
    reference["payload"]["item_type"] = item_type;
    // A raw JSONL reader can triage a turn without decoding every artifact.
    // This index is advisory; hydration always verifies the original body.
    if reference["payload"]["item_type"] == "event_msg"
        && let Some(review) = review.filter(|value| value["schemaVersion"] == 1)
    {
        reference["payload"]["turnReview"] = review.clone();
        reference["payload"]["reviewSource"] = serde_json::json!(
            "rollout-payloads/<sha256>.json beside sessions; verify bytes and SHA-256; /payload/timing/measurementEvidence/turnReview"
        );
        let mut indexed = serde_json::to_vec(&reference)?;
        indexed.push(b'\n');
        if indexed.len() < INLINE_BYTES {
            return Ok(indexed);
        }
        // Never make a reference undiscoverable by bounded readers.
        if let Some(payload) = reference["payload"].as_object_mut() {
            payload.remove("turnReview");
        }
    }
    let mut serialized = serde_json::to_vec(&reference)?;
    serialized.push(b'\n');
    Ok(serialized)
}
