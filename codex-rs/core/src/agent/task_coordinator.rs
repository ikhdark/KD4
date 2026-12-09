use chrono::DateTime;
use chrono::Utc;
use codex_agent_task_store::AdmittedAssignment;
use codex_agent_task_store::AgentReceipt;
use codex_agent_task_store::AgentStatusClaim;
use codex_agent_task_store::AgentTask;
use codex_agent_task_store::AgentTaskAuthorization;
use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::AgentTaskBindingDraft;
use codex_agent_task_store::Assignment;
use codex_agent_task_store::AssignmentAdmissionOrigin;
use codex_agent_task_store::AssignmentDraft;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::Attempt;
use codex_agent_task_store::AttemptAmendment;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::CriterionResult;
use codex_agent_task_store::CriterionStatus;
use codex_agent_task_store::LocalAgentTaskStore;
use codex_agent_task_store::NonproductiveRecovery;
use codex_agent_task_store::ObservationKind;
use codex_agent_task_store::PendingTerminalOutcome;
use codex_agent_task_store::ReceiptDraft;
use codex_agent_task_store::StoreError;
use codex_agent_task_store::StoreResult;
use codex_agent_task_store::TaskActor;
use codex_otel::SessionTelemetry;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::TurnCompletionAssessment;
use codex_state::StateRuntime;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::task_metrics::MetricsError;
use super::task_metrics::TASK_FIRST_MEANINGFUL_PROGRESS_DURATION_METRIC;
use super::task_metrics::TaskMetricRuntime;
use super::task_metrics::TerminalMetricFacts;
use super::task_metrics::terminal_metrics_ready;

#[derive(Default)]
struct BindingIndex {
    by_agent_path: HashMap<String, AgentTaskBinding>,
    by_assignment: HashMap<AssignmentId, AgentTaskBinding>,
    // Exact turn custody, before the matching outcome can be retained.
    pending_terminal_dispatches: HashMap<AttemptId, HashSet<String>>,
    // A finalizer that exhausts its local retries transfers the actual event,
    // not a status-only fence, to the coordinator's recovery pass.
    retry_terminal_dispatches: HashMap<(AttemptId, String), TerminalDispatchRetry>,
    // Repository paths each attempt's own patches wrote. Present only for an
    // attempt admitted by this process, so an entry is a complete ledger.
    attempt_writes: HashMap<AttemptId, std::collections::BTreeSet<String>>,
}

#[derive(Default)]
struct TaskMetricIndex {
    runtimes: HashMap<AssignmentId, TaskMetricRuntime>,
    active: HashSet<AssignmentId>,
    live_usage: HashMap<(ThreadId, String), LiveTaskUsage>,
    pending_terminal_metrics: HashMap<AssignmentId, PendingTerminalMetrics>,
    first_progress_attempts: AttemptDiagnosticWindow,
    hydrated_receipt_attempts: AttemptDiagnosticWindow,
    configured_capacity: Option<u32>,
}

#[derive(Clone, Copy)]
struct PendingTerminalMetrics {
    attempt_id: AttemptId,
    ready_facts: Option<TerminalMetricFacts>,
}

struct LiveTaskUsage {
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    worker_stopped: bool,
    final_usage_settled: bool,
    runtime_unavailable: bool,
}

#[derive(Clone)]
struct TerminalDispatchRetry {
    binding: AgentTaskBinding,
    status: AgentStatus,
    event: EventMsg,
}

pub(crate) struct TerminalDispatchOwner {
    coordinator: AgentTaskCoordinator,
    binding: AgentTaskBinding,
    turn_id: String,
}

impl Drop for TerminalDispatchOwner {
    fn drop(&mut self) {
        self.coordinator.finish_terminal_dispatch(self.binding.attempt_id, &self.turn_id);
    }
}

const MAX_DIAGNOSTIC_ATTEMPT_IDENTITIES: usize = 4_096;

/// Keep the newest observed UUIDv7 attempt IDs. A delayed ID at or below the
/// retired floor is skipped rather than counted again after eviction.
#[derive(Default)]
struct AttemptDiagnosticWindow {
    recent: BTreeSet<AttemptId>,
    retired_through: Option<AttemptId>,
}

impl AttemptDiagnosticWindow {
    fn insert(&mut self, attempt_id: AttemptId) -> bool {
        if self.retired_through.is_some_and(|floor| attempt_id <= floor)
            || !self.recent.insert(attempt_id)
        {
            return false;
        }
        if self.recent.len() > MAX_DIAGNOSTIC_ATTEMPT_IDENTITIES {
            self.retired_through = self.recent.pop_first();
        }
        true
    }
}

type AssignmentUpdates = HashMap<AssignmentId, Arc<tokio::sync::Mutex<()>>>;
type ReconciledTerminalOutcomes = HashMap<(AttemptId, String), i64>;

/// Host-only identity of the typed attempt that authorized a follow-up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(crate) struct TypedFollowupAttempt {
    pub(crate) assignment_id: AssignmentId,
    pub(crate) attempt_id: AttemptId,
}

impl TypedFollowupAttempt {
    pub(crate) fn matches(self, binding: &AgentTaskBinding) -> bool {
        self.assignment_id == binding.assignment_id && self.attempt_id == binding.attempt_id
    }
}

/// A legacy or unscoped tool follow-up must not take on a typed binding
/// that appeared after the wake was selected.
pub(crate) struct UnscopedFollowupWake;

pub(crate) struct ActiveTypedFollowup {
    pub(crate) binding: AgentTaskBinding,
    // Drop the guard before releasing the indexed slot owner.
    _guard: tokio::sync::OwnedMutexGuard<()>,
    _update: AssignmentUpdate,
}

/// Keeps the exact assignment entry alive across cancellation and queued acquisition.
struct AssignmentUpdate {
    assignment_id: AssignmentId,
    index: Arc<Mutex<AssignmentUpdates>>,
    lock: Option<Arc<tokio::sync::Mutex<()>>>,
}

impl AssignmentUpdate {
    async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.lock.as_ref().expect("assignment update slot is owned").lock().await
    }
}

impl Drop for AssignmentUpdate {
    fn drop(&mut self) {
        let mut index = self.index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // With no other caller holding or waiting, only this owner and the
        // index retain the slot. Removal is serialized with slot lookup.
        let lock = self.lock.take().expect("assignment update slot is owned");
        if Arc::strong_count(&lock) == 2 {
            index.remove(&self.assignment_id);
        }
        // Drop this owner's reference before unlocking the index, so two
        // simultaneous drops cannot both leave a counted owner behind.
        drop(lock);
    }
}

struct InitializedTaskStore {
    store: Arc<LocalAgentTaskStore>,
    root_session_id: String,
    state_runtime: Arc<StateRuntime>,
}

/// Per-call full-suite launch ownership shared within a validation task scope.
type SuiteBudgets =
    HashMap<(String, String), Arc<codex_command_analysis::command_preflight::FullSuiteBudget>>;

/// Last successful heartbeat renewal per assignment; each slot serializes one actor's renewals.
type HeartbeatReceipts =
    HashMap<AssignmentId, Arc<tokio::sync::Mutex<Option<TypedActorHeartbeatReceipt>>>>;

/// Trusted validation policy captured from the current root turn before child startup.
#[derive(Clone, Debug)]
pub(crate) struct ValidationTurnContext {
    pub(crate) scope: (String, String),
    pub(crate) mode: codex_protocol::validation::ValidationMode,
    /// Retains shared launch ownership while child initialization can suspend
    /// after its parent turn has stopped.
    pub(crate) budget: Arc<codex_command_analysis::command_preflight::FullSuiteBudget>,
}

/// This turn's bound attempt has sealed an authored receipt in the task store.
/// `handoff` is the parent-facing result built from that receipt.
pub(crate) struct AuthoredReceiptSealed {
    pub(crate) handoff: String,
}

/// Shared typed-task persistence and identity index for one root agent tree.
///
/// The coordinator is cloned with [`super::AgentControl`], so every child resolves the same
/// assignment/attempt identity. Legacy agents simply have no binding and bypass this layer.
#[derive(Clone, Default)]
pub(crate) struct AgentTaskCoordinator {
    store: Arc<OnceCell<InitializedTaskStore>>,
    fallback_state_runtime: Arc<OnceCell<Arc<StateRuntime>>>,
    binding_updates: Arc<Mutex<AssignmentUpdates>>,
    bindings: Arc<RwLock<BindingIndex>>,
    metrics: Arc<Mutex<TaskMetricIndex>>,
    suite_budgets: Arc<Mutex<SuiteBudgets>>,
    unavailable_descendants: Arc<RwLock<HashMap<String, String>>>,
    /// One owner for retry dispatch and durable reconciliation, not delivery.
    terminal_recovery: Arc<tokio::sync::Mutex<()>>,
    /// Settled sequences still visible in the durable pending set.
    reconciled_terminal_outcomes: Arc<Mutex<ReconciledTerminalOutcomes>>,
    heartbeat_receipts: Arc<Mutex<HeartbeatReceipts>>,
}

fn terminal_assessment(event: &EventMsg) -> Option<&TurnCompletionAssessment> {
    match event {
        EventMsg::TurnComplete(event) => event.timing.as_ref(),
        EventMsg::TurnAborted(event) => event.timing.as_ref(),
        _ => None,
    }
    .and_then(|timing| timing.completion_assessment.as_ref())
}

