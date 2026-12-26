//! Owns the tail selection of a command log.

use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;

use super::FinishedLog;
use super::capture_status::CaptureCeiling;
use super::io_error;
use super::line_index::CommandLogReader;
use crate::ToolOutputSelector;
use crate::ToolOutputSelectorStatus;
use crate::selector::exact::tail_selector_result;
use crate::selector::exact::tail_window_limit;

fn tail_of_retained_prefix(note: impl std::fmt::Display) -> String {
    format!("This tail ends the retained prefix, not the command's output: {note}.")
}

pub(super) fn select_tail(
    log: FinishedLog<'_>,
    selector: &ToolOutputSelector,
    remaining: &mut usize,
) -> Result<serde_json::Value, crate::ReadToolOutputError> {
    let FinishedLog { file, capture, cancellation, .. } = log;
    let mut selected = match tail_window_limit(selector, *remaining) {
        Err(message) => crate::invalid_selector_result(selector.clone(), message),
        Ok(_) if *remaining == 0 => crate::ToolOutputSelectorResult::state(
            selector.clone(), ToolOutputSelectorStatus::AggregateOmitted,
        ),
        Ok(limit) => {
            let length = capture.retained_bytes;
            let count = length.min(limit as u64) as usize;
            let mut reader = CommandLogReader { file, cancellation };
            reader.seek(SeekFrom::Start(length - count as u64)).map_err(io_error)?;
            let mut window = vec![0; count];
            reader.read_exact(&mut window).map_err(io_error)?;
            tail_selector_result(selector.clone(), &window, length, *remaining)
        }
    };
    if let Some(CaptureCeiling { note, .. }) = &capture.ceiling
        && selected.status == ToolOutputSelectorStatus::Ok
        && selected.message.is_none()
    {
        selected.message = Some(tail_of_retained_prefix(note));
    }
    *remaining = remaining.saturating_sub(crate::recovery_source_charge(&selected) as usize);
    serde_json::to_value(selected)
        .map_err(|error| crate::ReadToolOutputError::Io(error.to_string()))
}
