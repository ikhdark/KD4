//! Owns publishing the terminal interaction event for a dispatched poll or input.

use std::sync::Arc;

use codex_protocol::protocol::Event;

/// Transfer the original publication, not the input operation. Dropping this
/// waiter cannot interrupt an accepted rollout write or replay stdin. The
/// session's commit barrier retains publication ahead of turn terminalization.
pub(in crate::tools::handlers::unified_exec::write_stdin) async fn publish_interaction(
    session: &Arc<crate::session::Session>,
    bound: Option<tokio::time::Instant>,
    interaction: Event,
) -> bool {
    let Some(bound) = bound else {
        return session.send_event_raw_confirmed(interaction).await;
    };
    let commit = session.retain_tool_dispatch_commit();
    let tasks = session.terminal_tasks.clone();
    let session = Arc::clone(session);
    let publication = tasks.spawn(async move {
        let _commit = commit;
        session.send_event_raw_confirmed(interaction).await
    });
    matches!(tokio::time::timeout_at(bound, publication).await, Ok(Ok(true)))
}

pub(in crate::tools::handlers::unified_exec::write_stdin) fn unconfirmed_interaction_publication() -> &'static str {
    "Terminal interaction event publication was not confirmed before handback. This says nothing about input delivery; do not resend input."
}
