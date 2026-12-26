//! Owns the structured selection of a command log.

use std::io::{BufReader, Seek, SeekFrom};

use codex_protocol::artifact::script_pages::serialized_len;

use super::FinishedLog;
use super::io_error;
use super::line_index::CommandLogReader;
use super::line_index::lookup_command_log_index;
use super::line_index::position_command_jsonl_reader;
use super::line_index::retain_command_log_index;
use super::undelivered_rows::invalid;
use super::undelivered_rows::omitted;
use crate::ToolOutputSelector;

pub(super) fn select_structured(
    log: FinishedLog<'_>,
    selector: &ToolOutputSelector,
    remaining: &mut usize,
) -> Result<serde_json::Value, crate::ReadToolOutputError> {
    let FinishedLog { file, identity, capture, cancellation } = log;
    if *remaining == 0 {
        return match crate::structured::argument_error(selector) {
            Some(message) => invalid(selector, message),
            None => omitted(selector),
        };
    }
    let capacity = |frame: &crate::ToolOutputSelectorResult| {
        frame.value.as_ref().map_or(*remaining, |value| serialized_len(value)
            .map_or(0, |bytes| remaining.saturating_sub(bytes)))
    };
    let mut selected = if let Some(identity) = identity
        && matches!(selector, ToolOutputSelector::Structured {
            format: crate::structured::Format::Jsonl, ..
        })
    {
        let mut line_index = lookup_command_log_index(identity);
        let page = crate::structured::select_positioned_jsonl(
            selector.clone(), capture.complete, cancellation, capacity,
            |start_row| position_command_jsonl_reader(
                file, cancellation, start_row, identity.bytes, &mut line_index,
            ).map_err(crate::structured::row_read_failed),
        );
        log.check_cancelled()?;
        retain_command_log_index(identity.clone(), line_index);
        page
    } else {
        let mut reader = CommandLogReader { file, cancellation };
        reader.seek(SeekFrom::Start(0)).map_err(io_error)?;
        crate::structured::select_cancellable(
            BufReader::new(reader), selector.clone(), capture.complete, cancellation, capacity,
        )
    };
    log.check_cancelled()?;
    // Like the snapshot owner, charge only a delivered (ok) page.
    let charge = crate::recovery_source_charge(&selected) as usize;
    if charge > *remaining {
        crate::structured::mark_page_too_large(
            &mut selected,
            crate::structured::PAGE_OVER_REMAINING_BYTES,
        );
    } else {
        *remaining -= charge;
    }
    serde_json::to_value(selected)
        .map_err(|error| crate::ReadToolOutputError::Io(error.to_string()))
}
