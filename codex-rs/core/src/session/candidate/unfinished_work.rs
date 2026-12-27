//! What an unfinished plan has changed and run so far, across its turns and a restart.

use super::Session;
use super::TurnContext;
use crate::turn_diff_tracker::PlanEndpoints;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use codex_verification::adapter::FileChanges;
use codex_verification::ledger::Ledger;
use codex_verification::ledger::VerifiedBinding;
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

const RECORD_KIND: &str = "unfinished_plan_work";
const RECORD_VERSION: u64 = 1;

#[derive(Default)]
pub(super) struct UnfinishedWork {
    pub(super) previous_tasks: BTreeSet<String>,
    pub(super) endpoints: PlanEndpoints,
    /// The edits before a restart are not known, so the endpoints are incomplete.
    pub(super) missing_baseline: bool,
    runs: Mutex<Runs>,
}

/// Neither part vouches for a file that has changed since.
#[derive(Default, Deserialize, Serialize)]
struct Runs {
    /// What finished turns proved, newest first.
    proofs: Vec<VerifiedBinding>,
    /// Files that the model was asked to run, by their content then.
    asked: BTreeMap<PathBuf, Option<String>>,
}

impl UnfinishedWork {
    pub(super) fn new(previous_tasks: BTreeSet<String>) -> Self {
        Self { previous_tasks, ..Self::default() }
    }

    /// Work that this process did not see begin, and that left no record.
    pub(super) fn unknown(previous_tasks: BTreeSet<String>) -> Self {
        Self { missing_baseline: true, ..Self::new(previous_tasks) }
    }

    fn runs(&self) -> MutexGuard<'_, Runs> {
        self.runs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn proofs(&self) -> Vec<VerifiedBinding> {
        self.runs().proofs.clone()
    }

    /// Remember that the model was asked to run these files as they are now.
    pub(super) async fn record_request(&self, files: &FileChanges) {
        let now = contents(files).await;
        self.runs().asked.extend(now);
    }

    /// Whether the model was already asked to run all of these files as they are now.
    pub(super) async fn asked_for(&self, files: &FileChanges) -> bool {
        if self.runs().asked.is_empty() {
            return false;
        }
        let now = contents(files).await;
        let runs = self.runs();
        !now.is_empty() && now.iter().all(|(path, content)| runs.asked.get(path) == Some(content))
    }

    fn saved(&self) -> Option<Value> {
        Some(json!({
            "version": RECORD_VERSION,
            "previous_tasks": self.previous_tasks,
            "endpoints": self.endpoints.saved()?,
            "runs": serde_json::to_value(&*self.runs()).ok()?,
        }))
    }

    fn restored(record: &Value) -> Option<Self> {
        if record["version"] != RECORD_VERSION {
            return None;
        }
        Some(Self {
            previous_tasks: serde_json::from_value(record["previous_tasks"].clone()).ok()?,
            endpoints: PlanEndpoints::restored(record["endpoints"].clone())?,
            missing_baseline: false,
            // Without them the model is asked for a run once more.
            runs: serde_json::from_value(record["runs"].clone()).unwrap_or_default(),
        })
    }
}

/// The digest of each file, or None for one that is not there.
async fn contents(files: &FileChanges) -> BTreeMap<PathBuf, Option<String>> {
    let paths = files.changed.iter().chain(&files.removed).cloned().collect::<Vec<_>>();
    let read = |path: PathBuf| {
        let content = std::fs::read(&path).ok().map(|content| crate::tool_history::sha256(&content));
        (path, content)
    };
    tokio::task::spawn_blocking(move || paths.into_iter().map(read).collect()).await.unwrap_or_default()
}

/// Called when a turn has ended and its tools have settled. Without this record a
/// restarted session cannot tell which files the open plan already changed or ran.
pub(crate) async fn save_unfinished_work(session: &Session, turn: &TurnContext) {
    if turn.session_source.is_non_root_agent() {
        return;
    }
    let Some(work) = session.services.session_extension_data.get::<UnfinishedWork>() else {
        return;
    };
    if let Some(ledger) = turn.extension_data.get::<Ledger>() {
        work.runs().proofs = ledger.proofs();
    }
    let plan = session.services.plan_store.execution_snapshot().await;
    if work.missing_baseline || plan.is_none_or(|plan| plan.obligations.unresolved.is_empty()) {
        return;
    }
    if let Some(record) = work.saved() {
        session.record_diagnostic(RECORD_KIND, record).await;
    }
}

/// Replace what this session knew with the record that the reconstructed history ends
/// on. A rollback can reinstall an earlier plan, and the edits it dropped are still on
/// disk. That history has no complete record, and neither has one that was cut off.
pub(in crate::session) async fn restore_unfinished_work(session: &Session, rollout_items: &[RolloutItem]) {
    let known = &session.services.session_extension_data;
    known.remove::<UnfinishedWork>();
    let Some(record) = last_record(session, rollout_items) else {
        return;
    };
    // Restoring reads every listed file.
    let work = tokio::task::spawn_blocking(move || UnfinishedWork::restored(&record)).await;
    if let Ok(Some(work)) = work {
        known.insert(work);
    }
}

fn last_record(session: &Session, rollout_items: &[RolloutItem]) -> Option<Value> {
    for item in rollout_items.iter().rev() {
        match item {
            RolloutItem::EventMsg(EventMsg::TurnStarted(_) | EventMsg::ThreadRolledBack(_)) => return None,
            // A fork continues beside the thread that wrote its copied records.
            RolloutItem::SessionDiagnostics(row) if row.thread_id == session.thread_id => {
                if let Some(saved) = row.observations.iter().find(|saved| saved["kind"] == RECORD_KIND) {
                    return Some(saved["data"].clone());
                }
            }
            _ => {}
        }
    }
    None
}
