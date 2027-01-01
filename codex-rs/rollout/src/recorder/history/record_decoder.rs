//! Owns decoding one stored record into a rollout item.

use std::io::Error as IoError;
use std::io::ErrorKind;
use std::path::Path;

use codex_protocol::ThreadId;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::CURRENT_ROLLOUT_FORMAT_VERSION;
use codex_protocol::protocol::DiagnosticOrigin;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::RolloutLine;
use serde_json::Value;
use tracing::trace;
use tracing::warn;

// Keep the original discriminant comparison private to metadata discovery.
// Serde's error text can include arbitrary payload data.
#[derive(thiserror::Error)]
#[error("{cause} at rollout record {record_number}")]
struct DecodeFailure {
    record_number: usize,
    cause: crate::history_gap::Cause,
    variant_error: Option<serde_json::Error>,
}

impl std::fmt::Debug for DecodeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

/// Decode current rollout JSONL records with a stable record ordinal and thread identity.
#[derive(Default)]
pub(crate) struct RolloutRecordDecoder {
    pub(super) thread_id: Option<ThreadId>,
    pub(super) parse_errors: usize,
    pub(super) saw_non_empty_line: bool,
    pub(super) record_number: usize,
    pub(super) capture_origins: bool,
    pub(super) diagnostic_origin: Option<DiagnosticOrigin>,
}

pub(super) fn discard_verified_replay_capture(value: &mut Value) {
    if value["format_version"].as_u64()
        != Some(u64::from(CURRENT_ROLLOUT_FORMAT_VERSION))
        || value["type"].as_str() != Some("context_replay")
    {
        return;
    }
    let Some(payload) = value["payload"].as_object_mut() else {
        return;
    };
    if payload.len() != 5
        || !["version", "turn_id", "sampling_request_id", "physical_attempt_id"]
            .iter()
            .all(|key| payload.contains_key(*key))
    {
        return;
    }
    let Some(capture) = payload.get_mut("capture") else {
        return;
    };
    // The artifact reader has verified length/hash/type and fully parsed the
    // capture as Value, the exact unconstrained type of this field. Avoid
    // rematerializing that discarded tree through RolloutLine and the tagged
    // enum. The canonical decoder still validates the whole current envelope.
    // Reserved serde_json map keys can change meaning during re-deserialization;
    // leave those and unusual numeric representations on the original path.
    if is_plain_json(capture, |n| n.is_i64() || n.is_u64() || n.as_f64().is_some()) {
        *capture = Value::Null;
    }
}

fn is_plain_json(value: &Value, plain_number: fn(&serde_json::Number) -> bool) -> bool {
    match value {
        Value::Object(fields) => fields.iter().all(|(key, child)| {
            !key.starts_with("$serde_json::private::") && is_plain_json(child, plain_number)
        }),
        Value::Array(items) => items.iter().all(|item| is_plain_json(item, plain_number)),
        Value::Number(number) => plain_number(number),
        _ => true,
    }
}

impl RolloutRecordDecoder {
    pub(super) fn begin_record(&mut self) {
        self.saw_non_empty_line = true;
        self.record_number = self.record_number.saturating_add(1);
    }

    /// A record the caller classified as irrelevant still occupies its record slot.
    pub(crate) fn note_undecoded_record(&mut self) {
        self.begin_record();
    }

    /// A referenced body the caller could not read counts as a malformed record.
    pub(crate) fn note_unreadable_record(&mut self) {
        self.begin_record();
        self.parse_errors = self.parse_errors.saturating_add(1);
    }

    pub(crate) fn parse_errors(&self) -> usize {
        self.parse_errors
    }

