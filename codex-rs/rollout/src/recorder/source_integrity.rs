//! Owns the marker that a loaded history has reconstruction gaps.

use std::io::Error as IoError;
use std::io::ErrorKind;

use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use crate::history_gap::HistoryGap;
use codex_protocol::protocol::RolloutItem;

pub(super) const RECONSTRUCTION_NOTICE_ID_BASE: &str = "msg_rollout_gap";

/// Reserved loader-owned identity; provider output must not claim this namespace.
pub fn is_rollout_reconstruction_notice_id(id: &str) -> bool {
    id.starts_with("msg_rollout_gap_")
}

/// Reconstruction integrity is global source evidence, not a turn-local message.
/// Text alone (including a quoted gap tag) never grants this lifecycle.
pub fn is_rollout_reconstruction_notice(item: &codex_protocol::models::ResponseItem) -> bool {
    matches!(item, codex_protocol::models::ResponseItem::Message { id: Some(id), role, .. }
        if role == "developer" && is_rollout_reconstruction_notice_id(id))
}

/// Consumers that cannot represent partial source integrity must fail explicitly,
/// not project a surviving terminal boundary as a complete history.
pub fn ensure_rollout_source_integrity(items: &[RolloutItem]) -> std::io::Result<()> {
    let notice = items.iter().rev().find_map(|item| match item {
        RolloutItem::ResponseItem(item) if is_rollout_reconstruction_notice(item) => Some(item),
        RolloutItem::Compacted(item) => item
            .replacement_history
            .iter()
            .rev()
            .find(|item| is_rollout_reconstruction_notice(item)),
        _ => None,
    });
    let Some(notice) = notice else { return Ok(()) };
    const REFUSAL: &str = "rollout history has known reconstruction gaps; partial source integrity cannot be represented by this API view";
    Err(IoError::new(ErrorKind::InvalidData, match notice_gap(notice) {
        Some(gap) => format!("{REFUSAL}; {gap}"),
        None => REFUSAL.to_owned(),
    }))
}

// Checkpointed and caller-supplied notices are untrusted. Never echo their
// text. Only reserialize the closed, bounded schema. An older or damaged
// notice still refuses the view even when it has no usable details.
fn notice_gap(notice: &ResponseItem) -> Option<HistoryGap> {
    let ResponseItem::Message { content, .. } = notice else { return None };
    let [ContentItem::InputText { text }] = content.as_slice() else { return None };
    if text.len() > 2048 {
        return None;
    }
    let detail = text.strip_suffix("\n</rollout_reconstruction_gap>")?.rsplit_once('\n')?.1;
    serde_json::from_str(detail).ok()
}
