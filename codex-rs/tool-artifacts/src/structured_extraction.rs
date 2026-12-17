//! Bounded, read-only row extraction shared by files and retained command logs.
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Write;
use std::mem::size_of;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Cursor;
use std::io::Read;
use std::sync::Mutex;
use std::sync::OnceLock;
use tokio_util::sync::CancellationToken;

use serde::Deserialize;
use serde::Serialize;
use serde::ser::SerializeMap;
use serde_json::Value;
use serde_json::json;

use super::ToolOutputSelector;
use super::ToolOutputSelectorResult;
use super::ToolOutputSelectorStatus;

const MAX_DOCUMENT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ROW_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const MAX_ROWS: usize = 1_000;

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
                return Some(Err(format!("row read failed: {error}")));
            }
            Some(Err(format!("JSONL row exceeds {MAX_ROW_BYTES} bytes")))
        }
        Ok(_) => Some(serde_json::from_slice(&line).map_err(|error| error.to_string())),
        Err(error) => Some(Err(format!("row read failed: {error}"))),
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
        // A JSONL row is one line: skip earlier rows without buffering or
        // parsing them. This streaming path starts at byte zero on each call.
        for _ in 0..skip {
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
    // JSON documents and delimited records use a bounded source. JSONL remains
    // streaming, so arbitrarily large retained logs need no whole-log buffer.
    let mut bytes = Vec::new();
    reader
        .take(MAX_DOCUMENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err(
            "JSON/CSV/TSV extraction supports at most 16 MiB; use JSONL for streaming logs".into(),
        );
    }
    if format == Format::Json {
        let mut document = parse_snapshot_json(&bytes, cancellation)?;
        let selected = document
            .pointer_mut(pointer)
            .ok_or("JSON rows pointer was not found")?
            .take();
        return match selected {
            Value::Array(rows) => Ok(Rows::Document(Box::new(rows.into_iter().skip(skip).map(|row| Ok(Cow::Owned(row)))))),
            row @ Value::Object(_) => {
                Ok(Rows::Document(Box::new(std::iter::once(row).skip(skip).map(|row| Ok(Cow::Owned(row))))))
            }
            _ => Err("JSON rows pointer must select an array or object".into()),
        };
    }
    let mut csv = csv::ReaderBuilder::new()
        .delimiter(if format == Format::Tsv { b'\t' } else { b',' })
        .from_reader(std::io::Cursor::new(bytes));
    let headers = csv
        .headers()
        .map_err(|error| format!("invalid header: {error}"))?
        .clone();
    let mut seen = std::collections::BTreeSet::new();
    if headers.is_empty()
        || headers
            .iter()
            .any(|header| header.is_empty() || !seen.insert(header.to_owned()))
    {
        return Err("CSV/TSV requires nonempty, unique column names".into());
    }
    let mut records = csv.into_records();
    for _ in 0..skip {
        if cancelled(cancellation) {
            return Err("structured selection cancelled".into());
        }
        if records.next().is_none() {
            break;
        }
    }
    Ok(Rows::Document(Box::new(records.map(move |record| {
        let record = record.map_err(|error| error.to_string())?;
        Ok(Cow::Owned(Value::Object(
            headers
                .iter()
                .zip(record.iter())
                .map(|(key, value)| (key.to_owned(), Value::String(value.to_owned())))
                .collect(),
        )))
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

fn cancelled(token: Option<&CancellationToken>) -> bool {
    token.is_some_and(CancellationToken::is_cancelled)
}

fn snapshot_rows<'a>(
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

fn parse_snapshot_json(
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
struct StructuredDocumentReader<'a> {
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
                return Err(std::io::Error::other("structured selection cancelled"));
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
    let invalid = |message: String| {
        let mut invalid =
            ToolOutputSelectorResult::state(selector.clone(), ToolOutputSelectorStatus::Invalid);
        invalid.message = Some(message);
        invalid
    };
    if *start_row == 0
        || end_row.is_some_and(|end| end < *start_row)
        || !(1..=MAX_ROWS).contains(max_rows)
        || fields.len() > 64
        || filters.len() > 64
        || !valid_pointer(pointer)
        || fields.iter().any(|field| !valid_pointer(field))
        || filters.iter().any(|filter| {
            !valid_pointer(&filter.pointer)
                || (matches!(filter.op, Operator::Exists | Operator::Missing)
                    != filter.value.is_none())
        })
        || (*format != Format::Json && !pointer.is_empty())
    {
        return invalid("structured requires 1-based start_row <= end_row, max_rows 1..1000, at most 64 fields/filters, RFC 6901 pointers, and a value for every filter except exists/missing; pointer is JSON-only".into());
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
            return invalid("structured selection cancelled".into());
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
            && error.starts_with("row read failed:")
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
                            return invalid("structured selection cancelled".into());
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
            return invalid("structured selection cancelled".into());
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
            result.status = ToolOutputSelectorStatus::SelectorTooLarge;
            result.complete = false;
            result.value = None;
            result.continuation = None;
            result.message = Some(format!(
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
