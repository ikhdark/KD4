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
    let mut summaries = terminal_diagnostics_from_task(task).into_iter().collect::<Vec<_>>();
    if let Some(delivery) = current_host_completions(task)
        .rev()
        .find(|observation| observation.call_id.as_deref().and_then(delivery_recovery_turn) == Some(turn_id))
    {
        summaries.push(delivery.summary.clone());
    }
    (!summaries.is_empty()).then(|| summaries.join("\n\n"))
}

/// Without the word about its delivery, which a delivery makes untrue.
pub(crate) fn terminal_diagnostics_from_task(task: &AgentTask) -> Option<String> {
    terminal_host_observation(task).map(|terminal| terminal.summary.clone())
        .filter(|summary| summary != NO_COMPLETION_DIAGNOSTICS)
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
