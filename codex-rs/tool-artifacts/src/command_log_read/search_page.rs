//! Owns the search selections of a command log.

use std::io::{Read, Seek, SeekFrom};

use codex_protocol::artifact::script_pages::serialized_len;

use super::FinishedLog;
use super::io_error;
use crate::ToolOutputSelector;
use crate::ToolOutputSelectorStatus;
use crate::selector::search::EXCERPTS_ONLY;
use crate::selector::search::ExcerptRoom;

/// Carried from one search selector to the next.
pub(super) struct SearchPages {
    wire_remaining: usize,
    /// Read once, by the first selector that can search.
    snapshot: Option<crate::CommandSearchSnapshot>,
}

impl SearchPages {
    pub(super) fn new(wire_bytes: usize) -> Self {
        Self { wire_remaining: wire_bytes, snapshot: None }
    }

    pub(super) fn select(
        &mut self,
        log: FinishedLog<'_>,
        selector: &ToolOutputSelector,
        remaining: &mut usize,
    ) -> Result<serde_json::Value, crate::ReadToolOutputError> {
        let FinishedLog { capture, cancellation, .. } = log;
        // The shared selector enforces the smaller regex verification
        // budget after literal candidate discovery on the retained bytes.
        let limit = crate::MAX_RAW_OUTPUT_ARTIFACT_BYTES;
        let selected = if capture.retained_bytes > limit as u64 {
            let limited = |advice: std::fmt::Arguments<'_>| {
                format!("search is limited to {limit} retained bytes; use {advice}")
            };
            let message = match &capture.ceiling {
                // The ceiling hint owns what a narrower rerun may do.
                Some(_) => limited(format_args!(
                    "exact byte/line selections of this artifact's retained prefix. {}",
                    crate::COMMAND_LOG_CEILING_RECOVERY_HINT,
                )),
                None => limited(format_args!("{}", crate::selector::search::exact_selection_hint!())),
            };
            crate::invalid_selector_result(selector.clone(), message)
        } else if *remaining == 0 {
            match crate::search_argument_error(selector, capture.retained_bytes) {
                Some(message) => crate::invalid_selector_result(selector.clone(), message),
                None => crate::ToolOutputSelectorResult::state(
                    selector.clone(), ToolOutputSelectorStatus::AggregateOmitted,
                ),
            }
        } else {
            if self.snapshot.is_none() {
                let mut reader = log.reader();
                reader.seek(SeekFrom::Start(0)).map_err(io_error)?;
                let mut bytes = Vec::new();
                reader.take(crate::MAX_RAW_OUTPUT_ARTIFACT_BYTES as u64 + 1)
                    .read_to_end(&mut bytes).map_err(io_error)?;
                log.check_cancelled()?;
                if bytes.len() as u64 != capture.retained_bytes {
                    return Err(crate::ReadToolOutputError::Io("command log changed during search".into()));
                }
                self.snapshot = Some(crate::CommandSearchSnapshot::new(
                    bytes, capture.complete,
                ));
            }
            let snapshot = self.snapshot.as_ref().ok_or_else(|| {
                crate::ReadToolOutputError::Io("command log search snapshot unavailable".into())
            })?;
            snapshot.select_cancellable(selector.clone(), self.wire_remaining, *remaining, cancellation)
        };
        log.check_cancelled()?;
        let bytes = serialized_len(&selected)
            .map_err(|error| crate::ReadToolOutputError::Io(error.to_string()))?;
        self.wire_remaining = self.wire_remaining.saturating_sub(bytes);
        *remaining = remaining.saturating_sub(crate::recovery_source_charge(&selected) as usize);
        serde_json::to_value(selected)
            .map_err(|error| crate::ReadToolOutputError::Io(error.to_string()))
    }

    /// Call when every other selector of the response has been delivered.
    pub(super) fn add_excerpts(&self, rows: &mut serde_json::Value, mut room: ExcerptRoom) {
        let Some(snapshot) = &self.snapshot else { return };
        for row in rows.as_array_mut().into_iter().flatten() {
            if row.get_mut("value").is_some_and(|value| room.fill(value, snapshot.bytes())) {
                row["message"] = EXCERPTS_ONLY.into();
            }
        }
    }
}
