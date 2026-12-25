//! Owns the receipt for wake pages drained without a model turn.

use codex_agent_task_store::MAX_WAKE_EVENTS_PER_READ;
use codex_agent_task_store::MAX_WAKE_EVENTS_PER_ROOT;
use sha2::Digest;
use sha2::Sha256;

pub(super) const MAX_WAKE_EVENT_DRAIN_PAGES: usize =
    MAX_WAKE_EVENTS_PER_ROOT.div_ceil(MAX_WAKE_EVENTS_PER_READ);

pub(super) fn sha256_text(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}
