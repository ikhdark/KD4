//! Owns the whole-line ranges of a command log.

use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;

use base64::Engine as _;

use super::io_error;
use super::line_index::CommandLogIdentity;
use super::line_index::CommandLogLineIndex;
use super::line_index::CommandLogReader;
use super::line_index::LineCheckpointStride;
use super::line_index::lookup_command_log_index;
use super::reader_unavailable;
use super::undelivered_rows::line_past_end;
use super::undelivered_rows::omitted;
use crate::ToolOutputSelector;
use crate::ToolOutputSelectorStatus;

fn line_exceeds_response(line: impl std::fmt::Display, max_bytes: impl std::fmt::Display) -> String {
    format!("Line {line} cannot fit this whole-line response ({max_bytes} source bytes). Recover the remaining requested lines with read_tool_output using the returned byte continuation.")
}

/// Return the line boundaries seen. The caller caches them only for a read
/// that was not cancelled.
pub(super) fn deliver_lines(
    mut ranges: Vec<(usize, usize)>,
    reader: &mut Option<BufReader<CommandLogReader<'_>>>,
    identity: Option<&CommandLogIdentity>,
    max_bytes: usize,
    remaining: &mut usize,
    results: &mut Vec<serde_json::Value>,
) -> Result<CommandLogLineIndex, crate::ReadToolOutputError> {
    let mut line_index = identity.map(lookup_command_log_index).unwrap_or_default();
    let mut stride = identity.map(|identity| LineCheckpointStride::new(identity.bytes));
    let mut scanned_line = 1usize;
    let mut offset = 0u64;
    ranges.sort_unstable();
    let mut pending = ranges.as_slice();
    // Merge adjacent/overlapping requests as before, but don't validate or
    // scan a later independent group until it can deliver source bytes.
    while let Some(&(start, first_end)) = pending.first() {
        if *remaining == 0 {
            for &(start, end) in pending {
                results.push(omitted(&ToolOutputSelector::Lines { start, end })?);
            }
            break;
        }
        let reader = reader.as_mut().ok_or_else(reader_unavailable)?;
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
                let newline = memchr::memchr(b'\n', available);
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
                results.push(line_past_end(&ToolOutputSelector::Lines {
                    start: candidate, end: candidate_end,
                })?);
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
            let before = selection.len();
            let count = Read::by_ref(reader).take(remaining.saturating_add(1) as u64)
                .read_until(b'\n', &mut selection)
                .map_err(|error| crate::ReadToolOutputError::Io(error.to_string()))?;
            if count == 0 { break; }
            let newline = selection.last() == Some(&b'\n');
            if count > *remaining {
                // Keep only whole lines; the extra byte is a budget probe.
                selection.truncate(before);
                line_index.record(line, position + selection.len() as u64);
                if selection.is_empty() && *remaining == max_bytes {
                    // Find the whole unconsumed selection's exact byte extent
                    // without buffering it, including later requested lines.
                    // read_file cannot recover oversized or non-UTF-8 logs.
                    let start = position;
                    let mut byte_end = start + count as u64;
                    let mut lines_left = end - line + 1;
                    let mut line_at_end = line;
                    if let Some(stride) = &mut stride { stride.resume(start); }
                    if newline {
                        lines_left -= 1;
                        line_at_end = line_at_end.saturating_add(1);
                        if let Some(stride) = &mut stride { stride.record(line_at_end, byte_end, &mut line_index); }
                    }
                    while lines_left > 0 {
                        let available = reader.fill_buf().map_err(io_error)?;
                        if available.is_empty() { break; }
                        let newline = memchr::memchr(b'\n', available);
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
                    error = Some(line_exceeds_response(line, max_bytes));
                } else {
                    next_line = Some(line);
                }
                complete = false;
                break;
            }
            *remaining -= count;
            line += 1;
            if newline { indexed_end = Some((line, position + selection.len() as u64)); }
        }
        if let Some((line, offset)) = indexed_end { line_index.record(line, offset); }
        let mut item = serde_json::json!({
            "selector":{"kind":"lines","start":start,"end":end},
            "exact_bytes":selection.len(),
            "status":if error.is_some() {
                ToolOutputSelectorStatus::SelectorTooLarge
            } else {
                ToolOutputSelectorStatus::Ok
            },
            "complete":complete,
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
    Ok(line_index)
}
