//! Owns what the model is told when agent control refuses an operation.

use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;

use crate::FunctionCallError;
use crate::agent::control::THREAD_MANAGER_DROPPED;

const AGENT_CAPACITY_RECOVERY: &str =
    "Capacity refusal is not evidence that the target's task or result is missing. \
     Do not immediately retry or spawn a duplicate. Continue independent work; wait for a real \
     completion or capacity change before one targeted retry. Use queue-only send_message only \
     for information when no new turn is needed; it does not start work.";

fn collab_failure(operation: &str, err: CodexErr) -> String {
    format!("collab {operation} failed: {err}")
}

fn collab_error(operation: &str, err: CodexErr) -> FunctionCallError {
    match err {
        err @ CodexErr::AgentLimitReached { .. } => FunctionCallError::RespondToModel(format!(
            "{}. {AGENT_CAPACITY_RECOVERY}",
            collab_failure(operation, err),
        )),
        CodexErr::UnsupportedOperation(message) if message == THREAD_MANAGER_DROPPED => {
            FunctionCallError::RespondToModel("collab manager unavailable".to_string())
        }
        // The control layer's own text carries the retry or ownership guidance.
        CodexErr::UnsupportedOperation(message) => FunctionCallError::RespondToModel(message),
        err => FunctionCallError::RespondToModel(collab_failure(operation, err)),
    }
}

pub(crate) fn collab_spawn_error(err: CodexErr) -> FunctionCallError {
    collab_error("spawn", err)
}

pub(crate) fn collab_agent_error(agent_id: ThreadId, err: CodexErr) -> FunctionCallError {
    match err {
        CodexErr::ThreadNotFound(id) => {
            FunctionCallError::RespondToModel(format!("agent with id {id} not found"))
        }
        CodexErr::InternalAgentDied => {
            FunctionCallError::RespondToModel(format!("agent with id {agent_id} is closed"))
        }
        // The runtime stopped on a stalled live stream, which says nothing
        // about the agent's task; do not let it read as a closed or lost agent.
        CodexErr::AgentDeliveryIncomplete { reason } => FunctionCallError::RespondToModel(format!(
            "agent with id {agent_id} is not running: its runtime ended after its live event stream closed early ({reason}), which is not evidence that its task failed. {} Do not spawn a duplicate agent or repeat its task.",
            codex_mcp::event_queue::DeliveryIncomplete::RECOVERY
        )),
        err => collab_error("tool", err),
    }
}
