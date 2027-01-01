//! Resolves the other workers an assignment names, and waits until their attempts have ended.

use std::sync::Arc;

use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::LocalAgentTaskStore;
use codex_protocol::AgentPath;
use tokio::sync::watch;

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::tools::handlers::argument_refusal;

use super::arguments::AssignmentRequest;
use super::refusals::typed_task_store_error;
use super::unstarted::SpawnStage;
use super::unstarted::SpawnTicket;
use super::unstarted::UnstartedSpawns;

const REFERENCE_REFUSAL: &str = "spawn_agent_reference";
const ONE_RELATION: &str = "Use takes_over or reviews, not both: one continues the work, the other judges it.";
const NAMES_ITSELF: &str = "An assignment cannot name its own task_name. Give the new worker another name.";
const TASK_STORE_NOT_READY: &str =
    "agent_control/spawn: the task store of this session is not ready, so the assignment cannot name another worker";

fn unknown_worker(reference: &str) -> String {
    format!(
        "`{reference}` names no worker or assignment of this session. Use the task_name of a worker that exists or is in the same call, or an assignment_id."
    )
}

fn cannot_take_over_unstarted(reference: &str) -> String {
    format!("`{reference}` has not started, so there is no work to take over. Interrupt it if it should not start, then spawn the changed assignment.")
}

fn prerequisite_not_started(name: &str, reason: &str) -> String {
    format!("prerequisite {name} was not started: {reason}")
}

enum Source {
    Unstarted(watch::Receiver<SpawnStage>),
    Started(AssignmentId),
}

/// A worker that has to end before the one that names it can start.
struct Prerequisite {
    name: String,
    source: Source,
}

#[derive(Default)]
pub(super) struct Prerequisites {
    dependencies: Vec<Prerequisite>,
    reviews: Option<Prerequisite>,
    takes_over: Option<AssignmentId>,
    /// Earlier writers of the same files. Only their end counts, not their result.
    writers: Vec<Prerequisite>,
}

/// The same references once every prerequisite has ended.
#[derive(Debug, Default)]
pub(super) struct ResolvedReferences {
    pub(super) dependencies: Vec<AssignmentId>,
    pub(super) reviews: Option<AssignmentId>,
    pub(super) takes_over: Option<AssignmentId>,
}

impl Prerequisites {
    /// Runs before any worker of the call starts, so that siblings can name each other.
    pub(super) fn of(
        session: &Session,
        ticket: &SpawnTicket,
        assignment: &AssignmentRequest,
    ) -> Result<Self, FunctionCallError> {
        if assignment.takes_over.is_some() && assignment.reviews.is_some() {
            return Err(argument_refusal(ONE_RELATION, REFERENCE_REFUSAL));
        }
        let find = |reference: &String| find(session, ticket, reference);
        let takes_over = assignment.takes_over.as_ref().map(|reference| match find(reference)?.source {
            Source::Started(assignment_id) => Ok(assignment_id),
            Source::Unstarted(_) => Err(argument_refusal(cannot_take_over_unstarted(reference), REFERENCE_REFUSAL)),
        }).transpose()?;
        ticket.takes_over(takes_over);
        Ok(Self {
            dependencies: assignment.dependencies.iter().map(find).collect::<Result<_, _>>()?,
            reviews: assignment.reviews.as_ref().map(find).transpose()?,
            takes_over,
            writers: Vec::new(),
        })
    }

    /// Queues the worker behind these as well. The one that it takes over is stopped instead.
    pub(super) fn add_writers(&mut self, session: &Session, ticket: &SpawnTicket, writers: Vec<String>) {
        for writer in writers {
            if self.all().all(|known| known.name != writer)
                && let Ok(prerequisite) = find(session, ticket, &writer)
                && !matches!(prerequisite.source, Source::Started(started) if Some(started) == self.takes_over)
            {
                self.writers.push(prerequisite);
            }
        }
    }

    /// True if there were any. The caller wants another order than that of the writers.
    pub(super) fn drop_writers(&mut self) -> bool {
        !std::mem::take(&mut self.writers).is_empty()
    }

    pub(super) fn takes_over(&self) -> Option<AssignmentId> {
        self.takes_over
    }

    fn all(&self) -> impl Iterator<Item = &Prerequisite> {
        self.dependencies.iter().chain(&self.reviews).chain(&self.writers)
    }

    /// Names of the prerequisites whose work has not ended.
    pub(super) async fn unfinished(&self, session: &Session) -> Result<Vec<String>, FunctionCallError> {
        let mut names = Vec::new();
        for prerequisite in self.all() {
            let ended = match &prerequisite.source {
                Source::Unstarted(_) => false,
                Source::Started(assignment_id) => has_settled(session, *assignment_id).await?,
            };
            if !ended {
                names.push(prerequisite.name.clone());
            }
        }
        Ok(names)
    }

    /// Names as the ledger of unstarted workers knows them.
    pub(super) fn names(&self) -> Vec<String> {
        self.all().map(|prerequisite| prerequisite.name.clone()).collect()
    }

    /// Ends with the reason when a prerequisite can no longer end because it never started.
    pub(super) async fn resolve(
        self,
        session: &Session,
        ticket: &SpawnTicket,
    ) -> Result<ResolvedReferences, FunctionCallError> {
        let mut dependencies = Vec::with_capacity(self.dependencies.len());
        for prerequisite in self.dependencies {
            dependencies.push(prerequisite.ended(session, ticket).await?);
        }
        let reviews = match self.reviews {
            Some(prerequisite) => Some(prerequisite.ended(session, ticket).await?),
            None => None,
        };
        for writer in self.writers {
            // One that never started, or whose state cannot be read, holds up nobody.
            drop(writer.ended(session, ticket).await);
        }
        Ok(ResolvedReferences { dependencies, reviews, takes_over: self.takes_over })
    }
}

