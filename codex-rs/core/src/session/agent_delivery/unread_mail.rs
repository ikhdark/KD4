//! Owns reporting mail that an ended agent never read: to its parent, and to the peers still waiting on it.

use std::time::Duration;

use codex_agent_task_store::AgentTaskBinding;
use codex_protocol::AgentPath;
use codex_protocol::ResponseItemId;
use codex_protocol::protocol::InterAgentCommunication;

use crate::agent::attempt_result::stored_attempt_arguments;
use crate::agent::control::agent_parent;
use crate::agent_communication::AgentCommunicationContext;
use crate::agent_communication::AgentCommunicationKind;
use crate::session::session::Session;
use crate::session::turn_execution::bounded_path_list;

const UNREAD_AT_END: &str = "Messages to this agent that it had not read when it ended: ";
const READABLE_BELOW: &str =
    " Their text is at the end of this message or, if it did not fit, at /pending_peer_mail of Full result recovery.";
const NOT_READABLE: &str =
    " encrypted for this agent, so their text cannot be read here. Ask the author if it matters.";
const PEER_NOTICE: &str = concat!(
    "Host notice, not written by the agent named as sender: it ended with mail from you still unread. ",
    "Do not wait for its reply.",
);

/// Marks host notices, so that one left unread is never reported in turn.
const PEER_NOTICE_ID_PREFIX: &str = "agent-unread-";
/// The parent has the result by then. A slow mailbox must not hold up the end of the turn.
const PEER_NOTICE_BUDGET: Duration = Duration::from_millis(250);

/// A copy of the messages without their ciphertext. One that arrived encrypted has no content.
pub(super) struct UnreadMail(Vec<InterAgentCommunication>);

impl UnreadMail {
    pub(super) fn messages(&self) -> &[InterAgentCommunication] {
        &self.0
    }

    fn authors<'a>(&'a self, keep: impl Fn(&AgentPath) -> bool) -> Vec<&'a AgentPath> {
        let mut authors = Vec::new();
        for mail in &self.0 {
            if keep(&mail.author) && !authors.contains(&&mail.author) {
                authors.push(&mail.author);
            }
        }
        authors
    }

    /// A queue acknowledgment told the authors only that their mail was stored.
    pub(super) fn parent_note(&self) -> Option<String> {
        if self.0.is_empty() {
            return None;
        }
        let authors = self.authors(|_| true).into_iter().map(ToString::to_string).collect::<Vec<_>>();
        let mut note = format!("{UNREAD_AT_END}{} from {}.", self.0.len(), bounded_path_list(&authors));
        let encrypted = self.0.iter().filter(|mail| mail.content.is_empty()).count();
        if encrypted < self.0.len() {
            note.push_str(READABLE_BELOW);
        }
        if encrypted > 0 {
            note.push_str(&format!(" {encrypted} of them arrived{NOT_READABLE}"));
        }
        Some(note)
    }
}

impl Session {
    /// Neither consumes the mail nor wakes this agent; a later attempt can still read it.
    pub(super) async fn unread_mail(&self, agent: &AgentPath, parent: &AgentPath) -> UnreadMail {
        let mut mail = self.input_queue.pending_passive_mail().await;
        mail.retain(|mail| {
            let from_peer = mail.author != *agent
                && agent_parent(mail.author.as_str()) == Some(parent.as_str());
            mail.recipient == *agent
                && (mail.author == *parent || from_peer)
                && !mail.id.as_ref().is_some_and(|id| id.as_str().starts_with(PEER_NOTICE_ID_PREFIX))
        });
        for mail in &mut mail {
            mail.encrypted_content = None;
        }
        UnreadMail(mail)
    }

    /// Tells each peer that is still running, once per ended turn. It is queue-only mail, which
    /// ends a peer's wait for messages but starts no turn. The parent reads its own note instead.
    pub(super) async fn tell_peers_of_unread_mail(
        &self,
        unread: &UnreadMail,
        agent: &AgentPath,
        parent: &AgentPath,
        binding: Option<&AgentTaskBinding>,
        turn_id: &str,
    ) {
        let peers = unread.authors(|author| author != parent).into_iter().cloned().collect::<Vec<_>>();
        if peers.is_empty() {
            return;
        }
        let mut text = PEER_NOTICE.to_owned();
        if let Some(binding) = binding {
            text.push_str(&format!(
                " Its result: agent_task({}).",
                stored_attempt_arguments(binding.assignment_id, binding.attempt_id),
            ));
        }
        let control = &self.services.agent_control;
        let notices = futures::future::join_all(peers.into_iter().map(|peer| {
            let text = text.clone();
            async move {
                let Some(thread) = control.get_agent_id_for_path(&peer) else {
                    return;
                };
                if !matches!(control.spawn_child_running(thread).await, Ok(true)) {
                    return;
                }
                let mut notice = InterAgentCommunication::new(
                    agent.clone(), peer.clone(), text, /*trigger_turn*/ false,
                );
                // A repeated terminal dispatch of this turn is the same message.
                notice.id = Some(ResponseItemId::from_server(format!(
                    "{PEER_NOTICE_ID_PREFIX}{}-{turn_id}", self.thread_id,
                )));
                // Like the result itself, it is no task message for the peer.
                let context = AgentCommunicationContext::new(AgentCommunicationKind::Result, self.thread_id);
                if let Err(error) = control.send_inter_agent_communication(thread, notice, context).await {
                    tracing::debug!(%error, %peer, "could not tell a peer that its message was not read");
                }
            }
        }));
        if tokio::time::timeout(PEER_NOTICE_BUDGET, notices).await.is_err() {
            tracing::debug!(%agent, "telling peers about unread messages ran out of time");
        }
    }
}
