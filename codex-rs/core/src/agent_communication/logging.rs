//! Owns diagnostic logging of agent communication.

use codex_protocol::ThreadId;
use codex_protocol::protocol::InterAgentCommunication;

use super::AgentCommunicationContext;

const AGENT_COMMUNICATION_TARGET: &str = "codex_otel.agent_communication";

pub(crate) fn logging_enabled() -> bool {
    tracing::enabled!(target: AGENT_COMMUNICATION_TARGET, tracing::Level::INFO)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgentCommunicationState {
    Send,
    Receive,
}

impl AgentCommunicationState {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Send => "send",
            Self::Receive => "receive",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentCommunicationLogMetadata {
    Encrypted(usize),
    Plain(usize),
}

pub(crate) fn agent_communication_log_metadata(
    communication: &InterAgentCommunication,
) -> AgentCommunicationLogMetadata {
    if communication.content.is_empty() {
        AgentCommunicationLogMetadata::Encrypted(
            communication.encrypted_content.as_deref().unwrap_or_default().len(),
        )
    } else {
        AgentCommunicationLogMetadata::Plain(communication.content.len())
    }
}

pub(crate) fn emit_agent_communication_send(
    communication_id: &str,
    context: &AgentCommunicationContext,
    metadata: AgentCommunicationLogMetadata,
    receiver_thread_id: ThreadId,
) {
    let (content_type, content_bytes) = match metadata {
        AgentCommunicationLogMetadata::Encrypted(bytes) => ("encrypted", bytes),
        AgentCommunicationLogMetadata::Plain(bytes) => ("plain", bytes),
    };
    tracing::info!(
        target: AGENT_COMMUNICATION_TARGET,
        {
            event.name = "codex.agent_communication",
            communication_id,
            kind = context.kind.as_str(),
            state = AgentCommunicationState::Send.as_str(),
            sender_thread_id = %context.sender_thread_id,
            receiver_thread_id = %receiver_thread_id,
            content_type,
            content_bytes,
        },
        "agent communication"
    );
}

pub(crate) fn emit_agent_communication_receive(communication_id: &str) {
    tracing::info!(
        target: AGENT_COMMUNICATION_TARGET,
        {
            event.name = "codex.agent_communication",
            communication_id,
            state = AgentCommunicationState::Receive.as_str(),
        },
        "agent communication"
    );
}
