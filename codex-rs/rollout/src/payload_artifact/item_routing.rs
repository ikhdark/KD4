//! Owns which rollout items leave the line for a payload object.

use codex_protocol::items::TurnItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;

// The item types that this writer stores as replay chunks, as a reference names them.
const CONTEXT_REPLAY_ITEM_TYPE: &str = "context_replay";
pub(super) const EVENT_ITEM_TYPE: &str = "event_msg";

/// Decide from the canonical item before serializing or scheduling filesystem work.
pub(crate) fn is_artifact_candidate(item: &RolloutItem) -> bool {
    match item {
        RolloutItem::SessionMeta(_) | RolloutItem::ToolManifest(_) | RolloutItem::SessionDiagnostics(_) => true,
        RolloutItem::SamplingBoundary(boundary) => boundary.timing_checkpoint.is_some(),
        RolloutItem::ContextReplay { .. } => true,
        RolloutItem::EventMsg(event) => {
            is_file_change_record(item)
                || is_large_turn_diff(item)
                || matches!(event, EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_))
        }
        _ => false,
    }
}

/// A file-change lifecycle record can carry a large change set either before
/// execution or after settling its effects.
pub(crate) fn is_file_change_record(item: &RolloutItem) -> bool {
    match item {
        RolloutItem::EventMsg(EventMsg::ItemStarted(event)) => {
            matches!(&event.item, TurnItem::FileChange(_))
        }
        RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) => {
            matches!(&event.item, TurnItem::FileChange(_))
        }
        _ => false,
    }
}

/// Keep ordinary diffs inline. Only large bodies warrant an independent durable
/// object so history metadata scans can skip the bytes. JSON cannot shrink the
/// UTF-8 string, so this decision needs no serialization pass.
pub(crate) fn is_large_turn_diff(item: &RolloutItem) -> bool {
    const MIN_DIFF_BYTES: usize = 256 * 1024;
    matches!(item, RolloutItem::EventMsg(EventMsg::TurnDiff(event))
        if event.unified_diff.len() >= MIN_DIFF_BYTES)
}

/// The reference type of a record stored as replay chunks, not as one whole object.
pub(super) fn chunked_item_type(item: &RolloutItem) -> Option<&'static str> {
    match item {
        RolloutItem::ContextReplay { .. } => Some(CONTEXT_REPLAY_ITEM_TYPE),
        RolloutItem::EventMsg(EventMsg::TurnDiff(_)) => Some(EVENT_ITEM_TYPE),
        _ if is_file_change_record(item) => Some(EVENT_ITEM_TYPE),
        _ => None,
    }
}

/// A terminal profile is bounded by rows, not bytes. An aggregate diff can
/// span multiple patch calls. Both can outgrow queue admission while still
/// fitting in the payload store.
pub(super) fn is_spooled_event(event: &EventMsg) -> bool {
    matches!(
        event,
        EventMsg::TurnComplete(_)
            | EventMsg::TurnAborted(_)
            | EventMsg::TurnDiff(_)
    )
}

/// Records whose complete body may exceed the pending queue's byte budget.
pub(crate) fn is_spooled_before_admission(item: &RolloutItem) -> bool {
    matches!(item, RolloutItem::ContextReplay { .. } | RolloutItem::SessionDiagnostics(_))
        || matches!(item, RolloutItem::SamplingBoundary(boundary) if boundary.timing_checkpoint.is_some())
        || is_file_change_record(item)
        || matches!(item, RolloutItem::EventMsg(event) if is_spooled_event(event))
}
