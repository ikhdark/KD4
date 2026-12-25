//! Owns the structured selection of a command log.

use std::fs::File;
use std::io::BufReader;

use codex_protocol::artifact::script_pages::serialized_len;

use super::FinishedLog;
use super::io_error;
use super::line_index::CommandLogReader;
use super::line_index::lookup_command_log_index;
use super::line_index::open_command_log;
use super::line_index::position_command_jsonl_reader;
use super::line_index::retain_command_log_index;
use super::undelivered_rows::invalid;
use super::undelivered_rows::omitted;
use crate::ToolOutputSelector;

const LOG_PAGE_TOO_LARGE: &str =
    "Structured page exceeds remaining max_bytes; request separately with more space.";

pub(super) fn select_structured(
    log: FinishedLog<'_>,
    selector: &ToolOutputSelector,
    remaining: &mut usize,
) -> Result<serde_json::Value, crate::ReadToolOutputError> {
    let FinishedLog { path, capture, cancellation } = log;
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
    let mut selected = if matches!(selector, ToolOutputSelector::Structured {
        format: crate::structured::Format::Jsonl, ..
    }) {
        let (file, observed) = open_command_log(path).map_err(io_error)?;
        if let Some(identity) = observed {
            if identity.bytes != capture.retained_bytes {
                return Err(crate::ReadToolOutputError::Io(
                    "command log changed during structured recovery".into(),
                ));
            }
            let mut line_index = lookup_command_log_index(&identity);
            let page = crate::structured::select_positioned_jsonl(
                selector.clone(), capture.complete, cancellation, capacity,
                |start_row| position_command_jsonl_reader(
                    file, cancellation, start_row, identity.bytes, &mut line_index,
                ).map_err(crate::structured::row_read_failed),
            );
            log.check_cancelled()?;
            retain_command_log_index(identity, line_index);
            page
        } else {
            crate::structured::select_cancellable(
                BufReader::new(CommandLogReader { file, cancellation }), selector.clone(),
                capture.complete, cancellation, capacity,
            )
        }
    } else {
        let file = File::open(path).map_err(io_error)?;
        crate::structured::select_cancellable(
            BufReader::new(CommandLogReader { file, cancellation }), selector.clone(),
            capture.complete, cancellation, capacity,
        )
    };
    log.check_cancelled()?;
    // Like the snapshot owner, charge only a delivered (ok) page.
    let charge = crate::recovery_source_charge(&selected) as usize;
    if charge > *remaining {
        crate::structured::mark_page_too_large(
            &mut selected,
            LOG_PAGE_TOO_LARGE,
        );
    } else {
        *remaining -= charge;
    }
    serde_json::to_value(selected)
        .map_err(|error| crate::ReadToolOutputError::Io(error.to_string()))
}
