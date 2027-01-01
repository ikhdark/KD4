//! Live selections use original offsets and the range backend's revision;
//! they never grant snapshot retention, edit hashes or inspection credit.
use codex_file_system::FILE_RANGE_MAX_BYTES;
use codex_tools::CanonicalByteRange;
use serde_json::{Value, json};

use super::scan::{Hits, Index, Reader};
use super::{FileSelector, MAX_SERIALIZED_RANGE_BYTES, RangeReadOptions, range_row};
use crate::selector::exact::{successful_exact_selector_result, tail_selector_result, tail_window};
use crate::selector::search::{EXCERPT_BYTES, EXCERPTS_ONLY, SearchPage, excerpt_windows, mark_missing_search_context, push_excerpts, whole_characters};
use crate::{ToolOutputSelector as Selector, ToolOutputSelectorResult as Row, ToolOutputSelectorStatus as Status};

fn bytes(range: CanonicalByteRange) -> Selector {
    Selector::Bytes { start: range.start, end: range.end }
}

const READ_BYTE_CONTINUATION: &str = "Read the byte continuation for the exact lines.";

fn too_large(selector: &Selector, range: CanonicalByteRange) -> Row {
    let mut row = Row::state(selector.clone(), Status::SelectorTooLarge);
    row.canonical_range = Some(range);
    row.child_selectors.push(bytes(range));
    row.continuation = Some(bytes(range));
    row.message = Some(READ_BYTE_CONTINUATION.into());
    row
}

// Fill unused space only after all individually fitting siblings have been
// admitted. Prefer complete lines; even a huge single line can make progress
// at a UTF-8 boundary. Resume by byte so no second line scan is necessary.
async fn line_prefix(
    reader: &mut Reader<'_>, selector: &Selector, range: CanonicalByteRange, budget: usize,
) -> Result<Option<Row>, String> {
    let limit = range.start + range.len().min(budget as u64);
    let body = reader.body(CanonicalByteRange::new(range.start, limit)).await?;
    let len = match memchr::memrchr(b'\n', &body) {
        Some(last) => last + 1,
        None => match std::str::from_utf8(&body) {
            Ok(_) => body.len(),
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            Err(_) => return Err("live line prefix changed".into()),
        },
    };
    if len == 0 { return Ok(None); }
    let end = range.start + len as u64;
    let mut row = successful_exact_selector_result(
        selector.clone(), CanonicalByteRange::new(range.start, end), Vec::new(), &body[..len],
    );
    row.complete = false;
    row.continuation = Some(bytes(CanonicalByteRange::new(end, range.end)));
    Ok(Some(row))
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

/// A copy of a response that fits, with the bytes around matches whose lines did not.
/// `None` when it has no such match or the file can no longer be read.
async fn with_excerpts(reader: &mut Reader<'_>, output: &Value, remaining: usize) -> Option<Value> {
    let mut budget = EXCERPT_BYTES.min(remaining as u64);
    let mut extended = None;
    for (i, row) in output["results"].as_array()?.iter().enumerate() {
        let mut excerpts = Vec::new();
        for window in excerpt_windows(&row["value"], &mut budget) {
            let body = reader.body(window).await.ok()?;
            let range = whole_characters(window, &body);
            let text = std::str::from_utf8(
                &body[(range.start - window.start) as usize..(range.end - window.start) as usize],
            ).ok()?;
            excerpts.push(json!({"selector":bytes(range), "canonical_range":range,
                "exact_bytes":text.len(), "text":text}));
        }
        if !excerpts.is_empty() {
            let row = &mut extended.get_or_insert_with(|| output.clone())["results"][i];
            push_excerpts(&mut row["value"], excerpts);
            row["message"] = json!(EXCERPTS_ONLY);
        }
    }
    extended
}

fn search_not_scanned() -> String {
    format!(
        "Search not scanned within the {} MiB aggregate limit. Pass this row's continuation alone to read_file with the returned path.",
        super::scan::SCAN_BYTES / (1024 * 1024),
    )
}

fn aggregate_omitted(selector: &Selector, continuation: Option<Selector>) -> Row {
    let mut row = Row::state(selector.clone(), Status::AggregateOmitted);
    row.continuation = continuation;
    row
}

fn refused(selector: &FileSelector, message: &str) -> Value {
    json!({"selector":selector, "status":Status::Invalid, "complete":false, "message":message})
}

const LIVE_BYTE_RANGE_FORM: &str = "byte ranges require start within file and end > start";
const LIVE_SELECTION_OVER_BUDGET: &str =
    "Live selection exceeds delivery capacity. Pass range_recovery.arguments to read_file for byte extents; for other omitted rows, pass continuation alone with the returned path. If a search still does not fit alone, page the same query with a smaller max_results.";
const LIVE_METADATA_OVER_BUDGET: &str = "live selector metadata exceeds delivery capacity; split the batch";

const SELECTOR_NEEDS_SNAPSHOT: &str =
    "This selector needs a snapshot (at most 8 MiB). A larger file takes bytes, lines, tail, structured and literal search without enclosing items.";

const STRUCTURED_OVER_SCAN: &str = "structured rows are read from files of at most 512 MiB; use query_structured with a filter";

/// The same rows that a snapshot would give, read in one pass.
async fn structured_rows(reader: &mut Reader<'_>, selector: &Selector, size: u64, budget: usize) -> Result<Value, String> {
    if size > super::scan::SCAN_BYTES {
        return Ok(json!(Row { message: Some(STRUCTURED_OVER_SCAN.into()), ..Row::state(selector.clone(), Status::Invalid) }));
    }
    let path = reader.path.to_abs_path().map_err(|error| error.to_string())?;
    let (wanted, token) = (selector.clone(), reader.cancellation_token.clone());
    let (row, prefix) = tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(path.as_path()).map_err(|error| format!("unable to read rows: {error}"))?;
        let mut source = super::scan::Hashed::new(std::io::Read::take(file, size));
        let row = crate::structured::select_cancellable(
            std::io::BufReader::new(&mut source), wanted, true, Some(&token),
            |widest| budget.saturating_sub(json!(widest).to_string().len()),
        );
        Ok::<_, String>((row, source.finish()))
    }).await.map_err(|error| error.to_string())??;
    reader.settle_prefix(size, prefix).await?;
    Ok(json!(row))
}