pub(crate) fn terminal_completion_diagnostics(turn_id: &str, event: &EventMsg) -> Option<String> {
    match event {
        EventMsg::TurnComplete(completed) => Some(
            terminal_assessment(event)
                .and_then(|assessment| assessment.bounded_summary(&completed.turn_id))
                .unwrap_or_else(|| crate::agent::status::NO_COMPLETION_DIAGNOSTICS.to_string()),
        ),
        EventMsg::TurnAborted(_) => Some(format!(
            "Host terminal boundary for turn {turn_id}: turn aborted; partial effects may remain."
        )),
        _ => None,
    }
}

/// The reasons a terminal assessment declares its task `incomplete`, bounded for a receipt.
fn declared_incomplete_reasons(
    assessment: Option<&TurnCompletionAssessment>,
) -> Vec<String> {
    let Some(assessment) = assessment.filter(|assessment| {
        assessment
            .task_disposition
            .as_ref()
            .is_some_and(|disposition| disposition.request_state == "incomplete")
    }) else {
        return Vec::new();
    };
    let reasons = assessment
        .failed_checks
        .iter()
        .chain(&assessment.verification_gaps)
        .take(8)
        .map(|reason| reason.chars().take(192).collect::<String>())
        .collect::<Vec<_>>();
    if reasons.is_empty() {
        vec!["The host declared this turn's task incomplete.".to_string()]
    } else {
        reasons
    }
}

struct TypedActorHeartbeatReceipt {
    attempt_id: AttemptId,
    thread_id: Option<String>,
    renewed_at: tokio::time::Instant,
    progress: bool,
}

impl AgentTaskCoordinator {
    // SQLite owns path/thread uniqueness across assignments. The cache must
    // still publish mutations and reads of each assignment in their store order.
    fn assignment_update(&self, assignment_id: AssignmentId) -> AssignmentUpdate {
        let lock = Arc::clone(self.binding_updates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(assignment_id)
            .or_default());
        AssignmentUpdate {
            assignment_id,
            index: Arc::clone(&self.binding_updates),
            lock: Some(lock),
        }
    }

    pub(crate) fn validation_budget_for_turn(
        &self,
        scope: &(String, String),
    ) -> Arc<codex_command_analysis::command_preflight::FullSuiteBudget> {
        let mut retired = Vec::new();
        let budget = {
            let mut budgets = self
                .suite_budgets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Keep live root/child contexts, not every historical turn in a long session.
            retired.extend(
                budgets.extract_if(|key, budget| key != scope && Arc::strong_count(budget) == 1),
            );
            Arc::clone(budgets.entry(scope.clone()).or_default())
        };
        // Destroy retired budget state without holding the shared map lock.
        drop(retired);
        budget
    }

    pub(crate) fn record_unavailable_descendant(&self, thread: ThreadId, unavailable: bool) {
        let mut records = self.unavailable_descendants.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        if unavailable {
            records.insert(thread.to_string(), "missing_or_archived_thread: retained graph obligation is unresolved; restore storage or explicitly resolve the obligation".into());
        } else {
            records.remove(&thread.to_string());
        }
    }

    pub(crate) fn record_descendant_binding_conflict(&self, thread: ThreadId) {
        self.unavailable_descendants
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(thread.to_string(), "conflicting_binding: retained graph obligation is unresolved; reconcile the binding before restoring this descendant".into());
    }

    pub(crate) fn unavailable_descendants(&self) -> Vec<(String, String)> {
        let mut records = self.unavailable_descendants.read().unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter().map(|(id, reason)| (id.clone(), reason.clone())).collect::<Vec<_>>();
        records.sort();
        records
    }

    pub(crate) fn has_bindings(&self) -> bool {
        !self
            .bindings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_assignment
            .is_empty()
    }

    pub(crate) async fn initialize(
        &self,
        state_runtime: Arc<StateRuntime>,
        root_session_id: String,
    ) -> StoreResult<()> {
        let initialized = self
            .store
            .get_or_try_init(|| async {
                let store = LocalAgentTaskStore::initialize_shared(state_runtime.as_ref()).await?;
                let persisted = store
                    .list_agent_task_bindings(root_session_id.clone(), None)
                    .await?;
                // No store consumer can mutate bindings until this entire initializer is published.
                for binding in persisted {
                    self.remember_binding(binding);
                }
                Ok::<_, StoreError>(InitializedTaskStore {
                    store,
                    root_session_id: root_session_id.clone(),
                    state_runtime: Arc::clone(&state_runtime),
                })
            })
            .await?;
        if initialized.root_session_id != root_session_id {
            return Err(StoreError::RootSessionMismatch {
                expected: initialized.root_session_id.clone(),
                requested: root_session_id,
            });
        }
        self.reconcile_pending_terminal_outcomes().await?;
        Ok(())
    }

    pub(crate) async fn initialize_for_workspace_coordination(
        &self,
        state_runtime: Option<Arc<StateRuntime>>,
        sqlite_home: PathBuf,
        default_provider: String,
        root_session_id: String,
        ephemeral: bool,
    ) -> StoreResult<()> {
        // A missing session state runtime can mean intentionally nonpersistent,
        // not permission to create a separate disk-backed coordination owner.
        if ephemeral {
            return Err(StoreError::InvalidAssignment(
                "ephemeral sessions cannot initialize durable task coordination".to_string(),
            ));
        }
        let state_runtime = match state_runtime {
            Some(state_runtime) => state_runtime,
            None => self
                .fallback_state_runtime
                .get_or_try_init(|| async move {
                    StateRuntime::init(sqlite_home, default_provider)
                        .await
                        .map_err(|error| StoreError::Io(std::io::Error::other(error.to_string())))
                })
                .await?
                .clone(),
        };
        self.initialize(state_runtime, root_session_id).await
    }

    pub(crate) fn store(&self) -> Option<Arc<LocalAgentTaskStore>> {
        self.store
            .get()
            .map(|initialized| initialized.store.clone())
    }

    pub(crate) fn root_session_id(&self) -> Option<String> {
        self.store
            .get()
            .map(|initialized| initialized.root_session_id.clone())
    }

    pub(crate) fn initialize_metric_capacity(&self, max_threads: usize) {
        let capacity = u32::try_from(max_threads).unwrap_or(u32::MAX).max(1);
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        metrics.configured_capacity.get_or_insert(capacity);
    }

    pub(crate) fn record_first_meaningful_progress_once(
        &self,
        attempt_id: AttemptId,
        kind: ObservationKind,
        task_started_at: &DateTime<Utc>,
        progress_created_at: &DateTime<Utc>,
        session_telemetry: &SessionTelemetry,
    ) -> bool {
        if !kind.is_meaningful_progress() {
            return false;
        }
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !metrics.first_progress_attempts.insert(attempt_id) {
            return false;
        }
        drop(metrics);
        session_telemetry.counter(
            "codex.multi_agent.first_meaningful_progress",
            1,
            &[("kind", observation_metric_label(kind))],
        );
        // These are persisted UTC timestamps, possibly from different
        // processes. A backward wall-clock adjustment is not zero latency.
        if let Ok(duration) = progress_created_at
            .signed_duration_since(task_started_at)
            .to_std()
        {
            session_telemetry.record_duration(
                TASK_FIRST_MEANINGFUL_PROGRESS_DURATION_METRIC,
                duration,
                &[("kind", observation_metric_label(kind))],
            );
        }
        true
    }

    pub(crate) fn record_root_receipt_hydration_once(
        &self,
        attempt_id: AttemptId,
        session_telemetry: &SessionTelemetry,
    ) -> bool {
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !metrics.hydrated_receipt_attempts.insert(attempt_id) {
            return false;
        }
        drop(metrics);
        session_telemetry.counter(
            "codex.multi_agent.root_evidence_hydration",
            1,
            &[("evidence", "sealed_child_receipt")],
        );
        true
    }


    pub(crate) async fn create_admitted_assignment(
        &self,
        repo_root: &Path,
        draft: AssignmentDraft,
        agent_path: String,
        task_name: String,
    ) -> StoreResult<AdmittedAssignment> {
        self.require_root_scope(&draft.root_session_id)?;
        let store = self.required_store()?;
        let admitted = store
            .create_admitted_assignment_for_agent(
                repo_root,
                draft,
                agent_path.clone(),
                task_name.clone(),
                self.store
                    .get()
                    .ok_or_else(|| StoreError::InvalidAssignment("task store unavailable".into()))?
                    .state_runtime
                    .agent_job_runner_instance_id()
                    .to_string(),
            )
            .await?;
        // No fallible await after commit: observer cancellation must leave the
        // same provisional identity available to launch rollback and maintenance.
        self.remember_binding(AgentTaskBinding {
            assignment_id: admitted.assignment.assignment_id,
            attempt_id: admitted.attempt.attempt_id,
            root_session_id: admitted.assignment.root_session_id.clone(),
            agent_path,
            task_name,
            thread_id: None,
            bound_at: admitted.attempt.created_at,
            updated_at: admitted.attempt.created_at,
        });
        self.bindings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .attempt_writes
            .insert(admitted.attempt.attempt_id, Default::default());
        self.start_task_metrics(&admitted.assignment, admitted.attempt.attempt_id);
        Ok(admitted)
    }

