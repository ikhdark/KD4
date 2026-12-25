//! Owns reading one finished command log: selector order, the shared byte budget and the envelope.

use std::io::BufReader;
use std::path::Path;

use tokio_util::sync::CancellationToken;

use super::{HistoricalAuthenticity, ToolOutputArtifactId, ToolOutputSelector, ToolOutputSelectorResult, ToolOutputSelectorStatus};

mod byte_ranges;
mod capture_status;
mod line_index;
mod line_ranges;
mod search_page;
mod structured_page;
mod tail_page;
mod undelivered_rows;

use byte_ranges::deliver_bytes;
use capture_status::CaptureCeiling;
use capture_status::CaptureStatus;
use capture_status::read_capture_status;
use line_index::{CommandLogReader, check_read_cancellation, open_command_log, retain_command_log_index};
use line_ranges::deliver_lines;
use search_page::SearchPages;
use structured_page::select_structured;
use tail_page::select_tail;
use undelivered_rows::invalid;
use undelivered_rows::line_past_end;

/// One finished log under one read. Each step reopens the path and rejects a
/// length other than the recorded one.
#[derive(Clone, Copy)]
struct FinishedLog<'a> {
    path: &'a Path,
    capture: &'a CaptureStatus,
    cancellation: Option<&'a CancellationToken>,
}

impl FinishedLog<'_> {
    fn check_cancelled(&self) -> Result<(), super::ReadToolOutputError> {
        check_read_cancellation(self.cancellation).map_err(io_error)
    }
}

fn io_error(error: std::io::Error) -> super::ReadToolOutputError {
    super::ReadToolOutputError::Io(error.to_string())
}

fn reader_unavailable() -> super::ReadToolOutputError {
    super::ReadToolOutputError::Io("command log reader unavailable".into())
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
    read_command_log_with_origin(home, thread_id, artifact_id, selectors, max_bytes, wire_bytes, cancellation)
        .await.map(|selected| selected.map(|(output, _)| output))
}

const UNSUPPORTED_LOG_SELECTOR: &str =
    "Command logs support bytes, lines, tail, search and structured selectors; source snapshots retain sections and JSON pointers. Preserve this artifact_id and do not rerun its producer.";
const LINE_RANGE_FORM: &str = "expected 1-based start <= end";

fn retained_prefix_note(note: impl std::fmt::Display) -> String {
    format!("This log is the retained prefix of the command's output: {note}; any unavailable_ranges end is a lower bound.")
}

