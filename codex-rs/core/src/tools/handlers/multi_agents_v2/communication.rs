//! Owns building the envelope of an inter-agent message.

use codex_protocol::AgentPath;
use codex_protocol::protocol::InterAgentCommunication;

pub(in crate::tools::handlers) fn communication_from_tool_message(
    author: AgentPath,
    recipient: AgentPath,
    message: String,
) -> InterAgentCommunication {
    InterAgentCommunication::new_encrypted(
        author,
        recipient,
        Vec::new(),
        message,
        /*trigger_turn*/ true,
    )
}

pub(in crate::tools::handlers) fn communication_from_plaintext_message(
    author: AgentPath,
    recipient: AgentPath,
    message: String,
) -> InterAgentCommunication {
    InterAgentCommunication::new(
        author,
        recipient,
        Vec::new(),
        message,
        /*trigger_turn*/ true,
    )
}
