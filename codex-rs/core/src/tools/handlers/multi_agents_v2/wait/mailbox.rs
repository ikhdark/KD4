//! Owns waiting for new input alone.

use std::convert::Infallible;
use std::future::pending;

use codex_agent_task_store::WakeEventId;
use super::open_wait::EndedWait;
use super::open_wait::OpenWait;

/// Wait exclusively for input, cancellation or deadline. Callers with a
/// bounded in-flight mail window race this against their own fallback.
pub(super) async fn wait_for_mailbox(
    open: &mut OpenWait<'_>,
    parsed_cursor: Option<WakeEventId>,
) -> EndedWait {
    match open.before_delivery(pending::<Infallible>(), parsed_cursor).await {
        Ok(never) => match never {},
        Err(end) => end,
    }
}
