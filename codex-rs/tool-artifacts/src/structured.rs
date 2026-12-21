//! Bounded, read-only row extraction shared by files and retained command logs.
use std::borrow::Cow;
use std::io::Write;
use std::io::BufRead;
use std::io::Read;
use tokio_util::sync::CancellationToken;

use serde::Deserialize;
use serde::Serialize;
use serde::ser::SerializeMap;
use serde_json::Value;
use serde_json::json;

use super::ToolOutputSelector;
use super::ToolOutputSelectorResult;
use super::ToolOutputSelectorStatus;

mod snapshot_rows;

pub(crate) use snapshot_rows::{SnapshotRows, snapshot_json_retention_reservation};
use snapshot_rows::{cancelled, parse_snapshot_json, snapshot_rows};

const MAX_DOCUMENT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ROW_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const MAX_ROWS: usize = 1_000;
const SELECTION_CANCELLED: &str = "structured selection cancelled";
// These failures must never be handled as malformed rows, even in skip mode.
const ROW_READ_FAILURE: &str = "row read failed:";

pub(super) fn row_read_failed(error: impl std::fmt::Display) -> String {
    format!("{ROW_READ_FAILURE} {error}")
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    Json,
    Jsonl,
    Csv,
    Tsv,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MalformedRows {
    Error,
    Skip,
    Report,
}

pub(crate) const fn default_malformed_rows() -> MalformedRows {
    MalformedRows::Error
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operator {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Contains,
    Exists,
    Missing,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    pub pointer: String,
    pub op: Operator,
    // Keep explicit null distinct from an omitted comparison operand.
    #[serde(
        default,
        deserialize_with = "operand",
        skip_serializing_if = "Option::is_none"
    )]
    pub value: Option<Value>,
}

impl Filter {
    pub(crate) fn has_valid_operand(&self) -> bool {
        matches!(self.op, Operator::Exists | Operator::Missing) == self.value.is_none()
    }
}

fn operand<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

pub(crate) const fn default_start_row() -> usize {
    1
}

pub(crate) const fn default_max_rows() -> usize {
    100
}

pub(crate) fn valid_pointer(pointer: &str) -> bool {
    (pointer.is_empty() || pointer.starts_with('/'))
        && !pointer
            .split('~')
            .skip(1)
            .any(|part| !part.starts_with(['0', '1']))
}

fn decimal(number: &serde_json::Number) -> Result<bigdecimal::BigDecimal, String> {
    let text = number.to_string();
    // Bound both parsing and scale alignment during comparison. Oversized
    // operands are selector errors, never silently treated as non-matching.
    if text.len() > 4096 {
        return Err("numeric ordering operand exceeds 4096 bytes".into());
    }
    let exponent = text.split(['e', 'E']).nth(1)
        .map(str::parse::<i64>).transpose()
        .map_err(|_| "numeric ordering exponent out of range")?.unwrap_or(0);
    if !(-4096..=4096).contains(&exponent) {
        return Err("numeric ordering exponent exceeds +/-4096".into());
    }
    text.parse().map_err(|error| format!("invalid numeric ordering operand: {error}"))
}

fn compare(left: &Value, right: &Value) -> Result<Option<std::cmp::Ordering>, String> {
    Ok(match (left, right) {
        (Value::String(left), Value::String(right)) => Some(left.cmp(right)),
        (Value::Number(left), Value::Number(right)) => {
            let integer = |number: &serde_json::Number| {
                number
                    .as_i64()
                    .map(i128::from)
                    .or_else(|| number.as_u64().map(i128::from))
            };
            if let (Some(left), Some(right)) = (integer(left), integer(right)) {
                Some(left.cmp(&right))
            } else {
                Some(decimal(left)?.cmp(&decimal(right)?))
            }
        }
        _ => None,
    })
}

pub(crate) fn matches(row: &Value, filter: &Filter) -> Result<bool, String> {
    let field = row.pointer(&filter.pointer);
    Ok(match filter.op {
        Operator::Exists => field.is_some(),
        Operator::Missing => field.is_none(),
        // Equality and contains compare JSON representations (for example,
        // 1 and 1.0 need not be equal). Relational operators instead order
        // numeric values by magnitude. Preserve existing filter compatibility.
        Operator::Eq => field
            .zip(filter.value.as_ref())
            .is_some_and(|(a, b)| a == b),
        Operator::Ne => field
            .zip(filter.value.as_ref())
            .is_some_and(|(a, b)| a != b),
        Operator::Contains => field
            .zip(filter.value.as_ref())
            .is_some_and(|(a, b)| match (a, b) {
                (Value::String(a), Value::String(b)) => a.contains(b),
                (Value::Array(a), b) => a.contains(b),
                _ => false,
            }),
        op => field
            .zip(filter.value.as_ref())
            .map(|(a, b)| compare(a, b)).transpose()?.flatten()
            .is_some_and(|order| match op {
                Operator::Lt => order.is_lt(),
                Operator::Le => order.is_le(),
                Operator::Gt => order.is_gt(),
                Operator::Ge => order.is_ge(),
                _ => false,
            }),
    })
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

enum Rows<'a, R> {
    Jsonl(R),
    Document(Box<dyn Iterator<Item = Result<Cow<'a, Value>, String>> + 'a>),
}

