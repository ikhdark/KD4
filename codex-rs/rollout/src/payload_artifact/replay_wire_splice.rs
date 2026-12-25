//! Storage-only representation for the exact WebSocket request. Hydration
//! restores the ordinary diagnostic record after authenticating both requests.
use super::MAX_PAYLOAD_BYTES;
use super::digest;
use codex_protocol::protocol::RolloutItem;
use serde::Deserialize;
use serde::Serialize;
use serde::Serializer;
use serde::ser::SerializeMap;
use serde_json::Map;
use serde_json::Value;
use serde_json::value::RawValue;
use std::collections::BTreeMap;
use std::io;

pub(super) const KEY: &str = "transport_request_splice_v1";
const MIN_SHARED_BYTES: usize = 4096;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireSplice<'a> {
    prefix: &'a str,
    suffix: &'a str,
    logical_start_bytes: usize,
    shared_bytes: usize,
}

fn splice<'a>(logical: &str, wire: &'a str) -> Option<WireSplice<'a>> {
    if logical.len().min(wire.len()) < MIN_SHARED_BYTES
        || logical.len().max(wire.len()) as u64 > MAX_PAYLOAD_BYTES
    {
        return None;
    }
    let (mut left, mut right, mut len) = if logical == wire {
        (0, 0, wire.len())
    } else {
        let logical_fields = serde_json::from_str::<BTreeMap<&str, &RawValue>>(logical).ok()?;
        let wire_fields = serde_json::from_str::<BTreeMap<&str, &RawValue>>(wire).ok()?;
        // Seed from the largest unchanged top-level value (usually input,
        // instructions or tools). Borrow the exact original serialized bytes.
        let (l, r) = logical_fields.iter().filter_map(|(name, l)| {
            let r = wire_fields.get(name)?;
            (l.get() == r.get()).then_some((l.get(), r.get()))
        }).max_by_key(|(l, _)| l.len())?;
        let left = (l.as_ptr() as usize).checked_sub(logical.as_ptr() as usize)?;
        let right = (r.as_ptr() as usize).checked_sub(wire.as_ptr() as usize)?;
        (left, right, l.len())
    };
    let l = logical.as_bytes();
    let r = wire.as_bytes();
    while left != 0 && right != 0 && l[left - 1] == r[right - 1] {
        left -= 1;
        right -= 1;
        len += 1;
    }
    while left + len < l.len() && right + len < r.len() && l[left + len] == r[right + len] {
        len += 1;
    }
    while !logical.is_char_boundary(left) || !wire.is_char_boundary(right) {
        left += 1;
        right += 1;
        len -= 1;
    }
    while !logical.is_char_boundary(left + len) || !wire.is_char_boundary(right + len) {
        len -= 1;
    }
    (len >= MIN_SHARED_BYTES).then(|| WireSplice {
        prefix: &wire[..right],
        suffix: &wire[right + len..],
        logical_start_bytes: left,
        shared_bytes: len,
    })
}

struct CompactCapture<'a> {
    fields: &'a Map<String, Value>,
    splice: WireSplice<'a>,
}

impl Serialize for CompactCapture<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.fields.len()))?;
        for (key, value) in self.fields {
            if key == "transport_request_json" {
                map.serialize_entry(KEY, &self.splice)?;
            } else {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

#[derive(Serialize)]
pub(super) struct CompactReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    payload: CompactReplayPayload<'a>,
}

#[derive(Serialize)]
struct CompactReplayPayload<'a> {
    version: u8,
    turn_id: &'a Option<String>,
    sampling_request_id: &'a str,
    physical_attempt_id: &'a str,
    capture: CompactCapture<'a>,
}

pub(super) fn compact(item: &RolloutItem) -> Option<CompactReplay<'_>> {
    let RolloutItem::ContextReplay { version: 1, turn_id, sampling_request_id, physical_attempt_id, capture } = item else {
        return None;
    };
    let fields = capture.as_object()?;
    if fields.contains_key(KEY) || fields.get("schema_version")?.as_u64()? != 1 {
        return None;
    }
    let logical = fields.get("logical_request_json")?.as_str()?;
    let wire = fields.get("transport_request_json")?.as_str()?;
    let splice = splice(logical, wire)?;
    Some(CompactReplay {
        kind: "context_replay",
        payload: CompactReplayPayload {
            version: 1,
            turn_id,
            sampling_request_id,
            physical_attempt_id,
            capture: CompactCapture { fields, splice },
        },
    })
}

pub(super) fn matches_digest(capture: &Map<String, Value>, hash: &str, request: &str) -> bool {
    capture.get(hash).and_then(Value::as_str) == Some(digest(request.as_bytes()).as_str())
}

pub(super) fn expand(record: &mut Value, max_bytes: u64) -> io::Result<()> {
    let recognized = record["type"] == "context_replay" && record["payload"]["version"] == 1;
    let Some(capture) = record.pointer_mut("/payload/capture").and_then(Value::as_object_mut) else {
        return Ok(());
    };
    let Some(raw) = capture.get(KEY) else {
        return Ok(());
    };
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid retained WebSocket wire splice");
    if !recognized || capture.contains_key("transport_request_json")
        || capture.get("schema_version").and_then(Value::as_u64) != Some(1)
    {
        return Err(invalid());
    }
    let splice = WireSplice::deserialize(raw).map_err(|_| invalid())?;
    let logical = capture.get("logical_request_json").and_then(Value::as_str).ok_or_else(invalid)?;
    let end = splice.logical_start_bytes.checked_add(splice.shared_bytes).ok_or_else(invalid)?;
    let shared = logical.get(splice.logical_start_bytes..end).ok_or_else(invalid)?;
    let size = splice.prefix.len().checked_add(shared.len())
        .and_then(|n| n.checked_add(splice.suffix.len())).ok_or_else(invalid)?;
    if splice.shared_bytes == 0 || logical.len().max(size) as u64 > MAX_PAYLOAD_BYTES.min(max_bytes)
    {
        return Err(invalid());
    }
    if !matches_digest(capture, "logical_request_sha256", logical) {
        return Err(invalid());
    }
    let mut wire = String::with_capacity(size);
    wire.push_str(splice.prefix);
    wire.push_str(shared);
    wire.push_str(splice.suffix);
    if !matches_digest(capture, "transport_request_sha256", &wire) {
        return Err(invalid());
    }
    capture.remove(KEY);
    capture.insert("transport_request_json".into(), Value::String(wire));
    Ok(())
}
