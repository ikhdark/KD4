//! Starts a worker now, or queues it until its prerequisites have ended and a slot is free.

use std::sync::Arc;

use codex_agent_task_store::AssignmentId;
use codex_protocol::AgentPath;
use codex_protocol::protocol::InterAgentCommunication;
use codex_tools::JsonToolOutput;
use serde::Serialize;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::FunctionCallError;
use crate::agent::control::AgentExecutionGuard;
use crate::session::PendingDelegation;
use crate::session::session::Session;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::argument_refusal;

use super::SpawnAgentResult;
use super::arguments::SpawnRequest;
use super::dispatch_id;
use super::launch_worker;
use super::launch::spawn_cancelled;
use super::prerequisites::Prerequisites;
use super::repeated::remember;
use super::refusals::coverage_not_retained;
use super::unstarted::SpawnStage;
use super::unstarted::SpawnTicket;

const AFTER_NOT_STARTED: &str =
    "If it is still needed, spawn it again once the cause is gone; takes_over continues a prerequisite that ended unfinished.";
const NO_ACTIVE_TURN: &str = "agent_control/spawn: the turn is ending, so the worker was not queued";
const TURN_ENDED_FIRST: &str = "the turn ended before it could start";
const WITHDRAWN: &str = "it was withdrawn";

fn cycle_refusal(cycle: &[String]) -> String {
    format!("These workers would wait for each other forever: {}. Nothing was started for this one.", cycle.join(" -> "))
}

fn not_started_mail(path: &str, reason: &str) -> String {
    format!("Queued worker {path} was not started and did no work: {reason}.")
}

/// One spawn of a call, between its admission to the ledger and its outcome.
pub(super) struct PendingSpawn {
    pub(super) request: SpawnRequest,
    pub(super) contract: String,
    pub(super) ticket: SpawnTicket,
    pub(super) prerequisites: Prerequisites,
    /// Position in a batch.
    pub(super) index: Option<usize>,
}

impl PendingSpawn {
    /// Called for every spawn of the call before any of them starts.
    /// An order that the caller asked for goes before the order of the writers.
    pub(super) fn link(&mut self) -> Result<(), FunctionCallError> {
        self.ticket.wait_for(self.prerequisites.names())
            .or_else(|cycle| if self.prerequisites.drop_writers() {
                self.ticket.wait_for(self.prerequisites.names())
            } else {
                Err(cycle)
            })
            .map_err(|cycle| argument_refusal(cycle_refusal(&cycle), "spawn_agent_reference"))
    }
}

#[derive(Debug, Serialize)]
pub(super) struct QueuedSpawn {
    #[serde(skip)]
    pub(super) stage: watch::Receiver<SpawnStage>,
    pub(super) task_name: String,
    /// Empty when only a free worker slot is missing.
    pub(super) waiting_for: Vec<String>,
    pub(super) coverage_id: String,
}

pub(super) enum SpawnOutcome {
    Started(SpawnAgentResult, AssignmentId),
    Queued(QueuedSpawn),
}

impl SpawnOutcome {
    pub(super) fn into_output(self) -> Box<dyn ToolOutput> {
        match self {
            Self::Started(result, _) => boxed_tool_output(result),
            Self::Queued(result) => boxed_tool_output(JsonToolOutput::with_success(
                serde_json::json!({"status": "queued", "result": result}), Some(true),
            )),
        }
    }
}

pub(super) async fn start_or_queue(
    invocation: &ToolInvocation,
    pending: PendingSpawn,
) -> Result<SpawnOutcome, FunctionCallError> {
    let session = &invocation.session;
    let mut waiting_for = pending.prerequisites.unfinished(session).await?;
    // A worker that still runs needs time to stop.
    if let Some(predecessor) = pending.prerequisites.takes_over()
        && is_running(session, predecessor).await
    {
        waiting_for.push(session.services.agent_control.task_coordinator().binding_for_assignment(predecessor)
            .map_or_else(|| predecessor.to_string(), |binding| binding.agent_path));
    }
    let slot = if waiting_for.is_empty() {
        session.services.agent_control.try_reserve_worker_slot()
    } else {
        None
    };
    let Some(slot) = slot else {
        return queue(invocation, pending, waiting_for).await.map(SpawnOutcome::Queued);
    };
    let PendingSpawn { request, contract, ticket, prerequisites, index } = pending;
    let started = async {
        let references = prerequisites.resolve(session, &ticket).await?;
        launch_worker(invocation, request, references, index, Slot::Held(slot), &ticket, &mut None).await
    }.await;
    match &started {
        Ok((result, assignment_id)) => {
            remember(session, contract, result, *assignment_id);
            ticket.started(*assignment_id);
        }
        Err(error) => ticket.not_started(error.to_string()),
    }
    started.map(|(result, assignment_id)| SpawnOutcome::Started(result, assignment_id))
}

/// Where the worker's execution slot comes from.
pub(super) enum Slot {
    Held(AgentExecutionGuard),
    /// Free once the worker that is taken over has stopped. Waiting for one before that could last
    /// for ever, because that worker may hold the only slot that will ever be free.
    AfterPredecessor,
}

