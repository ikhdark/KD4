//! Bind runtime evidence and held answers to the current work and its published endpoints.

mod behavior;

pub(super) const COMMAND_EDITS: &str = "command_edits";
pub(super) const RUNS_OF_CHANGES: &str = "runs_of_changes";
mod beside;
mod deletions;
mod project;
mod route;
mod run_record;
mod runnable;
mod runtime_gap;
mod unfinished_work;

pub(crate) use beside::is_beside;
pub(crate) use beside::may_continue_work;
pub(crate) use beside::remember_start;
pub(super) use route::first_run_route;
pub(super) use run_record::record_runs;
pub(crate) use runtime_gap::RuntimeGap;
use runtime_gap::Uncovered;
pub(crate) use runtime_gap::ask_again;
pub(crate) use unfinished_work::record_worker_edits;
pub(super) use unfinished_work::restore_unfinished_work;
pub(crate) use unfinished_work::save_command_edits;
pub(crate) use unfinished_work::save_unfinished_work;
use unfinished_work::UnfinishedWork;
use super::Session;
use super::TurnContext;
use crate::plan_store::{PlanExecutionSnapshot, PlanLineage};
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::handlers::workspace::changed_by_others;
use codex_agent_task_store::{AssignmentId, AttemptId, RepoScope, SourceManifest};
use codex_verification::adapter::FileChanges;
use codex_verification::changes::can_run;
use codex_verification::runs::Ran;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn project(turn: &TurnContext) -> Arc<project::Project> {
    turn.extension_data.get_or_init(|| project::Project::discover(turn.cwd().as_path()))
}

// A no-op plan closure can reclaim an otherwise unrelated finished plan.
pub(crate) struct PlanObserved;

#[derive(Default)]
struct Inherited {
    finished: Option<String>,
    /// The last turn of this work ended without an answer, so what comes next, unless it asks
    /// something, is about it.
    was_cut_off: bool,
    work: Arc<UnfinishedWork>,
}

pub(super) fn remember_inherited(
    session: &Session, turn: &TurnContext, plan: Option<&PlanExecutionSnapshot>,
    tracker: &mut crate::turn_diff_tracker::TurnDiffTracker,
) {
    if turn.session_source.is_non_root_agent() {
        return;
    }
    // Bind the project before any model-directed changes to checkout markers.
    let _ = project(turn);
    // Initialize even without a plan: late input may re-enter this same turn.
    let inherited = turn.extension_data.get_or_init(|| {
        let ids = plan.into_iter().flat_map(|p| p.completed_requirement_ids.iter()
            .chain(p.withdrawn_requirement_ids.iter()).chain(p.obligations.unresolved.iter()))
            .cloned().collect::<BTreeSet<_>>();
        let history = &session.services.session_extension_data;
        let open_plan = plan.filter(|p| !p.obligations.unresolved.is_empty());
        let was_cut_off = history.get::<UnfinishedWork>()
            .is_some_and(|work| work.was_cut_off() && (open_plan.is_some() || !work.endpoints.is_empty()));
        let work = match (open_plan, history.get::<UnfinishedWork>()) {
            // A restart without a saved inventory has durable dispatches but no complete
            // root edit ledger. Do not certify just the edits observed after it.
            (Some(open), _) => {
                let work = history.get_or_init(|| UnfinishedWork::unknown(open.completed_requirement_ids.as_ref().clone()));
                work.go_on();
                work
            }
            // The turn that made these edits was interrupted before it could say what has not run.
            (None, Some(work)) if !work.is_answered() => work,
            (None, _) => {
                history.insert(UnfinishedWork::new(ids));
                history.get_or_init(UnfinishedWork::default)
            }
        };
        // A settled dispatch can still own edits the root never answered for.
        let finished = plan.filter(|p| p.obligations.unresolved.is_empty() && !work.has_delegations(p));
        Inherited {
            was_cut_off,
            work,
            finished: finished.map(|p| p.progress_revision.clone()),
        }
    });
    tracker.inherit_plan_endpoints(&inherited.work.endpoints);
}