pub(super) async fn select(
    reader: &mut Reader<'_>, selectors: &[FileSelector], args: &mut RangeReadOptions<'_>,
) -> Result<Value, String> {
    let first = reader.read(0, FILE_RANGE_MAX_BYTES).await?;
    let size = reader.size.ok_or("missing live file size")?;
    let index = Index::scan(reader, selectors, size, first, args.line_scan.as_deref_mut()).await?;
    let revision = reader.revision.as_deref().ok_or("missing live file revision")?;
    let mut output = super::live_output(reader.path, revision, size);
    if index.refusal.is_some() && size != 0 {
        output["binary_recovery"] = super::binary_recovery(reader.path, 0, size, Some(revision));
    }
    if index.lines > 0 && index.refusal.is_none() {
        output["total_lines"] = json!(index.lines);
    }
    // Reserve space for JSON escaping, match coordinates and continuation metadata.
    let mut remaining = if args.delivery_fits.is_some() { args.max_bytes } else {
        MAX_SERIALIZED_RANGE_BYTES / 3
    };
    let mut raw = args.max_bytes;
    let mut results = Vec::new();
    let mut first_oversize = None;
    for (i, request) in selectors.iter().enumerate() {
        let mut row = match request {
            FileSelector::Exact(s @ Selector::Bytes { start, end }) => {
                if end <= start || *start > size {
                    refused(request, LIVE_BYTE_RANGE_FORM)
                } else if *start < size && raw.min(remaining) == 0 {
                    json!(aggregate_omitted(s, Some(s.clone())))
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
                match tail_window(s, budget) {
                    Err(message) => refused(request, &message),
                    Ok(tail) => {
                        let start = size.saturating_sub(tail.read_limit() as u64);
                        let body = reader.body(CanonicalByteRange::new(start, size)).await?;
                        let row = tail_selector_result(tail, &body, size);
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
            FileSelector::Exact(s @ Selector::Structured { .. }) => {
                let row = structured_rows(reader, s, size, remaining).await?;
                remaining = remaining.saturating_sub(row.to_string().len());
                row
            }
            _ if !super::supports_live_text(request) => refused(request,
                SELECTOR_NEEDS_SNAPSHOT),
            _ if index.refusal.is_some() => refused(request, index.refusal.as_deref().unwrap_or_default()),
            FileSelector::Exact(s @ Selector::Lines { start, end }) => {
                match index.range(*start, *end, size) {
                    None => refused(request, "invalid line range or start past EOF"),
                    Some(range) if range.len() > remaining as u64 => {
                        first_oversize.get_or_insert((i, s, range));
                        json!(too_large(s, range))
                    }
                    Some(range) => {
                        let body = reader.body(range).await?;
                        remaining -= body.len();
                        json!(successful_exact_selector_result(s.clone(), range, Vec::new(), &body))
                    }
                }
            }
            FileSelector::Exact(s @ Selector::Search { .. }) => match index.searches.get(&i) {
                Some(Err(message)) => refused(request, message),
                Some(Ok(hits)) => json!(search(reader, size, &index, s, hits, &mut remaining).await?),
                None => {
                    // The index retains invalid diagnostics, so only a valid
                    // search skipped by the aggregate scan limit reaches here.
                    let mut row = aggregate_omitted(s, Some(s.clone()));
                    row.message = Some(search_not_scanned());
                    json!(row)
                }
            },
            _ => unreachable!("live selector classification"),
        };
        row["selector_index"] = json!(i);
        results.push(row);
    }
    if remaining != 0 && let Some((i, selector, range)) = first_oversize
        && let Some(row) = line_prefix(reader, selector, range, remaining).await?
    {
        results[i] = json!(row);
        results[i]["selector_index"] = json!(i);
    }
    if reader.cancellation_token.is_cancelled() {
        return Err(super::READ_FILE_CANCELLED.into());
    }
    reader.settle().await?;
    let update_status = |output: &mut Value| {
        let rows = output["results"].as_array().map(Vec::as_slice).unwrap_or_default();
        let complete = rows.iter().all(Row::is_complete_row);
        let any = rows.iter().any(|row| Row::row_status(row) == Some(Status::Ok));
        // One exact suffix per line or raw selector, in request order. Search
        // cursors advance matches, not context; keep them on their own rows.
        let pending = rows.iter().filter_map(|row| row.get("continuation"))
            .filter(|next| next["kind"] == "bytes").cloned().collect();
        output["file_complete"] = json!(super::live_file_complete(output, size));
        super::set_recovery(output, pending, None);
        output["complete"] = json!(complete);
        output["delivered_selection_complete"] = json!(complete);
        output["selection_status"] = json!(crate::selector::selection_status_from_outcomes(
            complete, any, complete,
        ));
    };
    output["results"] = Value::Array(results);
    if output["binary_recovery"].is_array() {
        output["binary_recovery"] = super::binary_recovery(reader.path, 0, size, reader.revision.as_deref());
    }
    super::bind_settled(&mut output, reader);
    update_status(&mut output);
    if args.fits(&output) {
        let extended = with_excerpts(reader, &output, remaining).await.filter(|extended| args.fits(extended));
        return Ok(extended.unwrap_or(output));
    }

    output["delivery_note"] = if reader.grown_to().is_some() {
        json!(format!("{} {LIVE_SELECTION_OVER_BUDGET}", super::GREW_WHILE_READ_NOTE))
    } else {
        json!(LIVE_SELECTION_OVER_BUDGET)
    };
    for (i, request) in selectors.iter().enumerate().rev() {
        let row = &mut output["results"][i];
        if Row::row_status(row).is_some_and(Status::is_resumable) {
            let FileSelector::Exact(selector) = request else { unreachable!("resumable live selector") };
            // Dropping delivered data restores the original selector or the
            // entire resolved line extent, never its former suffix/match cursor.
            let next = match selector {
                Selector::Lines { start, end } => index.range(*start, *end, size).map(bytes),
                Selector::Bytes { .. } | Selector::Search { .. } | Selector::Structured { .. } => Some(selector.clone()),
                _ if selectors.len() > 1 => Some(selector.clone()),
                _ => None,
            };
            *row = json!(aggregate_omitted(selector, next));
            row["selector_index"] = json!(i);
        } else if let Some(fields) = row.as_object_mut() {
            // Bound the diagnostic without making a refusal look resumable.
            fields.remove("message");
        }
        update_status(&mut output);
        if args.fits(&output) { return Ok(output); }
    }
    Err(LIVE_METADATA_OVER_BUDGET.into())
}
