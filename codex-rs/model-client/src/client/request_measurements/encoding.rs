//! Cancellable request parsing, serialization and byte-exact digests for diagnostics.

use std::collections::BTreeMap;
use std::io::Read;
use std::io::Write;

use serde_json::value::RawValue;
use sha2::Digest;
use sha2::Sha256;
use tokio_util::sync::CancellationToken;

const DIAGNOSTICS_CANCELLED: &str = "request diagnostics cancelled";

struct HashWriter(Sha256);

impl Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn serialized_digest(
    bytes: &[u8],
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<[u8; 32]> {
    ensure_measurement_not_cancelled(cancellation)?;
    let mut writer = CancellableWriter::new(HashWriter(Sha256::new()), cancellation);
    writer.write_all(bytes).map_err(serde_json::Error::io)?;
    Ok(writer.inner.0.finalize().into())
}

pub(super) type EncodedRequestFields<'a> = BTreeMap<&'a str, &'a [u8]>;

// Keep the fast borrowing serde path for ordinary bodies. At large-body
// sizes, identify exact spans with a cancellable streaming parser rather
// than de-serializing each whole field and item into owned RawValues.
struct BorrowedFields<'a>(Option<&'a CancellationToken>);
struct BorrowedItems<'a>(Option<&'a CancellationToken>);

fn ensure_parse_not_cancelled<E: serde::de::Error>(cancellation: Option<&CancellationToken>) -> Result<(), E> {
    if cancellation.is_some_and(CancellationToken::is_cancelled) {
        Err(E::custom(DIAGNOSTICS_CANCELLED))
    } else {
        Ok(())
    }
}

impl<'de> serde::de::Visitor<'de> for BorrowedFields<'_> {
    type Value = EncodedRequestFields<'de>;

    fn expecting(&self, message: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        message.write_str("a JSON request object")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut fields = BTreeMap::new();
        loop {
            ensure_parse_not_cancelled(self.0)?;
            let Some((key, value)) = map.next_entry::<&str, &RawValue>()? else { break };
            fields.insert(key, value.get().as_bytes());
        }
        Ok(fields)
    }
}

impl<'de> serde::de::Visitor<'de> for BorrowedItems<'_> {
    type Value = Vec<&'de [u8]>;

    fn expecting(&self, message: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        message.write_str("a JSON request array")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
        let mut items = Vec::new();
        loop {
            ensure_parse_not_cancelled(self.0)?;
            let Some(item) = sequence.next_element::<&RawValue>()? else { break };
            items.push(item.get().as_bytes());
        }
        Ok(items)
    }
}

pub(super) fn parse_measurement_fields<'a>(
    bytes: &'a [u8],
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<EncodedRequestFields<'a>> {
    if bytes.len() >= 512 * 1024 && let Some(cancellation) = cancellation {
        let mut cursor = MeasurementCursor::new(bytes, cancellation);
        let mut fields = BTreeMap::new();
        cursor.container(b'{', b'}', |cursor| {
            let key = serde_json::from_slice::<&str>(cursor.value()?)?;
            cursor.expect(b':')?;
            fields.insert(key, cursor.value()?);
            Ok(())
        })?;
        return Ok(fields);
    }
    let mut parser = serde_json::Deserializer::from_slice(bytes);
    let fields = serde::Deserializer::deserialize_map(&mut parser, BorrowedFields(cancellation));
    ensure_measurement_not_cancelled(cancellation)?;
    let fields = fields?;
    parser.end()?;
    Ok(fields)
}

pub(super) fn parse_measurement_items<'a>(
    bytes: &'a [u8],
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<Vec<&'a [u8]>> {
    if bytes.len() >= 512 * 1024 && let Some(cancellation) = cancellation {
        let mut cursor = MeasurementCursor::new(bytes, cancellation);
        let mut items = Vec::new();
        cursor.container(b'[', b']', |cursor| {
            items.push(cursor.value()?);
            Ok(())
        })?;
        return Ok(items);
    }
    let mut parser = serde_json::Deserializer::from_slice(bytes);
    let items = serde::Deserializer::deserialize_seq(&mut parser, BorrowedItems(cancellation));
    ensure_measurement_not_cancelled(cancellation)?;
    let items = items?;
    parser.end()?;
    Ok(items)
}

struct MeasurementRead<'a> {
    bytes: &'a [u8],
    cancellation: &'a CancellationToken,
    until_checkpoint: usize,
}

impl Read for MeasurementRead<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.until_checkpoint == 0 {
            if self.cancellation.is_cancelled() {
                return Err(std::io::Error::other(DIAGNOSTICS_CANCELLED));
            }
            self.until_checkpoint = MEASUREMENT_CHUNK_BYTES;
        }
        let copied = out.len().min(self.bytes.len()).min(self.until_checkpoint);
        let (prefix, rest) = self.bytes.split_at(copied);
        out[..copied].copy_from_slice(prefix);
        self.bytes = rest;
        self.until_checkpoint -= copied;
        Ok(copied)
    }
}

