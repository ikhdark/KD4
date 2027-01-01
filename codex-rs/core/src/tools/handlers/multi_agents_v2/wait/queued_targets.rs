//! Owns a wait for workers that were queued and have not started yet.

use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use futures::StreamExt;
use futures::stream::FuturesUnordered;

use codex_tools::builtin_specs::CompletionMode;

use crate::FunctionCallError;
use crate::agent::control::completion::ChildCompletionWait;
use crate::agent::control::completion::CompletionReason;

use super::super::spawn::unstarted::SpawnStage;
use super::super::spawn::unstarted::UnstartedSpawns;
use super::activity::wait_until_deadline;
use super::open_wait::OpenWait;
use super::result::STEERED_WAKE;
use super::result::WaitAgentResult;
use super::selected_targets::none_working;

fn target_not_started(path: &str, reason: &str) -> String {
    format!("{path} was queued and was not started: {reason}. Wait again without it.")
}

pub(super) fn still_queued(queued: &[String]) -> String {
    format!(" Still queued and not covered by this result: {}.", queued.join(", "))
}

pub(super) enum StartedTargets {
    /// Every target in `started` has a thread to wait for. The others are left out of this wait.
    Started { started: Vec<String>, queued: Vec<String> },
    Ended(Box<WaitAgentResult>),
}

/// A wait for all targets needs all of them to have started. Any other wait can go on with the
/// first that did.
pub(super) async fn started_targets(
    open: &mut OpenWait<'_>,
    targets: &[String],
    mode: CompletionMode,
) -> Result<StartedTargets, FunctionCallError> {
    let caller = open.turn.session_source.get_agent_path().unwrap_or_else(AgentPath::root);
    let spawns = UnstartedSpawns::of(open.session);
    loop {
        let mut started = Vec::new();
        let mut queued = Vec::new();
        let mut unstarted = FuturesUnordered::new();
        for target in targets {
            let path = caller.resolve(target).ok().map(|path| path.to_string());
            match path.and_then(|path| Some((spawns.stage_of(&path)?, path))) {
                Some((stage, path)) => {
                    queued.push(path.clone());
                    unstarted.push(async move { (path, SpawnStage::settled(stage).await) });
                }
                None => started.push(target.clone()),
            }
        }
        if unstarted.is_empty() || (mode != CompletionMode::All && !started.is_empty()) {
            return Ok(StartedTargets::Started { started, queued });
        }
        // What the queued ones wait for can have been stopped. Then nothing here ever ends.
        let awaited = || awaited_threads(open.session, &spawns, targets, &caller);
        let (reason, message) = tokio::select! {
            biased;
            _ = open.cancellation_token.cancelled() => (CompletionReason::Cancelled, None),
            _ = wait_until_deadline(open.deadline) => (CompletionReason::TimedOut, None),
            _ = open.input.steered() => (CompletionReason::Cancelled, Some(STEERED_WAKE.to_string())),
            wake = none_working(open.session, awaited) => (CompletionReason::Cancelled, Some(wake)),
            Some((path, stage)) = unstarted.next() => {
                if let SpawnStage::NotStarted(reason) = stage {
                    return Err(FunctionCallError::RespondToModel(target_not_started(&path, &reason)));
                }
                continue;
            }
        };
        let mut result = WaitAgentResult::selected(ChildCompletionWait::unopened(reason, mode, targets), None);
        if let Some(message) = message {
            result.message = message;
        }
        return Ok(StartedTargets::Ended(Box::new(result)));
    }
}

fn awaited_threads(
    session: &crate::session::session::Session,
    spawns: &UnstartedSpawns,
    targets: &[String],
    caller: &AgentPath,
) -> Option<Vec<ThreadId>> {
    let paths = targets.iter().filter_map(|target| caller.resolve(target).ok())
        .map(|path| path.to_string()).collect::<Vec<_>>();
    let coordinator = session.services.agent_control.task_coordinator();
    let mut threads = Vec::new();
    for path in spawns.held_up_by(&paths)? {
        let Some(binding) = AgentPath::try_from(path.as_str()).ok()
            .and_then(|path| coordinator.binding_for_agent_path(&path))
        else {
            continue;
        };
        if spawns.successor_of(binding.assignment_id).is_some() {
            return None;
        }
        threads.extend(binding.thread_id.and_then(|id| ThreadId::from_string(&id).ok()));
    }
    Some(threads)
}
