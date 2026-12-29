//! Lazy JSON trees scoped to one immutable snapshot.
use std::borrow::Cow;
use std::io::{BufRead, BufReader, Cursor, Read};
use std::mem::size_of;
use std::sync::OnceLock;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{
    Format, Rows, SELECTION_CANCELLED, check_document_size, json_rows, skip_jsonl_rows,
};

/// Owned by one immutable observation, never by a path or a caller-provided
/// offset. The on-wire continuation still carries start_row.
#[derive(Default)]
pub(crate) struct SnapshotRows {
    json: OnceLock<Result<Value, String>>,
}

const MAX_CACHED_JSON_SOURCE_BYTES: usize = 2 * 1024 * 1024;
const MAX_CACHED_JSON_TREE_BYTES: usize = 2 * 1024 * 1024;

/// Reserve for the lazy tree at snapshot admission, not after readers already
/// share the snapshot. The same bound below controls whether a parse is kept.
pub(crate) fn snapshot_json_retention_reservation(source_bytes: usize) -> usize {
    if source_bytes <= MAX_CACHED_JSON_SOURCE_BYTES {
        MAX_CACHED_JSON_TREE_BYTES
    } else {
        0
    }
}

fn fits_json_retention(
    parsed: &Result<Value, String>,
    mut remaining: usize,
    cancellation: Option<&CancellationToken>,
) -> bool {
    fn charge(remaining: &mut usize, bytes: usize) -> bool {
        if let Some(left) = remaining.checked_sub(bytes) {
            *remaining = left;
            true
        } else {
            false
        }
    }

    // Value slots are charged to their owning container. Stop on the first
    // exhausted budget; the walk itself uses only a stack of JSON depth.
    fn walk(value: &Value, remaining: &mut usize, cancellation: Option<&CancellationToken>) -> bool {
        if cancelled(cancellation) {
            return false;
        }
        match value {
            Value::Array(rows) => {
                charge(remaining, rows.capacity().saturating_mul(size_of::<Value>()))
                    && rows.iter().all(|row| walk(row, remaining, cancellation))
            }
            Value::Object(entries) => {
                // Map does not expose capacity. Allow for spare capacity, its
                // index/allocator overhead, and the inline key and Value slots.
                const PER_ENTRY: usize = 4 * size_of::<(String, Value)>() + 64;
                charge(remaining, entries.len().saturating_mul(PER_ENTRY))
                    && entries.iter().all(|(key, value)| {
                        charge(remaining, key.capacity()) && walk(value, remaining, cancellation)
                    })
            }
            Value::String(value) => charge(remaining, value.capacity()),
            // arbitrary_precision Numbers own their lexical string. Account for
            // allocation growth although its exact capacity is not exposed.
            Value::Number(value) => charge(
                remaining,
                value.as_str().len().saturating_mul(2).saturating_add(16),
            ),
            Value::Null | Value::Bool(_) => true,
        }
    }

    charge(&mut remaining, size_of::<Result<Value, String>>())
        && match parsed {
            Ok(value) => walk(value, &mut remaining, cancellation),
            Err(error) => charge(&mut remaining, error.capacity()),
        }
}

pub(super) fn cancelled(token: Option<&CancellationToken>) -> bool {
    token.is_some_and(CancellationToken::is_cancelled)
}

pub(super) fn snapshot_rows<'a>(
    bytes: &'a [u8],
    line_starts: &[u64],
    cache: Option<&'a SnapshotRows>,
    cancellation: Option<&'a CancellationToken>,
    format: Format,
    pointer: &str,
    start_row: usize,
) -> Result<Rows<'a, StructuredDocumentReader<'a>>, String> {
    if cancelled(cancellation) {
        return Err(SELECTION_CANCELLED.into());
    }
    if format == Format::Jsonl && !line_starts.is_empty() {
        let start = line_starts.get(start_row - 1).copied()
            .map_or(bytes.len(), |offset| (offset as usize).min(bytes.len()));
        return Ok(Rows::Jsonl(StructuredDocumentReader {
            input: Cursor::new(&bytes[start..]),
            cancellation,
        }));
    }
    if format == Format::Jsonl {
        // Snapshots without a dense line index can still be read. Check
        // cancellation between source rows while locating the start row.
        let mut reader = StructuredDocumentReader { input: Cursor::new(bytes), cancellation };
        skip_jsonl_rows(&mut reader, start_row - 1, cancellation)?;
        return Ok(Rows::Jsonl(reader));
    }
    check_document_size(bytes)?;
    let reservation = snapshot_json_retention_reservation(bytes.len());
    let cache = cache.filter(|_| reservation != 0);
    let ready = if let Some(ready) = cache.and_then(|cache| cache.json.get()) {
        Cow::Borrowed(ready.as_ref().map_err(Clone::clone)?)
    } else {
        let parsed = parse_snapshot_json(bytes, cancellation);
        let retain = cache.is_some() && fits_json_retention(&parsed, reservation, cancellation);
        // Never publish a cancellation-dependent failure in immutable state.
        if cancelled(cancellation) {
            return Err(SELECTION_CANCELLED.into());
        }
        if let Some(cache) = cache.filter(|_| retain) {
            Cow::Borrowed(cache.json.get_or_init(|| parsed).as_ref().map_err(Clone::clone)?)
        } else {
            Cow::Owned(parsed?)
        }
    };
    json_rows(ready, pointer, start_row - 1)
}

pub(super) fn parse_snapshot_json(
    bytes: &[u8],
    cancellation: Option<&CancellationToken>,
) -> Result<Value, String> {
    let parsed = if cancellation.is_none() {
        serde_json::from_slice(bytes)
    } else {
        serde_json::from_reader(BufReader::new(StructuredDocumentReader {
            input: Cursor::new(bytes), cancellation,
        }))
    };
    parsed.map_err(|error| format!("invalid JSON document: {error}"))
}

// Structured readers operate directly on the observed bytes. Check between
// bounded reads; neither a parsed value nor an OS read is preempted mid-operation.
pub(super) struct StructuredDocumentReader<'a> {
    input: Cursor<&'a [u8]>,
    cancellation: Option<&'a CancellationToken>,
}

impl Read for StructuredDocumentReader<'_> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if cancelled(self.cancellation) {
            return Err(std::io::Error::other(SELECTION_CANCELLED));
        }
        let max = output.len().min(16 * 1024);
        self.input.read(&mut output[..max])
    }
}

impl BufRead for StructuredDocumentReader<'_> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if cancelled(self.cancellation) {
            return Err(std::io::Error::other(SELECTION_CANCELLED));
        }
        let bytes = self.input.fill_buf()?;
        Ok(match self.cancellation {
            Some(_) => &bytes[..bytes.len().min(16 * 1024)],
            None => bytes,
        })
    }

    fn consume(&mut self, count: usize) {
        self.input.consume(count);
    }
}
