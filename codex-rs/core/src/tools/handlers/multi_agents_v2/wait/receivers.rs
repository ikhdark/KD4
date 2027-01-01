//! Optional receiver and mailbox attribution. A deadline here must not replace a settled result.
use super::open_wait::{deadline_elapsed, wait_until_deadline};
use super::result::{MAILBOX_WAKE_MESSAGE, WaitAgentResult};
use crate::agent::AgentStatus;
use codex_protocol::AgentPath;
use std::collections::HashMap;
use std::collections::HashSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(super) struct WaitReceivers {
    pub(super) thread_ids: Vec<codex_protocol::ThreadId>,
    pub(super) agents: Vec<codex_protocol::protocol::CollabAgentRef>,
    pub(super) states: HashMap<codex_protocol::ThreadId, AgentStatus>,
    pub(super) enrichment_incomplete: bool,
}

fn mailbox_wake_message(authors: &[String]) -> String {
    format!(
        "Wait woke on mailbox activity: messages from {} arrive with your next request.",
        crate::session::turn_execution::bounded_path_list(authors)
    )
}

pub(super) async fn annotate_wait_receivers(
    session: &crate::session::session::Session,
    result: &mut WaitAgentResult,
    deadline: Option<Instant>,
    cancellation_token: &CancellationToken,
) -> WaitReceivers {
    // Mail stays queued for the next request; name who it is from.
    let mut mailbox_authors = Vec::new();
    let mut receiver_enrichment_complete = true;
    if result.mailbox_wake {
        match observe_wait_enrichment(
            deadline,
            cancellation_token,
            session.input_queue.pending_mailbox_authors(),
        )
        .await
        {
            Some(authors) => {
                for author in authors {
                    if !mailbox_authors.contains(&author) {
                        mailbox_authors.push(author);
                    }
                }
            }
            None => receiver_enrichment_complete = false,
        }
    }
    if !mailbox_authors.is_empty() {
        let authors = mailbox_authors
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        result.message = result
            .message
            .replacen(MAILBOX_WAKE_MESSAGE, &mailbox_wake_message(&authors), 1);
    }
    let mut receivers = wait_receivers(
        session,
        result,
        &mailbox_authors,
        deadline,
        cancellation_token,
    )
    .await;
    receivers.enrichment_incomplete |= !receiver_enrichment_complete;
    receivers
}

/// Bound optional enrichment, not the selected result or its paired terminal
/// publication. A read that returns after the cutoff is not evidence.
pub(super) async fn observe_wait_enrichment<T>(
    deadline: Option<Instant>,
    cancellation_token: &CancellationToken,
    read: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => None,
        _ = wait_until_deadline(deadline) => None,
        value = read => {
            (!cancellation_token.is_cancelled() && !deadline_elapsed(deadline)).then_some(value)
        }
    }
}

/// Agents whose outcomes, pending work or mailbox messages this wait reports, with their
/// current runtime states.
async fn wait_receivers(
    session: &crate::session::session::Session,
    result: &WaitAgentResult,
    mailbox_authors: &[AgentPath],
    deadline: Option<Instant>,
    cancellation_token: &CancellationToken,
) -> WaitReceivers {
    let mut receivers = WaitReceivers::default();
    let agent_control = &session.services.agent_control;
    let mut thread_ids = Vec::new();
    let mut seen_threads = HashSet::new();
    let mut add_receiver = |thread_id| {
        if let Some(thread_id) = thread_id
            && seen_threads.insert(thread_id)
        {
            thread_ids.push(thread_id);
        }
    };
    if let Some(completion) = &result.completion {
        for id in completion.receiver_threads() {
            add_receiver(Some(id));
        }
    }
    let enrichment_closed = || cancellation_token.is_cancelled() || deadline_elapsed(deadline);
    for author in mailbox_authors {
        if enrichment_closed() {
            receivers.enrichment_incomplete = true;
            break;
        }
        let thread_id = agent_control.get_agent_id_for_path(author);
        if enrichment_closed() {
            receivers.enrichment_incomplete = true;
            break;
        }
        add_receiver(thread_id);
    }
    for thread_id in thread_ids {
        let metadata = if enrichment_closed() {
            None
        } else {
            let metadata = agent_control.get_agent_metadata(thread_id);
            (!enrichment_closed()).then_some(metadata)
        };
        if metadata.is_none() {
            receivers.enrichment_incomplete = true;
        }
        let metadata = metadata.flatten().unwrap_or_default();
        receivers.agents.push(codex_protocol::protocol::CollabAgentRef {
            thread_id,
            agent_nickname: metadata.agent_nickname,
            agent_role: metadata.agent_role,
        });
        match observe_wait_enrichment(deadline, cancellation_token, agent_control.get_status(thread_id))
            .await
        {
            Some(status) => {
                receivers.states.insert(thread_id, status);
            }
            None => receivers.enrichment_incomplete = true,
        }
        receivers.thread_ids.push(thread_id);
    }
    receivers
}
