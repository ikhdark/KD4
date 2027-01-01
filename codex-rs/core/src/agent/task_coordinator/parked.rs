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
    "Each listed worker published the given result and is now waiting for a message; send_message reaches it. ",
    "A result too long for here has the call that reads it.",
);
/// Recorded summaries have 115 bytes at the median and 312 at most.
const SUMMARY_BYTES: usize = 240;
/// A longer publication is named by the call that reads it.
const SHOWN_RESULT_BYTES: usize = 6 * 1024;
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
    fn describe(&self, published: Option<&AgentPartialResult>) -> Value {
        match published {
            Some(published) => json!({"agent_path": self.agent_path, "result": published.result}),
            None => json!({
                "agent_path": self.agent_path,
                "summary": self.summary,
                "read": partial_result_locator(self.assignment_id, self.attempt_id, Some(self.version)),
            }),
        }
    }
}

/// A waiting worker as the root is told of it.
pub(crate) struct ShownWorker {
    pub(crate) row: Value,
    published: Option<AgentPartialResult>,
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

    /// The rows that carry each publication itself, if it is short enough.
    pub(crate) async fn show_waiting(&self, workers: &[WaitingWorker]) -> Vec<ShownWorker> {
        let mut shown = Vec::with_capacity(workers.len());
        for worker in workers {
            let published = match (self.store(), self.root_session_id()) {
                (Some(store), Some(root)) => store
                    .get_agent_partial_result(&root, worker.assignment_id, Some(worker.attempt_id), Some(worker.version))
                    .await.ok().and_then(|(_, published)| published)
                    .filter(|published| serde_json::to_string(&published.result)
                        .is_ok_and(|text| text.len() <= SHOWN_RESULT_BYTES)),
                _ => None,
            };
            shown.push(ShownWorker { row: worker.describe(published.as_ref()), published });
        }
        shown
    }

    /// Call when the rows go to the root: a publication in them needs no other read.
    pub(crate) fn record_shown(&self, shown: &[ShownWorker]) {
        shown.iter().filter_map(|worker| worker.published.as_ref()).for_each(|published| self.record_root_read(published));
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

fn notice_text(shown: &[ShownWorker]) -> String {
    let workers = shown.iter().map(|worker| &worker.row).collect::<Vec<_>>();
    json!({"note": WAITING_WORKERS_NOTE, "waiting_workers": workers}).to_string()
}

/// Tells the root once per publication, in one item before its next request, which workers wait on
/// it. Unlike mail it does not interrupt a response in progress.
pub(crate) async fn report_waiting_workers(session: &Session, turn: &TurnContext) -> CodexResult<()> {
    if turn.session_source.is_non_root_agent() {
        return Ok(());
    }
    let coordinator = session.services.agent_control.task_coordinator();
    let waiting = async {
        let workers = coordinator.waiting_on_root(|worker| !worker.announced).await;
        let shown = coordinator.show_waiting(&workers).await;
        (workers, shown)
    };
    let Ok((workers, shown)) = tokio::time::timeout(NOTICE_BUDGET, waiting).await else {
        tracing::warn!("the notice about waiting workers is left to a later request");
        return Ok(());
    };
    // Workers that do not fit stay unannounced for the next request.
    let mut rows = workers.into_iter().zip(shown).collect::<Vec<_>>();
    let too_long = |rows: &[(WaitingWorker, ShownWorker)]| {
        let shown = rows.iter().map(|(_, shown)| &shown.row).collect::<Vec<_>>();
        AdditionalContextUserFragment::value_requires_recovery(&json!(shown).to_string())
    };
    while rows.len() > 1 && too_long(&rows) {
        rows.pop();
    }
    // One result alone can still be too long for a notice, which then names the call again.
    if too_long(&rows) {
        for (worker, shown) in &mut rows {
            *shown = ShownWorker { row: worker.describe(None), published: None };
        }
    }
    rows.retain(|(worker, _)| coordinator.parked_workers().claim_announcement(worker));
    if rows.is_empty() {
        return Ok(());
    }
    let shown = rows.into_iter().map(|(_, shown)| shown).collect::<Vec<_>>();
    let notice = AdditionalContextUserFragment::runtime_notice(WAITING_WORKERS_SOURCE, &notice_text(&shown));
    session.record_conversation_items(turn, std::slice::from_ref(&notice)).await?;
    coordinator.record_shown(&shown);
    Ok(())
}
