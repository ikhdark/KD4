//! Owns the live agent status implied by one emitted event.

use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::EventMsg;

/// Derive the next agent status from a single emitted event.
/// Returns `None` when the event does not affect status tracking.
pub(crate) fn agent_status_from_event(msg: &EventMsg) -> Option<AgentStatus> {
    match msg {
        EventMsg::TurnStarted(_) => Some(AgentStatus::Running),
        EventMsg::TurnComplete(ev) => {
            let status = if let Some(error) = ev.error.as_ref() {
                AgentStatus::Errored(error.message.clone())
            } else if let Some(stop_cause) = ev.timing.as_ref().and_then(|timing| timing.stop_cause)
            {
                AgentStatus::Stopped {
                    last_agent_message: ev.last_agent_message.clone(),
                    stop_cause,
                }
            } else {
                match ev.surfaced_result.clone() {
                    Some(surfaced_result) => AgentStatus::CompletedWithSurface {
                        last_agent_message: ev.last_agent_message.clone(),
                        surfaced_result,
                    },
                    None => AgentStatus::Completed(ev.last_agent_message.clone()),
                }
            };
            Some(status)
        }
        EventMsg::TurnAborted(ev) => match ev.reason {
            codex_protocol::protocol::TurnAbortReason::Interrupted
            | codex_protocol::protocol::TurnAbortReason::BudgetLimited
            | codex_protocol::protocol::TurnAbortReason::SessionShutdown => {
                Some(AgentStatus::Interrupted)
            }
            codex_protocol::protocol::TurnAbortReason::Replaced => Some(AgentStatus::Errored(
                "The turn was replaced by another turn.".to_string(),
            )),
            codex_protocol::protocol::TurnAbortReason::ReviewEnded => Some(AgentStatus::Errored(
                "The review ended before the agent completed.".to_string(),
            )),
            codex_protocol::protocol::TurnAbortReason::InternalError => Some(AgentStatus::Errored(
                "The turn was aborted because of an internal error.".to_string(),
            )),
            codex_protocol::protocol::TurnAbortReason::ProcessLost => Some(AgentStatus::Errored(
                "The process was lost before the turn completed.".to_string(),
            )),
        },
        EventMsg::Error(ev) if ev.affects_turn_status() => {
            Some(AgentStatus::Errored(ev.message.clone()))
        }
        // A rejected steer or rollback request leaves the active turn and its status unchanged.
        EventMsg::Error(_) => None,
        EventMsg::ShutdownComplete => Some(AgentStatus::Shutdown),
        _ => None,
    }
}
