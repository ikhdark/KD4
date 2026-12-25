//! Owns why a recovery stopped before its end.

use codex_protocol::artifact::ContinuationStopReason;
use serde::Serialize;

use crate::ReadToolOutputError;
use crate::ToolOutputSelector;
use super::RecoveryContinuationState;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RecoveryContinuationStopV1 {
    version: u8,
    pub(super) reason: ContinuationStopReason,
    pub(super) selector: Option<ToolOutputSelector>,
    pub(super) resumable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) message: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) page_selectors: Vec<ToolOutputSelector>,
    remaining_selectors: Vec<ToolOutputSelector>,
}

impl RecoveryContinuationState {
    pub(super) fn record_stop(
        &mut self,
        reason: ContinuationStopReason,
        selector: Option<ToolOutputSelector>,
    ) {
        let resumable = reason.is_limit() || reason == ContinuationStopReason::Cancelled;
        let reached_limit = |limit: &str| format!(
            "Recovery reached its {limit}. \
             Continue with the unconsumed selector in a new call."
        );
        let message = match reason {
            ContinuationStopReason::Budget => reached_limit("output budget"),
            ContinuationStopReason::PageLimit => reached_limit("automatic page limit"),
            ContinuationStopReason::Cancelled => "Recovery was cancelled. \
                Already recovered pages are retained; the unconsumed selector can be retried.".to_owned(),
            ContinuationStopReason::IdentityDrift => "The artifact identity or continuation changed. \
                Re-identify the artifact and start a new recovery; do not combine pages from different identities.".to_owned(),
            ContinuationStopReason::EnrichmentUnavailable => "This snapshot has no complete enclosing enrichment. \
                Ordinary search evidence was retained; repeating this selector cannot add the missing enrichment.".to_owned(),
            ContinuationStopReason::IncompleteOwnerResult => "The artifact has unavailable ranges or returned an incomplete continuation result. \
                Inspect the retained evidence and obtain the missing source before claiming complete recovery.".to_owned(),
            ContinuationStopReason::InvalidSelector => "The selector is invalid. \
                Correct it using the selector result message and the read_tool_output schema.".to_owned(),
            ContinuationStopReason::SelectorNotFound => "The selector did not find the requested content. \
                Inspect the artifact structure or revise the selector.".to_owned(),
            ContinuationStopReason::RepeatedSelector => "The continuation repeated an already consumed selector. \
                Stop this traversal and choose a different selector.".to_owned(),
            ContinuationStopReason::NoProgress => "The continuation did not advance within the original selection. \
                Preserve recovered pages and inspect the remaining selectors; do not rerun the producer.".to_owned(),
            ContinuationStopReason::PageReadError => "The continuation page could not be read.".to_owned(),
        };
        self.set_stop(reason, selector, resumable, message);
    }

    pub(super) fn record_page_read_error(
        &mut self,
        error: &ReadToolOutputError,
        selector: ToolOutputSelector,
    ) {
        let resumable = matches!(error, ReadToolOutputError::StillWriting);
        self.set_stop(
            ContinuationStopReason::PageReadError,
            Some(selector),
            resumable,
            error.for_model(),
        );
    }

    fn set_stop(
        &mut self,
        reason: ContinuationStopReason,
        selector: Option<ToolOutputSelector>,
        resumable: bool,
        message: String,
    ) {
        let remaining_selectors = self.remaining_selectors();
        // A child can overlap a delivered sibling, and its end can be only a
        // subdivision boundary. Advertise the actual outstanding extent.
        let selector = if resumable {
            remaining_selectors.iter().find(|pending| match (selector.as_ref(), *pending) {
                (Some(ToolOutputSelector::Bytes { start, .. }), ToolOutputSelector::Bytes { start: left, end }) =>
                    left <= start && start < end,
                (Some(cursor), owned) => cursor == owned,
                _ => false,
            }).cloned()
                .or_else(|| remaining_selectors.first().cloned())
        } else {
            selector
        };
        let resumable = resumable && !remaining_selectors.is_empty();
        self.continuation_stop = Some(RecoveryContinuationStopV1 {
            page_selectors: Vec::new(),
            remaining_selectors,
            version: 1,
            reason,
            selector,
            resumable,
            message: Some(message),
        });
    }
}
