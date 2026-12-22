//! Live selections use original offsets and the range backend's revision;
//! they never grant snapshot retention, edit hashes or inspection credit.
use codex_file_system::FILE_RANGE_MAX_BYTES;
use codex_tools::CanonicalByteRange;
use serde_json::{Value, json};

use super::scan::{Hits, Index, Reader};
use super::{FileSelector, MAX_SERIALIZED_RANGE_BYTES, RangeReadOptions, range_row};
use crate::selector::exact::{successful_exact_selector_result, tail_selector_result, tail_window_limit};
use crate::selector::search::{SearchPage, mark_missing_search_context};
use crate::{ToolOutputSelector as Selector, ToolOutputSelectorResult as Row, ToolOutputSelectorStatus as Status};

fn bytes(range: CanonicalByteRange) -> Selector {
    Selector::Bytes { start: range.start, end: range.end }
}

fn too_large(selector: &Selector, range: CanonicalByteRange) -> Row {
    let mut row = Row::state(selector.clone(), Status::SelectorTooLarge);
    row.canonical_range = Some(range);
    row.child_selectors.push(bytes(range));
    row.message = Some("Read child_selectors with if_file_revision for the exact bytes.".into());
    row
}

async fn search(
    reader: &mut Reader<'_>, size: u64, index: &Index, selector: &Selector, hits: &Hits,
    remaining: &mut usize,
) -> Result<Row, String> {
    let page = SearchPage {
        selector, indexed_matches: &hits.offsets, contexts: &hits.contexts,
        total_matches: hits.total, match_count_complete: hits.count_complete(),
        coverage_complete: true, enrichment_available: true,
    };
    let mut row = page.build(hits.offsets.len());
    let mut ranges = Vec::new();
    let mut missing = Vec::new();
    for child in &row.child_selectors {
        let Selector::Lines { start, end } = *child else { unreachable!() };
        let range = index.range(start, end, size).ok_or("missing live context boundary")?;
        if range.len() > *remaining as u64 {
            missing.push(bytes(range));
            continue;
        }
        let body = reader.body(range).await?;
        let text = std::str::from_utf8(&body).map_err(|_| "live search context changed")?;
        *remaining -= body.len();
        ranges.push(json!({"selector":child, "canonical_range":range,
            "exact_bytes":body.len(), "text":text}));
    }
    if let Some(value) = row.value.as_mut() {
        value["hydrated_ranges"] = Value::Array(ranges);
    }
    mark_missing_search_context(&mut row, &missing);
    Ok(row)
}

fn refused(selector: &FileSelector, message: &str) -> Value {
    json!({"selector":selector, "status":Status::Invalid, "complete":false, "message":message})
}