async fn is_running(session: &Session, assignment_id: AssignmentId) -> bool {
    use codex_protocol::protocol::AgentStatus;
    let control = &session.services.agent_control;
    let thread = control.task_coordinator().binding_for_assignment(assignment_id)
        .and_then(|binding| codex_protocol::ThreadId::from_string(&binding.thread_id?).ok());
    match thread {
        Some(thread) => matches!(control.get_status(thread).await, AgentStatus::PendingInit | AgentStatus::Running),
        None => false,
    }
}

async fn queue(
    invocation: &ToolInvocation,
    pending: PendingSpawn,
    waiting_for: Vec<String>,
) -> Result<QueuedSpawn, FunctionCallError> {
    let session = &invocation.session;
    let turn = &invocation.step_context.turn;
    // The open row keeps the turn from finishing as if nothing were outstanding.
    let mut coverage = session
        .retain_delegation_coverage(turn, &dispatch_id(&invocation.call_id, pending.index))
        .await.map_err(coverage_not_retained)?;
    let result = QueuedSpawn {
        stage: pending.ticket.stage(),
        task_name: pending.ticket.path().to_string(),
        waiting_for,
        coverage_id: coverage.id.clone(),
    };
    coverage.queue();
    pending.ticket.mark_queued(&coverage.id);
    let invocation = invocation.clone();
    let accepted = session.spawn_active_turn_auxiliary(move |_turn, turn_end| {
        start_when_ready(invocation, pending, coverage, turn_end)
    }).await;
    if !accepted {
        return Err(FunctionCallError::RespondToModel(NO_ACTIVE_TURN.to_string()));
    }
    Ok(result)
}

/// Owned by the turn. Its end, or a withdrawal, stops the wait or rolls the launch back.
async fn start_when_ready(
    mut invocation: ToolInvocation,
    pending: PendingSpawn,
    coverage: PendingDelegation,
    turn_end: CancellationToken,
) {
    let session = Arc::clone(&invocation.session);
    let PendingSpawn { request, contract, ticket, prerequisites, index } = pending;
    let withdrawn = ticket.withdrawn().clone();
    let stop = turn_end.child_token();
    invocation.cancellation_token = stop.clone();
    let mut coverage = Some(coverage);
    let mut ended_prerequisites = Vec::new();
    let started = {
        let mut launch = std::pin::pin!(async {
            let ready = async {
                let references = prerequisites.resolve(&session, &ticket).await?;
                ticket.clear_prerequisites();
                ended_prerequisites.clone_from(&references.dependencies);
                let slot = match references.takes_over {
                    Some(predecessor) if is_running(&session, predecessor).await => Slot::AfterPredecessor,
                    _ => Slot::Held(session.services.agent_control.wait_for_worker_slot().await),
                };
                Ok::<_, FunctionCallError>((references, slot))
            };
            let (references, slot) = tokio::select! {
                biased;
                _ = stop.cancelled() => Err(spawn_cancelled()),
                ready = ready => ready,
            }?;
            if let Some(coverage) = &mut coverage {
                coverage.resume();
            }
            launch_worker(&invocation, request, references, index, slot, &ticket, &mut coverage).await
        });
        tokio::select! {
            biased;
            started = &mut launch => started,
            _ = withdrawn.cancelled() => {
                stop.cancel();
                launch.await
            }
        }
    };
    // Only a worker that never reached its launch still has the row here.
    if let Some(unlaunched) = coverage.take()
        && let Err(error) = unlaunched.refused().await
    {
        tracing::warn!(%error, "failed to settle delegation coverage for a queued worker");
    }
    let path = ticket.path().to_string();
    let error = match started {
        Ok((result, assignment_id)) => {
            remember(&session, contract, &result, assignment_id);
            return ticket.started(assignment_id);
        }
        Err(error) => error.to_string(),
    };
    // The root withdrew it, so that is no news. The end of a turn is, but it asks for nothing:
    // the user may have stopped the work.
    if withdrawn.is_cancelled() {
        ticket.not_started(WITHDRAWN.to_string());
    } else if turn_end.is_cancelled() {
        ticket.not_started(TURN_ENDED_FIRST.to_string());
        tell_root(&session, &path, not_started_mail(&path, TURN_ENDED_FIRST)).await;
    } else {
        let reason = with_worker_names(&session, error, &ended_prerequisites);
        ticket.not_started(reason.clone());
        tell_root(&session, &path, format!("{} {AFTER_NOT_STARTED}", not_started_mail(&path, &reason))).await;
    }
}

/// The store knows its prerequisites by ID only. The root gave them names.
fn with_worker_names(session: &Session, mut text: String, assignments: &[AssignmentId]) -> String {
    for assignment_id in assignments {
        if let Some(binding) = session.services.agent_control.task_coordinator().binding_for_assignment(*assignment_id) {
            text = text.replace(&assignment_id.to_string(), &binding.agent_path);
        }
    }
    text
}

/// Queue-only mail: it ends a wait and arrives with the next request, but starts no turn.
pub(super) async fn tell_root(session: &Arc<Session>, about: &str, text: String) {
    let Ok(author) = AgentPath::try_from(about) else { return };
    let mail = InterAgentCommunication::new(author, AgentPath::root(), text, /*trigger_turn*/ false);
    if let Err(error) = session.input_queue.enqueue_mailbox_communication(mail, None).await {
        tracing::warn!(%error, about, "could not tell the root about a worker that did not start");
    }
}
