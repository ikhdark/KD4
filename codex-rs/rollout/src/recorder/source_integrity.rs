//! Owns the marker that a loaded history has reconstruction gaps.

use std::io::Error as IoError;
use std::io::ErrorKind;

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
    let partial = items.iter().any(|item| match item {
        RolloutItem::ResponseItem(item) => is_rollout_reconstruction_notice(item),
        RolloutItem::Compacted(item) => item
            .replacement_history
            .iter()
            .any(is_rollout_reconstruction_notice),
        _ => false,
    });
    if partial {
        Err(IoError::new(
            ErrorKind::InvalidData,
            "rollout history has known reconstruction gaps; partial source integrity cannot be represented by this API view",
        ))
    } else {
        Ok(())
    }
}
