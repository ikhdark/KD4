//! Bind root self-review and required runtime evidence to the current integrated candidate.

mod behavior;
mod harness;
mod runtime_gap;

pub(crate) use runtime_gap::RuntimeGap;
use super::Session;
use super::TurnContext;
use crate::plan_store::{PlanExecutionSnapshot, PlanLineage};
use crate::tools::context::SharedTurnDiffTracker;
use codex_agent_task_store::{AssignmentId, AttemptId, RepoScope, SourceManifest, capture_source_manifest};
use codex_protocol::plan_tool::{FindingOrigin, ReviewVerdict};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn harness(turn: &TurnContext) -> Arc<harness::Harness> {
    turn.extension_data.get_or_init(|| harness::Harness::discover(turn.cwd().as_path()))
}

pub(crate) fn requires_runtime(turn: &TurnContext) -> bool {
    harness(turn).active()
}

const COMMAND_MUTATION_INTENT: &str =
    "Command mutation intent was observed. Check its effects separately; the review manifest covers tracked paths only.";
const WORKER_COVERAGE_PENDING: &str =
    "Worker coverage is pending or unavailable; reconcile the exact attempts.";
const MISSING_BASELINE: &str =
    "The resumed plan has no complete pre-restart root edit inventory.";
const CANDIDATE_CHANGED_DURING_REVIEW: &str =
    "Input or workspace activity changed during root self-review. Recheck the final candidate.";
const REQUIREMENTS_CHANGED: &str =
    "Requirements changed after root self-review. Check the revised scope.";
const REPEATED_DEFECTS: &str =
    "Two consecutive reviews found new defects on the same path. Reassess the shared cause, fix every confirmed in-scope occurrence, and re-review. Ask only about a material decision the user owns.";

