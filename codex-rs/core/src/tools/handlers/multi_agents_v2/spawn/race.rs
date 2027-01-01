//! Workers that try different answers to one question: the first to complete ends the others.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use codex_agent_task_store::AttemptState;
use codex_agent_task_store::repository_workspace_id;
use codex_git_utils::WorkerCheckout;
use codex_git_utils::get_git_repo_root;
use codex_protocol::ThreadId;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tokio::sync::watch;

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::argument_refusal;
use crate::tools::handlers::multi_agents_v2::task::stop_and_abandon;

use super::arguments::SpawnRequest;
use super::prerequisites::wait_until_ended;
use super::rival_checkouts;
use super::staging::tell_root;
use super::unstarted::SpawnStage;
use super::unstarted::UnstartedSpawns;

const RACE_REFUSAL: &str = "spawn_agent_race";
const RACE_NEEDS_RIVALS: &str = "A race needs at least two assignments.";
const RACE_NEEDS_OWN_CHECKOUTS: &str =
    "Racing workers that edit files need a separate checkout each. Leave cwd out and the host makes one for every worker.";

fn lost_to(winner: &str) -> String {
    format!("lost the race to {winner}")
}

fn race_decided(winner: &str, stopped: &[String]) -> String {
    format!(
        "Race decided: {winner} completed first. Stopped: {}. What they published stays readable with agent_task/partial_result.",
        stopped.join(", "),
    )
}

/// One worker of the race. Its name alone could also mean an earlier worker.
pub(super) struct Entrant {
    pub(super) path: String,
    pub(super) stage: watch::Receiver<SpawnStage>,
    /// Made by the host for this worker.
    pub(super) checkout: Option<WorkerCheckout>,
}

/// Refused before anything is admitted. An entry that is itself refused is judged on its own.
pub(super) async fn refuse_unfit_race(
    requests: &[Result<SpawnRequest, FunctionCallError>],
) -> Result<(), FunctionCallError> {
    let refuse = |message| Err(argument_refusal(message, RACE_REFUSAL));
    if requests.len() < 2 {
        return refuse(RACE_NEEDS_RIVALS);
    }
    let mut checkouts = HashSet::new();
    for request in requests.iter().flatten() {
        let assignment = &request.assignment;
        // An inherited write scope is not written out, but it is still one.
        let writes = match &assignment.write_scope {
            Some(scopes) => !scopes.is_empty(),
            None => assignment.takes_over.is_some(),
        };
        if !writes {
            continue;
        }
        let Some(cwd) = request.cwd.clone() else {
            // The checkout of the worker that is taken over holds its files.
            if assignment.takes_over.is_some() {
                return refuse(RACE_NEEDS_OWN_CHECKOUTS);
            }
            continue;
        };
        // Two folders of one checkout are still the same files.
        let checkout = tokio::task::spawn_blocking(move || {
            let cwd = PathBuf::from(cwd);
            repository_workspace_id(&get_git_repo_root(&cwd).unwrap_or(cwd)).ok()
        }).await.ok().flatten();
        // A folder that cannot be identified is refused by the spawn itself.
        if checkout.is_some_and(|checkout| !checkouts.insert(checkout)) {
            return refuse(RACE_NEEDS_OWN_CHECKOUTS);
        }
    }
    Ok(())
}

