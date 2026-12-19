use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use base64::Engine as _;
use tokio_util::sync::CancellationToken;

use super::{ToolOutputArtifactId, ToolOutputSelector};
use crate::selector::exact::{tail_selector_result, tail_window_limit};

mod line_index;

use line_index::{CommandLogReader, LineCheckpointStride, check_read_cancellation, lookup_command_log_index,
    open_command_log, position_command_jsonl_reader, retain_command_log_index};

// Mirror only the no-I/O argument contract of structured::select. A skipped
// selector cannot validate content, filters against rows, or JSON root shape.
fn omitted_structured_argument_error(selector: &ToolOutputSelector) -> Option<&'static str> {
    let ToolOutputSelector::Structured {
        format, fields, filters, start_row, end_row, max_rows, pointer, ..
    } = selector else { unreachable!("structured selector owner"); };
    let valid_pointer = |pointer: &str| {
        (pointer.is_empty() || pointer.starts_with('/'))
            && !pointer.split('~').skip(1).any(|part| !part.starts_with(['0', '1']))
    };
    (*start_row == 0
        || end_row.is_some_and(|end| end < *start_row)
        || !(1..=super::structured::MAX_ROWS).contains(max_rows)
        || fields.len() > 64 || filters.len() > 64
        || !valid_pointer(pointer)
        || fields.iter().any(|field| !valid_pointer(field))
        || filters.iter().any(|filter| {
            use super::structured::Operator::{Exists, Missing};
            !valid_pointer(&filter.pointer)
                || (matches!(filter.op, Exists | Missing) != filter.value.is_none())
        })
        || (*format != super::structured::Format::Json && !pointer.is_empty()))
        .then_some("structured requires 1-based start_row <= end_row, max_rows 1..1000, at most 64 fields/filters, RFC 6901 pointers, and a value for every filter except exists/missing; pointer is JSON-only")
}

#[cfg(windows)]
fn pin_finished_command_log(path: &Path) -> Result<File, super::ReadToolOutputError> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};
    OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE).open(path)
        .map_err(|error| {
            if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) {
                super::ReadToolOutputError::StillWriting
            } else {
                super::ReadToolOutputError::Io(error.to_string())
            }
        })
}

#[cfg(not(windows))]
fn pin_finished_command_log(path: &Path) -> Result<File, super::ReadToolOutputError> {
    let (file, _) = super::open_regular_artifact(path)?;
    file.try_lock_shared().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => super::ReadToolOutputError::StillWriting,
        std::fs::TryLockError::Error(error) => super::ReadToolOutputError::Io(error.to_string()),
    })?;
    Ok(file)
}

/// Return None for an old/indexed artifact so its existing recovery owner handles it.
/// Reads are thread-confined, bounded-memory and never mutate saved logs.
pub async fn read_command_log(
    home: &Path, thread_id: &str, artifact_id: &str,
    selectors: &[ToolOutputSelector], max_bytes: usize,
) -> Result<Option<serde_json::Value>, super::ReadToolOutputError> {
    read_command_log_cancellable(home, thread_id, artifact_id, selectors, max_bytes, None).await
}

pub async fn read_command_log_cancellable(
    home: &Path, thread_id: &str, artifact_id: &str,
    selectors: &[ToolOutputSelector], max_bytes: usize,
    cancellation: Option<&CancellationToken>,
) -> Result<Option<serde_json::Value>, super::ReadToolOutputError> {
    read_command_log_with_limits(home, thread_id, artifact_id, selectors, max_bytes, max_bytes, cancellation).await
}