const REVIEW_PACKET_LIMIT: &str = "Self-review requires 1–2048 evidence characters and at most 64 findings, each with a nonblank path and finding of at most 1024 characters. This bounds the receipt, not the findings: preserve the complete inventory and cite it while the outstanding work stays open.";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SelfReview {
    verdict: ReviewVerdict,
    evidence: String,
    #[serde(default)]
    findings: Vec<Finding>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Finding {
    path: String,
    origin: FindingOrigin,
    finding: String,
}

impl SelfReview {
    pub(crate) fn is_clean(&self) -> bool {
        self.verdict == ReviewVerdict::Clean
    }

    pub(crate) fn validate(&self, turn: &TurnContext) -> Result<(), String> {
        if turn.session_source.is_non_root_agent() {
            return Err("self_review belongs to the root's integrated plan".into());
        }
        let invalid = |s: &str, limit| s.trim().is_empty() || s.chars().count() > limit;
        if invalid(&self.evidence, 2048) || self.findings.len() > 64
            || self.findings.iter().any(|f| invalid(&f.path, 1024) || invalid(&f.finding, 1024))
        {
            return Err(REVIEW_PACKET_LIMIT.into());
        }
        match self.verdict {
            ReviewVerdict::Clean if !self.findings.is_empty() => Err("clean cannot have open findings".into()),
            ReviewVerdict::ChangesNeeded if self.findings.is_empty() => Err("changes_needed requires findings".into()),
            _ => Ok(()),
        }
    }
}

#[derive(Default)]
struct Inherited {
    ids: BTreeSet<String>,
    finished: Option<String>,
    work: Arc<UnfinishedWork>,
}

#[derive(Default)]
struct UnfinishedWork {
    previous_tasks: BTreeSet<String>,
    endpoints: crate::turn_diff_tracker::ReviewEndpoints,
    missing_baseline: bool,
}

pub(super) fn forget_reconstructed_work(session: &Session) {
    session.services.session_extension_data.remove::<UnfinishedWork>();
}

pub(super) fn remember_inherited(
    session: &Session, turn: &TurnContext, plan: Option<&PlanExecutionSnapshot>,
    tracker: &mut crate::turn_diff_tracker::TurnDiffTracker,
) {
    if turn.session_source.is_non_root_agent() {
        return;
    }
    // Bind the project before any model-directed changes to checkout markers.
    let _ = harness(turn);
    // Initialize even without a plan: late input may re-enter this same turn.
    let inherited = turn.extension_data.get_or_init(|| {
        let ids = plan.into_iter().flat_map(|p| p.completed_requirement_ids.iter()
            .chain(p.retired_requirement_ids.iter()).chain(p.obligations.unresolved.iter()))
            .cloned().collect::<BTreeSet<_>>();
        let history = &session.services.session_extension_data;
        let work = if let Some(open) = plan.filter(|p| !p.obligations.unresolved.is_empty()) {
            // A cold restore has durable dispatches but no complete root edit ledger.
            // Do not certify just the edits observed after restart.
            history.get_or_init(|| UnfinishedWork {
                missing_baseline: true, previous_tasks: open.completed_requirement_ids.as_ref().clone(),
                ..Default::default()
            })
        } else {
            history.insert(UnfinishedWork { previous_tasks: ids.clone(), ..Default::default() });
            history.get_or_init(UnfinishedWork::default)
        };
        Inherited {
            ids, work,
            finished: plan.filter(|p| p.obligations.unresolved.is_empty()).map(|p| p.progress_revision.clone()),
        }
    });
    tracker.inherit_review_endpoints(&inherited.work.endpoints);
}

async fn active_lineage(session: &Session, turn: &TurnContext) -> Option<Arc<PlanLineage>> {
    let store = &session.services.plan_store;
    let snapshot = store.execution_snapshot().await?;
    let unchanged = turn.extension_data.get::<Inherited>()
        .is_some_and(|base| base.finished.as_ref() == Some(&snapshot.progress_revision));
    if unchanged && turn.extension_data.get::<Latest>().is_none() {
        return None;
    }
    Some(store.review_lineage().await)
}

#[derive(Default)]
struct Paths {
    // One entry per path; a recursive scope subsumes a single-file observation.
    workers: BTreeMap<PathBuf, BTreeMap<String, bool>>,
    unavailable: bool,
    runtime: behavior::Required,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Delivery {
    Spawn(AssignmentId),
    Exact(AssignmentId, AttemptId),
}

struct WorkerPaths {
    root: PathBuf,
    repository_id: String,
    workspace_id: String,
    scopes: Vec<RepoScope>,
    // An incomplete or amended attempt retains the original dispatch baseline.
    baseline: Option<Arc<SourceManifest>>,
}

// Cache only immutable endpoints for committed dispatches. Open bindings
// are read from each lineage, not installed by a speculative observation.
type Bindings = std::collections::HashMap<Delivery, Arc<std::sync::OnceLock<WorkerPaths>>>;
#[derive(Default)]
struct ReviewInputs(Mutex<Bindings>);

pub(crate) fn track(turn: &TurnContext, assignment: AssignmentId, attempt: AttemptId) {
    let inputs = turn.extension_data.get_or_init(ReviewInputs::default);
    inputs.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(Delivery::Exact(assignment, attempt)).or_default();
}

/// Called after durable sync. A reader of the committed lineage must see
/// the newly closed bindings even when the publication waiter was dropped.
pub(crate) fn commit_published(
    staged: codex_conversation::plan_store::StagedPlanUpdate<'_>,
    turn: &TurnContext,
    closing: &[Delivery],
) -> codex_conversation::plan_store::PlanStoreUpdate {
    if closing.is_empty() {
        return staged.commit_published();
    }
    let inputs = turn.extension_data.get_or_init(ReviewInputs::default);
    let mut committed = inputs.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let update = staged.commit_published();
    for &binding in closing {
        match binding {
            // A reopened assignment may now own a different attempt. Never
            // reuse the endpoint cache from its previous manual settlement.
            Delivery::Spawn(_) => { committed.insert(binding, Default::default()); }
            Delivery::Exact(..) => { committed.entry(binding).or_default(); }
        }
    }
    update
}

async fn worker_paths(session: &Session, turn: &TurnContext, delivery: Delivery) -> Option<WorkerPaths> {
    let coordinator = session.services.agent_control.task_coordinator();
    let assignment = match delivery {
        Delivery::Spawn(id) | Delivery::Exact(id, _) => id,
    };
    let mut baseline = None;
    let owner = coordinator.get_agent_task_authorization(assignment).await.ok()?;
    let mut scopes = owner.assignment.write_scope.clone();
    if !scopes.is_empty() {
        let attempt = match delivery {
            Delivery::Spawn(_) => owner.current_attempt.attempt_id,
            Delivery::Exact(_, attempt) => attempt,
        };
        let (record, receipt) = coordinator.store()?.get_agent_attempt(assignment, attempt).await.ok()?;
        let receipt = receipt?;
        if receipt.assignment_id != assignment || receipt.attempt_id != attempt {
            return None;
        }
        let owns_runtime = harness(turn).owns(std::path::Path::new(&owner.repo_root));
        let first_handoff = (record.ordinal == 0 && receipt.status.is_success())
            .then_some(receipt.handoff_source_manifest.as_ref()).flatten();
        let before = if first_handoff.is_some() || owns_runtime {
            codex_agent_task_store::dispatch_manifest(&owner.assignment, None).ok()
        } else {
            None
        };
        // A receipt attributes changes to its writer, but review covers the
        // candidate, including scoped changes attributed to another writer.
        if let (Some(after), Some(before)) = (first_handoff, before.as_ref())
            && receipt.dispatch_manifest_sha256.as_deref() == Some(before.sha256.as_str())
            && after.matches_source_scope(&before.repository_id, &before.workspace_id, &before.scopes)
            && after.verify().is_ok()
        {
            scopes = before.changes_to(after).into_iter()
                .map(|(path, _)| RepoScope { path: path.to_owned(), recursive: false }).collect();
        } else if owns_runtime {
            // Failed or corrected attempts need a live comparison against
            // the original baseline, not just the last attempt's own writes.
            baseline = Some(Arc::new(before?));
        }
    }
    Some(WorkerPaths {
        root: owner.repo_root.into(),
        repository_id: owner.assignment.repository_id.clone(),
        workspace_id: owner.assignment.workspace_id.clone(),
        scopes,
        baseline,
    })
}

async fn delivered_paths(
    session: &Session, turn: &TurnContext, lineage: &PlanLineage, closing: &[Delivery],
) -> (Paths, Bindings) {
    let inputs = turn.extension_data.get_or_init(ReviewInputs::default);
    let published = inputs.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    let mut bindings = published.clone();
    let sender = session.thread_id.to_string();
    for binding in closing.iter().copied().chain(lineage.open_spawn_bindings(&sender)
        .map(|(_, binding)| Delivery::Spawn(binding.assignment_id)))
    {
        // An open assignment follows the current attempt even after a rollback.
        // Its observation must not fill the cache of a later settlement.
        bindings.insert(binding, Default::default());
    }
    let mut paths = Paths::default();
    let inherited = turn.extension_data.get_or_init(Inherited::default);
    let mut followups = Vec::new();
    for (id, spawn) in lineage.review_delegations(&inherited.work.previous_tasks) {
        match spawn {
            Some(spawn) if spawn.sender_thread_id == sender => {
                // Rehydrate settled writers as well as open ones. Exact attempts
                // retained by the dispatch owner take precedence over latest.
                if !published.keys().any(|key| matches!(key, Delivery::Exact(id, _) if *id == spawn.assignment_id)) {
                    bindings.entry(Delivery::Spawn(spawn.assignment_id)).or_default();
                }
            }
            Some(_) => paths.unavailable = true,
            None => followups.push(id),
        }
    }
    if !followups.is_empty() {
        let coordinator = session.services.agent_control.task_coordinator();
        let statuses = match (coordinator.store(), coordinator.root_session_id()) {
            (Some(store), Some(root)) => store.followup_statuses(&root, &sender, &followups).await.ok(),
            _ => None,
        };
        for id in followups {
            match statuses.as_ref().and_then(|rows| rows.get(id)) {
                Some(status) => match status.observed_attempt() {
                    Some((assignment, attempt)) => {
                        bindings.entry(Delivery::Exact(assignment, attempt)).or_default();
                    }
                    None => paths.unavailable = true,
                },
                None => paths.unavailable = true,
            }
        }
    }
    for (&binding, cache) in &bindings {
        let worker = if let Some(cached) = cache.get() {
            cached
        } else {
            let Some(worker) = worker_paths(session, turn, binding).await else {
                paths.unavailable = true;
                continue;
            };
            cache.get_or_init(|| worker)
        };
        paths.runtime.include_worker(worker, turn).await;
        if !worker.scopes.is_empty() {
            let files = paths.workers.entry(worker.root.clone()).or_default();
            for scope in &worker.scopes {
                *files.entry(scope.path.clone()).or_default() |= scope.recursive;
            }
        }
    }
    (paths, published)
}

type Candidate = BTreeMap<PathBuf, SourceManifest>;

fn capture(root_files: Vec<PathBuf>, mut paths: Paths) -> Option<Candidate> {
    for file in root_files {
        let parent = file.parent()?;
        let root = codex_git_utils::get_git_repo_root(parent).unwrap_or_else(|| parent.to_owned());
        let relative = file.strip_prefix(&root).ok()?.to_str()?.replace('\\', "/");
        paths.workers.entry(root).or_default().entry(relative).or_insert(false);
    }
    paths.workers.into_iter().map(|(root, files)| {
        let scopes = files.into_iter().map(|(path, recursive)| RepoScope { path, recursive }).collect::<Vec<_>>();
        Some((root.clone(), capture_source_manifest(&root, &scopes).ok()?))
    }).collect()
}

// Capture policy is separate from semantic acceptance: a command with mutation
// intent has no authoritative endpoint set, even if the patch hashes still match.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Revision {
    epoch: u64,
    edits: u64,
    command_intent: u64,
    unproven_commands: u64,
}

impl Revision {
    fn new(epoch: u64, tracker: &crate::turn_diff_tracker::TurnDiffTracker) -> Self {
        Self {
            epoch,
            edits: tracker.attributed_mutation_revision(),
            command_intent: tracker.command_mutation_intent_revision(),
            unproven_commands: tracker.unproven_command_revision(),
        }
    }
}

struct Record {
    review: SelfReview,
    revision: Revision,
    candidate: Option<Candidate>,
    repeated: bool,
}

#[derive(Clone)]
struct Published {
    record: Arc<Record>,
    lineage: Arc<PlanLineage>,
}

// The answer and the latest review must describe the same work. Checklist
// progress and evidence recovery alone need not discard an authored answer.
#[derive(Clone)]
pub(crate) struct DeliveryScope {
    revision: Revision,
    lineage: Option<Arc<PlanLineage>>,
    record: Option<Arc<Record>>,
}

// Attach to the actual exec/wait call, not the last cell to finish.
#[derive(Default)]
struct Admissions(Mutex<BTreeMap<String, DeliveryScope>>);

impl DeliveryScope {
    pub(crate) fn admit(self, turn: &TurnContext, call: &str) {
        turn.extension_data.get_or_init(Admissions::default).0.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).insert(call.to_owned(), self);
    }

    pub(crate) fn take(turn: &TurnContext, call: &str) -> Option<Self> {
        turn.extension_data.get::<Admissions>()?.0.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).remove(call)
    }

    pub(crate) async fn is_current(
        &self, session: &Session, turn: &TurnContext, tracker: &SharedTurnDiffTracker,
    ) -> bool {
        current(session, turn, tracker).await.0.is_ok_and(|now| self.matches(&now))
    }

    // The Stop receipt may explain the tracker's unknown mutation, but
    // cannot explain away an actual change to an admitted endpoint.
    pub(crate) async fn unchanged_after_hook(&self, session: &Session, turn: &TurnContext) -> bool {
        if self.revision.epoch != session.input_queue.incorporated_user_intent_epoch() {
            return false;
        }
        let _publication = session.services.plan_store.publication_guard().await;
        let lineage = active_lineage(session, turn).await;
        let record = turn.extension_data.get::<Latest>().and_then(|last| {
            last.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref().map(|latest| Arc::clone(&latest.record))
        });
        // The hook receipt accounts for the clock only. A renewed clean
        // report is equivalent only under the ordinary scope comparison.
        if !self.matches(&Self { revision: self.revision, lineage, record }) {
            return false;
        }
        let Some(record) = &self.record else { return true };
        if !turn.file_system_sandbox_policy().has_full_disk_read_access() {
            return false;
        }
        let record = Arc::clone(record);
        tokio::task::spawn_blocking(move || {
            record.candidate.as_ref().is_some_and(|candidate| candidate.iter().all(|(root, manifest)| {
                capture_source_manifest(root, &manifest.scopes).is_ok_and(|now| now.sha256 == manifest.sha256)
            }))
        }).await.unwrap_or(false)
    }

    pub(crate) fn matches(&self, other: &Self) -> bool {
        if self.revision != other.revision {
            return false;
        }
        match (&self.lineage, &other.lineage) {
            (None, None) => return true,
            (Some(a), Some(b)) if a.same_review_scope(b) => {}
            _ => return false,
        }
        match (&self.record, &other.record) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || (a.revision == b.revision
                && a.review.is_clean() && b.review.is_clean()
                && a.candidate.as_ref().zip(b.candidate.as_ref()).is_some_and(|(left, right)| {
                    left.len() == right.len() && left.iter().all(|(root, manifest)| {
                        right.get(root).is_some_and(|m| m.sha256 == manifest.sha256)
                    })
                })),
            _ => false,
        }
    }
}