    /// Record paths a patch of this attempt wrote. Ignored for an attempt this
    /// process did not admit: a partial ledger must not look complete.
    pub(crate) fn record_attempt_writes(&self, attempt_id: AttemptId, paths: Vec<String>) {
        if let Some(written) = self
            .bindings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .attempt_writes
            .get_mut(&attempt_id)
        {
            written.extend(paths);
        }
    }

    /// The attempt's own patched paths, or `None` when they are not fully known.
    pub(crate) fn attempt_written_paths(&self, attempt_id: AttemptId) -> Option<Vec<String>> {
        self.bindings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .attempt_writes
            .get(&attempt_id)
            .map(|written| written.iter().cloned().collect())
    }

    pub(crate) fn forget_attempt_writes(&self, attempt_id: AttemptId) {
        self.bindings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .attempt_writes
            .remove(&attempt_id);
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize durable assignment recovery and binding cache invalidation"
    )]
    pub(crate) async fn recover_unstarted_assignments(&self) -> StoreResult<()> {
        self.reconcile_pending_terminal_outcomes().await?;
        let Some(initialized) = self.store.get() else {
            return Ok(());
        };
        let threshold = Utc::now()
            - chrono::Duration::seconds(codex_agent_task_store::DEFAULT_WORKSPACE_LEASE_SECONDS);
        for (assignment, owner) in initialized
            .store
            .unstarted_assignments(&initialized.root_session_id)
            .await?
        {
            if let Some(owner) = owner.as_deref()
                && initialized
                    .state_runtime
                    .agent_job_runner_instance_is_live(owner)
                    .await
                    .map_err(|error| StoreError::CorruptData(error.to_string()))?
            {
                continue;
            }
            let update = self.assignment_update(assignment);
            let _guard = update.lock().await;
            let recovered = initialized
                .store
                .recover_unstarted_assignment(assignment, threshold, owner)
                .await?;
            if let NonproductiveRecovery::Recovered { receipt, .. } = recovered {
                self.mark_attempt_terminal(receipt.assignment_id, receipt.attempt_id);
                self.forget_binding(assignment);
            }
        }
        Ok(())
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "One recovery pass owns terminal retry and reconciliation, independently of live tasks"
    )]
    pub(crate) async fn reconcile_pending_terminal_outcomes(&self) -> StoreResult<()> {
        let Some(initialized) = self.store.get() else {
            return Ok(());
        };
        let _recovery = self.terminal_recovery.lock().await;
        self.retry_terminal_dispatches().await;
        let through_sequence = initialized.store.terminal_outcome_high_water().await?.unwrap_or(0);
        let mut seen = HashSet::new();
        // Retention inserts SQLite-generated positive sequences. Restart from
        // the beginning each pass so rows that remain pending can be retried.
        let mut after_sequence = 0;
        while after_sequence < through_sequence {
            let page = initialized
                .store
                .pending_terminal_outcome_page(
                    &initialized.root_session_id,
                    after_sequence,
                    through_sequence,
                )
                .await?;
            let Some((last_sequence, _)) = page.last() else {
                break;
            };
            // Advance independently of decode, reconciliation or delivery.
            after_sequence = *last_sequence;
            for (sequence, pending) in page {
                if self.reconcile_terminal_outcome(sequence, pending).await {
                    seen.insert(sequence);
                }
            }
        }
        // Prune acknowledged and superseded rows after a complete pass.
        self.reconciled_terminal_outcomes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|_, sequence| seen.contains(sequence));
        Ok(())
    }

    async fn reconcile_terminal_outcome(
        &self,
        sequence: i64,
        pending: StoreResult<PendingTerminalOutcome>,
    ) -> bool {
        let pending = match pending {
            Ok(pending) => pending,
            Err(error) => {
                tracing::warn!(%error, "invalid terminal record retained; continuing unrelated recovery");
                return false;
            }
        };
        let key = (pending.binding.attempt_id, pending.turn_id.clone());
        if self
            .reconciled_terminal_outcomes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .is_some_and(|settled| *settled == sequence)
        {
            return true;
        }
        let binding = pending.binding;
        let result: StoreResult<()> = async {
            let status: AgentStatus = serde_json::from_str(&pending.status_json)?;
            let event: codex_protocol::protocol::EventMsg = serde_json::from_str(&pending.event_json)?;
            let path = AgentPath::try_from(binding.agent_path.as_str())
                .map_err(StoreError::InvalidAssignment)?;
            let thread = binding
                .thread_id
                .as_deref()
                .and_then(|id| ThreadId::from_string(id).ok())
                .ok_or_else(|| {
                    StoreError::CorruptData("pending terminal has no thread".into())
                })?;
            self.record_host_completion_and_seal(
                &binding, &path, thread, &pending.turn_id, &status, &event,
            ).await?;
            self.record_host_completion_observation(&binding, thread,
                &format!("{}:parent-delivery", pending.turn_id),
                format!("Completion retained across recovery; parent delivery is unacknowledged. Read get_agent_task for assignment {} attempt {}; do not replay the child.", binding.assignment_id, binding.attempt_id), None).await?;
            // Receipt recovery is not parent delivery. Retain the original
            // event until the delivery owner acknowledges it explicitly.
            Ok(())
        }
        .await;
        let settled = match result {
            Ok(()) => true,
            // A superseded attempt can never accept this evidence.
            Err(error @ StoreError::AttemptNotActive(_)) => {
                tracing::warn!(attempt_id = %binding.attempt_id, %error,
                    "terminal outcome belongs to a superseded attempt; retained without further reconciliation");
                true
            }
            Err(error) => {
                tracing::warn!(attempt_id = %binding.attempt_id, %error,
                    "terminal reconciliation remains pending; continuing unrelated recovery");
                false
            }
        };
        if settled {
            self.reconciled_terminal_outcomes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key, sequence);
        }
        settled
    }

    async fn retry_terminal_dispatches(&self) {
        let pending: Vec<_> = self.bindings.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retry_terminal_dispatches.iter()
            .map(|(key, retry)| (key.clone(), retry.clone()))
            .collect();
        for ((attempt_id, turn_id), retry) in pending {
            let result = if super::status::is_final(&retry.status) {
                self.retain_terminal_outcome(retry.binding, turn_id.clone(), &retry.status, &retry.event)
                    .await.map(|_| ())
            } else if let Some(thread_id) = retry.binding.thread_id.as_deref()
                .and_then(|id| ThreadId::from_string(id).ok())
            {
                self.record_host_completion_observation(
                    &retry.binding, thread_id, &turn_id,
                    format!("Host terminal boundary for turn {turn_id}: turn interrupted; partial effects may remain."), None,
                ).await
            } else {
                Err(StoreError::CorruptData("terminal dispatch retry has no thread".into()))
            };
            match result {
                Ok(()) | Err(StoreError::AttemptNotActive(_)) => {
                    self.bindings.write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .retry_terminal_dispatches.remove(&(attempt_id, turn_id));
                }
                Err(error) => {
                    // An ambiguous commit or conflicting retry can already
                    // have an authoritative row for this exact turn.
                    let retained = match self.store.get() {
                        Some(initialized) => initialized.store
                            .has_retained_terminal_dispatch(attempt_id, Some(&turn_id))
                            .await.unwrap_or(false),
                        None => false,
                    };
                    if retained {
                        self.bindings.write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .retry_terminal_dispatches.remove(&(attempt_id, turn_id.clone()));
                    }
                    warn!(%attempt_id, %turn_id, %error, retained,
                        "exact terminal dispatch could not be retried");
                }
            }
        }
    }

    pub(crate) async fn retain_terminal_outcome(
        &self,
        binding: AgentTaskBinding,
        turn_id: String,
        status: &AgentStatus,
        event: &codex_protocol::protocol::EventMsg,
    ) -> StoreResult<bool> {
        self.require_root_scope(&binding.root_session_id)?;
        let attempt_id = binding.attempt_id;
        let retained = self.required_store()?
            .retain_terminal_outcome(
                binding,
                turn_id.clone(),
                serde_json::to_string(status)?,
                serde_json::to_string(event)?,
            )
            .await?;
        // A successful write transfers custody to the durable pending row; a
        // stale attempt has no fallback authority. On error keep the live fence.
        self.finish_terminal_dispatch(attempt_id, &turn_id);
        Ok(retained)
    }

    pub(crate) async fn acknowledge_terminal_outcome(&self, attempt: AttemptId, turn_id: &str) -> StoreResult<()> {
        self.required_store()?
            .acknowledge_terminal_outcome(attempt, turn_id)
            .await?;
        // If a recovery pass has already read the row, keep its processed
        // marker until it completes. Delivery never waits for a recovery pass.
        if let Ok(_recovery) = self.terminal_recovery.try_lock() {
            self.reconciled_terminal_outcomes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&(attempt, turn_id.to_owned()));
        }
        Ok(())
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize durable binding writes and their cache publication"
    )]
    pub(crate) async fn bind_agent_task(
        &self,
        draft: AgentTaskBindingDraft,
    ) -> StoreResult<AgentTaskBinding> {
        self.get_agent_task_authorization(draft.assignment_id).await?;
        let update = self.assignment_update(draft.assignment_id);
        let _guard = update.lock().await;
        let binding = self.required_store()?.bind_agent_task(draft).await?;
        self.remember_binding(binding.clone());
        self.set_task_metric_active(binding.assignment_id, binding.attempt_id, true);
        Ok(binding)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize amendment commit and binding cache publication"
    )]
    pub(crate) async fn amend_agent_task(
        &self,
        assignment_id: AssignmentId,
        amendment: AttemptAmendment,
    ) -> StoreResult<Attempt> {
        let update = self.assignment_update(assignment_id);
        let _guard = update.lock().await;
        let (attempt, binding) = self
            .required_store()?
            .amend_agent_task_with_binding(self.root_actor()?, assignment_id, amendment)
            .await?;
        self.advance_task_metric_attempt(assignment_id, attempt.attempt_id);
        if let Some(binding) = binding {
            self.remember_binding(binding);
        } else {
            self.forget_binding(assignment_id);
        }
        Ok(attempt)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize durable binding removal and cache invalidation"
    )]
    pub(crate) async fn remove_agent_task_binding(
        &self,
        assignment_id: AssignmentId,
    ) -> StoreResult<bool> {
        let update = self.assignment_update(assignment_id);
        let _guard = update.lock().await;
        let terminal_attempt = self
            .binding_for_assignment(assignment_id)
            .map(|binding| binding.attempt_id);
        let removed = self
            .required_store()?
            .remove_agent_task_binding(self.root_actor()?, assignment_id)
            .await?;
        if let Some(attempt) = terminal_attempt {
            self.mark_attempt_terminal(assignment_id, attempt);
        }
        self.forget_binding(assignment_id);
        Ok(removed)
    }

    /// Resolve authority against the attempt captured at turn entry, never a
    /// correction attempt rebound while this turn's calls are still in flight.
    pub(crate) fn binding_for_turn(
        &self,
        turn: &crate::session::turn_context::TurnContext,
    ) -> Option<AgentTaskBinding> {
        if turn.multi_agent_version == MultiAgentVersion::V2 {
            // An unprepared or deliberately unbound V2 turn cannot borrow a
            // path's current binding, including during terminal publication.
            return turn.agent_task_binding.get().cloned().flatten();
        }
        turn.agent_task_binding
            .get_or_init(|| self.binding_for_source(&turn.session_source))
            .clone()
    }

    pub(crate) fn binding_for_source(
        &self,
        session_source: &SessionSource,
    ) -> Option<AgentTaskBinding> {
        session_source
            .get_agent_path()
            .and_then(|path| self.binding_for_agent_path(&path))
    }

    pub(crate) async fn heartbeat_typed_actor_binding(
        &self,
        binding: &AgentTaskBinding,
        progress: bool,
    ) -> StoreResult<bool> {
        self.heartbeat_typed_actor_binding_inner(binding, progress, true).await
    }

    pub(crate) async fn heartbeat_typed_actor_binding_if_due(
        &self,
        binding: &AgentTaskBinding,
        progress: bool,
    ) -> StoreResult<bool> {
        self.heartbeat_typed_actor_binding_inner(binding, progress, false).await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Single-flight renewal per actor so concurrent callers share one receipt"
    )]
    async fn heartbeat_typed_actor_binding_inner(
        &self,
        binding: &AgentTaskBinding,
        progress: bool,
        force: bool,
    ) -> StoreResult<bool> {
        let slot = Arc::clone(self.heartbeat_receipts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(binding.assignment_id).or_default());
        // Share successful renewals per exact actor, not a root-wide I/O lock.
        let mut receipt = slot.lock().await;
        if !force && receipt.as_ref().is_some_and(|prior|
            prior.attempt_id == binding.attempt_id && prior.thread_id == binding.thread_id
                && (!progress || prior.progress)
                && prior.renewed_at.elapsed() < std::time::Duration::from_secs(30))
        {
            return Ok(true);
        }
        let result = self.required_store()?
            .heartbeat_typed_workspace_actor(binding.clone(), progress).await;
        *receipt = matches!(&result, Ok(true)).then(|| TypedActorHeartbeatReceipt {
            attempt_id: binding.attempt_id,
            thread_id: binding.thread_id.clone(),
            renewed_at: tokio::time::Instant::now(),
            progress,
        });
        result
    }

    pub(crate) fn binding_for_agent_path(
        &self,
        agent_path: &AgentPath,
    ) -> Option<AgentTaskBinding> {
        self.bindings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_agent_path
            .get(agent_path.as_str())
            .cloned()
    }

    pub(crate) fn binding_for_assignment(
        &self,
        assignment_id: AssignmentId,
    ) -> Option<AgentTaskBinding> {
        self.bindings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_assignment
            .get(&assignment_id)
            .cloned()
    }

    pub(crate) fn bindings_for_recovery(&self) -> Vec<AgentTaskBinding> {
        self.bindings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_assignment
            .values()
            .cloned()
            .collect()
    }

    pub(crate) fn bindings_for_threads(&self, threads: &HashSet<ThreadId>) -> Vec<AgentTaskBinding> {
        let threads = threads.iter().map(ToString::to_string).collect::<HashSet<_>>();
        self.bindings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_assignment
            .values()
            .filter(|binding| binding.thread_id.as_ref().is_some_and(|id| threads.contains(id)))
            .cloned()
            .collect()
    }

    pub(crate) async fn get_agent_task(
        &self,
        assignment_id: AssignmentId,
        observation_limit: Option<usize>,
    ) -> StoreResult<AgentTask> {
        let task = self
            .required_store()?
            .get_agent_task(assignment_id, observation_limit)
            .await?;
        self.require_root_scope(&task.assignment.root_session_id)?;
        Ok(task)
    }

    pub(crate) async fn record_host_completion_and_seal(
        &self,
        binding: &AgentTaskBinding,
        agent_path: &AgentPath,
        thread_id: ThreadId,
        turn_id: &str,
        status: &AgentStatus,
        event: &EventMsg,
    ) -> StoreResult<()> {
        if binding.thread_id.as_deref() != Some(thread_id.to_string().as_str()) {
            return Ok(());
        }
        let summary = terminal_completion_diagnostics(turn_id, event)
            .ok_or_else(|| StoreError::CorruptData("pending terminal event is not terminal".into()))?;
        self.mark_attempt_terminal(binding.assignment_id, binding.attempt_id);
        let declared_gaps = Some(declared_incomplete_reasons(terminal_assessment(event)));
        let store = self.required_store()?;
        if matches!(status, AgentStatus::Completed(_) | AgentStatus::CompletedWithSurface { .. }) {
            let mut publication = store.record_host_completion_deferred(
                binding.attempt_id, format!("{thread_id}:{turn_id}"), summary,
            ).await?;
            let result = self.seal_missing_receipt_with_host_completion(
                agent_path, thread_id, status, binding.attempt_id, declared_gaps, Some(turn_id), Some(&mut publication),
            ).await;
            // An existing receipt or unresolved seal still needs its actual
            // host evidence. This is idempotent after an atomic publication.
            let published = publication.publish().await;
            match result {
                Ok(_) => published,
                Err(error) => {
                    if let Err(publication_error) = published {
                        warn!(%publication_error, "host completion fallback remains owned");
                    }
                    Err(error)
                }
            }
        } else {
            // Failures, stops and cancellation are actionable immediately.
            self.record_host_completion_observation(binding, thread_id, turn_id, summary, Some(status)).await?;
            self.seal_missing_receipt_with_host_completion(
                agent_path, thread_id, status, binding.attempt_id, declared_gaps, Some(turn_id), None,
            ).await?;
            Ok(())
        }
    }

    pub(crate) async fn record_host_completion_observation(
        &self,
        binding: &AgentTaskBinding,
        thread_id: ThreadId,
        turn_id: &str,
        summary: String,
        status: Option<&AgentStatus>,
    ) -> StoreResult<()> {
        if binding.thread_id.as_deref() != Some(thread_id.to_string().as_str()) {
            return Ok(());
        }
        let cause = match status {
            Some(AgentStatus::Stopped { stop_cause, .. }) => serde_json::to_value(stop_cause)?
                .as_str()
                .map(str::to_owned),
            _ => None,
        };
        self.required_store()?
            .record_host_completion_with_stop_cause(
                binding.attempt_id,
                format!("{thread_id}:{turn_id}"),
                summary,
                cause,
            )
            .await
    }

    pub(crate) async fn receiver_has_typed_binding(
        &self,
        agent_path: &AgentPath,
        thread_id: ThreadId,
    ) -> StoreResult<bool> {
        let thread_id = thread_id.to_string();
        let Some(binding) = self.binding_for_agent_path(agent_path)
            .filter(|binding| binding.thread_id.as_deref() == Some(thread_id.as_str()))
        else {
            return Ok(false);
        };
        let auth = self.get_agent_task_authorization(binding.assignment_id).await?;
        Ok(auth.admission_origin == AssignmentAdmissionOrigin::Typed)
    }

    /// Qualify the original receiver and attempt, never the path's successor.
    /// The returned lease excludes local amendments while the owner publishes
    /// the mailbox, the turn reservation, or the model-visible history item.
    pub(crate) async fn lock_active_typed_followup(
        &self,
        attempt: TypedFollowupAttempt,
        agent_path: &AgentPath,
        thread_id: ThreadId,
    ) -> StoreResult<Option<ActiveTypedFollowup>> {
        let update = self.assignment_update(attempt.assignment_id);
        let guard = Arc::clone(update.lock.as_ref().expect("assignment update slot is owned"))
            .lock_owned()
            .await;
        let thread_id = thread_id.to_string();
        let Some(binding) = self.binding_for_agent_path(agent_path).filter(|binding| {
            attempt.matches(binding) && binding.thread_id.as_deref() == Some(thread_id.as_str())
        }) else {
            return Ok(None);
        };
        let authorization = self.get_agent_task_authorization(attempt.assignment_id).await?;
        if authorization.admission_origin != AssignmentAdmissionOrigin::Typed
            || authorization.current_attempt.attempt_id != attempt.attempt_id
            || authorization.current_attempt.state != AttemptState::Active
        {
            return Ok(None);
        }
        Ok(Some(ActiveTypedFollowup { binding, _guard: guard, _update: update }))
    }

    pub(crate) async fn get_agent_task_authorization(
        &self,
        assignment_id: AssignmentId,
    ) -> StoreResult<AgentTaskAuthorization> {
        let authorization = self
            .required_store()?
            .get_agent_task_authorization(assignment_id)
            .await?;
        self.require_root_scope(&authorization.root_session_id)?;
        Ok(authorization)
    }

    pub(crate) async fn get_agent_task_binding(
        &self,
        assignment_id: AssignmentId,
    ) -> StoreResult<Option<AgentTaskBinding>> {
        if let Some(binding) = self.binding_for_assignment(assignment_id) {
            return Ok(Some(binding));
        }

        self.refresh_binding(assignment_id).await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize durable binding reads and cache publication against updates"
    )]
    pub(crate) async fn refresh_binding(
        &self,
        assignment_id: AssignmentId,
    ) -> StoreResult<Option<AgentTaskBinding>> {
        let update = self.assignment_update(assignment_id);
        let _guard = update.lock().await;
        let binding = self
            .required_store()?
            .get_agent_task_binding(assignment_id)
            .await?;
        if let Some(binding) = &binding {
            self.require_root_scope(&binding.root_session_id)?;
            self.remember_binding(binding.clone());
        } else {
            self.forget_binding(assignment_id);
        }
        Ok(binding)
    }

    pub(crate) fn root_actor(&self) -> StoreResult<TaskActor> {
        let root = self.root_session_id().ok_or_else(|| {
            StoreError::InvalidAssignment("task coordinator is not initialized".to_string())
        })?;
        Ok(TaskActor::RootSession(root))
    }

    fn require_root_scope(&self, requested: &str) -> StoreResult<()> {
        let expected = self.root_session_id().ok_or_else(|| {
            StoreError::InvalidAssignment("task coordinator is not initialized".to_string())
        })?;
        if expected != requested {
            return Err(StoreError::RootSessionMismatch {
                expected,
                requested: requested.to_string(),
            });
        }
        Ok(())
    }

    pub(crate) fn record_task_usage_for_turn(
        &self,
        thread_id: ThreadId,
        turn: &crate::session::turn_context::TurnContext,
        tokens: crate::agent::task_metrics::TokenClassTotals,
        calls: u64,
    ) {
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let TaskMetricIndex {
            live_usage,
            runtimes,
            ..
        } = &mut *metrics;
        let Some(usage) = live_usage.get_mut(&(thread_id, turn.sub_id.clone())) else {
            // No captured task owns this turn. Never borrow a later path binding.
            return;
        };
        let (assignment_id, attempt_id) = (usage.assignment_id, usage.attempt_id);
        // The runtime aggregates successive attempts of this same assignment.
        // It cannot retire while any captured turn still owns unsettled usage.
        let Some(runtime) = runtimes.get_mut(&assignment_id) else {
            usage.runtime_unavailable = true;
            return;
        };
        let result = runtime.record_usage(tokens, calls);
        drop(metrics);
        if let Err(error) = result {
            warn!(%assignment_id, %attempt_id, ?error, "failed to record typed-task token usage");
        }
    }

    /// Non-regular tasks (including standalone compaction) capture accounting
    /// identity before starting, without changing their tool/terminal authority.
    pub(crate) fn begin_task_usage(
        &self,
        thread_id: ThreadId,
        turn: &crate::session::turn_context::TurnContext,
    ) {
        if let Some(binding) = self.binding_for_source(&turn.session_source)
            .filter(|binding| binding.thread_id.as_deref() == Some(thread_id.to_string().as_str()))
        {
            self.register_task_usage(thread_id, turn, &binding);
        }
    }

    fn register_task_usage(
        &self,
        thread_id: ThreadId,
        turn: &crate::session::turn_context::TurnContext,
        binding: &AgentTaskBinding,
    ) {
        self.metrics.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_usage.entry((thread_id, turn.sub_id.clone())).or_insert(LiveTaskUsage {
                assignment_id: binding.assignment_id,
                attempt_id: binding.attempt_id,
                worker_stopped: false,
                final_usage_settled: false,
                runtime_unavailable: false,
            });
    }

    pub(crate) async fn finish_task_usage(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
        worker_stopped: bool,
        session_telemetry: &SessionTelemetry,
    ) {
        let (assignment_id, pending, missing_runtime) = {
            let mut metrics = self.metrics.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = (thread_id, turn_id.to_owned());
            let Some(usage) = metrics.live_usage.get_mut(&key) else {
                return;
            };
            if worker_stopped {
                usage.worker_stopped = true;
            } else {
                usage.final_usage_settled = true;
            }
            if !usage.worker_stopped || !usage.final_usage_settled {
                return;
            }
            let assignment_id = usage.assignment_id;
            let mut missing_runtime = usage.runtime_unavailable;
            metrics.live_usage.remove(&key);
            // Transfer the gap before releasing the usage fence. If no runtime
            // could be restored, emit the gap without a subtotal.
            if missing_runtime && let Some(runtime) = metrics.runtimes.get_mut(&assignment_id) {
                runtime.mark_usage_recording_gap();
                missing_runtime = false;
            }
            let pending = metrics.pending_terminal_metrics.get(&assignment_id).copied()
                .filter(|_| !metrics.live_usage.values().any(|usage| usage.assignment_id == assignment_id));
            (assignment_id, pending, missing_runtime)
        };
        if missing_runtime {
            super::task_metrics::emit_task_usage_runtime_unavailable(session_telemetry);
        }
        let Some(pending) = pending else {
            return;
        };
        if let Some(facts) = pending.ready_facts {
            self.emit_terminal_metric_facts(assignment_id, pending.attempt_id, facts, session_telemetry);
            return;
        }
        // Abandonment can install the fence before a ready snapshot is loaded.
        match self.get_agent_task(assignment_id, Some(0)).await {
            Ok(task) if task.current_attempt.attempt_id == pending.attempt_id => {
                self.emit_terminal_metrics_from_snapshot(&task, session_telemetry);
            }
            Ok(_) => {}
            Err(error) => warn!(%assignment_id, %error, "failed to resume deferred terminal task metrics"),
        }
    }

    pub(crate) fn mark_task_inactive(&self, assignment_id: AssignmentId, attempt_id: AttemptId) {
        self.set_task_metric_active(assignment_id, attempt_id, false);
    }

    pub(crate) fn mark_attempt_abandoned(&self, assignment_id: AssignmentId, attempt_id: AttemptId) {
        self.mark_attempt_terminal_inner(assignment_id, attempt_id, /*abandoned*/ true);
    }

    pub(crate) fn mark_attempt_terminal(&self, assignment_id: AssignmentId, attempt_id: AttemptId) {
        self.mark_attempt_terminal_inner(assignment_id, attempt_id, /*abandoned*/ false);
    }

    /// Live hint only: the tracked attempt and whether it reached a terminal
    /// boundary. `None` after the runtime was finalized or never created; the
    /// durable task stays the authority for any decision.
    pub(crate) fn tracked_attempt_terminal(&self, assignment_id: AssignmentId) -> Option<(AttemptId, bool)> {
        self.metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .runtimes
            .get(&assignment_id)
            .map(|runtime| (runtime.attempt_id, runtime.terminal))
    }

    fn mark_attempt_terminal_inner(&self, assignment_id: AssignmentId, attempt_id: AttemptId, abandoned: bool) {
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(runtime) = metrics.runtimes.get_mut(&assignment_id) else {
            return;
        };
        if runtime.attempt_id != attempt_id {
            return;
        }
        runtime.terminal = true;
        if abandoned && metrics.live_usage.values().any(|usage| usage.assignment_id == assignment_id) {
            metrics.pending_terminal_metrics.entry(assignment_id).or_insert(PendingTerminalMetrics {
                attempt_id,
                ready_facts: None,
            });
        }
        if metrics.active.remove(&assignment_id) {
            let errors = transition_metric_runtimes(&mut metrics);
            drop(metrics);
            warn_metric_transition_errors(errors);
        }
    }

    pub(crate) fn has_task_metric_runtime(&self, assignment_id: AssignmentId) -> bool {
        self.metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .runtimes
            .contains_key(&assignment_id)
    }

    pub(crate) async fn maybe_emit_terminal_metrics(
        &self,
        assignment_id: AssignmentId,
        session_telemetry: &SessionTelemetry,
    ) {
        if !self.has_task_metric_runtime(assignment_id) {
            return;
        }
        let task = match self.get_agent_task(assignment_id, Some(0)).await {
            Ok(task) => task,
            Err(error) => {
                warn!(
                    %assignment_id,
                    ?error,
                    "failed to load typed task for terminal metrics"
                );
                return;
            }
        };
        self.emit_terminal_metrics_from_snapshot(&task, session_telemetry);
    }

    /// The caller may already own the sealed outcome used for parent delivery.
    /// Reuse that snapshot, not a second store read; attempt/readiness and
    /// exactly-once runtime retirement checks still apply below.
    pub(crate) fn emit_terminal_metrics_from_snapshot(
        &self,
        task: &AgentTask,
        session_telemetry: &SessionTelemetry,
    ) {
        if terminal_metrics_ready(task) {
            self.emit_terminal_metric_facts(
                task.assignment.assignment_id,
                task.current_attempt.attempt_id,
                TerminalMetricFacts::capture(task),
                session_telemetry,
            );
        }
    }

    fn emit_terminal_metric_facts(
        &self,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
        facts: TerminalMetricFacts,
        session_telemetry: &SessionTelemetry,
    ) {
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !metrics.runtimes.get(&assignment_id).is_some_and(|runtime| {
            runtime.attempt_id == attempt_id && runtime.terminal
        }) {
            return;
        }
        if metrics.live_usage.values().any(|usage| usage.assignment_id == assignment_id) {
            metrics.pending_terminal_metrics.insert(assignment_id, PendingTerminalMetrics {
                attempt_id,
                ready_facts: Some(facts),
            });
            return;
        }
        let Some(mut runtime) = metrics.runtimes.remove(&assignment_id) else {
            return;
        };
        let transition_errors = if metrics.active.remove(&assignment_id) {
            transition_metric_runtimes(&mut metrics)
        } else {
            Vec::new()
        };
        let result = runtime.finish(facts);
        if result.is_err() {
            metrics.runtimes.insert(assignment_id, runtime);
        } else {
            metrics.pending_terminal_metrics.remove(&assignment_id);
        }
        drop(metrics);
        warn_metric_transition_errors(transition_errors);
        match result {
            Ok(Some(finalized)) => finalized.emit(session_telemetry),
            Ok(None) => warn!(%assignment_id, "typed-task metrics were already terminal"),
            Err(error) => warn!(
                %assignment_id,
                ?error,
                "failed to emit terminal typed-task metrics"
            ),
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize follow-up renewal and durable binding cache publication"
    )]
    pub(crate) async fn prepare_legacy_agent_turn(
        &self,
        turn: &crate::session::turn_context::TurnContext,
        thread_id: ThreadId,
        cancellation_token: &CancellationToken,
    ) -> StoreResult<()> {
        // Root sources cannot have a binding.
        let Some(agent_path) = turn.session_source.get_agent_path() else {
            turn.agent_task_binding.get_or_init(|| None);
            return Ok(());
        };
        let thread_id_text = thread_id.to_string();
        let current_binding = || self.binding_for_agent_path(&agent_path).filter(|binding| {
            binding.thread_id.as_deref() == Some(thread_id_text.as_str())
        });
        let captured = turn.agent_task_binding.get();
        let mut candidate = captured.cloned().unwrap_or_else(current_binding);
        let (store, binding, restored_active_attempt) = loop {
            if cancellation_token.is_cancelled() {
                return Ok(()); // The worker reports an interrupted turn.
            }
            let Some(mut binding) = candidate else {
                turn.agent_task_binding.get_or_init(|| None);
                return Ok(());
            };
            let update = self.assignment_update(binding.assignment_id);
            let _guard = update.lock().await;
            if cancellation_token.is_cancelled() {
                return Ok(());
            }
            if captured.is_none() {
                // The uncaptured path can change during acquisition. Resolve it
                // again without borrowing a replacement's assignment slot.
                let latest = current_binding();
                match latest {
                    Some(latest) if latest.assignment_id == binding.assignment_id => {
                        binding = latest;
                    }
                    changed => {
                        candidate = changed;
                        continue;
                    }
                }
            }

            let store = self.required_store()?;
            let authorization = store.get_agent_task_authorization(binding.assignment_id).await?;
            if cancellation_token.is_cancelled() {
                return Ok(());
            }
            let active = authorization.current_attempt.attempt_id == binding.attempt_id
                && authorization.current_attempt.state == AttemptState::Active;
            let typed_obligations = matches!(authorization.admission_origin, AssignmentAdmissionOrigin::Typed);
            if typed_obligations
                && (turn.extension_data.get::<UnscopedFollowupWake>().is_some()
                    || (captured.is_some()
                        && (!active || !current_binding().is_some_and(|current| {
                            current.assignment_id == binding.assignment_id
                                && current.attempt_id == binding.attempt_id
                        }))))
            {
                // The exact wake was superseded at the install-to-worker
                // boundary. Abort before sampling and recover unrecorded
                // mail through the existing finalizer.
                cancellation_token.cancel();
                return Ok(());
            }
            if !active {
                // Typed attempts cannot be renewed implicitly. Reject before sampling,
                // rather than spending a model request whose first tool must be blocked.
                if !matches!(
                    authorization.admission_origin,
                    AssignmentAdmissionOrigin::LegacyMessage { .. }
                ) {
                    return Err(StoreError::InvalidAssignment(format!(
                        "typed assignment {} has no active bound attempt; recover its retained receipt with get_agent_task, or explicitly admit new work before requesting another turn",
                        binding.assignment_id
                    )));
                }
                if captured.is_some() {
                    return Err(StoreError::InvalidAssignment(format!(
                        "plain-message assignment {} no longer owns this turn's admitted attempt",
                        binding.assignment_id
                    )));
                }
                binding = store.begin_legacy_agent_turn(binding.assignment_id).await?;
                // Publish the durable successor in this poll, before cancellation
                // can be observed or metric restoration can await.
                self.remember_binding(binding.clone());
                self.advance_task_metric_attempt(binding.assignment_id, binding.attempt_id);
            }
            turn.agent_task_binding.get_or_init(|| Some(binding.clone()));
            if typed_obligations {
                turn.extension_data.get_or_init(|| TypedFollowupAttempt {
                    assignment_id: binding.assignment_id,
                    attempt_id: binding.attempt_id,
                });
                turn.extension_data
                    .get_or_init(super::task_capabilities::CapabilityRefusals::default)
                    .use_typed_obligations();
            }
            self.register_task_usage(thread_id, turn, &binding);
            break (store, binding, active);
        };

        if !self.has_task_metric_runtime(binding.assignment_id) {
            match store.get_agent_task(binding.assignment_id, Some(0)).await {
                Ok(task)
                    if task.current_attempt.attempt_id == binding.attempt_id
                        && task.current_attempt.state == AttemptState::Active =>
                {
                    // Restore telemetry outside the mutation's I/O section,
                    // then recheck the exact assignment before publishing it.
                    let update = self.assignment_update(binding.assignment_id);
                    let _guard = update.lock().await;
                    if current_binding().is_some_and(|current|
                        current.assignment_id == binding.assignment_id
                            && current.attempt_id == binding.attempt_id)
                    {
                        self.activate_task_metric_attempt(&task, restored_active_attempt);
                    }
                }
                Ok(_) => {}
                Err(error) => warn!(?error, assignment_id = %binding.assignment_id,
                    "admitted agent turn is bound but task metrics could not be restored"),
            }
        }
        Ok(())
    }

    fn activate_task_metric_attempt(&self, task: &AgentTask, restored_active_attempt: bool) {
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active_turns = saturating_active_turns(metrics.active.len());
        let capacity = metric_capacity(&metrics, active_turns);
        // Only new deltas enter a recreated recorder. Previous emitted attempts
        // are not replayed, including when this coordinator was restored.
        if let std::collections::hash_map::Entry::Vacant(entry) =
            metrics.runtimes.entry(task.assignment.assignment_id)
        {
            match TaskMetricRuntime::new(
                &task.assignment,
                task.current_attempt.attempt_id,
                active_turns,
                capacity,
            ) {
                Ok(runtime) => {
                    entry.insert(runtime);
                }
                Err(error) => {
                    drop(metrics);
                    warn!(?error, "failed to recreate task metrics");
                    return;
                }
            }
        }
        let Some(runtime) = metrics.runtimes.get_mut(&task.assignment.assignment_id) else {
            return;
        };
        if runtime.attempt_id != task.current_attempt.attempt_id || runtime.terminal {
            return;
        }
        runtime.usage_history_partial |= restored_active_attempt;
        if metrics.active.insert(task.assignment.assignment_id) {
            let errors = transition_metric_runtimes(&mut metrics);
            drop(metrics);
            warn_metric_transition_errors(errors);
        }
    }


    pub(crate) fn own_terminal_dispatch(
        &self,
        binding: AgentTaskBinding,
        turn_id: String,
    ) -> TerminalDispatchOwner {
        self.begin_terminal_dispatch(&binding, &turn_id);
        TerminalDispatchOwner { coordinator: self.clone(), binding, turn_id }
    }

    pub(crate) fn park_terminal_dispatch(
        &self,
        binding: &AgentTaskBinding,
        turn_id: &str,
        status: AgentStatus,
        event: EventMsg,
    ) {
        let mut bindings = self.bindings.write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if bindings.pending_terminal_dispatches.get(&binding.attempt_id)
            .is_some_and(|turns| turns.contains(turn_id))
        {
            bindings.retry_terminal_dispatches.insert(
                (binding.attempt_id, turn_id.to_owned()),
                TerminalDispatchRetry { binding: binding.clone(), status, event },
            );
        }
    }

    pub(crate) fn begin_terminal_dispatch(&self, binding: &AgentTaskBinding, turn_id: &str) {
        let mut bindings = self.bindings.write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if bindings.by_assignment.get(&binding.assignment_id)
            .is_some_and(|current| current.attempt_id == binding.attempt_id
                && current.thread_id == binding.thread_id)
        {
            bindings.pending_terminal_dispatches
                .entry(binding.attempt_id)
                .or_default()
                .insert(turn_id.to_owned());
        }
    }

    pub(crate) fn finish_terminal_dispatch(&self, attempt_id: AttemptId, turn_id: &str) {
        let mut bindings = self.bindings.write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(turns) = bindings.pending_terminal_dispatches.get_mut(&attempt_id)
            && turns.remove(turn_id)
            && turns.is_empty()
        {
            bindings.pending_terminal_dispatches.remove(&attempt_id);
        }
    }

    fn live_terminal_dispatch_pending(&self, attempt_id: AttemptId) -> bool {
        let bindings = self.bindings.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        bindings.pending_terminal_dispatches.contains_key(&attempt_id)
            || bindings.retry_terminal_dispatches.keys().any(|(attempt, _)| *attempt == attempt_id)
    }

    /// A status-only fallback cannot preempt either the live terminal producer
    /// or the existing paged reconciliation owner of a retained event.
    pub(crate) async fn seal_missing_receipt_for_attempt(
        &self,
        agent_path: &AgentPath,
        expected_thread_id: ThreadId,
        status: &AgentStatus,
        expected_attempt_id: AttemptId,
    ) -> StoreResult<Option<AgentReceipt>> {
        self.seal_missing_receipt_with_host_completion(
            agent_path, expected_thread_id, status, expected_attempt_id, None, None, None,
        ).await
    }

    async fn terminal_dispatch_pending(
        &self,
        store: &LocalAgentTaskStore,
        attempt_id: AttemptId,
    ) -> StoreResult<bool> {
        Ok(self.live_terminal_dispatch_pending(attempt_id)
            || store.has_retained_terminal_outcome(attempt_id).await?
            || self.live_terminal_dispatch_pending(attempt_id))
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Fence stalled recovery against local attempt and binding transitions"
    )]
    pub(crate) async fn recover_stalled_binding(
        &self,
        observed: &AgentTaskBinding,
        no_progress_before: DateTime<Utc>,
    ) -> StoreResult<Option<NonproductiveRecovery>> {
        let update = self.assignment_update(observed.assignment_id);
        let _guard = update.lock().await;
        self.require_root_scope(&observed.root_session_id)?;
        let store = self.required_store()?;
        if !store.get_agent_task_binding(observed.assignment_id).await?.is_some_and(|current| {
            current.attempt_id == observed.attempt_id && current.thread_id == observed.thread_id
        }) {
            return Ok(None);
        }
        if self.terminal_dispatch_pending(store.as_ref(), observed.attempt_id).await? {
            return Ok(None);
        }
        let recovery = store
            .recover_nonproductive_assignment_for_attempt(
                observed.assignment_id, Some(observed.attempt_id), no_progress_before,
            )
            .await?;
        if let NonproductiveRecovery::Recovered { receipt, .. } = &recovery {
            self.mark_attempt_abandoned(receipt.assignment_id, receipt.attempt_id);
        } else if matches!(recovery, NonproductiveRecovery::NotEligible)
            && (store.has_retained_terminal_outcome(observed.attempt_id).await?
                || self.live_terminal_dispatch_pending(observed.attempt_id))
        {
            // SQLite may have seen custody acquired after the initial check.
            // Do not reinterpret that refusal as permission to send a nudge.
            return Ok(None);
        }
        Ok(Some(recovery))
    }

    pub(crate) async fn stalled_nudge_binding_is_current(
        &self,
        observed: &AgentTaskBinding,
        reserved_at: DateTime<Utc>,
    ) -> StoreResult<bool> {
        self.require_root_scope(&observed.root_session_id)?;
        Ok(!self.live_terminal_dispatch_pending(observed.attempt_id)
            && self.required_store()?.stalled_nudge_reservation_is_current(observed, reserved_at).await?
            && !self.live_terminal_dispatch_pending(observed.attempt_id))
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Keep lease-fenced recovery ordered with local attempt and binding transitions"
    )]
    async fn seal_missing_receipt_with_host_completion(
        &self,
        agent_path: &AgentPath,
        expected_thread_id: ThreadId,
        status: &AgentStatus,
        expected_attempt_id: AttemptId,
        declared_gaps: Option<Vec<String>>,
        retained_turn_id: Option<&str>,
        mut host_completion: Option<&mut codex_agent_task_store::DeferredHostCompletionWake>,
    ) -> StoreResult<Option<AgentReceipt>> {
        let expected_thread_id = expected_thread_id.to_string();
        let current = || self.binding_for_agent_path(agent_path).filter(|binding| {
            binding.thread_id.as_deref() == Some(expected_thread_id.as_str())
                && binding.attempt_id == expected_attempt_id
        });
        let Some(binding) = current() else {
            return Ok(None);
        };
        let update = self.assignment_update(binding.assignment_id);
        let _guard = update.lock().await;
        // Neither a replacement path nor a successor attempt inherits this event.
        if !current().is_some_and(|latest| latest.assignment_id == binding.assignment_id) {
            return Ok(None);
        }
        let store = self.required_store()?;
        let mut task = store.get_agent_task(binding.assignment_id, Some(0)).await?;
        if task.current_attempt.attempt_id != binding.attempt_id {
            return Ok(None);
        }
        if task.receipt.is_some() || task.current_attempt.state != AttemptState::Active {
            if let Some(publication) = host_completion.as_mut() {
                publication.publish().await?;
            }
            return Ok(None);
        }
        let declared_gaps = match declared_gaps {
            Some(gaps) => gaps,
            None if self.terminal_dispatch_pending(store.as_ref(), binding.attempt_id).await? => {
                return Ok(None);
            }
            None => Vec::new(),
        };
        if super::status::is_final(status)
            && task
                .validation_calls
                .iter()
                .any(|call| !call.status.is_terminal())
        {
            // A running validation lease makes settlement non-immediate. Keep
            // the host boundary actionable without implying a receipt exists.
            if let Some(publication) = host_completion.as_mut() {
                publication.publish().await?;
            }
            if let Some(turn_id) = retained_turn_id {
                // The exact retained outcome must win. Settle only expired
                // validation leases; do not generate a nonproductive receipt.
                if !store.settle_retained_terminal_validation_calls(
                    binding.assignment_id, binding.attempt_id, turn_id,
                ).await? {
                    return Err(StoreError::InvalidAssignment(
                        "retained terminal outcome is waiting for active validation leases".into(),
                    ));
                }
                task = store.get_agent_task(binding.assignment_id, Some(0)).await?;
                if task.current_attempt.attempt_id != binding.attempt_id || task.receipt.is_some() {
                    return Ok(None);
                }
            } else {
                match store.recover_nonproductive_assignment_for_attempt(
                    binding.assignment_id, Some(binding.attempt_id), Utc::now(),
                ).await? {
                    NonproductiveRecovery::Recovered { receipt, .. } => {
                        self.mark_attempt_terminal(receipt.assignment_id, receipt.attempt_id);
                        return Ok(Some(*receipt));
                    }
                    NonproductiveRecovery::Suspended(_) => return Ok(None),
                    NonproductiveRecovery::NotEligible => {
                        // A durable row may have won since the original check.
                        if self.terminal_dispatch_pending(store.as_ref(), binding.attempt_id).await? {
                            return Ok(None);
                        }
                    }
                }
            }
        }
        let validation_call_ids = task
            .validation_calls
            .iter()
            .filter(|call| call.attempt_id == binding.attempt_id && call.status.is_terminal())
            .map(|call| call.call_id.clone())
            .collect();
        let legacy_outcome = matches!(
            task.assignment.admission_origin,
            AssignmentAdmissionOrigin::LegacyMessage { .. }
        );
        let (outcome, summary) = match status {
            AgentStatus::Stopped {
                last_agent_message,
                stop_cause,
            } => (
                AgentStatusClaim::NeedsMain,
                format!(
                    "Execution stopped: {stop_cause:?}. {}",
                    last_agent_message
                        .as_deref()
                        .unwrap_or("No authored report was delivered.")
                ),
            ),
            AgentStatus::Completed(Some(message)) if !message.trim().is_empty() => {
                (AgentStatusClaim::Completed, message.clone())
            }
            AgentStatus::CompletedWithSurface {
                last_agent_message, ..
            } => (
                AgentStatusClaim::Completed,
                last_agent_message
                    .clone()
                    .filter(|message| !message.trim().is_empty())
                    .unwrap_or_else(|| "Agent returned a surfaced result.".to_string()),
            ),
            AgentStatus::Errored(message) => (AgentStatusClaim::Failed, message.clone()),
            AgentStatus::Shutdown => (
                AgentStatusClaim::Abandoned,
                "Agent shut down before returning a final response.".to_string(),
            ),
            _ => (
                AgentStatusClaim::NeedsMain,
                "Agent stopped without a final response.".to_string(),
            ),
        };
        // A final response ends the turn; it cannot outrank the host's own record
        // that the turn left work undone. The report still reaches the parent.
        let unfulfilled = legacy_outcome
            && outcome == AgentStatusClaim::Completed
            && !declared_gaps.is_empty();
        let outcome = if unfulfilled { AgentStatusClaim::NeedsMain } else { outcome };
        let mut receipt = ReceiptDraft {
            status: AgentStatusClaim::NeedsMain,
            summary: format!(
                "typed agent {agent_path}, attempt {}, stopped with execution outcome {outcome:?} without submitting a receipt: {summary}", binding.attempt_id
            ),
            criterion_results: task
                .assignment
                .effective_criteria(task.current_attempt.amendment.as_ref())
                .iter()
                .map(|criterion| CriterionResult {
                    evidence_ref: None,
                    criterion_id: criterion.id.clone(),
                    status: CriterionStatus::NotRun,
                    evidence: Some("No criterion report was submitted; acceptance is unverified. Recorded validation calls remain linked separately.".to_string()),
                })
                .collect(),
            declared_changes: Vec::new(),
            validation_call_ids,
            blockers: vec!["typed agent finished without a valid receipt".to_string()],
            risks: Vec::new(),
            next_action: Some(
                format!("Inspect assignment {} attempt {} and the linked validation calls; check evidence freshness and supply the missing criterion report before accepting the result.", binding.assignment_id, binding.attempt_id),
            ),
            architecture_contract: None,
            host_written_paths: None,
        };
        if legacy_outcome {
            receipt.status = outcome;
            receipt.summary = summary;
            // A host final response is lifecycle evidence, not a typed
            // validation/acceptance report.
            receipt.validation_call_ids.clear();
            receipt.blockers = if unfulfilled { declared_gaps } else { Vec::new() };
            receipt.next_action = unfulfilled.then(|| {
                "Treat this report as unfulfilled until its blockers are resolved; handle them here or send this worker a follow-up.".to_string()
            });
        }
        let result = if let Some(publication) = host_completion {
            publication.seal_receipt(receipt, legacy_outcome).await
        } else if legacy_outcome {
            store
                .record_legacy_agent_outcome(binding.attempt_id, receipt)
                .await
        } else {
            store
                .submit_agent_receipt(binding.attempt_id, receipt)
                .await
        };
        match result {
            Ok(receipt) => {
                self.mark_attempt_terminal(receipt.assignment_id, receipt.attempt_id);
                Ok(Some(receipt))
            }
            Err(error) => {
                if binding_no_longer_needs_receipt(store.as_ref(), &binding).await? {
                    self.mark_task_inactive(binding.assignment_id, binding.attempt_id);
                    Ok(None)
                } else {
                    Err(error)
                }
            }
        }
    }

    fn required_store(&self) -> StoreResult<Arc<LocalAgentTaskStore>> {
        self.store().ok_or_else(|| {
            StoreError::CorruptData(
                "typed agent task store is unavailable for this legacy or uninitialized session"
                    .to_string(),
            )
        })
    }

    fn remember_binding(&self, binding: AgentTaskBinding) {
        let mut bindings = self
            .bindings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(previous) = bindings.by_assignment.remove(&binding.assignment_id) {
            bindings.by_agent_path.remove(&previous.agent_path);
            if previous.attempt_id != binding.attempt_id || previous.thread_id != binding.thread_id {
                bindings.pending_terminal_dispatches.remove(&previous.attempt_id);
            }
        }
        if let Some(previous) = bindings.by_agent_path.remove(&binding.agent_path) {
            bindings.by_assignment.remove(&previous.assignment_id);
            bindings.pending_terminal_dispatches.remove(&previous.attempt_id);
        }
        bindings
            .by_agent_path
            .insert(binding.agent_path.clone(), binding.clone());
        bindings
            .by_assignment
            .insert(binding.assignment_id, binding);
    }

    fn forget_binding(&self, assignment_id: AssignmentId) {
        self.heartbeat_receipts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).remove(&assignment_id);
        let mut bindings = self
            .bindings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(binding) = bindings.by_assignment.remove(&assignment_id) else {
            return;
        };
        bindings.pending_terminal_dispatches.remove(&binding.attempt_id);
        if bindings
            .by_agent_path
            .get(&binding.agent_path)
            .is_some_and(|candidate| candidate.assignment_id == assignment_id)
        {
            bindings.by_agent_path.remove(&binding.agent_path);
        }
    }

    fn start_task_metrics(&self, assignment: &Assignment, attempt_id: AttemptId) {
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active_turns = saturating_active_turns(metrics.active.len());
        let capacity = metric_capacity(&metrics, active_turns);
        match TaskMetricRuntime::new(assignment, attempt_id, active_turns, capacity) {
            Ok(runtime) => {
                metrics.runtimes.insert(assignment.assignment_id, runtime);
            }
            Err(error) => {
                drop(metrics);
                warn!(
                    assignment_id = %assignment.assignment_id,
                    ?error,
                    "failed to initialize typed-task metrics"
                );
            }
        }
    }

    // Call only for a successor selected by the durable binding mutation, while
    // holding binding_updates. Keep all un-emitted assignment totals intact.
    fn advance_task_metric_attempt(&self, assignment_id: AssignmentId, attempt_id: AttemptId) {
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(runtime) = metrics.runtimes.get_mut(&assignment_id) else {
            return;
        };
        if runtime.attempt_id != attempt_id {
            runtime.attempt_id = attempt_id;
            runtime.terminal = false;
            metrics.pending_terminal_metrics.remove(&assignment_id);
        }
        if metrics.runtimes.get(&assignment_id).is_some_and(|runtime| !runtime.terminal)
            && metrics.active.insert(assignment_id)
        {
            let errors = transition_metric_runtimes(&mut metrics);
            drop(metrics);
            warn_metric_transition_errors(errors);
        }
    }

    fn set_task_metric_active(
        &self,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
        active: bool,
    ) {
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !metrics.runtimes.get(&assignment_id).is_some_and(|runtime| {
            runtime.attempt_id == attempt_id && (!active || !runtime.terminal)
        }) {
            return;
        }
        let changed = if active {
            metrics.active.insert(assignment_id)
        } else {
            metrics.active.remove(&assignment_id)
        };
        if changed {
            let errors = transition_metric_runtimes(&mut metrics);
            drop(metrics);
            warn_metric_transition_errors(errors);
        }
    }
}

