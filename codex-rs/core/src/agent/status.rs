//! Projecting a durable task into an agent status.

mod event_status;
mod host_observation;

use codex_protocol::protocol::AgentStatus;

use codex_agent_task_store::AgentStatusClaim;
use codex_agent_task_store::AgentTask;
pub(crate) use codex_agent_task_store::parent_delivery_origin;
pub(crate) use event_status::agent_status_from_event;
pub(crate) use host_observation::NO_COMPLETION_DIAGNOSTICS;
pub(crate) use host_observation::completion_diagnostics_from_task;
use crate::agent::receipt_text::receipt_error_status;
use host_observation::terminal_host_observation;
use host_observation::terminal_host_observation_summary;
use host_observation::without_host_observation;

/// Projects the durable typed-task outcome used by parent notifications.
pub(crate) fn agent_status_from_task(
    task: &AgentTask,
    observed_status: Option<(codex_agent_task_store::AttemptId, &AgentStatus)>,
) -> Option<AgentStatus> {
    agent_status_and_handoff_from_task(task, observed_status).map(|(status, _)| status)
}

/// A current, admitted attempt with no loaded actor and no receipt can still
/// accept work. Do not project it as nonexistent or as a terminal notification.
pub(crate) fn cold_agent_status_from_task(task: &AgentTask) -> Option<AgentStatus> {
    agent_status_from_task(task, None).or_else(|| {
        (task.receipt.is_none() && !task.current_attempt.state.is_terminal())
            .then_some(AgentStatus::Interrupted)
    })
}

/// Needs intervention, not a failure of the worker's turn. Keep the legacy
/// AgentStatus projection for wire clients; the completion envelope has the
/// authoritative disposition from the same attempt as the projected report.
#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AgentHandoff {
    NeedsMain,
    Blocked,
}

pub(crate) fn agent_status_and_handoff_from_task(
    task: &AgentTask,
    observed_status: Option<(codex_agent_task_store::AttemptId, &AgentStatus)>,
) -> Option<(AgentStatus, Option<AgentHandoff>)> {
    let current_observation = observed_status
        .filter(|(attempt, _)| *attempt == task.current_attempt.attempt_id)
        .map(|(_, status)| status);
    let (mut status, mut handoff) = agent_status_from_task_inner(task, current_observation)?;
    let cause = match current_observation {
        Some(AgentStatus::Stopped { stop_cause, .. }) => Some(*stop_cause),
        Some(_) => None, // A later live outcome must not revive an older capacity stop.
        None => terminal_host_observation(task)
            .and_then(|observation| observation.execution_stop_cause.as_ref())
            .and_then(|code| serde_json::from_value(serde_json::Value::String(code.clone())).ok()),
    };
    if let Some(stop_cause) = cause {
        handoff = None;
        let last_agent_message = match status {
            AgentStatus::Completed(message)
            | AgentStatus::Stopped {
                last_agent_message: message,
                ..
            }
            | AgentStatus::CompletedWithSurface {
                last_agent_message: message,
                ..
            } => message,
            AgentStatus::Errored(message) => Some(message),
            _ => None,
        };
        status = AgentStatus::Stopped {
            last_agent_message,
            stop_cause,
        };
    }
    Some((status, handoff))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ColdAgentReportRevision {
    attempt: codex_agent_task_store::AttemptId,
    sealed_at: chrono::DateTime<chrono::Utc>,
    needs_main: bool,
    host_observation: Option<codex_agent_task_store::MutationEventId>,
}

pub(crate) fn cold_agent_report_revision(task: &AgentTask) -> Option<ColdAgentReportRevision> {
    let receipt = task.receipt.as_ref()?;
    let current = &task.current_attempt;
    if receipt.attempt_id != current.attempt_id {
        return None;
    }
    // The store inserts one immutable receipt per attempt. The mutable
    // attempt state and append-only host completion can alter its display.
    Some(ColdAgentReportRevision {
        attempt: current.attempt_id,
        sealed_at: receipt.sealed_at,
        needs_main: current.state == codex_agent_task_store::AttemptState::NeedsMain,
        host_observation: terminal_host_observation(task).map(|observation| observation.event_id),
    })
}

fn agent_status_from_task_inner(
    task: &AgentTask,
    observed_status: Option<&AgentStatus>,
) -> Option<(AgentStatus, Option<AgentHandoff>)> {
    let receipt = task.receipt.as_ref()?;
    if receipt.attempt_id != task.current_attempt.attempt_id {
        return None;
    }
    // Strip legacy host decorations without altering the authored report.
    let host_observation = terminal_host_observation_summary(task);
    let receipt_summary = without_host_observation(&receipt.summary, host_observation);
    let needs_main = task.current_attempt.state == codex_agent_task_store::AttemptState::NeedsMain;
    if receipt.status == AgentStatusClaim::Completed && needs_main {
        return Some((
            AgentStatus::Errored(format!("Agent needs main: {receipt_summary}")),
            Some(AgentHandoff::NeedsMain),
        ));
    }
    // Keep the already-produced report instead of making the parent wake a sealed
    // worker to reconstruct it. The attempt check above still excludes stale text,
    // and neither this prose nor a pending gate is promoted into verification.
    match receipt.status {
        AgentStatusClaim::Completed => {
            let status = match observed_status {
                Some(AgentStatus::CompletedWithSurface { last_agent_message, surfaced_result }) => {
                    AgentStatus::CompletedWithSurface {
                        last_agent_message: last_agent_message.as_deref()
                            .map(|message| without_host_observation(message, host_observation).to_string()),
                        surfaced_result: surfaced_result.clone(),
                    }
                }
                Some(AgentStatus::Completed(Some(message))) => AgentStatus::Completed(Some(
                    without_host_observation(message, host_observation).to_string(),
                )),
                _ => AgentStatus::Completed(Some(receipt_summary.to_string())),
            };
            Some((status, None))
        }
        AgentStatusClaim::NeedsMain => Some((
            receipt_error_status(receipt, receipt_summary),
            Some(AgentHandoff::NeedsMain),
        )),
        AgentStatusClaim::Blocked => Some((
            receipt_error_status(receipt, receipt_summary),
            Some(AgentHandoff::Blocked),
        )),
        AgentStatusClaim::Failed | AgentStatusClaim::Violated | AgentStatusClaim::Abandoned => {
            Some((receipt_error_status(receipt, receipt_summary), None))
        }
    }
}

pub(crate) fn is_final(status: &AgentStatus) -> bool {
    !matches!(
        status,
        AgentStatus::PendingInit | AgentStatus::Running | AgentStatus::Interrupted
    )
}