/// The unfinished work that this turn continues, or its own.
fn work(turn: &TurnContext) -> Arc<UnfinishedWork> {
    Arc::clone(&turn.extension_data.get_or_init(Inherited::default).work)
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
    unavailable: bool,
    runtime: behavior::Required,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Delivery {
    Spawn(AssignmentId),
    Exact(AssignmentId, AttemptId),
}

/// Files that a worker may have changed, where they count. No scopes: none of them.
#[derive(PartialEq, Eq)]
struct WorkerPaths {
    attempt: AttemptId,
    root: PathBuf,
    repository_id: String,
    workspace_id: String,
    scopes: Vec<RepoScope>,
    // An incomplete or amended attempt retains the original dispatch baseline, and so
    // does work from another worktree: only what was merged differs from it here.
    baseline: Option<Arc<SourceManifest>>,
    layouts: codex_agent_task_store::HostLayouts,
    unsealed: bool,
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
    let owner = coordinator.get_agent_task_authorization(assignment).await.ok()?;
    let attempt = match delivery {
        Delivery::Spawn(_) => owner.current_attempt.attempt_id,
        Delivery::Exact(_, attempt) => attempt,
    };
    let mut paths = WorkerPaths {
        attempt,
        root: owner.repo_root.into(),
        repository_id: owner.assignment.repository_id.clone(),
        workspace_id: owner.assignment.workspace_id.clone(),
        scopes: Vec::new(),
        baseline: None,
        layouts: Default::default(),
        unsealed: false,
    };
    if owner.assignment.write_scope.is_empty() {
        return Some(paths);
    }
    let (record, receipt) = coordinator.store()?.get_agent_attempt(assignment, attempt).await.ok()?;
    paths.unsealed = receipt.is_none();
    if receipt.as_ref().is_some_and(|r| r.assignment_id != assignment || r.attempt_id != attempt) {
        return None;
    }
    let project = project(turn);
    let merged_into = project.merges(&paths.root, &owner.assignment).ok()?;
    let mut before = codex_agent_task_store::dispatch_manifest(&owner.assignment, None).ok()?;
    // A receipt attributes changes to its writer, but execution and delivery cover the
    // candidate, including scoped changes attributed to another writer of this session.
    let after = receipt.as_ref().and_then(|r| r.handoff_source_manifest.as_ref()).filter(|after|
        after.matches_source_scope(&before.repository_id, &before.workspace_id, &before.scopes)
            && after.verify().is_ok()
    );
    let changed = match after {
        Some(after) => {
            let sealed_at = Some(after.captured_at.timestamp());
            Some(own_changes(session, turn, &paths.root, &before, after, sealed_at).await)
        }
        None => None,
    };
    let first_handoff = record.ordinal == 0 && receipt.as_ref().is_some_and(|r| {
        r.status.is_success() && r.dispatch_manifest_sha256.as_deref() == Some(before.sha256.as_str())
    });
    match (changed, merged_into) {
        (Some(changed), Some(_)) => {
            before.retain(&changed);
            paths.scopes = files(changed);
            paths.baseline = Some(Arc::new(before));
        }
        (Some(changed), None) if first_handoff => {
            paths.scopes = files(changed);
            let sealed = receipt?;
            let after = sealed.handoff_source_manifest?;
            // Only transfer evidence bound to this exact successful handoff. The live
            // file is checked separately at assessment, including on cached deliveries.
            let mut layouts = sealed.host_layouts;
            for entry in &after.entries {
                if let Some(layout) = layouts.remove(&entry.path)
                    && entry.content_hash.as_ref() == Some(&layout.current_sha256)
                {
                    paths.layouts.insert(entry.path.clone(), layout);
                }
            }
        }
        // Failed or corrected attempts need a live comparison against
        // the original baseline, not just the last attempt's own writes.
        _ => {
            paths.scopes = owner.assignment.write_scope.clone();
            paths.baseline = Some(Arc::new(before));
        }
    }
    if let Some(root) = merged_into {
        paths.root = root.to_owned();
        paths.workspace_id = codex_agent_task_store::repository_workspace_id(root).ok()?;
    }
    Some(paths)
}

/// The thread by which the shared record of edits knows this session and its agents.
pub(crate) async fn root_thread(session: &Session) -> String {
    let root = session.services.agent_control.root_session_for_permissions(session.thread_id).await;
    root.as_deref().unwrap_or(session).thread_id.to_string()
}

/// The files below `root` whose content differs between two states of a worker's scope, without those
/// that only other sessions changed. They answer for their own edits. The later state is the one on
/// disk, or was sealed in that second.
async fn own_changes(
    session: &Session, turn: &TurnContext, root: &Path, before: &SourceManifest, after: &SourceManifest,
    sealed_at: Option<i64>,
) -> BTreeSet<String> {
    let content = |manifest: &SourceManifest, name: &str| manifest.entries.iter()
        .find(|entry| entry.path == name).and_then(|entry| entry.content_hash.clone());
    let mut changed = before.content_changes_to(after).into_iter()
        .map(|(name, _)| name.to_owned()).collect::<BTreeSet<_>>();
    let files = changed.iter().map(|name| (root.join(name), content(before, name), content(after, name))).collect();
    let others = changed_by_others(turn.config.codex_home.as_path(), &root_thread(session).await, files, sealed_at).await;
    changed.retain(|name| !others.contains(&root.join(name)));
    changed
}

fn files(paths: BTreeSet<String>) -> Vec<RepoScope> {
    paths.into_iter().map(|path| RepoScope { path, recursive: false }).collect()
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
    let unstarted = crate::tools::handlers::multi_agents_v2::UnstartedSpawns::of(session);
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
            // A queued worker has changed nothing yet.
            None if unstarted.holds_row(id) => {}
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
    // An open spawn can resolve to an exact attempt already in this pass.
    // Share only identical sealed evidence, never a live scan across assessments.
    let mut checked = std::collections::HashMap::new();
    for (&binding, cache) in &bindings {
        let worker = if let Some(cached) = cache.get() {
            cached
        } else {
            let Some(worker) = worker_paths(session, turn, binding).await else {
                paths.unavailable = true;
                continue;
            };
            // Interrupted workers may have written before sealing. Compare the live scope
            // with dispatch, but never cache it in place of a future receipt.
            if worker.unsealed {
                paths.runtime.include_worker(session, turn, &worker).await;
                continue;
            }
            cache.get_or_init(|| worker)
        };
        if checked.insert(worker.attempt, worker) != Some(worker) {
            paths.runtime.include_worker(session, turn, worker).await;
        }
    }
    (paths, published)
}

// Track activity that could make an answer stale even if file hashes match.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Revision {
    epoch: u64,
    edits: u64,
    unproven_commands: u64,
}