fn transition_metric_runtimes(metrics: &mut TaskMetricIndex) -> Vec<(AssignmentId, MetricsError)> {
    let active_turns = saturating_active_turns(metrics.active.len());
    let capacity = metric_capacity(metrics, active_turns);
    metrics
        .runtimes
        .iter_mut()
        .filter_map(|(assignment_id, runtime)| {
            runtime.transition_concurrency(active_turns, capacity)
                .err()
                .map(|error| (*assignment_id, error))
        })
        .collect()
}

fn warn_metric_transition_errors(errors: Vec<(AssignmentId, MetricsError)>) {
    for (assignment_id, error) in errors {
        warn!(
            %assignment_id,
            ?error,
            "failed to update typed-task concurrency metrics"
        );
    }
}

fn saturating_active_turns(active: usize) -> u32 {
    u32::try_from(active).unwrap_or(u32::MAX)
}

fn metric_capacity(metrics: &TaskMetricIndex, active_turns: u32) -> u32 {
    metrics.configured_capacity.unwrap_or(1).max(active_turns)
}

const fn observation_metric_label(kind: ObservationKind) -> &'static str {
    match kind {
        ObservationKind::Accepted => "accepted",
        ObservationKind::Starting => "starting",
        ObservationKind::Reading => "reading",
        ObservationKind::Editing => "editing",
        ObservationKind::Reviewing => "reviewing",
        ObservationKind::Validating => "validating",
        ObservationKind::Blocked => "blocked",
        ObservationKind::ToolCall => "tool_call",
        ObservationKind::Mutation => "mutation",
        ObservationKind::GateChanged => "gate_changed",
        ObservationKind::ReceiptSealed => "receipt_sealed",
        ObservationKind::HostCompletion => "host_completion",
        ObservationKind::Completed => "completed",
        ObservationKind::PartialResult => "partial_result",
        ObservationKind::NeedsMain => "needs_main",
        ObservationKind::Violated => "violated",
        ObservationKind::Abandoned => "abandoned",
    }
}

async fn binding_no_longer_needs_receipt(
    store: &LocalAgentTaskStore,
    binding: &AgentTaskBinding,
) -> StoreResult<bool> {
    let task = store.get_agent_task(binding.assignment_id, Some(0)).await?;
    Ok(task.current_attempt.attempt_id != binding.attempt_id
        || task.receipt.is_some()
        || task.current_attempt.state != AttemptState::Active)
}