impl Prerequisite {
    /// The assignment whose result stands for this prerequisite. That is another one when the
    /// named worker stopped short and its work was taken over.
    async fn ended(self, session: &Session, ticket: &SpawnTicket) -> Result<AssignmentId, FunctionCallError> {
        let Self { mut name, source } = self;
        let mut holder = match source {
            Source::Started(assignment_id) => assignment_id,
            Source::Unstarted(stage) => match SpawnStage::settled(stage).await {
                SpawnStage::Started(assignment_id) => assignment_id,
                SpawnStage::NotStarted(reason) => {
                    return Err(FunctionCallError::RespondToModel(prerequisite_not_started(&name, &reason)));
                }
                SpawnStage::Pending => unreachable!("a settled stage is final"),
            },
        };
        loop {
            wait_until_ended(session, holder).await?;
            let Some(successor) = successor(session, holder).await? else { return Ok(holder) };
            let path = session.services.agent_control.task_coordinator().binding_for_assignment(successor)
                .map_or_else(|| successor.to_string(), |binding| binding.agent_path);
            ticket.follow(&name, &path);
            (holder, name) = (successor, path);
        }
    }
}

fn store(session: &Session) -> Result<Arc<LocalAgentTaskStore>, FunctionCallError> {
    session.services.agent_control.task_coordinator().store()
        .ok_or_else(|| FunctionCallError::RespondToModel(TASK_STORE_NOT_READY.to_string()))
}

/// Only assignments of this root. The events that end a wait cover no others.
async fn state(session: &Session, assignment_id: AssignmentId) -> Result<AttemptState, FunctionCallError> {
    session.services.agent_control.task_coordinator()
        .get_agent_task_authorization(assignment_id).await
        .map(|task| task.current_attempt.state)
        .map_err(typed_task_store_error)
}

/// Who continues the work of an assignment that has ended. Nobody, if it completed.
async fn successor(session: &Session, assignment_id: AssignmentId) -> Result<Option<AssignmentId>, FunctionCallError> {
    if state(session, assignment_id).await? == AttemptState::Completed {
        return Ok(None);
    }
    // A takeover seals the old attempt a moment before the new one exists.
    let starting = UnstartedSpawns::of(session).successor_of(assignment_id);
    if let Some(stage) = starting
        && let SpawnStage::Started(successor) = SpawnStage::settled(stage).await
    {
        return Ok(Some(successor));
    }
    store(session)?.successor_of(assignment_id).await.map_err(typed_task_store_error)
}

async fn has_settled(session: &Session, mut assignment_id: AssignmentId) -> Result<bool, FunctionCallError> {
    loop {
        let state = state(session, assignment_id).await?;
        if !state.is_terminal() {
            return Ok(false);
        }
        if state == AttemptState::Completed {
            return Ok(true);
        }
        if UnstartedSpawns::of(session).successor_of(assignment_id).is_some() {
            return Ok(false);
        }
        match store(session)?.successor_of(assignment_id).await.map_err(typed_task_store_error)? {
            Some(successor) => assignment_id = successor,
            None => return Ok(true),
        }
    }
}

/// Returns at the first moment that the current attempt is sealed, whatever its outcome.
/// Admission decides whether that outcome is good enough.
pub(super) async fn wait_until_ended(
    session: &Session,
    assignment_id: AssignmentId,
) -> Result<AttemptState, FunctionCallError> {
    let store = store(session)?;
    let Some(root) = session.services.agent_control.task_coordinator().root_session_id() else {
        return Err(FunctionCallError::RespondToModel(TASK_STORE_NOT_READY.to_string()));
    };
    // Take the cursor before the read, so that a receipt committed in between still wakes this.
    let mut cursor = store.current_wake_cursor(&root).await.map_err(typed_task_store_error)?;
    loop {
        let state = state(session, assignment_id).await?;
        if state.is_terminal() {
            return Ok(state);
        }
        cursor = store.wait_for_wake_events(root.clone(), cursor).await
            .map_err(typed_task_store_error)?.latest_event_id;
    }
}

/// A task name wins over an ID of the same spelling, as for every other agent tool.
fn find(session: &Session, ticket: &SpawnTicket, reference: &str) -> Result<Prerequisite, FunctionCallError> {
    let coordinator = session.services.agent_control.task_coordinator();
    if let Ok(path) = AgentPath::root().resolve(reference) {
        if path.as_str() == ticket.path() {
            return Err(argument_refusal(NAMES_ITSELF, REFERENCE_REFUSAL));
        }
        let found = |source| Prerequisite { name: path.to_string(), source };
        if let Some(binding) = coordinator.binding_for_agent_path(&path) {
            return Ok(found(Source::Started(binding.assignment_id)));
        }
        if let Some(stage) = UnstartedSpawns::of(session).stage_of(path.as_str()) {
            return Ok(found(Source::Unstarted(stage)));
        }
    }
    let assignment_id = AssignmentId::parse(reference)
        .map_err(|_| argument_refusal(unknown_worker(reference), REFERENCE_REFUSAL))?;
    let name = coordinator.binding_for_assignment(assignment_id)
        .map_or_else(|| reference.to_string(), |binding| binding.agent_path);
    Ok(Prerequisite { name, source: Source::Started(assignment_id) })
}
