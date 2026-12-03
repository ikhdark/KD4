//! Preserve full model-attempt detail without serializing unbounded log fields.
use super::session_telemetry::ModelAttemptTelemetry;
use std::io;
use std::io::Write;

const PART_BYTES: usize = 16 * 1024;

pub(super) struct Detail {
    pub(super) inline: Option<String>,
    pub(super) chunks: Option<usize>,
    pub(super) items: Option<usize>,
}

/// Small arrays retain their schema-2 inline fields. For a larger array, its
/// receipt declares the number of schema-1 UTF-8 parts and the original item
/// count. Parts precede the receipt and are not themselves attempt receipts.
pub(super) fn serialize<T: serde::Serialize>(
    record: &ModelAttemptTelemetry,
    vector: &'static str,
    items: &[T],
) -> Detail {
    let mut writer = ChunkWriter {
        record,
        vector,
        buffer: Vec::with_capacity(PART_BYTES.min(256)),
        index: 0,
    };
    let outcome = serde_json::to_writer(&mut writer, items)
        .ok()
        .and_then(|()| writer.finish().ok());
    match outcome {
        Some(detail) => Detail {
            items: detail.chunks.map(|_| items.len()),
            ..detail
        },
        // Previously an errored serialization looked like an empty array.
        // A zero count explicitly invalidates any parts already emitted.
        None => Detail {
            inline: None,
            chunks: Some(0),
            items: Some(items.len()),
        },
    }
}

struct ChunkWriter<'a> {
    record: &'a ModelAttemptTelemetry,
    vector: &'static str,
    buffer: Vec<u8>,
    index: usize,
}

impl ChunkWriter<'_> {
    fn emit_part(&mut self, final_part: bool) -> io::Result<()> {
        let valid_len = match std::str::from_utf8(&self.buffer) {
            Ok(_) => self.buffer.len(),
            Err(error) if !final_part && error.error_len().is_none() => error.valid_up_to(),
            Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
        };
        // Serde writes UTF-8, but a part boundary can cut a code point. Keep
        // its incomplete suffix (at most three bytes) for the next part.
        let json_part = std::str::from_utf8(&self.buffer[..valid_len])
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        tracing::event!(
            target: crate::targets::OTEL_LOG_ONLY_TARGET,
            tracing::Level::INFO,
            event.name = "codex.model_attempt_detail_chunk",
            schema_version = 1_u32,
            clock_id = self.record.clock_id.as_str(),
            attempt_started_us = self.record.attempt_started_us,
            sampling_request_id = self.record.sampling_request_id.as_str(),
            attempt_id = self.record.attempt_id.as_str(),
            details_only = self.record.details_only,
            vector = self.vector,
            part_index = self.index,
            json_part = json_part,
        );
        self.index += 1;
        self.buffer.drain(..valid_len);
        Ok(())
    }

    fn finish(mut self) -> io::Result<Detail> {
        if self.index == 0 {
            let json = String::from_utf8(self.buffer)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            return Ok(Detail {
                inline: Some(json),
                chunks: None,
                items: None,
            });
        }
        if !self.buffer.is_empty() {
            self.emit_part(/*final_part*/ true)?;
        }
        Ok(Detail {
            inline: None,
            chunks: Some(self.index),
            items: None,
        })
    }
}

impl Write for ChunkWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut remaining = bytes;
        while !remaining.is_empty() {
            if self.buffer.len() == PART_BYTES {
                self.emit_part(/*final_part*/ false)?;
            }
            let len = remaining.len().min(PART_BYTES - self.buffer.len());
            let (part, rest) = remaining.split_at(len);
            self.buffer.extend_from_slice(part);
            remaining = rest;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
