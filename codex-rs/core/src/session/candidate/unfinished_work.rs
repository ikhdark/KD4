//! What unfinished work has changed and run so far, across its turns and a restart: that of an open
//! plan, or of a turn that ended without an answer.

mod outcomes;
mod recovery;

pub(in crate::session) use recovery::restore_unfinished_work;
pub(crate) use recovery::save_command_edits;
use super::Session;
use super::TurnContext;
use super::beside::is_beside;
use crate::content_digests::content_digests;
use crate::turn_diff_tracker::CommandEdit;
use crate::turn_diff_tracker::PlanEndpoints;
use crate::plan_store::PlanExecutionSnapshot;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

const RECORD_KIND: &str = "unfinished_work";
const RECORD_VERSION: u64 = 1;

#[derive(Default)]
pub(super) struct UnfinishedWork {
    pub(super) previous_tasks: BTreeSet<String>,
    pub(super) endpoints: PlanEndpoints,
    /// The edits before a restart are not known, so the endpoints are incomplete.
    pub(super) missing_baseline: bool,
    /// The user got an answer about it, with what had not run on record.
    is_answered: AtomicBool,
    /// The last turn beside or on it ended without any answer.
    was_cut_off: AtomicBool,
    seen: Mutex<Seen>,
}

pub(super) type Contents = BTreeMap<PathBuf, Option<String>>;

/// Files by their content then. Neither part says anything about a file that changed since.
#[derive(Default, Deserialize, Serialize)]
struct Seen {
    /// What a run covered.
    ran: Contents,
    /// The same uninterrupted layout chain may span several restarts. Keep the actual run hash above.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    layout_origins: BTreeMap<PathBuf, String>,
    /// Original launches and outstanding failures, including failed-only revisions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    outcomes: Vec<codex_verification::runs::Ran>,
    /// What the model was asked to run.
    asked: Contents,
}

fn unchanged<'a>(now: &'a Contents, then: &'a Contents) -> impl Iterator<Item = &'a PathBuf> {
    now.iter().filter(|(path, content)| then.get(*path) == Some(*content)).map(|(path, _)| path)
}

impl UnfinishedWork {
    pub(super) fn new(previous_tasks: BTreeSet<String>) -> Self {
        Self { previous_tasks, ..Self::default() }
    }

    /// Work that this process did not see begin, and that left no record.
    pub(super) fn unknown(previous_tasks: BTreeSet<String>) -> Self {
        Self { missing_baseline: true, ..Self::new(previous_tasks) }
    }

    /// Another turn works on it, and nobody has been told about that one yet.
    pub(super) fn go_on(&self) {
        self.is_answered.store(false, Ordering::Relaxed);
    }

    pub(super) fn is_answered(&self) -> bool {
        self.is_answered.load(Ordering::Relaxed)
    }

    pub(super) fn was_cut_off(&self) -> bool {
        self.was_cut_off.load(Ordering::Relaxed)
    }

    pub(super) fn has_delegations(&self, plan: &PlanExecutionSnapshot) -> bool {
        plan.repair_lineage().candidate_delegations(&self.previous_tasks).next().is_some()
    }

    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Remember that the model was asked to run these files as they are now.
    pub(super) async fn record_request(&self, files: impl IntoIterator<Item = PathBuf>) {
        let now = content_digests(files).await;
        self.seen().asked.extend(now);
    }

    /// Whether the model was already asked to run all of these files as they are now.
    pub(super) async fn asked_for(&self, files: impl IntoIterator<Item = PathBuf>) -> bool {
        if self.seen().asked.is_empty() {
            return false;
        }
        let files = files.into_iter().collect::<BTreeSet<_>>();
        let count = files.len();
        // One that cannot be read now is missing here, and nobody knows that it is the same.
        let now = content_digests(files).await;
        count > 0 && unchanged(&now, &self.seen().asked).count() == count
    }

    fn saved(&self) -> Option<Value> {
        Some(json!({
            "version": RECORD_VERSION,
            "previous_tasks": self.previous_tasks,
            "endpoints": self.endpoints.saved()?,
            "is_answered": self.is_answered(),
            "was_cut_off": self.was_cut_off(),
            "missing_baseline": self.missing_baseline,
            "seen": serde_json::to_value(&*self.seen()).ok()?,
        }))
    }

    fn restored(record: &Value) -> Option<Self> {
        if record["version"] != RECORD_VERSION {
            return None;
        }
        Some(Self {
            previous_tasks: serde_json::from_value(record["previous_tasks"].clone()).ok()?,
            endpoints: PlanEndpoints::restored(record["endpoints"].clone())?,
            missing_baseline: record["missing_baseline"].as_bool().unwrap_or(false),
            is_answered: record["is_answered"].as_bool()?.into(),
            was_cut_off: record["was_cut_off"].as_bool().unwrap_or(false).into(),
            // Without them the model is asked for a run once more.
            seen: serde_json::from_value(record["seen"].clone()).unwrap_or_default(),
        })
    }
}

/// The root agent answers for what a worker changed beside its assignment as well.
pub(crate) fn record_worker_edits(root: &Session, edits: &[CommandEdit]) {
    if let Some(work) = root.services.session_extension_data.get::<UnfinishedWork>() {
        let _ = work.endpoints.record_command_edits(edits);
    }
}

/// Called when a turn has ended and its tools have settled. Without this record a
/// restarted session cannot tell which files the open work already changed or ran.
/// `coverage_limit` bounds only the look at what earlier runs cover. Without that the record
/// is still complete about the edits, and the next turn may ask for a run once more.
pub(crate) async fn save_unfinished_work(
    session: &Session, turn: &TurnContext, has_answer: bool, coverage_limit: Option<Duration>,
) {
    if turn.session_source.is_non_root_agent() {
        return;
    }
    let Some(work) = session.services.session_extension_data.get::<UnfinishedWork>() else {
        return;
    };
    work.was_cut_off.store(!has_answer, Ordering::Relaxed);
    // An answer beside the work says nothing about it.
    if has_answer && !is_beside(session, turn).await {
        work.is_answered.store(true, Ordering::Relaxed);
    }
    let plan = session.services.plan_store.execution_snapshot().await;
    let delegated = plan.as_ref().filter(|plan| work.has_delegations(plan));
    let pending = !work.is_answered() && (work.missing_baseline || !work.endpoints.is_empty() || delegated.is_some());
    if !pending && plan.as_ref().is_none_or(|plan| plan.obligations.unresolved.is_empty()) {
        return;
    }
    // An interruption can bypass the normal assessment even after a successful run.
    // Save its coverage while the session's command history is still available.
    if !has_answer && pending && turn.extension_data.get::<super::Inherited>().is_some() {
        let coverage = async {
            let mut required = super::behavior::Required::of_edits(work.endpoints.behavior_edits());
            if let Some(plan) = delegated {
                let (mut paths, _) = super::delivered_paths(session, turn, plan.repair_lineage(), &[]).await;
                required.include_workers(&mut paths);
            }
            let super::behavior::Assessed { gap, ran, .. } = required.assess(session, turn, true).await;
            super::record_runs(session, turn, &ran, gap.as_ref()).await;
        };
        match coverage_limit {
            None => coverage.await,
            Some(limit) => if tokio::time::timeout(limit, coverage).await.is_err() {
                tracing::info!(turn_id = %turn.sub_id, "the coverage of earlier runs was not saved in time for a stopped turn");
            },
        }
    }
    if let Some(record) = work.saved() {
        session.record_diagnostic(RECORD_KIND, record).await;
    }
}
