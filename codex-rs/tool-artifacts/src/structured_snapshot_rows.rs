//! Lazy JSON trees and record checkpoints scoped to one immutable snapshot.
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Cursor, Read};
use std::mem::size_of;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{Format, MAX_DOCUMENT_BYTES, Rows};

/// Pure checkpoints owned by one immutable observation, never by a path or a
/// caller-provided offset. The on-wire continuation still carries start_row.
#[derive(Default)]
pub(crate) struct SnapshotRows {
    json: OnceLock<Result<Value, String>>,
    delimited: [Mutex<BTreeMap<usize, csv::Position>>; 2],
}

const MAX_CACHED_JSON_SOURCE_BYTES: usize = 2 * 1024 * 1024;
const MAX_CACHED_JSON_TREE_BYTES: usize = 2 * 1024 * 1024;
const MAX_RECORD_CHECKPOINTS: usize = 1024;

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
        return Err("structured selection cancelled".into());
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
        // cancellation between source rows while locating a legacy cursor.
        let mut reader = StructuredDocumentReader { input: Cursor::new(bytes), cancellation };
        for _ in 1..start_row {
            if cancelled(cancellation) {
                return Err("structured selection cancelled".into());
            }
            match reader.skip_until(b'\n') {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) => return Err(format!("row read failed: {error}")),
            }
        }
        return Ok(Rows::Jsonl(reader));
    }
    if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err("JSON/CSV/TSV extraction supports at most 16 MiB; use JSONL for streaming logs".into());
    }
    if format == Format::Json {
        let reservation = snapshot_json_retention_reservation(bytes.len());
        let cache = cache.filter(|_| reservation != 0);
        let ready = if let Some(ready) = cache.and_then(|cache| cache.json.get()) {
            Cow::Borrowed(ready.as_ref().map_err(Clone::clone)?)
        } else {
            let parsed = parse_snapshot_json(bytes, cancellation);
            let retain = cache.is_some() && fits_json_retention(&parsed, reservation, cancellation);
            // Never publish a cancellation-dependent failure in immutable state.
            if cancelled(cancellation) {
                return Err("structured selection cancelled".into());
            }
            if let Some(cache) = cache.filter(|_| retain) {
                Cow::Borrowed(cache.json.get_or_init(|| parsed).as_ref().map_err(Clone::clone)?)
            } else {
                Cow::Owned(parsed?)
            }
        };
        let rows: Box<dyn Iterator<Item = Result<Cow<'a, Value>, String>> + 'a> = match ready {
            Cow::Borrowed(document) => match document.pointer(pointer) {
                Some(Value::Array(rows)) => Box::new(rows.iter().skip(start_row - 1).map(|row| Ok(Cow::Borrowed(row)))),
                Some(row @ Value::Object(_)) => Box::new(std::iter::once(row).skip(start_row - 1).map(|row| Ok(Cow::Borrowed(row)))),
                Some(_) => return Err("JSON rows pointer must select an array or object".into()),
                None => return Err("JSON rows pointer was not found".into()),
            },
            Cow::Owned(mut document) => match document.pointer_mut(pointer).map(Value::take) {
                Some(Value::Array(rows)) => Box::new(rows.into_iter().skip(start_row - 1).map(|row| Ok(Cow::Owned(row)))),
                Some(row @ Value::Object(_)) => Box::new(std::iter::once(row).skip(start_row - 1).map(|row| Ok(Cow::Owned(row)))),
                Some(_) => return Err("JSON rows pointer must select an array or object".into()),
                None => return Err("JSON rows pointer was not found".into()),
            },
        };
        return Ok(Rows::Document(rows));
    }
    let mut csv = csv::ReaderBuilder::new()
        .delimiter(if format == Format::Tsv { b'\t' } else { b',' })
        .from_reader(StructuredDocumentReader { input: Cursor::new(bytes), cancellation });
    let headers = csv.headers().map_err(|error| format!("invalid header: {error}"))?.clone();
    let mut seen = std::collections::BTreeSet::new();
    if headers.is_empty()
        || headers.iter().any(|header| header.is_empty() || !seen.insert(header))
    {
        return Err("CSV/TSV requires nonempty, unique column names".into());
    }
    let checkpoints = cache.map(|cache| &cache.delimited[usize::from(format == Format::Tsv)]);
    let mut row = 1;
    if let Some((nearest, position)) = checkpoints.and_then(|entries| {
        entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .range(..=start_row).next_back().map(|(&row, position)| (row, position.clone()))
    }) {
        csv.seek(position).map_err(|error| format!("row read failed: {error}"))?;
        row = nearest;
    }
    let mut record = csv::StringRecord::new();
    while row < start_row {
        if cancelled(cancellation) {
            return Err("structured selection cancelled".into());
        }
        if matches!(csv.read_record(&mut record), Ok(false)) {
            return Ok(Rows::Document(Box::new(std::iter::empty())));
        }
        row += 1;
    }
    Ok(Rows::Document(Box::new(std::iter::from_fn(move || {
        // An unselective filter may scan millions of records. Keep a bounded
        // seek distance without locking the cache for every examined row.
        if let Some(entries) = checkpoints
            && (row == start_row || row % 128 == 0)
        {
            let mut entries = entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if entries.len() == MAX_RECORD_CHECKPOINTS && !entries.contains_key(&row) {
                entries.pop_first();
            }
            entries.insert(row, csv.position().clone());
        }
        row = row.saturating_add(1);
        match csv.read_record(&mut record) {
            Ok(false) => None,
            Err(error) => Some(Err(error.to_string())),
            Ok(true) => Some(Ok(Cow::Owned(Value::Object(headers.iter().zip(record.iter())
                .map(|(key, value)| (key.to_owned(), Value::String(value.to_owned())))
                .collect())))),
        }
    }))))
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
            return Err(std::io::Error::other("structured selection cancelled"));
        }
        let max = output.len().min(16 * 1024);
        self.input.read(&mut output[..max])
    }
}

impl BufRead for StructuredDocumentReader<'_> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if cancelled(self.cancellation) {
            return Err(std::io::Error::other("structured selection cancelled"));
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

impl std::io::Seek for StructuredDocumentReader<'_> {
    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        self.input.seek(position)
    }
}