impl<'a, R: BufRead> Rows<'a, R> {
    fn next(&mut self) -> Option<Result<Cow<'a, Value>, String>> {
        match self {
            Self::Jsonl(reader) => jsonl_row(reader).map(|row| row.map(Cow::Owned)),
            Self::Document(rows) => rows.next(),
        }
    }

    /// Called only at a page boundary, when this source will be dropped.
    fn needs_continuation(&mut self) -> bool {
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

fn skip_jsonl_rows(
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

fn check_document_size(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err(
            "JSON/CSV/TSV extraction supports at most 16 MiB; use JSONL for streaming logs".into(),
        );
    }
    Ok(())
}

fn json_rows<'a, R>(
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
        _ => return Err("JSON rows pointer must select an array or object".into()),
    };
    Ok(Rows::Document(rows))
}

fn delimited_reader<R: Read>(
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
    let mut seen = std::collections::BTreeSet::new();
    if headers.is_empty()
        || headers
            .iter()
            .any(|header| header.is_empty() || !seen.insert(header))
    {
        return Err("CSV/TSV requires nonempty, unique column names".into());
    }
    Ok((csv, headers))
}

fn delimited_row(headers: &csv::StringRecord, record: &csv::StringRecord) -> Value {
    Value::Object(
        headers
            .iter()
            .zip(record.iter())
            .map(|(key, value)| (key.to_owned(), Value::String(value.to_owned())))
            .collect(),
    )
}

/// Yields rows numbered from `start_row`; earlier rows are skipped.
fn rows<'a, R: BufRead + 'a>(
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

/// Entries admitted to one page and the counters for its scanned input rows.
#[derive(Default)]
struct Page {
    rows: Vec<Value>,
    errors: Vec<Value>,
    malformed_rows: u64,
    rows_scanned: u64,
}

impl Page {
    fn entries(&self) -> usize {
        self.rows.len() + self.errors.len()
    }

    /// `cursor` is the next unconsumed input row; `None` exhausts the selection.
    fn result(
        self,
        selector: &ToolOutputSelector,
        coverage_complete: bool,
        cursor: Option<usize>,
    ) -> ToolOutputSelectorResult {
        let mut result =
            ToolOutputSelectorResult::state(selector.clone(), ToolOutputSelectorStatus::Ok);
        result.complete = true;
        let mut value = json!({
            "rows": [],
            "errors": [],
            "malformed_rows": self.malformed_rows,
            "rows_scanned": self.rows_scanned,
            "rows_exhausted": cursor.is_none(),
            "coverage_complete": coverage_complete,
        });
        // Move admitted entries into their existing keys instead of copying them.
        value["rows"] = Value::Array(self.rows);
        value["errors"] = Value::Array(self.errors);
        result.value = Some(value);
        result.continuation = cursor.map(|row| {
            let mut next = selector.clone();
            if let ToolOutputSelector::Structured { start_row, .. } = &mut next {
                *start_row = row;
            }
            next
        });
        result
    }
}

/// Projection is derived data, never an exact byte range or acquisition proof.
/// `capacity` is supplied by the existing file/recovery response-budget owner:
/// given the widest empty page, it returns the serialized row/error entry bytes
/// that still fit. Admission keeps a running count instead of re-serializing
/// the accumulated page, and no returned page exceeds that bound.
pub(crate) fn select_cancellable(
    reader: impl BufRead,
    selector: ToolOutputSelector,
    coverage_complete: bool,
    cancellation: Option<&CancellationToken>,
    capacity: impl FnOnce(&ToolOutputSelectorResult) -> usize,
) -> ToolOutputSelectorResult {
    select_from(
        selector, coverage_complete, cancellation, capacity,
        |format, pointer, start_row| rows(reader, format, pointer, start_row, cancellation),
    )
}

/// A command-log owner may position a pinned JSONL reader at the validated
/// start row. Row numbers, filters and pagination stay with this owner.
pub(crate) fn select_positioned_jsonl<R: BufRead>(
    selector: ToolOutputSelector,
    coverage_complete: bool,
    cancellation: Option<&CancellationToken>,
    capacity: impl FnOnce(&ToolOutputSelectorResult) -> usize,
    open_at_row: impl FnOnce(usize) -> Result<R, String>,
) -> ToolOutputSelectorResult {
    select_from(selector, coverage_complete, cancellation, capacity,
        |format, _, start_row| {
            if format != Format::Jsonl {
                return Err("positioned command-log selection requires JSONL".into());
            }
            open_at_row(start_row).map(Rows::Jsonl)
        },
    )
}

pub(crate) fn select_snapshot(
    snapshot: &[u8],
    line_starts: &[u64],
    cache: Option<&SnapshotRows>,
    selector: ToolOutputSelector,
    coverage_complete: bool,
    cancellation: Option<&CancellationToken>,
    capacity: impl FnOnce(&ToolOutputSelectorResult) -> usize,
) -> ToolOutputSelectorResult {
    select_from(
        selector, coverage_complete, cancellation, capacity,
        |format, pointer, start_row| snapshot_rows(snapshot, line_starts, cache, cancellation, format, pointer, start_row),
    )
}

struct BorrowedFields<'a>(Vec<(&'a str, &'a Value)>);

impl Serialize for BorrowedFields<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut object = serializer.serialize_map(Some(self.0.len()))?;
        for (field, value) in &self.0 {
            object.serialize_entry(field, value)?;
        }
        object.end()
    }
}