pub(super) async fn select(
    reader: &mut Reader<'_>, selectors: &[FileSelector], args: &RangeReadOptions<'_>,
    environment_id: &str,
) -> Result<Value, String> {
    let first = reader.read(0, FILE_RANGE_MAX_BYTES).await?;
    let size = reader.size.ok_or("missing live file size")?;
    let index = Index::scan(reader, selectors, size, first).await?;
    let mut output = json!({
        "path":reader.path.inferred_native_path_string(), "canonical_uri":reader.path.to_string(),
        "environment_id":environment_id, "read_mode":crate::source::ReadMode::ByteRanges,
        "selector_coordinate_space":crate::source::encoding::SelectorCoordinateSpace::SourceBytes, "file_revision":reader.revision,
        "file_bytes":size, "file_complete":false,
        "retained_bytes":0, "retained_artifact_complete":false,
        "delivery_note":"Live selection, not a snapshot. Pass file_revision as if_file_revision to read_file for continuations, missing_context or child byte selectors.",
    });
    if index.lines > 0 && index.refusal.is_none() {
        output["total_lines"] = json!(index.lines);
    }
    // Reserve space for JSON escaping, match coordinates and continuation metadata.
    let mut remaining = if args.delivery_fits.is_some() { args.max_bytes } else {
        MAX_SERIALIZED_RANGE_BYTES / 3
    };
    let mut raw = args.max_bytes;
    let mut results = Vec::new();
    for (i, request) in selectors.iter().enumerate() {
        let mut row = match request {
            FileSelector::Exact(Selector::Bytes { start, end }) => {
                if end <= start || *start > size {
                    refused(request, "byte ranges require start within file and end > start")
                } else if raw.min(remaining) == 0 {
                    json!(Row::state(Selector::Bytes { start:*start, end:*end }, Status::AggregateOmitted))
                } else {
                    let limit = (*end).min(size).min(start.saturating_add(raw.min(remaining) as u64));
                    let body = reader.body(CanonicalByteRange::new(*start, limit)).await?;
                    raw -= body.len();
                    remaining -= body.len();
                    range_row(i, (*start, *end), &body, (*end).min(size), None, reader.path,
                        reader.revision.as_deref())
                }
            }
            FileSelector::Exact(s @ Selector::Tail { .. }) => {
                let budget = remaining.min(raw);
                match tail_window_limit(s, budget) {
                    Err(message) => refused(request, message),
                    Ok(limit) => {
                        let start = size.saturating_sub(limit as u64);
                        let body = reader.body(CanonicalByteRange::new(start, size)).await?;
                        let row = tail_selector_result(s.clone(), &body, size, budget);
                        let mut value = json!(row);
                        if let Some(range) = row.canonical_range {
                            let selected = &body[(range.start - start) as usize..];
                            let page = range_row(i, (range.start, size), selected, size, None,
                                reader.path, reader.revision.as_deref());
                            if page["data_base64"].is_string() {
                                value = page;
                                value["selector"] = json!(s);
                                value["value"] = json!(row.value);
                                value["child_selectors"] = json!(row.child_selectors);
                            }
                            raw -= selected.len();
                            remaining -= selected.len();
                        }
                        value
                    }
                }
            }
            _ if !super::supports_live_text(request) => refused(request,
                "This selector needs a snapshot (at most 8 MiB). Use live bytes, lines, tail or literal search without enclosing; for large record sets use query_structured."),
            _ if index.refusal.is_some() => refused(request, index.refusal.unwrap_or_default()),
            FileSelector::Exact(s @ Selector::Lines { start, end }) => {
                match index.range(*start, *end, size) {
                    None => refused(request, "invalid line range or start past EOF"),
                    Some(range) if range.len() > remaining as u64 => json!(too_large(s, range)),
                    Some(range) => {
                        let body = reader.body(range).await?;
                        remaining -= body.len();
                        json!(successful_exact_selector_result(s.clone(), range, Vec::new(), &body))
                    }
                }
            }
            FileSelector::Exact(s @ Selector::Search { .. }) => match &index.searches[&i] {
                Err(message) => refused(request, message),
                Ok(hits) => json!(search(reader, size, &index, s, hits, &mut remaining).await?),
            },
            _ => unreachable!("live selector classification"),
        };
        row["selector_index"] = json!(i);
        results.push(row);
    }
    if reader.cancellation_token.is_cancelled() {
        return Err("read_file cancelled".into());
    }
    let fits = |value: &Value| {
        serde_json::to_vec(value).is_ok_and(|b| b.len() <= MAX_SERIALIZED_RANGE_BYTES)
            && args.delivery_fits.is_none_or(|fits| fits(value))
    };
    let update_status = |output: &mut Value| {
        let rows = output["results"].as_array().map(Vec::as_slice).unwrap_or_default();
        let complete = rows.iter().all(Row::is_complete_row);
        let any = rows.iter().any(|row| Row::row_status(row) == Some(Status::Ok));
        output["complete"] = json!(complete);
        output["delivered_selection_complete"] = json!(complete);
        output["selection_status"] = json!(crate::selector::selection_status_from_outcomes(
            complete, any, complete,
        ));
    };
    output["results"] = Value::Array(results);
    update_status(&mut output);
    if fits(&output) { return Ok(output); }

    output["delivery_note"] = json!("Live selection exceeds delivery capacity. Retry fewer selectors or fewer matches/context lines with if_file_revision; use bounded bytes for oversized lines.");
    for (i, request) in selectors.iter().enumerate().rev() {
        let row = &mut output["results"][i];
        if Row::row_status(row).is_some_and(Status::is_resumable) {
            *row = json!({"selector_index":i, "selector":request,
                "status":Status::AggregateOmitted, "complete":false});
        } else if let Some(fields) = row.as_object_mut() {
            // Bound the diagnostic without making a refusal look resumable.
            fields.remove("message");
        }
        update_status(&mut output);
        if fits(&output) { return Ok(output); }
    }
    Err("live selector metadata exceeds delivery capacity; split the batch".into())
}