impl Revision {
    fn new(epoch: u64, tracker: &crate::turn_diff_tracker::TurnDiffTracker) -> Self {
        Self {
            epoch,
            edits: tracker.attributed_mutation_revision(),
            unproven_commands: tracker.unproven_command_revision(),
        }
    }
}

// Checklist progress and evidence recovery alone need not discard an authored answer.
#[derive(Clone)]
pub(crate) struct DeliveryScope {
    revision: Revision,
    lineage: Option<Arc<PlanLineage>>,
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
        let Candidate { scope, gap, .. } = current(session, turn, tracker).await;
        !gap.is_some_and(|gap| gap.holds_answer(turn)) && self.matches(&scope)
    }

    pub(crate) async fn unchanged_after_hook(&self, session: &Session, turn: &TurnContext) -> bool {
        if self.revision.epoch != session.input_queue.incorporated_user_intent_epoch() {
            return false;
        }
        let _publication = session.services.plan_store.publication_guard().await;
        let lineage = active_lineage(session, turn).await;
        self.same_requirements(lineage.as_deref())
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
    }
}

// A plan update already holds the publication guard and may own a staged
// lineage. Never reacquire the plan lock or snapshot files for a checklist.
// It is work on the plan itself, so the turn does not stand beside it.
pub(crate) async fn plan_gap(
    session: &Session, turn: &TurnContext, tracker: &SharedTurnDiffTracker,
    epoch: u64, lineage: &Arc<PlanLineage>, closing: &[Delivery],
) -> Option<RuntimeGap> {
    observe(session, turn, tracker, epoch, Some(Arc::clone(lineage)), closing, false).await.gap
}

/// The finished work as it is now, and what the runs so far say about it.
pub(crate) struct Candidate {
    pub(crate) scope: DeliveryScope,
    pub(crate) gap: Option<RuntimeGap>,
    /// Outstanding failures for individual linked workloads.
    pub(crate) failed_last: Option<String>,
    /// The runs that cover the changed files.
    pub(crate) ran: Vec<Ran>,
}

/// A finished answer, a plan update and a receipt wait for their check. One that takes longer than this
/// leaves open what has run, and says so.
const CHECK_LIMIT: std::time::Duration = std::time::Duration::from_secs(20);

/// How often a check starts again on the state that something else left meanwhile.
const MAX_REPEATED_CHECKS: usize = 2;

async fn within_limit<T>(check: impl Future<Output = T>) -> Option<T> {
    tokio::time::timeout(CHECK_LIMIT, check).await.ok()
}

