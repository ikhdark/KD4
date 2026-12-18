//! Raw JSONL framing and format checks shared by readers, scans and append validation.

use std::io;

use codex_protocol::protocol::CURRENT_ROLLOUT_FORMAT_VERSION;

/// Validates the version before callers skip a record or hydrate an artifact.
/// Inline decoding also uses this guard for already-materialized record values.
pub(crate) fn validate_rollout_version(
    version: Option<&serde_json::Value>,
    record: usize,
) -> io::Result<()> {
    if version.and_then(serde_json::Value::as_u64) == Some(u64::from(CURRENT_ROLLOUT_FORMAT_VERSION)) {
        return Ok(());
    }
    let detail = match version {
        Some(version) => format!("unsupported rollout format version {version}"),
        None => "missing rollout format version".to_string(),
    };
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("{detail} at record {record}"),
    ))
}

#[derive(serde::Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum RolloutWireField {
    FormatVersion,
    #[serde(other)]
    Ignore,
}

#[derive(Default)]
struct RolloutWireHeader {
    version: Option<serde_json::Value>,
    saw_unsupported_version: bool,
    duplicate_version: bool,
}

impl<'de> serde::de::Visitor<'de> for &mut RolloutWireHeader {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a rollout record object")
    }

    fn visit_map<M: serde::de::MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        while let Some(field) = map.next_key()? {
            match field {
                RolloutWireField::FormatVersion => {
                    let value: serde_json::Value = map.next_value()?;
                    self.saw_unsupported_version |=
                        value.as_u64() != Some(u64::from(CURRENT_ROLLOUT_FORMAT_VERSION));
                    self.duplicate_version |= self.version.replace(value).is_some();
                }
                RolloutWireField::Ignore => {
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct RolloutWireFormat {
    records: usize,
}

impl RolloutWireFormat {
    pub(crate) fn advance_record(&mut self) {
        self.records = self.records.saturating_add(1);
    }

    pub(crate) fn observe_line(&mut self, line: &str) -> io::Result<()> {
        self.advance_record();
        // The writer prefix is sufficient to check the version of an ordinary
        // inline record here. Payload decoding still handles syntax and damage.
        if rollout_record_tag(line.as_bytes()).is_some() || line.trim().is_empty() {
            return Ok(());
        }

        let mut header = RolloutWireHeader::default();
        let mut parser = serde_json::Deserializer::from_str(line);
        let parsed = serde::Deserializer::deserialize_map(&mut parser, &mut header)
            .and_then(|()| parser.end());
        if let Err(error) = parsed {
            // Malformed JSON, including a torn tail, remains a recoverable gap
            // unless its prefix already identifies an unsupported record.
            return if header.saw_unsupported_version {
                Err(self.invalid_record(error))
            } else {
                Ok(())
            };
        }
        if header.saw_unsupported_version && header.duplicate_version {
            return Err(self.invalid_record("ambiguous rollout format version"));
        }
        validate_rollout_version(header.version.as_ref(), self.records)
    }

    fn invalid_record(&self, cause: impl std::fmt::Display) -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid rollout record {}: {cause}", self.records),
        )
    }
}

/// Splits the optional writer origin and item tag from a current record envelope.
pub(crate) fn rollout_record_tag(line: &[u8]) -> Option<(&[u8], &[u8])> {
    let rest = line.strip_prefix(br#"{"timestamp":""#)?;
    let rest = &rest[rest.iter().position(|byte| *byte == b'"')? + 1..];
    let rest = rest.strip_prefix(br#","format_version":"#)?;
    let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
    let version = std::str::from_utf8(&rest[..digits]).ok()?.parse::<u64>().ok()?;
    if version != u64::from(CURRENT_ROLLOUT_FORMAT_VERSION) {
        return None;
    }
    let mut rest = &rest[digits..];
    if let Some(origin) = rest.strip_prefix(br#","diagnostic_origin":{"id":""#) {
        let (_, origin) = take_string_field(origin, b"")?;
        let (_, origin) = take_string_field(origin, br#","thread_id":""#)?;
        let (_, mut origin) = take_string_field(origin, br#","timestamp":""#)?;
        for key in [
            br#","event_id":""#.as_slice(),
            br#","turn_id":""#.as_slice(),
            br#","sampling_request_id":""#.as_slice(),
            br#","physical_attempt_id":""#.as_slice(),
            br#","parent_mcp_startup_attempt_id":""#.as_slice(),
        ] {
            if origin.starts_with(key) {
                (_, origin) = take_string_field(origin, key)?;
            }
        }
        rest = origin.strip_prefix(b"}")?;
    }
    take_string_field(rest, br#","type":""#)
}

/// Returns a JSON string value that cannot contain an escape, and what follows it.
pub(crate) fn take_string_field<'a>(input: &'a [u8], key: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let rest = input.strip_prefix(key)?;
    let end = rest.iter().position(|byte| *byte == b'"')?;
    let value = &rest[..end];
    (!value.iter().any(|byte| *byte == b'\\' || *byte < 0x20))
        .then_some((value, &rest[end + 1..]))
}

/// Converts one raw JSONL record, without its line ending, into text.
///
/// Records are written as complete UTF-8 lines, but a process killed mid-append can
/// tear the last one inside a multi-byte character, and the next append then
/// terminates that fragment in place. Emit a non-JSON record for invalid UTF-8 so
/// callers count and skip it without losing later records. Lossy decoding could
/// instead turn corrupted bytes inside a JSON string into apparently valid evidence.
pub(crate) fn decode_rollout_line(mut line: Vec<u8>) -> String {
    if line.last() == Some(&b'\n') {
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    }
    String::from_utf8(line).unwrap_or_else(|_| "invalid UTF-8 rollout record".to_owned())
}