#[derive(Default)]
struct Latest(Mutex<Option<Published>>);

pub(crate) struct Observation {
    revision: Revision,
    record: Option<Arc<Record>>,
    submitted: bool,
    gap: Option<String>,
    runtime_gap: Option<RuntimeGap>,
    notices: Vec<String>,
}

pub(crate) struct Coverage {
    pub(crate) gap: Option<String>,
    pub(crate) runtime_gap: Option<RuntimeGap>,
    pub(crate) notices: Vec<String>,
    pub(crate) references: Vec<String>,
}

pub(crate) async fn observe(
    session: &Session,
    turn: &TurnContext,
    tracker: &SharedTurnDiffTracker,
    epoch: u64,
    submitted: Option<SelfReview>,
    lineage: &PlanLineage,
) -> Observation {
    observe_update(session, turn, tracker, epoch, submitted, lineage, &[]).await
}

pub(crate) async fn observe_update(
    session: &Session,
    turn: &TurnContext,
    tracker: &SharedTurnDiffTracker,
    epoch: u64,
    submitted: Option<SelfReview>,
    lineage: &PlanLineage,
    closing: &[Delivery],
) -> Observation {
    let (root_files, revision, mut notices, mut tracker_required) = {
        let t = tracker.lock().await;
        (t.review_endpoints(), Revision::new(epoch, &t), t.review_notices(), behavior::Required::observe(&t, turn))
    };
    let (mut paths, published) = delivered_paths(session, turn, lineage, closing).await;
    if requires_runtime(turn) {
        tracker_required.include_workers(&mut paths);
    }
    let prior = turn.extension_data.get::<Latest>().and_then(|last| {
        last.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    });
    if revision.command_intent != 0 {
        notices.push(COMMAND_MUTATION_INTENT.into());
    }
    let missing_baseline = turn.extension_data.get::<Inherited>().is_some_and(|i| i.work.missing_baseline);
    let mut gap = if missing_baseline {
        Some(MISSING_BASELINE.to_owned())
    } else if revision.command_intent != 0 {
        Some("A mutating command supplied no authoritative endpoint inventory.".to_owned())
    } else if paths.unavailable {
        Some(WORKER_COVERAGE_PENDING.to_owned())
    } else if root_files.is_none() {
        Some("Endpoint coverage is incomplete; the host cannot identify all candidate effects.".to_owned())
    } else {
        None
    };
    let no_report = submitted.is_none() && prior.is_none();
    if no_report && gap.is_none()
        && (!paths.workers.is_empty() || root_files.as_ref().is_some_and(|files| !files.is_empty()))
    {
        gap = Some("No root self-review recorded for this turn's edited candidate.".into());
    }
    let mut candidate = if !no_report && gap.is_none() && let Some(files) = root_files
        && turn.file_system_sandbox_policy().has_full_disk_read_access()
    {
        tokio::task::spawn_blocking(move || capture(files, paths)).await.ok().flatten()
    } else { None };
    let mut runtime_gap = if missing_baseline && requires_runtime(turn) {
        Some(RuntimeGap::MissingBaseline)
    } else {
        tracker_required.gap(turn).await
    };
    let current = {
        let t = tracker.lock().await;
        Revision::new(session.input_queue.incorporated_user_intent_epoch(), &t)
    };
    // Include the blocking capture window and the no-report path.
    let inputs = turn.extension_data.get_or_init(ReviewInputs::default);
    let changed = inputs.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter().any(|(binding, cache)| {
            published.get(binding).is_none_or(|before| !Arc::ptr_eq(before, cache))
        });
    if current != revision || changed {
        candidate = None;
        gap = Some(CANDIDATE_CHANGED_DURING_REVIEW.into());
        if requires_runtime(turn) {
            runtime_gap.get_or_insert(RuntimeGap::CandidateChanged);
        }
    }
    let publish = submitted.is_some();
    let record = if let Some(review) = submitted {
        let repeated = prior.is_some_and(|prior| {
            let old = prior.record;
            review.verdict == ReviewVerdict::ChangesNeeded
                && old.review.verdict == ReviewVerdict::ChangesNeeded
                && review.findings.iter().any(|f| f.origin == FindingOrigin::New
                    && old.review.findings.iter().any(|p| p.origin == FindingOrigin::New && p.path == f.path))
        });
        Some(Arc::new(Record { review, revision, candidate, repeated }))
    } else {
        if let Some(previous) = &prior {
            let old = &previous.record;
            if !lineage.same_review_scope(&previous.lineage) {
                gap.get_or_insert_with(|| REQUIREMENTS_CHANGED.into());
            }
            if let (Some(before), Some(after)) = (&old.candidate, &candidate) {
                let mut changed = BTreeSet::new();
                for root in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
                    match (before.get(root), after.get(root)) {
                        (Some(a), Some(b)) if a.sha256 != b.sha256 => {
                            let left = a.entries.iter().collect::<BTreeSet<_>>();
                            let right = b.entries.iter().collect::<BTreeSet<_>>();
                            changed.extend(left.symmetric_difference(&right).map(|e| root.join(&e.path)));
                            gap = Some("Review manifest changed.".into());
                        }
                        (Some(a), None) | (None, Some(a)) => {
                            gap = Some("Review manifest changed.".into());
                            changed.extend(a.entries.iter().map(|e| root.join(&e.path)));
                        }
                        _ => {}
                    }
                }
                if !changed.is_empty() {
                    gap = Some(format!("{} paths changed since root self-review (first 12): {:?}.",
                        changed.len(), changed.iter().take(12).collect::<Vec<_>>()));
                }
            } else {
                gap.get_or_insert_with(|| "Root review coverage could not be rechecked.".into());
            }
            if old.revision != revision {
                gap.get_or_insert_with(|| "Input, edits or unproven command activity changed after root self-review.".into());
            }
        }
        prior.map(|previous| previous.record)
    };
    if let Some(entry) = &record {
        if entry.candidate.is_none() {
            gap.get_or_insert_with(|| "Root self-review has no complete candidate manifest.".into());
        }
        if entry.repeated {
            notices.push(REPEATED_DEFECTS.into());
        }
        let outcome = match entry.review.verdict {
            ReviewVerdict::Clean => "clean",
            ReviewVerdict::ChangesNeeded => "changes needed",
            ReviewVerdict::InsufficientEvidence => "insufficient evidence",
        };
        if gap.is_some() || !entry.review.is_clean() {
            gap = Some(format!("Root self-review: {outcome} ({} open findings). {}",
                entry.review.findings.len(), gap.unwrap_or_default()));
        }
    }
    Observation { revision, record, submitted: publish, gap, runtime_gap, notices }
}