/// Something can move while this looks, such as a worker that settles. Looking again is this check's
/// own work. The model is asked only about a state that keeps moving, or about a new message.
async fn observe(
    session: &Session, turn: &TurnContext, tracker: &SharedTurnDiffTracker,
    epoch: u64, lineage: Option<Arc<PlanLineage>>, closing: &[Delivery], is_beside: bool,
) -> Candidate {
    let mut candidate = observe_once(session, turn, tracker, epoch, lineage.clone(), closing, is_beside).await;
    let repeats = within_limit(async {
        for _ in 0..MAX_REPEATED_CHECKS {
            let moved = matches!(candidate.gap, Some(RuntimeGap::CandidateChanged));
            if !moved || session.input_queue.incorporated_user_intent_epoch() != epoch {
                break;
            }
            let next = observe_once(session, turn, tracker, epoch, lineage.clone(), closing, is_beside).await;
            if matches!(next.gap, Some(RuntimeGap::Unfinished)) {
                break;
            }
            candidate = next;
        }
    }).await;
    if repeats.is_none() {
        tracing::info!(turn_id = %turn.sub_id, "the finished work kept moving until the limit of its check");
    }
    candidate
}

async fn observe_once(
    session: &Session, turn: &TurnContext, tracker: &SharedTurnDiffTracker,
    epoch: u64, lineage: Option<Arc<PlanLineage>>, closing: &[Delivery], is_beside: bool,
) -> Candidate {
    let (scope, mut required) = {
        let tracker = tracker.lock().await;
        let scope = DeliveryScope { revision: Revision::new(epoch, &tracker), lineage };
        (scope, behavior::Required::observe(&tracker))
    };
    let missing_baseline = turn.extension_data.get::<Inherited>().is_some_and(|i| i.work.missing_baseline);
    let assessed = within_limit(async {
        let mut published = None;
        if let Some(lineage) = scope.lineage.as_deref() {
            let (mut paths, bindings) = delivered_paths(session, turn, lineage, closing).await;
            required.include_workers(&mut paths);
            published = Some(bindings);
        }
        (required.assess(session, turn, is_beside).await, published)
    }).await;
    let is_unfinished = assessed.is_none();
    let (behavior::Assessed { gap, failed_last, ran }, published) = assessed.unwrap_or_default();
    // All of this took time. Compare with the state that it started from.
    let bindings_changed = published.is_some_and(|published| {
        let inputs = turn.extension_data.get_or_init(DeliveryInputs::default);
        inputs.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter().any(|(binding, cache)| {
                published.get(binding).is_none_or(|prior| !Arc::ptr_eq(prior, cache))
            })
    });
    let now = Revision::new(session.input_queue.incorporated_user_intent_epoch(), &*tracker.lock().await);
    let moved = now != scope.revision || bindings_changed;
    let gap = gap
        .or(moved.then_some(RuntimeGap::CandidateChanged))
        .or(missing_baseline.then_some(RuntimeGap::MissingBaseline))
        .or(is_unfinished.then_some(RuntimeGap::Unfinished));
    let failed_last = runtime_gap::failure_notes(&failed_last);
    Candidate { scope, gap, failed_last, ran }
}

pub(crate) async fn current(
    session: &Session, turn: &TurnContext, tracker: &SharedTurnDiffTracker,
) -> Candidate {
    let _publication = session.services.plan_store.publication_guard().await;
    let epoch = session.input_queue.incorporated_user_intent_epoch();
    let lineage = active_lineage(session, turn).await;
    let is_beside = is_beside(session, turn).await;
    observe(session, turn, tracker, epoch, lineage, &[], is_beside).await
}

/// Assess a terminal delivery without asking for a run until its refusal is attached.
pub(crate) async fn delivery_scope(
    session: &Session, turn: &TurnContext, tracker: &SharedTurnDiffTracker,
) -> Result<DeliveryScope, RuntimeGap> {
    let Candidate { scope, gap, .. } = current(session, turn, tracker).await;
    match gap.filter(|gap| gap.holds_answer(turn)) {
        Some(gap) => Err(gap),
        None => Ok(scope),
    }
}

/// Every changed file that can run, whether or not an earlier run covers it.
pub(crate) async fn changed_files(
    session: &Session, turn: &TurnContext, tracker: &SharedTurnDiffTracker,
) -> FileChanges {
    let _publication = session.services.plan_store.publication_guard().await;
    let mut required = behavior::Required::observe(&*tracker.lock().await);
    if let Some(lineage) = active_lineage(session, turn).await {
        required.include_workers(&mut delivered_paths(session, turn, &lineage, &[]).await.0);
    }
    required.into_files(&project(turn)).await
}

/// What is missing for the changes of one worker, wherever they were made or merged.
pub(crate) async fn gap_of_attempt(
    session: &Session, turn: &TurnContext, assignment: AssignmentId, attempt: AttemptId,
) -> Option<RuntimeGap> {
    let Some(worker) = worker_paths(session, turn, Delivery::Exact(assignment, attempt)).await else {
        return Some(RuntimeGap::UnknownEndpoints);
    };
    let mut required = behavior::Required::default();
    within_limit(async {
        required.include_worker(session, turn, &worker).await;
        required.assess(session, turn, false).await.gap
    }).await.unwrap_or(Some(RuntimeGap::Unfinished))
}

