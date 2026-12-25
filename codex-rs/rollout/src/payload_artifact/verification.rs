//! Strict, non-enrolling hydration for an already selected diagnostic record.

use super::KIND;
use super::hydration::read_authenticated_payload;
use super::may_be_reference;
use super::replay_chunks;
use super::replay_wire_splice;
use codex_protocol::protocol::CURRENT_ROLLOUT_FORMAT_VERSION;
use serde::de::DeserializeSeed;
use serde::de::MapAccess;
use serde::de::Visitor;
use serde_json::Map;
use serde_json::Value;
use serde_json::value::RawValue;
use std::fmt;
use std::io;
use std::path::Path;

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid rollout verification record",
    )
}

// Reject duplicate keys on the path that selects and authenticates the body.
// Value alone would silently choose the last copy, including escaped keys.
struct Envelope(&'static [&'static str]);

impl<'de> DeserializeSeed<'de> for Envelope {
    type Value = Value;

    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Envelope {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a rollout object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut fields = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if fields.contains_key(&key) {
                return Err(serde::de::Error::custom("duplicate rollout field"));
            }
            let value = match self.0.split_first() {
                Some((name, rest)) if key == *name => map.next_value_seed(Self(rest))?,
                _ => map.next_value()?,
            };
            fields.insert(key, value);
        }
        Ok(Value::Object(fields))
    }
}

impl Envelope {
    fn decode(self, bytes: &[u8]) -> io::Result<Value> {
        let mut parser = serde_json::Deserializer::from_slice(bytes);
        let value = self.deserialize(&mut parser).map_err(|_| invalid())?;
        parser.end().map_err(|_| invalid())?;
        Ok(value)
    }
}

/// Authenticate one complete payload reference (without LF) from `path` and
/// restore its JSONL record. Does not open the rollout, project or enroll any
/// history, or treat a capture or a pre-send marker as evidence of dispatch.
/// The body and the resulting record must both fit in `max_bytes`.
pub fn hydrate_verification_line(path: &Path, line: &str, max_bytes: usize) -> io::Result<String> {
    if !may_be_reference(line) || line.contains('\n') {
        return Err(invalid());
    }
    let mut reference = Envelope(&["payload"]).decode(line.as_bytes())?;
    let metadata = &reference["payload"];
    if reference["type"] != KIND
        || reference["format_version"] != CURRENT_ROLLOUT_FORMAT_VERSION
        || time::OffsetDateTime::parse(
            reference["timestamp"].as_str().ok_or_else(invalid)?,
            &time::format_description::well_known::Rfc3339,
        )
        .is_err()
        || reference.as_object().ok_or_else(invalid)?.len() != 4
        || metadata.as_object().ok_or_else(invalid)?.keys().any(|key| {
            !matches!(
                key.as_str(),
                "item_type"
                    | "bytes"
                    | "sha256"
                    | replay_chunks::KEY
                    | "turnReview"
                    | "reviewSource"
            )
        })
    {
        return Err(invalid());
    }
    let envelope = match metadata["item_type"].as_str() {
        Some("context_replay") => Envelope(&["payload", "capture", replay_wire_splice::KEY]),
        Some(
            "event_msg"
            | "turn_context"
            | "session_meta"
            | "tool_manifest"
            | "sampling_boundary"
            | "session_diagnostics",
        ) => Envelope(&["payload"]),
        _ => return Err(invalid()),
    };
    let body = read_authenticated_payload(path, &reference, max_bytes as u64, None)?.payload;
    let mut item = envelope.decode(&body)?;
    drop(body);
    if item["type"] != metadata["item_type"]
        || !item["payload"].is_object()
        || item
            .as_object()
            .ok_or_else(invalid)?
            .keys()
            .any(|key| !matches!(key.as_str(), "type" | "payload" | "diagnostic_origin"))
    {
        return Err(invalid());
    }
    if item["type"] == "context_replay" {
        verify_replay(&mut item, max_bytes as u64)?;
    }
    item["timestamp"] = reference["timestamp"].take();
    item["format_version"] = reference["format_version"].take();
    let mut output = LimitedLine {
        bytes: Vec::new(),
        max_bytes,
    };
    serde_json::to_writer(&mut output, &item).map_err(io::Error::other)?;
    String::from_utf8(output.bytes).map_err(|_| invalid())
}

fn verify_replay(item: &mut Value, max_bytes: u64) -> io::Result<()> {
    let payload = &item["payload"];
    let capture = payload["capture"].as_object().ok_or_else(invalid)?;
    if payload["version"] != 1
        || ["sampling_request_id", "physical_attempt_id"]
            .iter()
            .any(|key| payload[*key].as_str().is_none_or(str::is_empty))
        || capture.get("schema_version").and_then(Value::as_u64) != Some(1)
        || capture
            .get("thread_id")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        || !matches!(&payload["turn_id"], Value::Null | Value::String(_))
        || capture.keys().any(|key| {
            key.starts_with("transport_request_splice") && key != replay_wire_splice::KEY
        })
    {
        return Err(invalid());
    }
    if let Some(marker) = capture.get("marker") {
        if marker != "pre_send_marker_v1"
            || !matches!(
                capture.get("transport").and_then(Value::as_str),
                Some("responses_http" | "responses_websocket")
            )
            || capture.keys().any(|key| {
                key.starts_with("logical_request_") || key.starts_with("transport_request_")
            })
        {
            return Err(invalid());
        }
        return Ok(());
    }
    let expanded = capture.contains_key(replay_wire_splice::KEY);
    if expanded {
        // Expansion authenticates logical and reconstructed transport bytes.
        replay_wire_splice::expand(item, max_bytes)?;
    }
    let capture = item["payload"]["capture"].as_object().ok_or_else(invalid)?;
    let verify_request = |field: &str, hash: &str| {
        let request = capture
            .get(field)
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        if !request.trim_start().starts_with('{')
            || serde_json::from_str::<&RawValue>(request).is_err()
            || (!expanded && !replay_wire_splice::matches_digest(capture, hash, request))
        {
            return Err(invalid());
        }
        Ok(())
    };
    verify_request("logical_request_json", "logical_request_sha256")?;
    match capture.get("transport").and_then(Value::as_str) {
        Some("responses_websocket") => {
            verify_request("transport_request_json", "transport_request_sha256")
        }
        // Legacy HTTP has no separately retained wire. Its digest repeats the
        // logical digest; preserve the explicit null, never synthesize a send.
        Some("responses_http")
            if matches!(capture.get("transport_request_json"), Some(Value::Null))
                && capture.get("transport_request_sha256")
                    == capture.get("logical_request_sha256") =>
        {
            Ok(())
        }
        _ => Err(invalid()),
    }
}

// Stop during encoding: restoring a splice can grow the escaped record beyond
// the caller's limit even when both the stored body and wire fit individually.
struct LimitedLine {
    bytes: Vec<u8>,
    max_bytes: usize,
}

impl io::Write for LimitedLine {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.max_bytes - self.bytes.len() {
            return Err(io::Error::other("hydrated rollout exceeds byte limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
