//! Bind runtime evidence and held answers to the current work and its published endpoints.

mod behavior;
mod harness;
mod runtime_gap;

pub(crate) use runtime_gap::RuntimeGap;
use super::Session;
use super::TurnContext;
use crate::plan_store::{PlanExecutionSnapshot, PlanLineage};
use crate::tools::context::SharedTurnDiffTracker;
use codex_agent_task_store::{AssignmentId, AttemptId, RepoScope, SourceManifest, capture_source_manifest};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn harness(turn: &TurnContext) -> Arc<harness::Harness> {
    turn.extension_data.get_or_init(|| harness::Harness::discover(turn.cwd().as_path()))
}

pub(crate) fn requires_runtime(turn: &TurnContext) -> bool {
    harness(turn).active()
}

const WORKER_COVERAGE_PENDING: &str =
    "Worker coverage is pending or unavailable; reconcile the exact attempts.";
const MISSING_BASELINE: &str =
    "The resumed plan has no complete pre-restart root edit inventory.";
const CANDIDATE_CHANGED: &str =
    "Input or workspace activity changed while checking the candidate. Recheck the final state.";
const UNKNOWN_COMMAND_EFFECTS: &str =
    "A mutating command supplied no authoritative endpoint inventory.";
const INCOMPLETE_ENDPOINTS: &str =
    "Endpoint coverage is incomplete; the host cannot identify all candidate effects.";
const SNAPSHOT_UNAVAILABLE: &str =
    "The host could not establish the current files for answer delivery.";

// A no-op plan closure can reclaim an otherwise unrelated finished plan.
pub(crate) struct PlanObserved;

#[derive(Default)]
struct Inherited {
    finished: Option<String>,
    work: Arc<UnfinishedWork>,
}

#[derive(Default)]
struct UnfinishedWork {
    previous_tasks: BTreeSet<String>,
    endpoints: crate::turn_diff_tracker::PlanEndpoints,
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
            history.insert(UnfinishedWork { previous_tasks: ids, ..Default::default() });
            history.get_or_init(UnfinishedWork::default)
        };
        Inherited {
            work,
            finished: plan.filter(|p| p.obligations.unresolved.is_empty()).map(|p| p.progress_revision.clone()),
        }
    });
    tracker.inherit_plan_endpoints(&inherited.work.endpoints);
}