/// Owned by the turn. If the turn ends before the race does, its workers simply run on.
pub(super) async fn watch_race(invocation: &ToolInvocation, entrants: Vec<Entrant>) {
    if entrants.len() < 2 && entrants.iter().all(|entrant| entrant.checkout.is_none()) {
        return;
    }
    let session = Arc::clone(&invocation.session);
    invocation.session.spawn_active_turn_auxiliary(move |turn, turn_end| async move {
        let winner = tokio::select! {
            biased;
            _ = turn_end.cancelled() => None,
            winner = first_to_complete(&session, &entrants) => winner,
        };
        if winner.is_none() && !turn_end.is_cancelled() {
            // All of them ended without completing. What they did is still worth a look.
            for entrant in entrants {
                offer_checkout(&session, &entrant.path, entrant.checkout, true).await;
            }
            return;
        }
        if let Some(winner) = winner {
            // Decided. Stopping the others is finished even if the turn ends meanwhile, because
            // a worker with a sealed attempt must not run on.
            let owner = Arc::clone(&session);
            let stopping = session.terminal_tasks.spawn(async move { stop_others(&owner, &turn, winner, entrants).await });
            if let Err(error) = stopping.await {
                tracing::warn!(%error, "stopping the workers that lost a race failed");
            }
        }
    }).await;
}

/// `None` when every entrant ended without completing. Each result reaches the root as usual.
async fn first_to_complete(session: &Session, entrants: &[Entrant]) -> Option<usize> {
    let mut running = entrants.iter().enumerate().map(|(index, entrant)| async move {
        let SpawnStage::Started(assignment_id) = SpawnStage::settled(entrant.stage.clone()).await else { return None };
        let state = wait_until_ended(session, assignment_id).await.ok()?;
        (state == AttemptState::Completed).then_some(index)
    }).collect::<FuturesUnordered<_>>();
    while let Some(ended) = running.next().await {
        if ended.is_some() {
            return ended;
        }
    }
    None
}

async fn stop_others(session: &Arc<Session>, turn: &TurnContext, winner: usize, mut entrants: Vec<Entrant>) {
    let Entrant { path: winner, checkout: won, .. } = entrants.swap_remove(winner);
    let control = &session.services.agent_control;
    // Queued ones first. One that waits for another entrant would otherwise report that its
    // prerequisite was abandoned, which is no news once the race is over.
    let (mut stopped, mut running) = (Vec::new(), Vec::new());
    let mut checkouts = Vec::new();
    for entrant in entrants {
        let unstarted = matches!(*entrant.stage.borrow(), SpawnStage::Pending);
        if unstarted && UnstartedSpawns::of(session).withdraw(&entrant.path) {
            checkouts.push((entrant.path.clone(), entrant.checkout));
            stopped.push(entrant.path);
        } else {
            running.push(entrant);
        }
    }
    for Entrant { path, stage, checkout } in running {
        checkouts.push((path.clone(), checkout));
        // One that is starting right now is stopped as soon as it has.
        let SpawnStage::Started(assignment_id) = SpawnStage::settled(stage).await else { continue };
        let active = control.task_coordinator().get_agent_task_authorization(assignment_id).await.ok()
            .map(|task| task.current_attempt)
            .filter(|attempt| attempt.state == AttemptState::Active);
        let Some(attempt) = active else { continue };
        match stop_and_abandon(session, turn, assignment_id, Some(attempt.attempt_id), lost_to(&winner)).await {
            Ok(_) => {
                let thread = control.task_coordinator().binding_for_assignment(assignment_id)
                    .and_then(|binding| ThreadId::from_string(&binding.thread_id?).ok());
                if let Some(thread) = thread {
                    control.end_worker_processes(thread).await;
                }
                session.settle_replaced_delegation(assignment_id, lost_to(&winner)).await;
                stopped.push(path);
            }
            Err(error) => tracing::warn!(%error, path, "could not stop a worker that lost its race"),
        }
    }
    if !stopped.is_empty() {
        tell_root(session, &winner, race_decided(&winner, &stopped)).await;
    }
    offer_checkout(session, &winner, won, true).await;
    for (path, checkout) in checkouts {
        offer_checkout(session, &path, checkout, false).await;
    }
}

async fn offer_checkout(session: &Arc<Session>, path: &str, checkout: Option<WorkerCheckout>, keep: bool) {
    if let Some(checkout) = checkout {
        tell_root(session, path, rival_checkouts::offer(path, checkout, keep).await).await;
    }
}
