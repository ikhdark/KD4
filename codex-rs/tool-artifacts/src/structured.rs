//! Bounded, read-only row extraction shared by files and retained command logs.
use std::io::Write;
use std::io::BufRead;
use tokio_util::sync::CancellationToken;

use serde::Deserialize;
use serde::Serialize;
use serde::ser::SerializeMap;
use serde_json::Value;
use serde_json::json;

use super::ToolOutputSelector;
use super::ToolOutputSelectorResult;
use super::ToolOutputSelectorStatus;

mod filter;
mod rows;
mod snapshot_rows;

pub(crate) use snapshot_rows::{SnapshotRows, snapshot_json_retention_reservation};
use snapshot_rows::{cancelled, snapshot_rows};
pub use filter::Filter;
pub use filter::Operator;
pub(crate) use filter::matches;
pub(crate) use filter::valid_pointer;
pub(crate) use rows::MAX_ROW_BYTES;
pub(super) use rows::row_read_failed;
use rows::ROW_READ_FAILURE;
use rows::Rows;
use rows::check_document_size;
use rows::delimited_reader;
use rows::delimited_row;
use rows::json_rows;
use rows::rows;
use rows::skip_jsonl_rows;
pub(crate) use rows::unique_column_names;

pub(crate) const MAX_ROWS: usize = 1_000;
const MAX_FIELDS_OR_FILTERS: usize = 64;
const SELECTION_CANCELLED: &str = "structured selection cancelled";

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

pub(crate) const fn default_start_row() -> usize {
    1
}

pub(crate) const fn default_max_rows() -> usize {
    100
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

fn structured_selector_form() -> String {
    format!("structured requires 1-based start_row <= end_row, max_rows 1..{MAX_ROWS}, at most {MAX_FIELDS_OR_FILTERS} fields/filters, RFC 6901 pointers, and a value for every filter except exists/missing; pointer is JSON-only")
}

// Validate only the arguments: command logs also use this when no row can
// be read within the remaining budget.
pub(crate) fn argument_error(selector: &ToolOutputSelector) -> Option<String> {
    let ToolOutputSelector::Structured {
        format, fields, filters, start_row, end_row, max_rows, pointer, ..
    } = selector else { unreachable!("structured selector owner"); };
    (*start_row == 0
        || end_row.is_some_and(|end| end < *start_row)
        || !(1..=MAX_ROWS).contains(max_rows)
        || fields.len() > MAX_FIELDS_OR_FILTERS
        || filters.len() > MAX_FIELDS_OR_FILTERS
        || !valid_pointer(pointer)
        || fields.iter().any(|field| !valid_pointer(field))
        || filters.iter().any(|filter| !valid_pointer(&filter.pointer) || !filter.has_valid_operand())
        || (*format != Format::Json && !pointer.is_empty()))
        .then(structured_selector_form)
}

pub(crate) const PAGE_OVER_REMAINING_BYTES: &str = concat!(
    "Structured page exceeds remaining max_bytes. Request this original selector alone. ",
    "If it still exceeds max_bytes, increase that limit within the tool's bounds without changing the selection.",
);

pub(crate) fn mark_page_too_large(result: &mut ToolOutputSelectorResult, message: impl Into<String>) {
    result.status = ToolOutputSelectorStatus::SelectorTooLarge;
    result.complete = false;
    result.value = None;
    result.continuation = None;
    result.message = Some(message.into());
}

fn projected_row_too_large(number: impl std::fmt::Display) -> String {
    format!(concat!(
        "projected row {} cannot fit the remaining response budget. ",
        "If other selectors shared the budget, request this original selector alone. ",
        "If the row still cannot fit, recover it from the same source with exact byte or line selections and apply the original projection. ",
        "A split projection must cover every originally requested field for the same row.",
    ), number)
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
        return invalid(message);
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
            mark_page_too_large(&mut result, projected_row_too_large(number));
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