/// Search metadata shares the delivery envelope, not the source-byte quota.
pub async fn read_command_log_with_limits(
    home: &Path, thread_id: &str, artifact_id: &str,
    selectors: &[ToolOutputSelector], max_bytes: usize, wire_bytes: usize,
    cancellation: Option<&CancellationToken>,
) -> Result<Option<serde_json::Value>, super::ReadToolOutputError> {
    let id = artifact_id.parse::<ToolOutputArtifactId>()
        .map_err(|_| super::ReadToolOutputError::InvalidArtifactId)?;
    if id.to_string() != artifact_id { return Err(super::ReadToolOutputError::InvalidArtifactId); }
    let cancellation = cancellation.cloned();
    let path = home.join("command-output").join(thread_id).join(format!("{id}.log"));
    let selectors = selectors.to_vec();
    let artifact_id = artifact_id.to_owned();
    tokio::task::spawn_blocking(move || {
        let cancellation = cancellation.as_ref();
        let io_error = |error: std::io::Error| super::ReadToolOutputError::Io(error.to_string());
        let check_cancelled = || check_read_cancellation(cancellation).map_err(io_error);
        check_cancelled()?;
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(super::ReadToolOutputError::Io(error.to_string())),
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(super::ReadToolOutputError::Io("command log is not a regular file".into()));
        }
        let status_path = path.with_extension("status");
        let (status_file, _) = match super::open_regular_artifact(&status_path) {
            Ok(status) => status,
            Err(super::ReadToolOutputError::Expired) => {
                let _pin = pin_finished_command_log(&path)?;
                // The writer may have completed between the first read and
                // the pin. Do not pronounce status missing without a reread.
                super::open_regular_artifact(&status_path).map_err(|error| {
                    if matches!(error, super::ReadToolOutputError::Expired) {
                        super::ReadToolOutputError::Io(
                            "command log is present but terminal capture status is unavailable"
                                .into(),
                        )
                    } else { error }
                })?
            }
            Err(error) => return Err(error),
        };
        let mut status = Vec::new();
        status_file.take(4097).read_to_end(&mut status)
            .map_err(|error| super::ReadToolOutputError::Io(error.to_string()))?;
        if status.len() > 4096 {
            return Err(super::ReadToolOutputError::Io("command status exceeds its byte limit".into()));
        }
        let status: serde_json::Value = serde_json::from_slice(&status)
            .map_err(|error| super::ReadToolOutputError::Io(error.to_string()))?;
        // This checksum is a producer claim, not verification of selected bytes.
        // Without a well-formed identity or with a recorded gap, completeness
        // cannot be established even when the requested bytes are available.
        let claimed_sha256 = status["sha256"].as_str().filter(|sha256| {
            status["bytes"].as_u64() == Some(metadata.len())
                && sha256.len() == 64
                && sha256.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        });
        let capture_complete = status["complete"] == true
            && claimed_sha256.is_some()
            && status["ceiling"].is_null();
        // A log that stopped at its ceiling ends mid-stream; every read says so.
        let ceiling = status["ceiling"].as_object().map(|gap| {
            let omitted = gap.get("omitted_bytes").and_then(serde_json::Value::as_u64).unwrap_or(0);
            let exact = gap.get("other_loss") == Some(&serde_json::Value::Bool(false));
            (omitted, format!(
                "capture stopped at the per-command log ceiling; {}{omitted} later producer bytes were not captured",
                if exact { "" } else { "at least " },
            ), gap.get("limit_bytes").and_then(serde_json::Value::as_u64))
        });
        let mut remaining = max_bytes;
        let mut search_wire_remaining = wire_bytes;
        let mut results = Vec::new();
        // Selector-local errors must not discard independent retained evidence.
        // Reuse the snapshot owner's invalid-result contract for command logs.
        let invalid = |selector: &ToolOutputSelector, message: String| {
            serde_json::to_value(super::invalid_selector_result(selector.clone(), message))
                .map_err(|error| super::ReadToolOutputError::Io(error.to_string()))
        };
        let omitted = |selector: &ToolOutputSelector| {
            serde_json::to_value(super::ToolOutputSelectorResult::state(
                selector.clone(), super::ToolOutputSelectorStatus::AggregateOmitted,
            )).map_err(|error| super::ReadToolOutputError::Io(error.to_string()))
        };
        let mut ranges = Vec::with_capacity(selectors.len());
        let mut byte_ranges = Vec::new();
        let mut search_snapshot = None;
        for selector in &selectors {
            check_cancelled()?;
            if matches!(selector, ToolOutputSelector::Tail { .. }) {
                let mut selected = match tail_window_limit(selector, remaining) {
                    Err(message) => super::invalid_selector_result(selector.clone(), message),
                    Ok(_) if remaining == 0 => super::ToolOutputSelectorResult::state(
                        selector.clone(), super::ToolOutputSelectorStatus::AggregateOmitted,
                    ),
                    Ok(limit) => {
                        let (mut file, _identity) = open_command_log(&path)
                            .map_err(|error| super::ReadToolOutputError::Io(error.to_string()))?;
                        let length = file.metadata()
                            .map_err(|error| super::ReadToolOutputError::Io(error.to_string()))?.len();
                        if length != metadata.len() {
                            return Err(super::ReadToolOutputError::Io("command log changed during tail read".into()));
                        }
                        let count = length.min(limit as u64) as usize;
                        file.seek(SeekFrom::Start(length - count as u64))
                            .map_err(|error| super::ReadToolOutputError::Io(error.to_string()))?;
                        let mut window = vec![0; count];
                        CommandLogReader { file, cancellation }.read_exact(&mut window).map_err(io_error)?;
                        tail_selector_result(selector.clone(), &window, length, remaining)
                    }
                };
                if let Some((_, note, _)) = &ceiling
                    && selected.status == super::ToolOutputSelectorStatus::Ok
                    && selected.message.is_none()
                {
                    selected.message = Some(format!(
                        "This tail ends the retained prefix, not the command's output: {note}."
                    ));
                }
                remaining = remaining.saturating_sub(super::recovery_source_charge(&selected) as usize);
                results.push(serde_json::to_value(selected)
                    .map_err(|error| super::ReadToolOutputError::Io(error.to_string()))?);
                continue;
            }
            if selector.is_search() {
                // The shared selector enforces the smaller regex verification
                // budget after literal candidate discovery on the retained bytes.
                let limit = super::MAX_RAW_OUTPUT_ARTIFACT_BYTES;
                let selected = if metadata.len() > limit as u64 {
                    super::invalid_selector_result(selector.clone(), match &ceiling {
                        // The ceiling hint owns what a narrower rerun may do.
                        Some(_) => format!(
                            "search is limited to {limit} retained bytes; use exact byte/line selections of this artifact's retained prefix. {}",
                            super::COMMAND_LOG_CEILING_RECOVERY_HINT
                        ),
                        None => format!(
                            "search is limited to {limit} retained bytes; use exact byte/line selections of this artifact, never rerun its producer"
                        ),
                    })
                } else if remaining == 0 {
                    match super::search_argument_error(selector, metadata.len()) {
                        Some(message) => super::invalid_selector_result(selector.clone(), message),
                        None => super::ToolOutputSelectorResult::state(
                            selector.clone(), super::ToolOutputSelectorStatus::AggregateOmitted,
                        ),
                    }
                } else {
                    if search_snapshot.is_none() {
                        let (file, _identity) = open_command_log(&path)
                            .map_err(|error| super::ReadToolOutputError::Io(error.to_string()))?;
                        let mut bytes = Vec::new();
                        CommandLogReader { file, cancellation }
                            .take(super::MAX_RAW_OUTPUT_ARTIFACT_BYTES as u64 + 1)
                            .read_to_end(&mut bytes).map_err(io_error)?;
                        check_cancelled()?;
                        if bytes.len() as u64 != metadata.len() {
                            return Err(super::ReadToolOutputError::Io("command log changed during search".into()));
                        }
                        search_snapshot = Some(super::CommandSearchSnapshot::new(
                            bytes, capture_complete,
                        ));
                    }
                    let snapshot = search_snapshot.as_ref().ok_or_else(|| {
                        super::ReadToolOutputError::Io("command log search snapshot unavailable".into())
                    })?;
                    snapshot.select_cancellable(selector.clone(), search_wire_remaining, remaining, cancellation)
                };
                check_cancelled()?;
                let bytes = serde_json::to_vec(&selected)
                    .map_err(|error| super::ReadToolOutputError::Io(error.to_string()))?;
                search_wire_remaining = search_wire_remaining.saturating_sub(bytes.len());
                remaining = remaining.saturating_sub(super::recovery_source_charge(&selected) as usize);
                results.push(serde_json::to_value(selected)
                    .map_err(|error| super::ReadToolOutputError::Io(error.to_string()))?);
                continue;
            }
            if matches!(selector, ToolOutputSelector::Structured { .. }) {
                if remaining == 0 {
                    results.push(match omitted_structured_argument_error(selector) {
                        Some(message) => invalid(selector, message.into())?,
                        None => omitted(selector)?,
                    });
                    continue;
                }
                let capacity = |frame: &super::ToolOutputSelectorResult| {
                    frame.value.as_ref().map_or(remaining, |value| serde_json::to_vec(value)
                        .map_or(0, |bytes| remaining.saturating_sub(bytes.len())))
                };
                let mut selected = if matches!(selector, ToolOutputSelector::Structured {
                    format: super::structured::Format::Jsonl, ..
                }) {
                    let (file, observed) = open_command_log(&path).map_err(io_error)?;
                    if let Some(identity) = observed {
                        if identity.bytes != metadata.len() {
                            return Err(super::ReadToolOutputError::Io(
                                "command log changed during structured recovery".into(),
                            ));
                        }
                        let mut line_index = lookup_command_log_index(&identity);
                        let page = super::structured::select_positioned_jsonl(
                            selector.clone(), capture_complete, cancellation, capacity,
                            |start_row| position_command_jsonl_reader(
                                file, cancellation, start_row, identity.bytes, &mut line_index,
                            ).map_err(|error| format!("row read failed: {error}")),
                        );
                        check_cancelled()?;
                        retain_command_log_index(identity, line_index);
                        page
                    } else {
                        super::structured::select_cancellable(
                            BufReader::new(CommandLogReader { file, cancellation }), selector.clone(),
                            capture_complete, cancellation, capacity,
                        )
                    }
                } else {
                    let file = File::open(&path).map_err(io_error)?;
                    super::structured::select_cancellable(
                        BufReader::new(CommandLogReader { file, cancellation }), selector.clone(),
                        capture_complete, cancellation, capacity,
                    )
                };
                check_cancelled()?;
                // Like the snapshot owner, charge only a delivered (ok) page.
                let charge = super::recovery_source_charge(&selected) as usize;
                if charge > remaining {
                    selected.status = super::ToolOutputSelectorStatus::SelectorTooLarge;
                    selected.complete = false;
                    selected.value = None;
                    selected.continuation = None;
                    selected.message = Some("Structured page exceeds remaining max_bytes; request separately with more space.".into());
                } else {
                    remaining -= charge;
                }
                results.push(serde_json::to_value(selected)
                    .map_err(|error| super::ReadToolOutputError::Io(error.to_string()))?);
                continue;
            }
            if let ToolOutputSelector::Bytes { start, end } = selector {
                if start > end || *start > metadata.len() {
                    results.push(invalid(selector, format!(
                        "byte range must be within retained bytes 0..{}", metadata.len()
                    ))?);
                    continue;
                }
                // Match the indexed artifact owner: an oversized upper bound
                // reads the available tail; a start beyond EOF stays invalid.
                byte_ranges.push((*start, (*end).min(metadata.len())));
                continue;
            }
            let ToolOutputSelector::Lines { start, end } = selector else {
                results.push(invalid(selector,
                    "Command logs support bytes, lines, tail, search and structured selectors; source snapshots retain sections and JSON pointers. Preserve this artifact_id and do not rerun its producer.".into())?);
                continue;
            };
            if *start == 0 || end < start {
                results.push(invalid(selector, "expected 1-based start <= end".into())?);
                continue;
            }
            if *start as u64 > metadata.len().max(1) {
                results.push(invalid(selector, "line range starts beyond the retained log".into())?);
                continue;
            }
            ranges.push((*start, *end));
        }
        let (mut reader, identity) = if remaining == 0 || (ranges.is_empty() && byte_ranges.is_empty()) {
            (None, None)
        } else {
            let (file, identity) = if ranges.is_empty() {
                let (file, len) = super::open_regular_artifact(&path)?;
                if len != metadata.len() {
                    return Err(super::ReadToolOutputError::Io(
                        "command log changed during byte read".into(),
                    ));
                }
                (file, None)
            } else {
                open_command_log(&path).map_err(io_error)?
            };
            (Some(BufReader::new(CommandLogReader { file, cancellation })), identity)
        };
        let mut line_index = identity.as_ref().map(lookup_command_log_index).unwrap_or_default();
        let mut stride = identity.as_ref().map(|identity| LineCheckpointStride::new(identity.bytes));
        let mut scanned_line = 1usize;
        let mut offset = 0u64;
        ranges.sort_unstable();
        let mut pending = ranges.as_slice();
        // Merge adjacent/overlapping requests as before, but don't validate or
        // scan a later independent group until it can deliver source bytes.
        while let Some(&(start, first_end)) = pending.first() {
            if remaining == 0 {
                for &(start, end) in pending {
                    results.push(omitted(&ToolOutputSelector::Lines { start, end })?);
                }
                break;
            }
            let reader = reader.as_mut().ok_or_else(|| {
                super::ReadToolOutputError::Io("command log reader unavailable".into())
            })?;
            let mut end = first_end;
            let mut valid_start = None;
            let mut consumed = 0;
            reader.seek(SeekFrom::Start(offset)).map_err(io_error)?;
            if let Some(stride) = &mut stride { stride.resume(offset); }
            for &(candidate, candidate_end) in pending {
                if candidate > end.saturating_add(1) { break; }
                consumed += 1;
                let (known_line, known_offset) = line_index.before(candidate);
                if known_line > scanned_line {
                    (scanned_line, offset) = (known_line, known_offset);
                    reader.seek(SeekFrom::Start(offset)).map_err(io_error)?;
                    if let Some(stride) = &mut stride { stride.resume(offset); }
                }
                while scanned_line < candidate {
                    let available = reader.fill_buf().map_err(io_error)?;
                    if available.is_empty() { break; }
                    let newline = available.iter().position(|byte| *byte == b'\n');
                    let count = newline.map_or(available.len(), |index| index + 1);
                    reader.consume(count);
                    offset += count as u64;
                    if newline.is_some() {
                        scanned_line += 1;
                        if let Some(stride) = &mut stride { stride.record(scanned_line, offset, &mut line_index); }
                    }
                }
                // A final newline reaches a boundary, not another line. Keep
                // line one selectable even for an empty log.
                if scanned_line == candidate
                    && (candidate == 1 || !reader.fill_buf().map_err(io_error)?.is_empty())
                {
                    valid_start.get_or_insert(offset);
                    end = end.max(candidate_end);
                    line_index.record(scanned_line, offset);
                } else {
                    results.push(invalid(
                        &ToolOutputSelector::Lines { start: candidate, end: candidate_end },
                        "line range starts beyond the retained log".into(),
                    )?);
                }
            }
            pending = &pending[consumed..];
            let Some(position) = valid_start else { continue; };
            reader.seek(SeekFrom::Start(position)).map_err(io_error)?;
            let mut line = start;
            let mut selection = Vec::new();
            let mut complete = true;
            let mut next_line = None;
            let mut next_bytes = None;
            let mut error = None;
            let mut indexed_end = None;
            while line <= end {
                let mut bytes = Vec::new();
                let count = Read::by_ref(reader).take(remaining.saturating_add(1) as u64)
                    .read_until(b'\n', &mut bytes)
                    .map_err(|error| super::ReadToolOutputError::Io(error.to_string()))?;
                if count == 0 { break; }
                if count > remaining {
                    line_index.record(line, position + selection.len() as u64);
                    if selection.is_empty() && remaining == max_bytes {
                        // Find the whole unconsumed selection's exact byte extent
                        // without buffering it, including later requested lines.
                        // read_file cannot recover oversized or non-UTF-8 logs.
                        let start = position;
                        let mut byte_end = start + count as u64;
                        let mut lines_left = end - line + 1;
                        let mut line_at_end = line;
                        if let Some(stride) = &mut stride { stride.resume(start); }
                        if bytes.last() == Some(&b'\n') {
                            lines_left -= 1;
                            line_at_end = line_at_end.saturating_add(1);
                            if let Some(stride) = &mut stride { stride.record(line_at_end, byte_end, &mut line_index); }
                        }
                        while lines_left > 0 {
                            let available = reader.fill_buf().map_err(io_error)?;
                            if available.is_empty() { break; }
                            let newline = available.iter().position(|byte| *byte == b'\n');
                            let count = newline.map_or(available.len(), |index| index + 1);
                            reader.consume(count);
                            byte_end += count as u64;
                            if newline.is_some() {
                                lines_left -= 1;
                                line_at_end = line_at_end.saturating_add(1);
                                if let Some(stride) = &mut stride { stride.record(line_at_end, byte_end, &mut line_index); }
                            }
                        }
                        next_bytes = Some((start, byte_end));
                        error = Some(format!(
                            "Line {line} cannot fit this whole-line response ({max_bytes} source bytes). Recover the remaining requested lines with read_tool_output using the returned byte continuation."
                        ));
                    } else {
                        next_line = Some(line);
                    }
                    complete = false;
                    break;
                }
                remaining -= count;
                let newline = bytes.last() == Some(&b'\n');
                selection.extend_from_slice(&bytes);
                line += 1;
                if newline { indexed_end = Some((line, position + selection.len() as u64)); }
            }
            if let Some((line, offset)) = indexed_end { line_index.record(line, offset); }
            let mut item = serde_json::json!({
                "selector":{"kind":"lines","start":start,"end":end},
                "exact_bytes":selection.len(),
                "status":if error.is_some() { "selector_too_large" } else { "ok" }, "complete":complete,
            });
            item["canonical_range"] = serde_json::json!({"start":position,"end":position + selection.len() as u64});
            if let Some(error) = error { item["message"] = error.into(); }
            match String::from_utf8(selection) {
                Ok(text) => item["text"] = text.into(),
                Err(error) => item["data_base64"] =
                    base64::engine::general_purpose::STANDARD.encode(error.into_bytes()).into(),
            }
            if let Some(start) = next_line {
                item["continuation"] = serde_json::json!({"kind":"lines","start":start,"end":end});
            }
            if let Some((start, end)) = next_bytes {
                item["continuation"] = serde_json::json!({"kind":"bytes","start":start,"end":end});
            }
            results.push(item);
        }
        let normalized_bytes = super::normalize_byte_ranges_with_fit(byte_ranges, |_, _| true);
        for (start, end) in normalized_bytes {
            if remaining == 0 && start < end {
                results.push(omitted(&ToolOutputSelector::Bytes { start, end })?);
                continue;
            }
            let count = (end - start).min(remaining as u64) as usize;
            let mut bytes = vec![0; count];
            if count != 0 {
                let reader = reader.as_mut().ok_or_else(|| {
                    super::ReadToolOutputError::Io("command log reader unavailable".into())
                })?;
                reader.seek(SeekFrom::Start(start)).map_err(io_error)?;
                reader.read_exact(&mut bytes).map_err(io_error)?;
            }
            remaining -= count;
            let delivered_end = start + count as u64;
            let mut item = serde_json::json!({
                "selector":{"kind":"bytes","start":start,"end":end},
                "status":"ok", "complete":delivered_end == end,
                "canonical_range":{"start":start,"end":delivered_end},
                "exact_bytes":count,
            });
            match String::from_utf8(bytes) {
                Ok(text) => item["text"] = text.into(),
                Err(error) => item["data_base64"] =
                    base64::engine::general_purpose::STANDARD.encode(error.into_bytes()).into(),
            }
            if delivered_end < end {
                item["continuation"] = serde_json::json!({"kind":"bytes","start":delivered_end,"end":end});
            }
            results.push(item);
        }
        results.sort_by_key(|result| result["canonical_range"]["start"].as_u64().unwrap_or(u64::MAX));
        // With other loss recorded the omitted count is a lower bound; tail
        // results already say so, give every other delivered result the same.
        if let Some((_, note, _)) = &ceiling
            && status["ceiling"]["other_loss"] != false
        {
            for result in &mut results {
                if result["status"] == "ok" && result["message"].is_null() {
                    result["message"] = format!(
                        "This log is the retained prefix of the command's output: {note}; any unavailable_ranges end is a lower bound."
                    ).into();
                }
            }
        }
        check_cancelled()?;
        if let Some(identity) = identity { retain_command_log_index(identity, line_index); }
        let mut response = serde_json::json!({
            "artifact_id":artifact_id,
            "canonical_sha256":claimed_sha256,
            "canonical_bytes":metadata.len(),
            "historical_authenticity":"unverified",
            "complete":results.iter().all(|r| r["complete"] == true),
            "delivered_selection_complete":results.iter().all(|r| r["complete"] == true),
            "retained_bytes":metadata.len(),
            "retained_artifact_complete":capture_complete,
            "results":results,
        });
        // Bytes the sink received directly after a full retained prefix and did
        // not store; with other loss recorded this is a lower bound. These are
        // producer-stream offsets past canonical_bytes (the retained length),
        // unlike snapshot ranges, which lie within [0, canonical_bytes).
        if let Some((omitted, _, limit)) = ceiling
            && omitted > 0
            && limit == Some(metadata.len())
        {
            response["unavailable_ranges"] = serde_json::json!([
                {"start": metadata.len(), "end": metadata.len().saturating_add(omitted)}
            ]);
        }
        Ok(Some(response))
    }).await.map_err(|error| super::ReadToolOutputError::Io(error.to_string()))?
}
