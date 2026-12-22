use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::EventMsg;

use codex_agent_task_store::AgentStatusClaim;
use codex_agent_task_store::AgentTask;
use codex_agent_task_store::delivery_recovery_turn;
pub(crate) use codex_agent_task_store::parent_delivery_origin;

pub(crate) const NO_COMPLETION_DIAGNOSTICS: &str = "Host terminal boundary: no completion diagnostics recorded; this is not verification evidence.";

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

/// Only the newest terminal origin and its delivery recovery apply. A later
/// clean terminal marker supersedes older diagnostics even within one attempt.
pub(crate) fn completion_diagnostics_from_task(task: &AgentTask) -> Option<String> {
    let Some(terminal) = terminal_host_observation(task) else {
        return current_host_completions(task).next_back().map(|observation| {
            format!(
                "Terminal diagnostic provenance is incomplete. {}",
                observation.summary,
            )
        });
    };
    let turn_id = terminal.call_id.as_deref()?;
    let mut summaries = Vec::new();
    if terminal.summary != NO_COMPLETION_DIAGNOSTICS {
        summaries.push(terminal.summary.as_str());
    }
    if let Some(delivery) = current_host_completions(task)
        .rev()
        .find(|observation| observation.call_id.as_deref().and_then(delivery_recovery_turn) == Some(turn_id))
    {
        summaries.push(&delivery.summary);
    }
    (!summaries.is_empty()).then(|| summaries.join("\n\n"))
}

/// The current attempt's terminal host observation, selected exactly as in
/// `completion_diagnostics_from_task`. Older terminal statuses and receipts may
/// carry this text as a prefix.
fn terminal_host_observation_summary(task: &AgentTask) -> Option<&str> {
    terminal_host_observation(task)
        .map(|observation| observation.summary.as_str())
        .filter(|summary| !summary.is_empty() && *summary != NO_COMPLETION_DIAGNOSTICS)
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

fn current_host_completions(
    task: &AgentTask,
) -> impl DoubleEndedIterator<Item = &codex_agent_task_store::RuntimeObservation> {
    task.observations.iter().filter(|observation| {
        observation.attempt_id == task.current_attempt.attempt_id
            && observation.kind == codex_agent_task_store::ObservationKind::HostCompletion
    })
}

fn terminal_host_observation(task: &AgentTask) -> Option<&codex_agent_task_store::RuntimeObservation> {
    current_host_completions(task).rev().find(|observation| {
        observation
            .call_id
            .as_deref()
            .is_some_and(|origin| delivery_recovery_turn(origin).is_none())
    })
}

/// Removes only an exact leading copy of a legacy host observation.
fn without_host_observation<'a>(message: &'a str, summary: Option<&str>) -> &'a str {
    match summary.and_then(|summary| message.strip_prefix(summary)) {
        Some("") => "",
        Some(rest) => rest.strip_prefix("\n\n").unwrap_or(message),
        None => message,
    }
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

pub(super) fn append_receipt_list<'a>(
    text: &mut String,
    heading: &str,
    items: impl ExactSizeIterator<Item = &'a str>,
) {
    const DISPLAYED: usize = 8;
    let count = items.len();
    if count == 0 {
        return;
    }
    text.push_str(heading);
    text.push_str(&items.take(DISPLAYED).collect::<Vec<_>>().join("; "));
    if count > DISPLAYED {
        text.push_str(&format!("; and {} more", count - DISPLAYED));
    }
}

pub(super) fn append_receipt_next_action(text: &mut String, next: Option<&str>) {
    if let Some(next) = next.map(str::trim).filter(|next| !next.is_empty()) {
        text.push_str("\nNext action: ");
        text.push_str(next);
    }
}

fn receipt_error_status(
    receipt: &codex_agent_task_store::AgentReceipt,
    summary: &str,
) -> AgentStatus {
    let status = receipt.status.as_str();
    let mut message = format!("durable typed receipt status: {status}: {summary}");
    append_receipt_list(&mut message, "\nBlockers: ", receipt.blockers.iter().map(String::as_str));
    append_receipt_next_action(&mut message, receipt.next_action.as_deref());
    AgentStatus::Errored(message)
}

pub(crate) fn is_final(status: &AgentStatus) -> bool {
    !matches!(
        status,
        AgentStatus::PendingInit | AgentStatus::Running | AgentStatus::Interrupted
    )
}

