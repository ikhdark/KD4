//! Owns what the root knows of its unfinished workers: the publications it has not received, which workers wait for its answer, and which halted ones it has heard of.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;

use codex_agent_task_store::AgentPartialResult;
use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_protocol::ThreadId;
use codex_protocol::error::Result as CodexResult;
use serde_json::Value;
use serde_json::json;

use crate::context::AdditionalContextUserFragment;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

use super::AgentTaskCoordinator;

/// Compaction and recorded sessions know the notice by this name.
const WAITING_WORKERS_SOURCE: &str = "waiting_workers";
const PUBLICATIONS_NOTE: &str = concat!(
    "Workers published these provisional results while they work on. ",
    "One with waits_for_you has stopped until you answer it with send_message. ",
    "Where evidence is missing, the call in `read` returns it.",
);
const NOTHING_PUBLISHED: &str = "It has published nothing that says what it waits for.";
/// Recorded summaries have 115 bytes at the median and 312 at most.
const SUMMARY_BYTES: usize = 240;
/// A worker that waits without having published anything may wait for another worker. After
/// this long the root hears of it all the same: nobody else may know that it waits.
const UNEXPLAINED_WAIT: Duration = Duration::from_secs(10);
/// A publication up to this size is shown whole although its worker goes on.
const WHOLE_PUBLICATION_BYTES: usize = 2 * 1024;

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
    result: AgentPartialResult,
    ended_wait: bool,
}

#[derive(Default)]
struct Published {
    agent_path: String,
    thread_id: Option<String>,
    version: u32,
    summary: String,
    /// What the root has not received, oldest first.
    unreceived: VecDeque<Publication>,
}

struct ParkedWorker {
    binding: AgentTaskBinding,
    thread_id: ThreadId,
    /// One turn can have several waits open.
    waits: usize,
    since: Instant,
    /// The root has read that it waits.
    told: bool,
    ended_wait: bool,
}

impl ParkedWorker {
    fn concerns_root(&self, has_published: bool) -> bool {
        !self.told && (has_published || self.since.elapsed() >= UNEXPLAINED_WAIT)
    }
}

/// Kept in memory: a parked wait and the publications before it belong to live turns. A later
/// root still reads every publication from the store.
#[derive(Default)]
pub(super) struct ParkedWorkers {
    parked: HashMap<AttemptId, ParkedWorker>,
    published: HashMap<AttemptId, Published>,
    /// Stopped or never started, as the root knows.
    known_halted: HashSet<AttemptId>,
}

/// One worker that needs the root's attention.
struct Entry {
    attempt_id: AttemptId,
    version: Option<u32>,
    waits: bool,
    whole: Value,
    brief: Value,
}

impl ParkedWorkers {
    /// What the root has not been told, workers that wait for it first.
    fn untold(&self) -> Vec<Entry> {
        let mut entries = Vec::new();
        for (attempt_id, published) in &self.published {
            let parked = self.parked.get(attempt_id);
            let waits = parked.is_some();
            for (index, publication) in published.unreceived.iter().enumerate() {
                let newest = index + 1 == published.unreceived.len();
                entries.push(publication_entry(&published.agent_path, &publication.result, waits && newest));
            }
            if published.unreceived.is_empty() && parked.is_some_and(|parked| parked.concerns_root(true)) {
                entries.push(waiting_entry(*attempt_id, &published.agent_path, &published.summary));
            }
        }
        entries.extend(self.parked.iter()
            .filter(|(attempt_id, parked)| !self.published.contains_key(attempt_id) && parked.concerns_root(false))
            .map(|(attempt_id, parked)| waiting_entry(*attempt_id, &parked.binding.agent_path, NOTHING_PUBLISHED)));
        entries.sort_by(|left, right| {
            right.waits.cmp(&left.waits)
                .then_with(|| left.brief["agent_path"].as_str().cmp(&right.brief["agent_path"].as_str()))
                .then_with(|| left.version.cmp(&right.version))
        });
        entries
    }