/// Use the same active plan and published verdict for admission, retries,
/// sibling settlement, and the final completion assessment.
pub(crate) async fn current(
    session: &Session, turn: &TurnContext, tracker: &SharedTurnDiffTracker,
) -> (Result<DeliveryScope, String>, Option<Coverage>) {
    let _publication = session.services.plan_store.publication_guard().await;
    let epoch = session.input_queue.incorporated_user_intent_epoch();
    let Some(lineage) = active_lineage(session, turn).await else {
        let (revision, required) = {
            let t = tracker.lock().await;
            (Revision::new(epoch, &t), behavior::Required::observe(&t, turn))
        };
        let scope = DeliveryScope { revision, lineage: None, record: None };
        if !requires_runtime(turn) {
            return (Ok(scope), None);
        }
        let gap = required.gap(turn).await;
        let current = Revision::new(session.input_queue.incorporated_user_intent_epoch(), &*tracker.lock().await);
        let Some(gap) = gap.or_else(|| (current != revision).then_some(RuntimeGap::CandidateChanged)) else {
            return (Ok(scope), None);
        };
        return (Err(gap.message()), Some(Coverage {
            gap: None, runtime_gap: Some(gap), notices: Vec::new(), references: Vec::new(),
        }));
    };
    let observation = observe(session, turn, tracker, epoch, None, &lineage).await;
    let scope = match observation.runtime_gap.as_ref().map(RuntimeGap::message).or_else(|| observation.gap.clone()) {
        Some(gap) => Err(gap),
        None => Ok(DeliveryScope {
            revision: observation.revision, lineage: Some(lineage), record: observation.record.clone(),
        }),
    };
    (scope, Some(observation.assessment()))
}

