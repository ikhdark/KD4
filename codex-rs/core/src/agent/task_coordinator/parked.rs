//! Owns which workers wait on the root: parked until mail arrives, with a newest publication the root has not read.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;

use codex_agent_task_store::AgentPartialResult;
use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::AttemptState;
use codex_protocol::ThreadId;
use codex_protocol::error::Result as CodexResult;
use serde_json::Value;
use serde_json::json;

use crate::context::AdditionalContextUserFragment;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

use super::AgentTaskCoordinator;

const WAITING_WORKERS_SOURCE: &str = "waiting_workers";
const WAITING_WORKERS_NOTE: &str = concat!(
    "Each listed worker published a result you have not read and is now waiting for a message. ",
    "Read it with the given call. send_message reaches the worker.",
);
/// Recorded summaries have 115 bytes at the median and 312 at most.
const SUMMARY_BYTES: usize = 240;
/// The notice is advisory. A slow store leaves it to a later request.
const NOTICE_BUDGET: Duration = Duration::from_millis(250);

/// The one call that reads a publication, or the latest one without `version`.
pub(crate) fn partial_result_locator(
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    version: Option<u32>,
) -> Value {
    let mut arguments = json!({"assignment_id": assignment_id, "attempt_id": attempt_id});
    if let Some(version) = version {
        arguments["version"] = json!(version);
    }
    json!({
        "tool": "agent_task",
        "arguments": {"operation": "partial_result", "arguments": arguments},
    })
}

struct Publication {
    version: u32,
    summary: String,
    root_read: bool,
    announced: bool,
}

struct ParkedWorker {
    binding: AgentTaskBinding,
    thread_id: ThreadId,
    /// One turn can have several waits open.
    waits: usize,
}

/// Kept in memory: a parked wait and the publications before it belong to live turns.
#[derive(Default)]
pub(super) struct ParkedWorkers {
    parked: HashMap<AttemptId, ParkedWorker>,
    /// Only the newest publication of each attempt.
    publications: HashMap<AttemptId, Publication>,
}

impl ParkedWorkers {
    fn waiting(&self) -> Vec<WaitingWorker> {
        let mut workers = self
            .parked
            .iter()
            .filter_map(|(attempt_id, parked)| {
                let publication = self.publications.get(attempt_id).filter(|publication| !publication.root_read)?;
                Some(WaitingWorker {
                    assignment_id: parked.binding.assignment_id,
                    attempt_id: *attempt_id,
                    thread_id: parked.thread_id,
                    agent_path: parked.binding.agent_path.clone(),
                    version: publication.version,
                    summary: publication.summary.clone(),
                    announced: publication.announced,
                })
            })
            .collect::<Vec<_>>();
        workers.sort_by(|left, right| left.agent_path.cmp(&right.agent_path));
        workers
    }

    /// Whether this exact publication still has to be announced. Claims it if so.
    fn claim_announcement(&mut self, worker: &WaitingWorker) -> bool {
        self.parked.contains_key(&worker.attempt_id)
            && self.publications.get_mut(&worker.attempt_id).is_some_and(|publication| {
                publication.version == worker.version
                    && !publication.root_read
                    && !std::mem::replace(&mut publication.announced, true)
            })
    }
}

/// A parked worker with the publication that the root has not read.
pub(crate) struct WaitingWorker {
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    pub(crate) thread_id: ThreadId,
    agent_path: String,
    version: u32,
    summary: String,
    announced: bool,
}

impl WaitingWorker {
    pub(crate) fn describe(&self) -> Value {
        json!({
            "agent_path": self.agent_path,
            "summary": self.summary,
            "read": partial_result_locator(self.assignment_id, self.attempt_id, Some(self.version)),
        })
    }
}

/// Marks its worker as parked until it is dropped, however the wait ends.
#[must_use = "the worker counts as parked only while this is held"]
pub(crate) struct ParkedWait {
    workers: Arc<Mutex<ParkedWorkers>>,
    attempt_id: AttemptId,
}