    fn mark_told(&mut self, entry: &Entry) {
        if let Some(version) = entry.version
            && let Some(published) = self.published.get_mut(&entry.attempt_id)
        {
            published.unreceived.retain(|known| known.result.version != version);
        }
        if entry.waits && let Some(parked) = self.parked.get_mut(&entry.attempt_id) {
            parked.told = true;
        }
    }
}

fn waiting_entry(attempt_id: AttemptId, agent_path: &str, summary: &str) -> Entry {
    let brief = json!({"agent_path": agent_path, "summary": summary, "waits_for_you": true});
    Entry { attempt_id, version: None, waits: true, whole: brief.clone(), brief }
}

fn publication_entry(agent_path: &str, published: &AgentPartialResult, waits: bool) -> Entry {
    let result = &published.result;
    let mut brief = json!({
        "agent_path": agent_path,
        "version": published.version,
        "summary": codex_utils_string::truncate_middle_chars(&result.summary, SUMMARY_BYTES),
        "read": partial_result_locator(published.assignment_id, published.attempt_id, Some(published.version)),
    });
    if waits {
        brief["waits_for_you"] = true.into();
    }
    let whole = if waits || result.summary.len() + result.evidence.len() <= WHOLE_PUBLICATION_BYTES {
        let mut whole = brief.clone();
        if let Some(fields) = whole.as_object_mut() {
            fields.shift_remove("read");
            fields.insert("summary".into(), json!(result.summary));
            fields.insert("evidence".into(), json!(result.evidence));
            if !result.limitations.is_empty() {
                fields.insert("limitations".into(), json!(result.limitations));
            }
        }
        whole
    } else {
        brief.clone()
    };
    Entry { attempt_id: published.attempt_id, version: Some(published.version), waits, whole, brief }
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
            .or_insert_with(|| ParkedWorker {
                binding, thread_id, waits: 0, since: Instant::now(), told: false, ended_wait: false,
            })
            .waits += 1;
        ParkedWait { workers: Arc::clone(&self.parked_workers), attempt_id }
    }

    /// An identical replay returns the stored version again and changes nothing here.
    pub(crate) fn record_publication(&self, binding: &AgentTaskBinding, result: &AgentPartialResult) {
        let mut workers = self.parked_workers();
        let published = workers.published.entry(result.attempt_id).or_default();
        if published.version >= result.version {
            return;
        }
        published.agent_path.clone_from(&binding.agent_path);
        published.thread_id.clone_from(&binding.thread_id);
        published.version = result.version;
        published.summary = codex_utils_string::truncate_middle_chars(&result.result.summary, SUMMARY_BYTES);
        published.unreceived.push_back(Publication { result: result.clone(), ended_wait: false });
    }

    pub(crate) fn record_root_read(&self, result: &AgentPartialResult) {
        if let Some(published) = self.parked_workers().published.get_mut(&result.attempt_id) {
            published.unreceived.retain(|known| known.result.version != result.version);
        }
    }

    /// Those of these workers that the root has read are waiting for it, although no wait has ended
    /// for that yet. Names each to one caller only.
    pub(crate) fn claim_reminder(&self, threads: &[ThreadId]) -> Vec<String> {
        let mut paths = self.parked_workers().parked.values_mut()
            .filter(|parked| parked.told && threads.contains(&parked.thread_id))
            .filter_map(|parked| (!std::mem::replace(&mut parked.ended_wait, true))
                .then(|| parked.binding.agent_path.clone()))
            .collect::<Vec<_>>();
        paths.sort();
        paths
    }

    /// True for the first caller. The root hears once that an attempt does not go on by itself.
    pub(crate) fn claim_halted(&self, attempt: AttemptId) -> bool {
        self.parked_workers().known_halted.insert(attempt)
    }

    /// The root has sent it a message that starts it, so a later stop is news again.
    pub(crate) fn forget_halted(&self, attempt: AttemptId) {
        self.parked_workers().known_halted.remove(&attempt);
    }

    /// The parked ones among these. A parked worker never works, whatever the root has read.
    pub(crate) fn parked_among(&self, threads: &[ThreadId]) -> Vec<ThreadId> {
        self.parked_workers().parked.values()
            .map(|parked| parked.thread_id)
            .filter(|thread| threads.contains(thread))
            .collect()
    }

    /// Says for the end of a wait what these parked workers wait for.
    pub(crate) fn describe_parked(&self, threads: &[ThreadId]) -> Vec<Value> {
        let workers = self.parked_workers();
        let mut rows = workers.parked.iter()
            .filter(|(_, parked)| threads.contains(&parked.thread_id))
            .map(|(attempt_id, parked)| {
                let published = workers.published.get(attempt_id);
                let mut row = json!({
                    "agent_path": parked.binding.agent_path,
                    "summary": published.map_or(NOTHING_PUBLISHED, |published| published.summary.as_str()),
                });
                if published.is_some() {
                    row["read"] = partial_result_locator(parked.binding.assignment_id, *attempt_id, None);
                }
                row
            })
            .collect::<Vec<_>>();
        rows.sort_by(|left, right| left["agent_path"].as_str().cmp(&right["agent_path"].as_str()));
        rows
    }

    /// The paths of those among these workers that published something the root has not received,
    /// or that now wait for it. Names each publication and each wait to one caller only.
    pub(crate) fn claim_news(&self, threads: &[ThreadId]) -> Vec<String> {
        let names = threads.iter().map(ToString::to_string).collect::<Vec<_>>();
        let mut workers = self.parked_workers();
        let ParkedWorkers { parked, published, .. } = &mut *workers;
        let mut paths = Vec::new();
        for (attempt_id, published) in published.iter_mut() {
            if !published.thread_id.as_ref().is_some_and(|thread| names.contains(thread)) {
                continue;
            }
            let mut news = false;
            for publication in &mut published.unreceived {
                news |= !std::mem::replace(&mut publication.ended_wait, true);
            }
            if let Some(parked) = parked.get_mut(attempt_id).filter(|parked| parked.concerns_root(true)) {
                news |= !std::mem::replace(&mut parked.ended_wait, true);
            }
            if news {
                paths.push(published.agent_path.clone());
            }
        }
        for (attempt_id, parked) in parked.iter_mut() {
            if !published.contains_key(attempt_id) && threads.contains(&parked.thread_id) && parked.concerns_root(false)
                && !std::mem::replace(&mut parked.ended_wait, true)
            {
                paths.push(parked.binding.agent_path.clone());
            }
        }
        paths.sort();
        paths
    }
}

