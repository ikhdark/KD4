//! Answers a spawn that repeats an earlier one with the worker that the first one started.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_agent_task_store::AssignmentId;
use codex_protocol::AgentPath;

use crate::session::session::Session;

use super::SpawnAgentResult;
use super::arguments::SpawnRequest;
use super::staging::SpawnOutcome;
use super::unstarted::UnstartedSpawns;

/// The contract as the caller wrote it. Equal text means the same spawn.
pub(super) fn contract_of(request: &SpawnRequest) -> String {
    format!("{request:?}")
}

struct StartedSpawn {
    contract: String,
    result: SpawnAgentResult,
    assignment_id: AssignmentId,
}

#[derive(Default)]
struct StartedSpawns(Mutex<HashMap<String, StartedSpawn>>);

impl StartedSpawns {
    fn of(session: &Session) -> Arc<Self> {
        session.services.session_extension_data.get_or_init(Self::default)
    }
}

pub(super) fn remember(session: &Session, contract: String, result: &SpawnAgentResult, assignment_id: AssignmentId) {
    StartedSpawns::of(session).0.lock().unwrap_or_else(PoisonError::into_inner).insert(
        result.task_name.clone(),
        StartedSpawn { contract, result: result.clone(), assignment_id },
    );
}

/// The same name with the same contract. Another contract under a used name is still refused.
pub(super) fn find(session: &Session, request: &SpawnRequest) -> Option<SpawnOutcome> {
    let path = AgentPath::root().join(&request.task_name).ok()?.to_string();
    let contract = contract_of(request);
    if let Some(queued) = UnstartedSpawns::of(session).queued_as(&path, &contract) {
        return Some(SpawnOutcome::Queued(queued));
    }
    let started = StartedSpawns::of(session);
    let started = started.0.lock().unwrap_or_else(PoisonError::into_inner);
    let earlier = started.get(&path).filter(|earlier| earlier.contract == contract)?;
    let result = SpawnAgentResult { already_started: true, ..earlier.result.clone() };
    Some(SpawnOutcome::Started(result, earlier.assignment_id))
}
