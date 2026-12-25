//! Owns decoding a JSON, JSONL, CSV or TSV source into rows.

use std::borrow::Cow;
use std::io::BufRead;
use std::io::Read;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::Format;
use super::SELECTION_CANCELLED;
use super::snapshot_rows::cancelled;
use super::snapshot_rows::parse_snapshot_json;

const MAX_DOCUMENT_BYTES: u64 = 16 * 1024 * 1024;

/// Applies to rows read through a selector and through a query alike.
pub(crate) const MAX_ROW_BYTES: usize = 8 * 1024 * 1024;

// These failures must never be handled as malformed rows, even in skip mode.
pub(super) const ROW_READ_FAILURE: &str = "row read failed:";

pub(crate) fn row_read_failed(error: impl std::fmt::Display) -> String {
    format!("{ROW_READ_FAILURE} {error}")
}

fn jsonl_row(reader: &mut impl BufRead) -> Option<Result<Value, String>> {
    let mut line = Vec::new();
    // The row bound excludes its `\n` or `\r\n` terminator, as at EOF.
    match (&mut *reader)
        .take((MAX_ROW_BYTES + 2) as u64)
        .read_until(b'\n', &mut line)
    {
        Ok(0) => None,
        Ok(_)
            if line.len()
                - usize::from(line.ends_with(b"\n"))
                - usize::from(line.ends_with(b"\r\n"))
                > MAX_ROW_BYTES =>
        {
            if line.last() != Some(&b'\n')
                && let Err(error) = reader.skip_until(b'\n')
            {
                return Some(Err(row_read_failed(error)));
            }
            Some(Err(format!("JSONL row exceeds {MAX_ROW_BYTES} bytes")))
        }
        Ok(_) => Some(serde_json::from_slice(&line).map_err(|error| error.to_string())),
        Err(error) => Some(Err(row_read_failed(error))),
    }
}

pub(super) enum Rows<'a, R> {
    Jsonl(R),
    Document(Box<dyn Iterator<Item = Result<Cow<'a, Value>, String>> + 'a>),
}

impl<'a, R: BufRead> Rows<'a, R> {
    pub(super) fn next(&mut self) -> Option<Result<Cow<'a, Value>, String>> {
        match self {
            Self::Jsonl(reader) => jsonl_row(reader).map(|row| row.map(Cow::Owned)),
            Self::Document(rows) => rows.next(),
        }
    }

    /// Called only at a page boundary, when this source will be dropped.
    pub(super) fn needs_continuation(&mut self) -> bool {
        match self {
            // Probe for exact EOF without consuming or parsing the next row.
            // On I/O failure exhaustion is unknown: the next selector owns
            // the unread row and will report a read failure if it persists.
            Self::Jsonl(reader) => loop {
                match reader.fill_buf() {
                    Ok(bytes) => break !bytes.is_empty(),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break true,
                }
            },
            Self::Document(rows) => rows.next().is_some(),
        }
    }
}

pub(super) fn skip_jsonl_rows(
    reader: &mut impl BufRead,
    skip: usize,
    cancellation: Option<&CancellationToken>,
) -> Result<(), String> {
    // Advance unindexed readers without buffering or parsing preceding lines.
    for _ in 0..skip {
        if cancelled(cancellation) {
            return Err(SELECTION_CANCELLED.into());
        }
        match reader.skip_until(b'\n') {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => return Err(row_read_failed(error)),
        }
    }
    Ok(())
}

fn document_too_large() -> String {
    format!(
        "JSON/CSV/TSV extraction supports at most {} MiB; use JSONL for streaming logs",
        MAX_DOCUMENT_BYTES / (1024 * 1024),
    )
}

pub(super) fn check_document_size(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err(document_too_large());
    }
    Ok(())
}

const ROWS_POINTER_TARGET: &str = "JSON rows pointer must select an array or object";

pub(super) fn json_rows<'a, R>(
    document: Cow<'a, Value>,
    pointer: &str,
    skip: usize,
) -> Result<Rows<'a, R>, String> {
    let selected = match document {
        Cow::Borrowed(value) => value.pointer(pointer).map(Cow::Borrowed),
        Cow::Owned(mut value) => value.pointer_mut(pointer).map(|row| Cow::Owned(row.take())),
    }.ok_or("JSON rows pointer was not found")?;
    let rows: Box<dyn Iterator<Item = Result<Cow<'a, Value>, String>> + 'a> = match selected {
        Cow::Borrowed(Value::Array(rows)) => Box::new(rows.iter().skip(skip).map(|row| Ok(Cow::Borrowed(row)))),
        Cow::Owned(Value::Array(rows)) => Box::new(rows.into_iter().skip(skip).map(|row| Ok(Cow::Owned(row)))),
        row if row.is_object() => Box::new(std::iter::once(Ok(row)).skip(skip)),
        _ => return Err(ROWS_POINTER_TARGET.into()),
    };
    Ok(Rows::Document(rows))
}

/// One unnamed column is usable, for example an exported index.
pub(crate) fn unique_column_names(headers: &csv::StringRecord) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    headers.iter().all(|header| seen.insert(header))
}

const HEADER_ROW_REQUIRED: &str = "CSV/TSV requires a header row with unique column names";

pub(super) fn delimited_reader<R: Read>(
    input: R,
    format: Format,
) -> Result<(csv::Reader<R>, csv::StringRecord), String> {
    let mut csv = csv::ReaderBuilder::new()
        .delimiter(if format == Format::Tsv { b'\t' } else { b',' })
        .from_reader(input);
    let headers = csv
        .headers()
        .map_err(|error| format!("invalid header: {error}"))?
        .clone();
    if headers.is_empty() || !unique_column_names(&headers) {
        return Err(HEADER_ROW_REQUIRED.into());
    }
    Ok((csv, headers))
}

pub(super) fn delimited_row(headers: &csv::StringRecord, record: &csv::StringRecord) -> Value {
    Value::Object(
        headers
            .iter()
            .zip(record.iter())
            .map(|(key, value)| (key.to_owned(), Value::String(value.to_owned())))
            .collect(),
    )
}

/// Yields rows numbered from `start_row`; earlier rows are skipped.
pub(super) fn rows<'a, R: BufRead + 'a>(
    reader: R,
    format: Format,
    pointer: &str,
    start_row: usize,
    cancellation: Option<&'a CancellationToken>,
) -> Result<Rows<'a, R>, String> {
    let skip = start_row.saturating_sub(1);
    if format == Format::Jsonl {
        let mut reader = reader;
        skip_jsonl_rows(&mut reader, skip, cancellation)?;
        return Ok(Rows::Jsonl(reader));
    }
    // JSON documents and delimited records use a bounded source. JSONL remains
    // streaming, so arbitrarily large retained logs need no whole-log buffer.
    let mut bytes = Vec::new();
    reader
        .take(MAX_DOCUMENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    check_document_size(&bytes)?;
    if format == Format::Json {
        let document = parse_snapshot_json(&bytes, cancellation)?;
        return json_rows(Cow::Owned(document), pointer, skip);
    }
    let (csv, headers) = delimited_reader(std::io::Cursor::new(bytes), format)?;
    let mut records = csv.into_records();
    for _ in 0..skip {
        if cancelled(cancellation) {
            return Err(SELECTION_CANCELLED.into());
        }
        if records.next().is_none() {
            break;
        }
    }
    Ok(Rows::Document(Box::new(records.map(move |record| {
        let record = record.map_err(|error| error.to_string())?;
        Ok(Cow::Owned(delimited_row(&headers, &record)))
    }))))
}