struct MeasurementCursor<'a, 'cancel> {
    remaining: &'a [u8],
    cancellation: &'cancel CancellationToken,
}

impl<'a, 'cancel> MeasurementCursor<'a, 'cancel> {
    fn new(bytes: &'a [u8], cancellation: &'cancel CancellationToken) -> Self {
        Self { remaining: bytes, cancellation }
    }

    fn invalid() -> serde_json::Error {
        serde_json::Error::io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid request diagnostics JSON container",
        ))
    }

    fn skip_whitespace(&mut self) -> serde_json::Result<()> {
        loop {
            ensure_measurement_not_cancelled(Some(self.cancellation))?;
            let chunk = &self.remaining[..self.remaining.len().min(MEASUREMENT_CHUNK_BYTES)];
            if let Some(offset) = chunk.iter().position(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n')) {
                self.remaining = &self.remaining[offset..];
                return Ok(());
            }
            if chunk.is_empty() {
                return Ok(());
            }
            self.remaining = &self.remaining[chunk.len()..];
        }
    }

    fn expect(&mut self, expected: u8) -> serde_json::Result<()> {
        self.skip_whitespace()?;
        self.remaining = self.remaining.strip_prefix(&[expected]).ok_or_else(Self::invalid)?;
        Ok(())
    }

    fn value(&mut self) -> serde_json::Result<&'a [u8]> {
        self.skip_whitespace()?;
        // IgnoredAny follows the same raw-value skip path as borrowed
        // RawValue. The stream offset excludes the following separator,
        // even if serde peeks ahead to disambiguate a primitive token.
        let mut stream = serde_json::Deserializer::from_reader(MeasurementRead {
            bytes: self.remaining,
            cancellation: self.cancellation,
            until_checkpoint: 0,
        })
        .into_iter::<serde::de::IgnoredAny>();
        stream.next().ok_or_else(Self::invalid)??;
        let (value, remaining) = self.remaining.split_at(stream.byte_offset());
        self.remaining = remaining;
        Ok(value)
    }

    fn container(
        &mut self,
        start: u8,
        end: u8,
        mut visit: impl FnMut(&mut Self) -> serde_json::Result<()>,
    ) -> serde_json::Result<()> {
        self.expect(start)?;
        self.skip_whitespace()?;
        if self.remaining.first() != Some(&end) {
            loop {
                visit(self)?;
                self.skip_whitespace()?;
                if self.remaining.first() == Some(&end) {
                    break;
                }
                self.expect(b',')?;
            }
        }
        self.expect(end)?;
        self.skip_whitespace()?;
        if !self.remaining.is_empty() {
            return Err(Self::invalid());
        }
        Ok(())
    }
}

pub(super) fn ensure_measurement_not_cancelled(
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<()> {
    if cancellation.is_some_and(CancellationToken::is_cancelled) {
        return Err(serde_json::Error::io(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            DIAGNOSTICS_CANCELLED,
        )));
    }
    Ok(())
}

pub(super) const MEASUREMENT_CHUNK_BYTES: usize = 64 * 1024;

pub(super) struct CancellableWriter<'a, W> {
    pub(super) inner: W,
    cancellation: Option<&'a CancellationToken>,
}

impl<'a, W> CancellableWriter<'a, W> {
    pub(super) fn new(inner: W, cancellation: Option<&'a CancellationToken>) -> Self {
        Self { inner, cancellation }
    }
}

impl<W: Write> Write for CancellableWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.write_all(bytes)?;
        Ok(bytes.len())
    }

    // std's default write_all retries Interrupted; a cancelled diagnostic must
    // propagate it immediately instead of retrying the same write indefinitely.
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        for chunk in bytes.chunks(MEASUREMENT_CHUNK_BYTES) {
            if self.cancellation.is_some_and(CancellationToken::is_cancelled) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    DIAGNOSTICS_CANCELLED,
                ));
            }
            self.inner.write_all(chunk)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

pub(super) fn serialize_cancellable(
    value: &impl serde::Serialize,
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<Vec<u8>> {
    ensure_measurement_not_cancelled(cancellation)?;
    let mut writer = CancellableWriter::new(Vec::new(), cancellation);
    serde_json::to_writer(&mut writer, value)?;
    Ok(writer.inner)
}

pub(super) fn serialized_len_cancellable(
    value: &impl serde::Serialize,
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<u64> {
    #[derive(Default)]
    struct CountingWriter(u64);

    impl Write for CountingWriter {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(u64::try_from(buffer.len()).unwrap_or(u64::MAX));
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    ensure_measurement_not_cancelled(cancellation)?;
    let mut writer = CancellableWriter::new(CountingWriter::default(), cancellation);
    serde_json::to_writer(&mut writer, value)?;
    Ok(writer.inner.0)
}
