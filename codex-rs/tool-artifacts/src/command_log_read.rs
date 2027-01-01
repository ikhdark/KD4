//! Owns reading one finished command log: selector order, the shared byte budget and the envelope.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use codex_protocol::artifact::script_pages::serialized_len;
use tokio_util::sync::CancellationToken;

use super::{HistoricalAuthenticity, ToolOutputSelector, ToolOutputSelectorResult, ToolOutputSelectorStatus};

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
use line_index::{
    CommandLogIdentity, CommandLogReader, check_read_cancellation, command_log_identity,
    retain_command_log_index,
};
use line_ranges::deliver_lines;
use search_page::SearchPages;
use crate::selector::search::ExcerptRoom;
use structured_page::select_structured;
use tail_page::select_tail;
use undelivered_rows::invalid;
use undelivered_rows::line_past_end;

/// One finished log under one read. All selectors use the same pinned file.
#[derive(Clone, Copy)]
struct FinishedLog<'a> {
    file: &'a File,
    identity: Option<&'a CommandLogIdentity>,
    capture: &'a CaptureStatus,
    cancellation: Option<&'a CancellationToken>,
}

impl<'a> FinishedLog<'a> {
    fn reader(self) -> CommandLogReader<'a> {
        CommandLogReader::new(self.file, self.cancellation, self.capture.pipe.as_ref())
            .ending_at(self.capture.live.then_some(self.capture.retained_bytes))
    }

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
    read_command_log_with_origin(home, thread_id, artifact_id, selectors, max_bytes, max_bytes, None)
        .await.map(|selected| selected.map(|(output, _)| output))
}

const LIVE_LOG_NOTE: &str =
    "The command still runs. This is what its log held when the read started; newer output can be missing, and later reads can find more.";
const UNSUPPORTED_LOG_SELECTOR: &str =
    "Command logs support bytes, lines, tail, search and structured selectors; source snapshots retain sections and JSON pointers. Preserve this artifact_id and do not rerun its producer.";
const LINE_RANGE_FORM: &str = "expected 1-based start <= end";

fn retained_prefix_note(note: impl std::fmt::Display) -> String {
    format!("This log is the retained prefix of the command's output: {note}; any unavailable_ranges end is a lower bound.")
}

/// Return producer attribution separately from the unverified recovery
/// envelope. It is diagnostic metadata, never authority to retrieve bytes.
/// Search metadata shares the delivery envelope, not the source-byte quota.
pub async fn read_command_log_with_origin(
    home: &Path, thread_id: &str, artifact_id: &str,
    selectors: &[ToolOutputSelector], max_bytes: usize, wire_bytes: usize,
    cancellation: Option<&CancellationToken>,
) -> Result<Option<(serde_json::Value, Option<String>)>, super::ReadToolOutputError> {
    let (id, stream) = crate::command_log::parse_handle(artifact_id)
        .ok_or(super::ReadToolOutputError::InvalidArtifactId)?;
    let cancellation = cancellation.cloned();
    let path = home.join("command-output").join(thread_id).join(format!("{id}.log"));
    let selectors = selectors.to_vec();
    let artifact_id = artifact_id.to_owned();
    let thread_id = thread_id.to_owned();
    tokio::task::spawn_blocking(move || {
        let cancellation = cancellation.as_ref();
        check_read_cancellation(cancellation).map_err(io_error)?;
        let Some((file, capture)) = read_capture_status(
            &path, &thread_id, &id.to_string(), stream.as_ref(), cancellation,
        )? else {
            if stream.is_some() { return Err(super::ReadToolOutputError::Expired); }
            return Ok(None);
        };
        let identity = if stream.is_none() && capture.write_excluded() && selectors.iter().any(|selector| matches!(
            selector,
            ToolOutputSelector::Lines { .. } | ToolOutputSelector::Structured {
                format: crate::structured::Format::Jsonl, ..
            }
        )) {
            command_log_identity(&file, &path, capture.retained_bytes)
        } else {
            None
        };
        let log = FinishedLog { file: &file, identity: identity.as_ref(), capture: &capture, cancellation };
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
        let line_identity = log.identity.filter(|_| !ranges.is_empty() && remaining != 0);
        let mut reader = (remaining != 0 && (!ranges.is_empty() || !byte_ranges.is_empty()))
            .then(|| BufReader::new(log.reader()));
        let line_index = deliver_lines(
            ranges, &mut reader, line_identity, max_bytes, &mut remaining, &mut results,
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
        capture.recheck_shared_read(&file)?;
        if let Some(identity) = line_identity { retain_command_log_index(identity.clone(), line_index); }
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
        if capture.live {
            response["capture_in_progress"] = true.into();
            response["delivery_note"] = LIVE_LOG_NOTE.into();
        }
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
        let used = serialized_len(&response).map_err(|error| super::ReadToolOutputError::Io(error.to_string()))?;
        let room = ExcerptRoom::new(remaining as u64, wire_bytes.saturating_sub(used));
        search_pages.add_excerpts(&mut response["results"], room);
        Ok(Some((response, capture.origin)))
    }).await.map_err(|error| super::ReadToolOutputError::Io(error.to_string()))?
}