impl Observation {
    pub(crate) fn permits_checked_delivery(&self) -> bool {
        self.gap.is_none() && self.runtime_gap.is_none()
    }

    pub(crate) fn check_closure(&self, resolves_input: bool) -> Result<(), crate::FunctionCallError> {
        if (resolves_input || self.submitted && self.record.as_ref().is_some_and(|r| r.review.is_clean()))
            && let Some(gap) = &self.runtime_gap
        {
            return Err(crate::FunctionCallError::RespondToModel(gap.message()));
        }
        Ok(())
    }

    pub(crate) async fn publish(
        self, turn: &TurnContext, tracker: &SharedTurnDiffTracker, lineage: &Arc<PlanLineage>,
    ) -> Option<serde_json::Value> {
        // Even a no-op closure with a missing report assessed this plan
        // in the current turn; it is no longer unrelated finished history.
        let latest = turn.extension_data.get_or_init(Latest::default);
        if self.submitted && let Some(record) = &self.record {
            *latest.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Published {
                record: Arc::clone(record),
                lineage: Arc::clone(lineage),
            });
            if record.candidate.is_some() {
                tracker.lock().await.mark_reviewed();
            }
        }
        let inherited = turn.extension_data.get_or_init(Inherited::default);
        Some(serde_json::json!({
            "assessor":"root_self_review",
            "submitted":self.submitted,
            "requirements":lineage.review_counts(&inherited.ids),
            "report":self.record.as_ref().map(|r| &r.review),
            "manifest_sha256":self.record.iter().flat_map(|r| r.candidate.iter())
                .flat_map(|m| m.values().map(|s| &s.sha256)).collect::<Vec<_>>(),
            "gap":self.runtime_gap.as_ref().map(RuntimeGap::message).or(self.gap), "notices":self.notices,
        }))
    }

    pub(crate) fn assessment(self) -> Coverage {
        let mut references = Vec::new();
        // A historical clean report and its hashes are not evidence for a stale candidate.
        if let Some(entry) = self.record && (self.gap.is_none() && self.runtime_gap.is_none() || !entry.review.is_clean()) {
            references.push(format!("root_self_review:{}", serde_json::json!(entry.review.verdict).as_str().unwrap_or_default()));
            if let Some(manifests) = &entry.candidate {
                references.extend(manifests.values().map(|m| format!("native:review_manifest:{}", m.sha256)));
            }
        }
        Coverage { gap: self.gap, runtime_gap: self.runtime_gap, notices: self.notices, references }
    }
}