impl Drop for ParkedWait {
    fn drop(&mut self) {
        let mut workers = self.workers.lock().unwrap_or_else(PoisonError::into_inner);
        let ended = workers.parked.get_mut(&self.attempt_id).is_some_and(|parked| {
            parked.waits = parked.waits.saturating_sub(1);
            parked.waits == 0
        });
        if ended {
            workers.parked.remove(&self.attempt_id);
        }
    }
}

impl AgentTaskCoordinator {
    fn parked_workers(&self) -> MutexGuard<'_, ParkedWorkers> {
        self.parked_workers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn park_worker(&self, binding: AgentTaskBinding, thread_id: ThreadId) -> ParkedWait {
        let attempt_id = binding.attempt_id;
        self.parked_workers()
            .parked
            .entry(attempt_id)
            .or_insert_with(|| ParkedWorker { binding, thread_id, waits: 0 })
            .waits += 1;
        ParkedWait { workers: Arc::clone(&self.parked_workers), attempt_id }
    }

    /// An identical replay returns the stored version again and changes nothing here.
    pub(crate) fn record_publication(&self, published: &AgentPartialResult) {
        let mut workers = self.parked_workers();
        if workers.publications.get(&published.attempt_id)
            .is_some_and(|known| known.version >= published.version)
        {
            return;
        }
        workers.publications.insert(published.attempt_id, Publication {
            version: published.version,
            summary: codex_utils_string::truncate_middle_chars(&published.result.summary, SUMMARY_BYTES),
            root_read: false,
            announced: false,
        });
    }

    pub(crate) fn record_root_read(&self, result: &AgentPartialResult) {
        if let Some(publication) = self.parked_workers().publications.get_mut(&result.attempt_id)
            && publication.version == result.version
        {
            publication.root_read = true;
        }
    }

    /// The `wanted` workers that wait on the root and whose attempt is still open. Asks the
    /// store only when memory names such a worker. A store error names none.
    pub(crate) async fn waiting_on_root(
        &self,
        wanted: impl Fn(&WaitingWorker) -> bool + Send,
    ) -> Vec<WaitingWorker> {
        let mut workers = self.parked_workers().waiting();
        workers.retain(wanted);
        if workers.is_empty() {
            return workers;
        }
        let (Some(store), Some(root)) = (self.store(), self.root_session_id()) else {
            return Vec::new();
        };
        let assignments = workers.iter().map(|worker| worker.assignment_id).collect::<Vec<_>>();
        match store.observe_spawn_attempts(&root, &assignments).await {
            Ok(current) => {
                workers.retain(|worker| {
                    current.get(&worker.assignment_id) == Some(&(worker.attempt_id, AttemptState::Active))
                });
                workers
            }
            Err(error) => {
                tracing::warn!(%error, "could not check the attempts of workers that wait on the root");
                Vec::new()
            }
        }
    }
}

fn notice_text(workers: &[WaitingWorker]) -> String {
    let workers = workers.iter().map(WaitingWorker::describe).collect::<Vec<_>>();
    json!({"note": WAITING_WORKERS_NOTE, "waiting_workers": workers}).to_string()
}

/// Tells the root once per publication, in one item before its next request, which workers wait on
/// it. Unlike mail it does not interrupt a response in progress.
pub(crate) async fn report_waiting_workers(session: &Session, turn: &TurnContext) -> CodexResult<()> {
    if turn.session_source.is_non_root_agent() {
        return Ok(());
    }
    let coordinator = session.services.agent_control.task_coordinator();
    let waiting = coordinator.waiting_on_root(|worker| !worker.announced);
    let Ok(mut workers) = tokio::time::timeout(NOTICE_BUDGET, waiting).await else {
        tracing::warn!("the notice about waiting workers is left to a later request");
        return Ok(());
    };
    // Workers that do not fit stay unannounced for the next request.
    while workers.len() > 1 && AdditionalContextUserFragment::value_requires_recovery(&notice_text(&workers)) {
        workers.pop();
    }
    workers.retain(|worker| coordinator.parked_workers().claim_announcement(worker));
    if workers.is_empty() {
        return Ok(());
    }
    let notice = AdditionalContextUserFragment::runtime_notice(WAITING_WORKERS_SOURCE, &notice_text(&workers));
    session.record_conversation_items(turn, std::slice::from_ref(&notice)).await?;
    Ok(())
}