/// What the runs so far say about the files of one attempt, as these were then.
#[derive(Default)]
pub(crate) struct WorkerCheck {
    contents: BTreeMap<PathBuf, Option<String>>,
    gap: Option<RuntimeGap>,
    pub(crate) layouts: codex_agent_task_store::HostLayouts,
    /// Files that can run and that this check does not describe as they are now.
    moved: Vec<String>,
}

impl WorkerCheck {
    /// Keep only what holds for the attempt's files as they are now. Every other file is named
    /// instead of checked again, because that can take long and the files can change again meanwhile.
    pub(crate) async fn settle(&mut self, turn: &TurnContext, names: &[String]) {
        let project = project(turn);
        let root = codex_utils_absolute_path::normalize_for_native_workdir(project.root());
        let now = worker_contents(turn, names).await;
        let moved = names.iter().map(|name| (name.clone(), root.join(name))).filter(|(_, path)| {
            let content = now.get(path);
            content.is_none() || content != self.contents.get(path)
        }).collect::<Vec<_>>();
        if moved.is_empty() {
            return;
        }
        for (name, _) in &moved {
            self.layouts.remove(name);
        }
        if let Some(RuntimeGap::Uncovered(files)) = self.gap.take_if(|gap| matches!(gap, RuntimeGap::Uncovered(_))) {
            self.gap = files.without(&moved.iter().map(|(_, path)| path.clone()).collect()).map(RuntimeGap::Uncovered);
        }
        let all = moved.iter().map(|(name, _)| name.clone()).collect();
        // Reads the files, like the check.
        self.moved = tokio::task::spawn_blocking(move || {
            let runs = moved.into_iter().filter(|(name, path)| can_run(Path::new(name)) && project.has_to_run(path));
            runs.map(|(name, _)| name).collect()
        }).await.unwrap_or(all);
    }

    /// What the receipt says about runs of the files that it seals.
    pub(crate) fn risks(&self) -> Vec<String> {
        let moved = (!self.moved.is_empty()).then(|| runtime_gap::changed_during_check(&self.moved));
        self.gap.iter().map(RuntimeGap::record).chain(moved).collect()
    }
}

/// What the files of an attempt contain now, None for one that is not there.
async fn worker_contents(turn: &TurnContext, names: &[String]) -> BTreeMap<PathBuf, Option<String>> {
    let root = codex_utils_absolute_path::normalize_for_native_workdir(project(turn).root());
    crate::content_digests::content_digests(names.iter().map(|name| root.join(name))).await
}

/// Keep only layout evidence that starts at dispatch or follows a known code
/// edit. Neither a worker's claims nor a comment over another writer's change suffice.
pub(crate) async fn worker_handoff(
    session: &Session, turn: &TurnContext, tracker: &SharedTurnDiffTracker,
    task: &codex_agent_task_store::AgentTask, names: &[String],
) -> WorkerCheck {
    if names.is_empty() {
        return WorkerCheck::default();
    }
    // Before anything is read, so that a later change cannot pass for the checked state.
    let contents = worker_contents(turn, names).await;
    let project = project(turn);
    let root = codex_utils_absolute_path::normalize_for_native_workdir(project.root());
    let mut layouts = codex_agent_task_store::HostLayouts::new();
    let mut edits = tracker.lock().await.behavior_edits();
    let mut required = behavior::Required::default();
    for name in names {
        if let Some(layout) = edits.get_mut(&root.join(name)).and_then(crate::turn_diff_tracker::LastEdit::take_layout) {
            layouts.insert(name.clone(), layout);
        }
    }
    if !layouts.is_empty() {
        if task.current_attempt.ordinal == 0
            && let Ok(before) = codex_agent_task_store::dispatch_manifest(&task.assignment, None)
        {
            // Capture emits manifest entries in canonical path order.
            layouts.retain(|name, layout| layout.last_code_edit.is_some()
                || before.entries.binary_search_by(|entry| entry.path.cmp(name)).is_ok_and(|index|
                    before.entries[index].content_hash.as_ref() == Some(&layout.original_sha256)));
        } else {
            layouts.clear();
        }
    }
    for name in names {
        required.add_worker_file(&root, name, &layouts);
    }
    let gap = within_limit(required.assess(session, turn, false)).await.map_or(Some(RuntimeGap::Unfinished), |assessed| assessed.gap);
    WorkerCheck { contents, gap, layouts, moved: Vec::new() }
}