/// Return producer attribution separately from the unverified recovery
/// envelope. It is diagnostic metadata, never authority to retrieve bytes.
pub async fn read_command_log_with_origin(
    home: &Path, thread_id: &str, artifact_id: &str,
    selectors: &[ToolOutputSelector], max_bytes: usize, wire_bytes: usize,
    cancellation: Option<&CancellationToken>,
) -> Result<Option<(serde_json::Value, Option<String>)>, super::ReadToolOutputError> {
    let id = ToolOutputArtifactId::parse_canonical(artifact_id)
        .ok_or(super::ReadToolOutputError::InvalidArtifactId)?;
    let cancellation = cancellation.cloned();
    let path = home.join("command-output").join(thread_id).join(format!("{id}.log"));
    let selectors = selectors.to_vec();
    let artifact_id = artifact_id.to_owned();
    let thread_id = thread_id.to_owned();
    tokio::task::spawn_blocking(move || {
        let cancellation = cancellation.as_ref();
        check_read_cancellation(cancellation).map_err(io_error)?;
        let Some(capture) = read_capture_status(&path, &thread_id, &artifact_id)? else {
            return Ok(None);
        };
        let log = FinishedLog { path: &path, capture: &capture, cancellation };
        let mut remaining = max_bytes;
        let mut search_pages = SearchPages::new(wire_bytes);
        let mut results = Vec::new();
        let mut ranges = Vec::with_capacity(selectors.len());
        let mut byte_ranges = Vec::new();
        for selector in &selectors {
            log.check_cancelled()?;
            if matches!(selector, ToolOutputSelector::Tail { .. }) {
                results.push(select_tail(log, selector, &mut remaining)?);
                continue;
            }
            if selector.is_search() {
                results.push(search_pages.select(log, selector, &mut remaining)?);
                continue;
            }
            if matches!(selector, ToolOutputSelector::Structured { .. }) {
                results.push(select_structured(log, selector, &mut remaining)?);
                continue;
            }
            if let ToolOutputSelector::Bytes { start, end } = selector {
                if start > end || *start > capture.retained_bytes {
                    results.push(invalid(selector, super::retained_byte_range_message(capture.retained_bytes))?);
                    continue;
                }
                // Match the indexed artifact owner: an oversized upper bound
                // reads the available tail; a start beyond EOF stays invalid.
                byte_ranges.push((*start, (*end).min(capture.retained_bytes)));
                continue;
            }
            let ToolOutputSelector::Lines { start, end } = selector else {
                results.push(invalid(selector,
                    UNSUPPORTED_LOG_SELECTOR.into())?);
                continue;
            };
            if *start == 0 || end < start {
                results.push(invalid(selector, LINE_RANGE_FORM.into())?);
                continue;
            }
            if *start as u64 > capture.retained_bytes.max(1) {
                results.push(line_past_end(selector)?);
                continue;
            }
            ranges.push((*start, *end));
        }
        let (mut reader, identity) = if remaining == 0 || (ranges.is_empty() && byte_ranges.is_empty()) {
            (None, None)
        } else {
            let (file, identity) = if ranges.is_empty() {
                let (file, len) = super::open_regular_artifact(&path)?;
                if len != capture.retained_bytes {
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
        let line_index = deliver_lines(
            ranges, &mut reader, identity.as_ref(), max_bytes, &mut remaining, &mut results,
        )?;
        deliver_bytes(byte_ranges, &mut reader, &mut remaining, &mut results)?;
        results.sort_by_key(|result| result["canonical_range"]["start"].as_u64().unwrap_or(u64::MAX));
        // With other loss recorded the omitted count is a lower bound; tail
        // results already say so, give every other delivered result the same.
        if let Some(CaptureCeiling { omitted_is_exact: false, note, .. }) = &capture.ceiling {
            for result in &mut results {
                if ToolOutputSelectorResult::row_status(result) == Some(ToolOutputSelectorStatus::Ok)
                    && result["message"].is_null()
                {
                    result["message"] = retained_prefix_note(note).into();
                }
            }
        }
        log.check_cancelled()?;
        if let Some(identity) = identity { retain_command_log_index(identity, line_index); }
        let complete = results.iter().all(|result| result["complete"] == true);
        let mut response = serde_json::json!({
            "artifact_id":artifact_id,
            "canonical_sha256":capture.claimed_sha256,
            "canonical_bytes":capture.retained_bytes,
            "historical_authenticity":HistoricalAuthenticity::Unverified,
            "complete":complete,
            "delivered_selection_complete":complete,
            "retained_bytes":capture.retained_bytes,
            "retained_artifact_complete":capture.complete,
            "results":results,
        });
        // Bytes the sink received directly after a full retained prefix and did
        // not store; with other loss recorded this is a lower bound. These are
        // producer-stream offsets past canonical_bytes (the retained length),
        // unlike snapshot ranges, which lie within [0, canonical_bytes).
        if let Some(CaptureCeiling { omitted, limit, .. }) = capture.ceiling
            && omitted > 0
            && limit == Some(capture.retained_bytes)
        {
            response["unavailable_ranges"] = serde_json::json!([
                {"start": capture.retained_bytes, "end": capture.retained_bytes.saturating_add(omitted)}
            ]);
        }
        Ok(Some((response, capture.origin)))
    }).await.map_err(|error| super::ReadToolOutputError::Io(error.to_string()))?
}
