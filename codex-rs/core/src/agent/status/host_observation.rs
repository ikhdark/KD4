//! Owns which host observation describes an attempt's terminal turn.

use codex_agent_task_store::AgentTask;
use codex_agent_task_store::delivery_recovery_turn;

pub(crate) const NO_COMPLETION_DIAGNOSTICS: &str = "Host terminal boundary: no completion diagnostics recorded; this is not verification evidence.";
const TERMINAL_PROVENANCE_INCOMPLETE: &str = "Terminal diagnostic provenance is incomplete.";

/// Only the newest terminal origin and its delivery recovery apply. A later
/// clean terminal marker supersedes older diagnostics even within one attempt.
pub(crate) fn completion_diagnostics_from_task(task: &AgentTask) -> Option<String> {
    let Some(terminal) = terminal_host_observation(task) else {
        return current_host_completions(task).next_back().map(|observation| {
            format!(
                "{TERMINAL_PROVENANCE_INCOMPLETE} {}",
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
pub(super) fn terminal_host_observation_summary(task: &AgentTask) -> Option<&str> {
    terminal_host_observation(task)
        .map(|observation| observation.summary.as_str())
        .filter(|summary| !summary.is_empty() && *summary != NO_COMPLETION_DIAGNOSTICS)
}

fn current_host_completions(
    task: &AgentTask,
) -> impl DoubleEndedIterator<Item = &codex_agent_task_store::RuntimeObservation> {
    task.observations.iter().filter(|observation| {
        observation.attempt_id == task.current_attempt.attempt_id
            && observation.kind == codex_agent_task_store::ObservationKind::HostCompletion
    })
}

pub(super) fn terminal_host_observation(task: &AgentTask) -> Option<&codex_agent_task_store::RuntimeObservation> {
    current_host_completions(task).rev().find(|observation| {
        observation
            .call_id
            .as_deref()
            .is_some_and(|origin| delivery_recovery_turn(origin).is_none())
    })
}

/// Removes only an exact leading copy of a legacy host observation.
pub(super) fn without_host_observation<'a>(message: &'a str, summary: Option<&str>) -> &'a str {
    match summary.and_then(|summary| message.strip_prefix(summary)) {
        Some("") => "",
        Some(rest) => rest.strip_prefix("\n\n").unwrap_or(message),
        None => message,
    }
}