#[derive(Serialize)]
struct ProjectedRow<T> {
    row: usize,
    value: T,
}

#[derive(Serialize)]
struct MalformedRow<'a> {
    row: usize,
    message: &'a str,
}

fn fit_entry(
    entry: &impl Serialize,
    available: usize,
    occupied: bool,
    cancellation: Option<&CancellationToken>,
) -> Option<usize> {
    struct BudgetWriter<'a> {
        remaining: usize,
        cancellation: Option<&'a CancellationToken>,
    }

    impl Write for BudgetWriter<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if cancelled(self.cancellation) {
                return Err(std::io::Error::other(SELECTION_CANCELLED));
            }
            self.remaining = self.remaining.checked_sub(buf.len())
                .ok_or_else(|| std::io::Error::other("structured entry exceeds budget"))?;
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut writer = BudgetWriter {
        remaining: available.checked_sub(usize::from(occupied))?,
        cancellation,
    };
    serde_json::to_writer(&mut writer, entry).ok()?;
    Some(available - writer.remaining)
}

fn result_entry(number: usize, key: &str, value: Value) -> Value {
    Value::Object([
        ("row".to_owned(), Value::from(number)),
        (key.to_owned(), value),
    ].into_iter().collect())
}

// Validate only the arguments: command logs also use this when no row can
// be read within the remaining budget.
pub(crate) fn argument_error(selector: &ToolOutputSelector) -> Option<&'static str> {
    let ToolOutputSelector::Structured {
        format, fields, filters, start_row, end_row, max_rows, pointer, ..
    } = selector else { unreachable!("structured selector owner"); };
    (*start_row == 0
        || end_row.is_some_and(|end| end < *start_row)
        || !(1..=MAX_ROWS).contains(max_rows)
        || fields.len() > 64
        || filters.len() > 64
        || !valid_pointer(pointer)
        || fields.iter().any(|field| !valid_pointer(field))
        || filters.iter().any(|filter| !valid_pointer(&filter.pointer) || !filter.has_valid_operand())
        || (*format != Format::Json && !pointer.is_empty()))
        .then_some("structured requires 1-based start_row <= end_row, max_rows 1..1000, at most 64 fields/filters, RFC 6901 pointers, and a value for every filter except exists/missing; pointer is JSON-only")
}

pub(crate) fn mark_page_too_large(result: &mut ToolOutputSelectorResult, message: impl Into<String>) {
    result.status = ToolOutputSelectorStatus::SelectorTooLarge;
    result.complete = false;
    result.value = None;
    result.continuation = None;
    result.message = Some(message.into());
}