async fn active_lineage(session: &Session, turn: &TurnContext) -> Option<Arc<PlanLineage>> {
    let store = &session.services.plan_store;
    let snapshot = store.execution_snapshot().await?;
    let unchanged = turn.extension_data.get::<Inherited>()
        .is_some_and(|base| base.finished.as_ref() == Some(&snapshot.progress_revision));
    if unchanged && turn.extension_data.get::<PlanObserved>().is_none() {
        return None;
    }
    Some(store.delivery_lineage().await)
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
struct DeliveryInputs(Mutex<Bindings>);

pub(crate) fn track(turn: &TurnContext, assignment: AssignmentId, attempt: AttemptId) {
    let inputs = turn.extension_data.get_or_init(DeliveryInputs::default);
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
    let inputs = turn.extension_data.get_or_init(DeliveryInputs::default);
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
        // A receipt attributes changes to its writer, but execution and delivery cover the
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
    let inputs = turn.extension_data.get_or_init(DeliveryInputs::default);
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
    for (id, spawn) in lineage.candidate_delegations(&inherited.work.previous_tasks) {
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

// Track activity that could make an answer stale even if file hashes match.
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

// Checklist progress and evidence recovery alone need not discard an authored answer.
#[derive(Clone)]
pub(crate) struct DeliveryScope {
    revision: Revision,
    lineage: Option<Arc<PlanLineage>>,
    manifest: Option<Arc<Candidate>>,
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
        delivery_scope(session, turn, tracker).await.is_ok_and(|now| self.matches(&now))
    }

    // The Stop receipt may explain the tracker's unknown mutation, but
    // cannot explain away an actual change to an admitted endpoint.
    pub(crate) async fn unchanged_after_hook(&self, session: &Session, turn: &TurnContext) -> bool {
        if self.revision.epoch != session.input_queue.incorporated_user_intent_epoch() {
            return false;
        }
        let _publication = session.services.plan_store.publication_guard().await;
        let lineage = active_lineage(session, turn).await;
        if !self.same_requirements(lineage.as_deref()) {
            return false;
        }
        let Some(manifest) = &self.manifest else { return true };
        if !turn.file_system_sandbox_policy().has_full_disk_read_access() {
            return false;
        }
        let manifest = Arc::clone(manifest);
        tokio::task::spawn_blocking(move || {
            manifest.iter().all(|(root, manifest)| {
                capture_source_manifest(root, &manifest.scopes).is_ok_and(|now| now.sha256 == manifest.sha256)
            })
        }).await.unwrap_or(false)
    }

    fn same_requirements(&self, other: Option<&PlanLineage>) -> bool {
        match (self.lineage.as_deref(), other) {
            (None, None) => true,
            (Some(a), Some(b)) => a.same_delivery_scope(b),
            _ => false,
        }
    }

    pub(crate) fn matches(&self, other: &Self) -> bool {
        self.revision == other.revision
            && self.same_requirements(other.lineage.as_deref())
            && match (&self.manifest, &other.manifest) {
                (None, None) => true,
                (Some(left), Some(right)) => left.len() == right.len()
                    && left.iter().all(|(root, manifest)| {
                        right.get(root).is_some_and(|m| m.sha256 == manifest.sha256)
                    }),
                _ => false,
            }
    }
}

#[derive(Default)]
pub(crate) struct Coverage {
    pub(crate) runtime_gap: Option<RuntimeGap>,
    pub(crate) endpoint_gap: Option<&'static str>,
}

impl Coverage {
    pub(crate) fn is_complete(&self) -> bool {
        self.runtime_gap.is_none() && self.endpoint_gap.is_none()
    }

    pub(crate) fn message(&self) -> Option<String> {
        self.runtime_gap.as_ref().map(RuntimeGap::message)
            .or_else(|| self.endpoint_gap.map(str::to_owned))
    }
}

// A plan update already holds the publication guard and may own a staged
// lineage. Never reacquire the plan lock or snapshot files for a checklist.
pub(crate) async fn plan_coverage(
    session: &Session, turn: &TurnContext, tracker: &SharedTurnDiffTracker,
    epoch: u64, lineage: &Arc<PlanLineage>, closing: &[Delivery],
) -> Coverage {
    observe(session, turn, tracker, epoch, Some(Arc::clone(lineage)), closing, false).await.1
}

async fn observe(
    session: &Session, turn: &TurnContext, tracker: &SharedTurnDiffTracker,
    epoch: u64, lineage: Option<Arc<PlanLineage>>, closing: &[Delivery], for_delivery: bool,
) -> (DeliveryScope, Coverage) {
    let (revision, root_files, mut required) = {
        let t = tracker.lock().await;
        (Revision::new(epoch, &t), lineage.as_ref().and_then(|_| t.plan_endpoints()), behavior::Required::observe(&t, turn))
    };
    let mut coverage = Coverage::default();
    let mut manifest = None;
    let mut bindings_changed = false;
    if let Some(lineage) = lineage.as_deref() {
        let (mut paths, published) = delivered_paths(session, turn, lineage, closing).await;
        if requires_runtime(turn) {
            required.include_workers(&mut paths);
        }
        let missing_baseline = turn.extension_data.get::<Inherited>().is_some_and(|i| i.work.missing_baseline);
        coverage.endpoint_gap = if missing_baseline {
            Some(MISSING_BASELINE)
        } else if revision.command_intent != 0 {
            Some(UNKNOWN_COMMAND_EFFECTS)
        } else if paths.unavailable {
            Some(WORKER_COVERAGE_PENDING)
        } else if let Some(files) = root_files {
            // Only an authored answer needs an endpoint snapshot for later
            // comparison on retry, sibling settlement or after a Stop hook.
            if for_delivery && (!files.is_empty() || !paths.workers.is_empty()) {
                if turn.file_system_sandbox_policy().has_full_disk_read_access() {
                    manifest = tokio::task::spawn_blocking(move || capture(files, paths))
                        .await.ok().flatten().map(Arc::new);
                }
                manifest.is_none().then_some(SNAPSHOT_UNAVAILABLE)
            } else {
                None
            }
        } else {
            Some(INCOMPLETE_ENDPOINTS)
        };
        coverage.runtime_gap = if missing_baseline && requires_runtime(turn) {
            Some(RuntimeGap::MissingBaseline)
        } else {
            required.gap(turn).await
        };
        let inputs = turn.extension_data.get_or_init(DeliveryInputs::default);
        bindings_changed = inputs.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter().any(|(binding, cache)| {
                published.get(binding).is_none_or(|prior| !Arc::ptr_eq(prior, cache))
            });
    } else {
        coverage.runtime_gap = required.gap(turn).await;
    }
    let current = Revision::new(session.input_queue.incorporated_user_intent_epoch(), &*tracker.lock().await);
    if current != revision || bindings_changed {
        coverage.endpoint_gap = Some(CANDIDATE_CHANGED);
        if requires_runtime(turn) {
            coverage.runtime_gap.get_or_insert(RuntimeGap::CandidateChanged);
        }
    }
    (DeliveryScope { revision, lineage, manifest }, coverage)
}

pub(crate) async fn current(
    session: &Session, turn: &TurnContext, tracker: &SharedTurnDiffTracker, for_delivery: bool,
) -> (DeliveryScope, Coverage) {
    let _publication = session.services.plan_store.publication_guard().await;
    let epoch = session.input_queue.incorporated_user_intent_epoch();
    let lineage = active_lineage(session, turn).await;
    observe(session, turn, tracker, epoch, lineage, &[], for_delivery).await
}

pub(crate) async fn delivery_scope(
    session: &Session, turn: &TurnContext, tracker: &SharedTurnDiffTracker,
) -> Result<DeliveryScope, String> {
    let (scope, coverage) = current(session, turn, tracker, true).await;
    match coverage.message() {
        Some(gap) => Err(gap),
        None => Ok(scope),
    }
}
