//! What each kind of agent communication is allowed to do.

pub(crate) mod completion;
mod logging;

use codex_protocol::ThreadId;
pub(crate) use logging::agent_communication_log_metadata;
pub(crate) use logging::emit_agent_communication_receive;
pub(crate) use logging::emit_agent_communication_send;
pub(crate) use logging::logging_enabled;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentCommunicationKind {
    Message,
    Followup,
    Nudge,
    Result,
}

impl AgentCommunicationKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Followup => "followup",
            Self::Nudge => "nudge",
            Self::Result => "result",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentCommunicationContext {
    kind: AgentCommunicationKind,
    sender_thread_id: ThreadId,
    sender_turn_id: Option<String>,
    sender_validation_scope: Option<(String, String)>,
}

impl AgentCommunicationContext {
    pub(crate) fn new(kind: AgentCommunicationKind, sender_thread_id: ThreadId) -> Self {
        Self {
            kind,
            sender_thread_id,
            sender_turn_id: None,
            sender_validation_scope: None,
        }
    }

    pub(crate) fn with_sender_turn(mut self, turn_id: String) -> Self {
        self.sender_turn_id = Some(turn_id);
        self
    }

    /// The root validation turn the sending turn acts for.
    pub(crate) fn with_sender_validation_scope(mut self, scope: (String, String)) -> Self {
        self.sender_validation_scope = Some(scope);
        self
    }

    /// Only a deliberate follow-up delegates its sender's validation scope.
    /// Terminal results and host nudges never move a receiver between scopes.
    pub(crate) fn followup_validation_scope(&self) -> Option<&(String, String)> {
        (self.kind == AgentCommunicationKind::Followup)
            .then_some(self.sender_validation_scope.as_ref())
            .flatten()
    }

    pub(crate) fn needs_attempt(&self) -> bool {
        matches!(self.kind, AgentCommunicationKind::Followup | AgentCommunicationKind::Nudge)
    }

    pub(crate) fn followup_turn_owner(&self) -> Option<(ThreadId, &str)> {
        (self.kind == AgentCommunicationKind::Followup)
            .then(|| self.sender_turn_id.as_deref().map(|turn| (self.sender_thread_id, turn)))
            .flatten()
    }

    pub(crate) fn tracks_last_task_message(&self) -> bool {
        matches!(
            self.kind,
            AgentCommunicationKind::Message
                | AgentCommunicationKind::Followup
                | AgentCommunicationKind::Nudge
        )
    }

    pub(crate) fn is_terminal_result(&self) -> bool {
        self.kind == AgentCommunicationKind::Result
    }
}
