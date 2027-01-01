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
        Some(version) => match version.as_u64() {
            Some(version) => format!("unsupported rollout format version {version}"),
            None => "invalid rollout format version".to_owned(),
        },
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
        if line.trim().is_empty() {
            return Ok(());
        }

        // A writer prefix alone cannot rule out a second envelope version.
        if let Some((_, rest)) = rollout_record_tag(line.as_bytes()) {
            let tail = &line[line.len() - rest.len()..];
            if !tail.contains("format_version") && !tail.contains("\\u") {
                return Ok(());
            }
        }
        self.check_header(serde_json::Deserializer::from_str(line))
    }

    /// Check a skipped metadata line without allocating its (potentially
    /// very large) body. Drain even a malformed record through its newline.
    pub(crate) fn observe_skipped(
        &mut self,
        prefix: &[u8],
        rest: &mut impl io::BufRead,
    ) -> io::Result<()> {
        use io::Read;
        struct Line<'a, R>(&'a mut R, bool);
        impl<R: io::BufRead> Read for Line<'_, R> {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if self.1 || out.is_empty() { return Ok(0) }
                let buf = self.0.fill_buf()?;
                let bytes = &buf[..buf.len().min(out.len())];
                let n = if let Some(at) = bytes.iter().position(|b| *b == b'\n') {
                    self.1 = true;
                    at + 1
                } else {
                    bytes.len()
                };
                out[..n].copy_from_slice(&bytes[..n]);
                self.0.consume(n);
                Ok(n)
            }
        }
        self.advance_record();
        let mut line = io::BufReader::new(prefix.chain(Line(rest, false)));
        self.check_header(serde_json::Deserializer::from_reader(&mut line))?;
        io::copy(&mut line, &mut io::sink())?;
        Ok(())
    }

    fn check_header<'de, R: serde_json::de::Read<'de>>(
        &self,
        mut parser: serde_json::Deserializer<R>,
    ) -> io::Result<()> {
        let mut header = RolloutWireHeader::default();
        let parsed = serde::Deserializer::deserialize_map(&mut parser, &mut header)
            .and_then(|()| parser.end());
        if let Err(error) = parsed {
            // Malformed JSON remains a recoverable gap
            // unless its prefix already identifies an unsupported record.
            return if error.is_io() {
                Err(error.into())
            } else if header.saw_unsupported_version || header.duplicate_version {
                Err(self.invalid_record("invalid rollout format version"))
            } else {
                Ok(())
            };
        }
        if header.duplicate_version {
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

/// Whether an unterminated last line is a fragment of a record. Its writer stopped
/// inside the append, so the record was never written: readers end before the line and
/// the next append removes it. A complete record that lacks only its line ending counts.
pub(crate) fn is_unwritten_tail(line: &str) -> bool {
    serde_json::from_str::<serde::de::IgnoredAny>(line).is_err()
}

/// Converts one raw JSONL record, without its line ending, into text.
///
/// Emit a non-JSON record for invalid UTF-8 so callers count and skip it without
/// losing later records. Lossy decoding could instead turn corrupted bytes inside a
/// JSON string into apparently valid evidence.
pub(crate) fn decode_rollout_line(mut line: Vec<u8>) -> String {
    if line.last() == Some(&b'\n') {
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    }
    String::from_utf8(line).unwrap_or_else(|_| "invalid UTF-8 rollout record".to_owned())
}
