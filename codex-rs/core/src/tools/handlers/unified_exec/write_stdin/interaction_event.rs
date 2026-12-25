//! Owns publishing the terminal interaction event for a dispatched poll or input.

use std::sync::Arc;

use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TerminalInteractionEvent;

use super::outcome::DispatchedInteraction;

const INTERACTION_EVENT_UNCONFIRMED: &str =
    "Terminal interaction event publication was not confirmed before handback. This says nothing about input delivery; do not resend input.";

/// A passive poll remains visible while the process has a live handle.
/// Attempted input stays visible even on exit, but a recovery-only
/// receipt must not echo an interaction that was never dispatched.
pub(super) fn interaction_event(
    interaction: &DispatchedInteraction<'_>,
    call_id: &str,
    live_id: Option<u32>,
) -> Option<Event> {
    let args = interaction.args;
    let turn_id = interaction.launch_turn_id.as_ref()?;
    ((!interaction.input_operation || interaction.input_dispatched)
        && (!args.chars.is_empty() || live_id.is_some()))
    .then(|| Event {
        id: turn_id.clone(),
        msg: EventMsg::TerminalInteraction(TerminalInteractionEvent {
            call_id: call_id.to_owned(),
            process_id: live_id.unwrap_or(args.session_id).to_string(),
            stdin: args.chars.clone(),
        }),
    })
}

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
    INTERACTION_EVENT_UNCONFIRMED
}