    pub(crate) fn decode(&mut self, line: &str) -> std::io::Result<Option<RolloutItem>> {
        self.begin_record();
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                warn!(target: super::super::LOG_TARGET,
                    record = self.record_number,
                    bytes = line.len(),
                    "failed to parse rollout record as JSON"
                );
                self.parse_errors = self.parse_errors.saturating_add(1);
                return Ok(None);
            }
        };
        self.decode_value(v)
    }

    pub(super) fn decode_value(&mut self, mut v: Value) -> std::io::Result<Option<RolloutItem>> {
        let record_number = self.record_number;
        if let Some(fields) = v.as_object() {
            crate::wire::validate_rollout_version(fields.get("format_version"), record_number)?;
        }
        // Secondary session metadata is provenance for a fork source, not
        // the canonical thread's schema/operational history. Preserve the
        // existing recoverable-gap treatment for that optional provenance.
        let secondary_metadata =
            self.thread_id.is_some() && v.get("type").and_then(Value::as_str) == Some("session_meta");
        // Malformed optional provenance isn't a history gap.
        let origin = if self.capture_origins {
            v.as_object_mut().and_then(|fields| fields.remove("diagnostic_origin"))
        } else {
            None
        };
        let record_type = v.get("type").and_then(Value::as_str);
        let compacted = record_type == Some("compacted");
        // Skipping incompatible settings can replay historical developer context
        // under different semantics. Preserve the file, but refuse the resume.
        let settings_record = record_type == Some("turn_context")
            || (record_type == Some("event_msg")
                && v.pointer("/payload/type").and_then(Value::as_str)
                    == Some("thread_settings_applied"));
        // EventMsg's internally tagged decoder buffers every field. Move the
        // already-decoded, untyped evidence around that buffer, keeping the
        // typed timing and event envelope on the canonical validation path.
        // Reserved keys and integers requiring a 128-bit visitor must still
        // go through serde, including any rejection by the tag buffer.
        let evidence = if record_type == Some("event_msg")
            && matches!(v["payload"]["type"].as_str(), Some("task_complete" | "turn_aborted"))
        {
            v.pointer_mut("/payload/timing/measurementEvidence")
                .filter(|e| e.is_object() && is_plain_json(e, |n| n.is_i64() || n.is_u64() || n.is_f64()))
                .map(Value::take)
        } else {
            None
        };
        match RolloutLine::from_json_value(v) {
            Ok(rollout_line) => {
                let mut item = rollout_line.item;
                if let Some(evidence) = evidence {
                    let timing = match &mut item {
                        RolloutItem::EventMsg(EventMsg::TurnComplete(event)) => &mut event.timing,
                        RolloutItem::EventMsg(EventMsg::TurnAborted(event)) => &mut event.timing,
                        _ => unreachable!("only terminal events lend measurement evidence"),
                    };
                    if let Some(timing) = timing {
                        std::sync::Arc::make_mut(timing).measurement_evidence = Some(evidence);
                    }
                }
                // Use the FIRST SessionMeta encountered in the file as the canonical
                // thread id and main session information. Keep all items intact.
                if self.thread_id.is_none()
                    && let RolloutItem::SessionMeta(session_meta_line) = &item
                {
                    self.thread_id = Some(session_meta_line.meta.id);
                }
                if item.is_origin_diagnostic() {
                    self.diagnostic_origin = origin
                        .and_then(|value| serde_json::from_value::<DiagnosticOrigin>(value).ok())
                        .filter(|origin| !origin.id.is_nil());
                }
                Ok(Some(item))
            }
            Err(e) => {
                // A checkpoint replaces the entire model history. Skipping a malformed or
                // unsupported checkpoint would reconstruct a different conversation.
                let (kind, cause, variant_error) = if compacted {
                    (ErrorKind::InvalidData, crate::history_gap::Cause::InvalidCheckpoint, None)
                } else if settings_record {
                    (ErrorKind::InvalidData, crate::history_gap::Cause::InvalidSettings, None)
                } else if !secondary_metadata && e.to_string().starts_with("unknown variant `") {
                    // Match the Serde diagnostic itself, not quoted record data inside it.
                    (ErrorKind::Unsupported, crate::history_gap::Cause::UnsupportedRepresentation, Some(e))
                } else {
                    trace!(target: super::super::LOG_TARGET, record_number, "failed to parse rollout line");
                    self.parse_errors = self.parse_errors.saturating_add(1);
                    return Ok(None);
                };
                Err(IoError::new(kind, DecodeFailure { record_number, cause, variant_error }))
            }
        }
    }

    pub(crate) fn is_unknown_record_type(error: &IoError, record_type: &str) -> bool {
        error.get_ref()
            .and_then(|inner| inner.downcast_ref::<DecodeFailure>())
            .and_then(|failure| failure.variant_error.as_ref())
            .is_some_and(|error| error.to_string().contains(&format!("unknown variant `{record_type}`")))
    }

    pub(super) fn refusal(error: &IoError) -> crate::history_gap::Cause {
        error.get_ref()
            .and_then(|inner| inner.downcast_ref::<DecodeFailure>())
            .map_or(crate::history_gap::Cause::InvalidVersion, |failure| failure.cause)
    }

    pub(crate) fn finish(&self, path: &Path) -> std::io::Result<Option<ThreadId>> {
        if !self.saw_non_empty_line {
            return Err(IoError::new(ErrorKind::InvalidData, crate::recorder::EMPTY_SESSION_FILE));
        }

        // A damaged metadata payload must not hide an otherwise usable rollout.
        Ok(self.thread_id.or_else(|| {
            let (_, id) =
                crate::list::parse_timestamp_uuid_from_filename(path.file_name()?.to_str()?)?;
            ThreadId::from_string(&id.to_string()).ok()
        }))
    }
}
