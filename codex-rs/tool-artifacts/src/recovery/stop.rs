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

impl super::DrainedRecoveryTransaction {
    /// These selectors did not fit beside the delivered ones. They stay part of the read.
    pub fn leave_out(&mut self, selectors: Vec<ToolOutputSelector>) {
        self.output.complete = false;
        match &mut self.continuation_stop {
            Some(stop) => {
                stop.resumable |= stop.remaining_selectors.is_empty();
                stop.remaining_selectors.extend(selectors);
            }
            None => self.continuation_stop = Some(RecoveryContinuationStopV1 {
                version: 1,
                reason: ContinuationStopReason::Budget,
                selector: selectors.first().cloned(),
                resumable: true,
                message: Some(format!("{BUDGET_REACHED}{READ_THE_REST}")),
                page_selectors: Vec::new(),
                remaining_selectors: selectors,
            }),
        }
    }
}

const BUDGET_REACHED: &str = "Recovery reached its output budget.";
const READ_THE_REST: &str = " read_tool_output: same artifact/owner, selectors=remaining_selectors.";

impl RecoveryContinuationState {
    pub(super) fn record_stop(
        &mut self,
        reason: ContinuationStopReason,
        selector: Option<ToolOutputSelector>,
    ) {
        let message = match reason {
            ContinuationStopReason::Budget => BUDGET_REACHED,
            ContinuationStopReason::PageLimit => "Recovery reached its automatic page limit.",
            ContinuationStopReason::Cancelled => "Recovery was cancelled. Already recovered pages are retained.",
            ContinuationStopReason::IdentityDrift => "The artifact identity or continuation changed. \
                Before recovery, verify the original artifact_id, source_thread_id, canonical_sha256 and canonical_bytes; report any gap. Do not combine pages from a fresh artifact.",
            ContinuationStopReason::EnrichmentUnavailable => "This snapshot has no complete enclosing enrichment. \
                Ordinary search evidence was retained; repeating this selector cannot add the missing enrichment.",
            ContinuationStopReason::IncompleteOwnerResult => "The artifact has unavailable ranges or returned an incomplete continuation result. \
                Keep results. Use unavailable_ranges and continuation_stop.remaining_selectors to separate recoverable scope from gaps on this artifact.",
            ContinuationStopReason::InvalidSelector => "The selector is invalid. \
                Correct continuation_stop.selector using its results entry and schema, without changing the target.",
            ContinuationStopReason::SelectorNotFound => "The selector did not find the requested content. \
                Check the results entry for continuation_stop.selector before retrying; verify its target address, not a substitute.",
            ContinuationStopReason::RepeatedSelector => "The continuation repeated an already consumed selector. \
                Stop this traversal. Recover an outstanding extent only through an independently verified exact selection of the same artifact; otherwise report the gap.",
            ContinuationStopReason::NoProgress => "The continuation did not advance within the original selection. \
                Preserve recovered pages; continuation_stop.remaining_selectors lists the outstanding scope. Do not follow a nonresumable cursor or rerun the producer.",
            ContinuationStopReason::PageReadError => "The continuation page could not be read.",
        };
        self.set_stop(reason, selector, false, message.to_owned());
    }

    pub(super) fn record_page_read_error(
        &mut self,
        error: &ReadToolOutputError,
        selector: ToolOutputSelector,
    ) {
        self.set_stop(
            ContinuationStopReason::PageReadError,
            Some(selector),
            matches!(error, ReadToolOutputError::StillWriting),
            error.for_model(),
        );
    }

    fn set_stop(
        &mut self,
        reason: ContinuationStopReason,
        selector: Option<ToolOutputSelector>,
        owner_still_writing: bool,
        mut message: String,
    ) {
        let remaining_selectors = self.remaining_selectors();
        let can_continue_selection = reason.is_limit() || reason == ContinuationStopReason::Cancelled;
        let may_resume = can_continue_selection || owner_still_writing;
        // A child can overlap a delivered sibling, and its end can be only a
        // subdivision boundary. Advertise the actual outstanding extent.
        let selector = if may_resume {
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
        let resumable = may_resume && !remaining_selectors.is_empty();
        if can_continue_selection {
            message.push_str(if resumable {
                READ_THE_REST
            } else {
                " No resumable selector was issued; report any outstanding scope."
            });
        }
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