fn select_from<'a, R: BufRead>(
    selector: ToolOutputSelector,
    coverage_complete: bool,
    cancellation: Option<&CancellationToken>,
    capacity: impl FnOnce(&ToolOutputSelectorResult) -> usize,
    make_source: impl FnOnce(Format, &str, usize) -> Result<Rows<'a, R>, String>,
) -> ToolOutputSelectorResult {
    let ToolOutputSelector::Structured {
        format,
        fields,
        filters,
        start_row,
        end_row,
        max_rows,
        malformed_rows,
        pointer,
    } = &selector
    else {
        unreachable!("structured selector owner");
    };
    let invalid = |message: String| crate::invalid_selector_result(selector.clone(), message);
    if let Some(message) = argument_error(&selector) {
        return invalid(message.into());
    }
    let mut source = match make_source(*format, pointer, *start_row) {
        Ok(rows) => rows,
        Err(error) => return invalid(error),
    };
    // Maximal counters and cursor bound every page's frame; its entries add
    // exactly their serialized bytes plus separating commas.
    let widest = Page {
        malformed_rows: u64::MAX,
        rows_scanned: u64::MAX,
        ..Page::default()
    };
    let capacity = capacity(&widest.result(&selector, coverage_complete, Some(usize::MAX)));
    let mut page = Page::default();
    let mut entry_bytes = 0_usize;
    // Stop before polling the row after the inclusive bound. A poll can read
    // and parse a JSONL row (or fail) even when that row is not selected.
    let input_rows = end_row.map_or(usize::MAX, |end| end - *start_row + 1);
    for index in 0..input_rows {
        if cancelled(cancellation) {
            return invalid(SELECTION_CANCELLED.into());
        }
        if page.entries() >= *max_rows {
            let cursor = source.needs_continuation().then(|| *start_row + index);
            return page.result(&selector, coverage_complete, cursor);
        }
        let Some(row) = source.next() else {
            break;
        };
        let number = *start_row + index;
        if let Err(error) = &row
            && error.starts_with(ROW_READ_FAILURE)
        {
            return invalid(error.clone());
        }
        let available = capacity - entry_bytes;
        let (error_entry, admitted) = match row {
            Ok(row) => {
                let matched = filters.iter().try_fold(true, |matched, filter| {
                    if matched { matches(&row, filter) } else { Ok(false) }
                });
                let matched = match matched {
                    Ok(matched) => matched,
                    Err(error) => return invalid(format!("row {number}: {error}")),
                };
                if !matched {
                    page.rows_scanned += 1;
                    continue;
                }
                let occupied = !page.rows.is_empty();
                let admitted = if fields.is_empty() {
                    let entry = ProjectedRow { row: number, value: row.as_ref() };
                    fit_entry(&entry, available, occupied, cancellation)
                        .map(|bytes| (bytes, result_entry(number, "value", row.into_owned())))
                } else {
                    let mut selected = Vec::new();
                    let mut seen = std::collections::HashSet::new();
                    for field in fields {
                        if cancelled(cancellation) {
                            return invalid(SELECTION_CANCELLED.into());
                        }
                        if seen.insert(field.as_str())
                            && let Some(value) = row.pointer(field)
                        {
                            selected.push((field.as_str(), value));
                        }
                    }
                    let entry = ProjectedRow { row: number, value: BorrowedFields(selected) };
                    fit_entry(&entry, available, occupied, cancellation).and_then(|bytes| {
                        // Clone only after admission; every copy now fits on the page.
                        let mut projected = serde_json::Map::new();
                        for (key, value) in entry.value.0 {
                            if cancelled(cancellation) {
                                return None;
                            }
                            projected.insert(key.to_owned(), value.clone());
                        }
                        Some((bytes, result_entry(number, "value", Value::Object(projected))))
                    })
                };
                (false, admitted)
            }
            Err(error) => {
                if *malformed_rows == MalformedRows::Error {
                    return invalid(format!("malformed row {number}: {error}"));
                }
                if *malformed_rows == MalformedRows::Skip {
                    page.malformed_rows += 1;
                    page.rows_scanned += 1;
                    continue;
                }
                let entry = MalformedRow { row: number, message: &error };
                let admitted = fit_entry(&entry, available, !page.errors.is_empty(), cancellation)
                    .map(|bytes| (bytes, result_entry(number, "message", Value::String(error))));
                (true, admitted)
            }
        };
        if cancelled(cancellation) {
            return invalid(SELECTION_CANCELLED.into());
        }
        let Some((bytes, entry)) = admitted else {
            if page.entries() > 0 {
                return page.result(&selector, coverage_complete, Some(number));
            }
            // Retrying from this same row would return this page again, so
            // this is a terminal selector failure rather than a continuation.
            // Like a page over max_bytes, it has no page value: nothing was
            // delivered, and rows_exhausted:false would promise a continuation.
            let mut result = page.result(&selector, coverage_complete, Some(number));
            mark_page_too_large(&mut result, format!(
                "projected row {number} cannot fit the remaining response budget; select fewer fields, request this selector without siblings, or use exact bytes/lines"
            ));
            return result;
        };
        entry_bytes += bytes;
        page.rows_scanned += 1;
        if error_entry {
            page.malformed_rows += 1;
            page.errors.push(entry);
        } else {
            page.rows.push(entry);
        }
    }
    page.result(&selector, coverage_complete, None)
}
