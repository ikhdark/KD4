//! Recover the prompt size a compaction window started from.
//!
//! The window's token limit covers growth since its first request. Without that
//! size a reopened thread would count its whole history as the starting prompt.
//! Only the small remainder up to the physical window would be left as budget,
//! and context relief would run in tiny steps that each re-read most of the prompt.

use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;

use crate::state::FirstRequestInput;

/// Input of the first metered sampling request in `window`, the records
/// after the newest surviving compaction (all of them when there is none).
pub(super) fn first_observed_input(window: &[RolloutItem]) -> Option<FirstRequestInput> {
    let mut sampling = None;
    window.iter().find_map(|item| match item {
        RolloutItem::SamplingBoundary(boundary) => {
            sampling = Some(boundary);
            None
        }
        // A compaction request is metered as well, but opens no sampling boundary.
        RolloutItem::EventMsg(EventMsg::TokenCount(event)) => event
            .sampling_attempt
            .as_ref()
            .filter(|receipt| {
                sampling.is_some_and(|boundary| {
                    boundary.sampling_request_id == receipt.sampling_request_id
                        && boundary.physical_attempt_id == receipt.physical_attempt_id
                })
            })
            .filter(|receipt| receipt.usage.known_input().is_some())
            .map(|receipt| FirstRequestInput::from_usage(&receipt.usage)),
        _ => None,
    })
}