fn notice_text(entries: &[Value]) -> String {
    json!({"note": PUBLICATIONS_NOTE, "workers": entries}).to_string()
}

/// Hands the root each publication once, in one item before its next request, and says which
/// workers wait for it. Unlike mail it does not interrupt a response in progress.
pub(crate) async fn report_waiting_workers(session: &Session, turn: &TurnContext) -> CodexResult<()> {
    if turn.session_source.is_non_root_agent() {
        return Ok(());
    }
    let coordinator = session.services.agent_control.task_coordinator();
    let entries = coordinator.parked_workers().untold();
    let mut shown = Vec::new();
    let mut told = Vec::new();
    for entry in entries {
        // What does not fit, even as a summary, stays for the next request.
        let fits = [&entry.whole, &entry.brief].into_iter().any(|form| {
            shown.push(form.clone());
            let fits = !AdditionalContextUserFragment::value_requires_recovery(&notice_text(&shown));
            if !fits {
                shown.pop();
            }
            fits
        });
        if fits {
            told.push(entry);
        }
    }
    if shown.is_empty() {
        return Ok(());
    }
    let notice = AdditionalContextUserFragment::runtime_notice(WAITING_WORKERS_SOURCE, &notice_text(&shown));
    session.record_conversation_items(turn, std::slice::from_ref(&notice)).await?;
    let mut workers = coordinator.parked_workers();
    for entry in &told {
        workers.mark_told(entry);
    }
    Ok(())
}
