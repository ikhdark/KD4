mod bindings;
mod metrics;
mod terminal;

pub(crate) use terminal::TerminalRecovery;

use chrono::DateTime;
use chrono::Utc;
use codex_agent_task_store::AdmittedAssignment;
use codex_agent_task_store::AgentTask;
use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::AssignmentDraft;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::LocalAgentTaskStore;
use codex_agent_task_store::StoreError;
use codex_agent_task_store::StoreResult;
use codex_agent_task_store::TaskActor;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnCompletionAssessment;
use codex_state::StateRuntime;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::fs::OpenOptions;
use std::fs::TryLockError;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
use tokio::sync::OnceCell;
use tracing::warn;
use uuid::Uuid;

use super::task_metrics::TaskMetricRuntime;
use super::task_metrics::TerminalMetricFacts;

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
    fn slot(&self) -> &Arc<tokio::sync::Mutex<()>> {
        self.lock.as_ref().unwrap_or_else(|| unreachable!("assignment update slot is owned"))
    }

    async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.slot().lock().await
    }
}

impl Drop for AssignmentUpdate {
    fn drop(&mut self) {
        let mut index = self.index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // With no other caller holding or waiting, only this owner and the
        // index retain the slot. Removal is serialized with slot lookup.
        let Some(lock) = self.lock.take() else {
            unreachable!("assignment update slot is owned");
        };
        if Arc::strong_count(&lock) == 2 {
            index.remove(&self.assignment_id);
        }
        // Drop this owner's reference before unlocking the index, so two
        // simultaneous drops cannot both leave a counted owner behind.
        drop(lock);
    }
}

const TASK_LAUNCH_LEASE_DIR: &str = "agent-task-launch-leases";

/// Custody of one provisional assignment until the launch or rollback settles.
/// A process exit releases the OS lock even if the pathname remains.
pub(crate) struct TaskLaunchLease {
    owner: String,
    path: PathBuf,
    file: Option<File>,
}

impl TaskLaunchLease {
    async fn acquire(home: &Path) -> StoreResult<Self> {
        let owner = Uuid::new_v4().to_string();
        let directory = home.join(TASK_LAUNCH_LEASE_DIR);
        tokio::task::spawn_blocking(move || -> io::Result<Self> {
            std::fs::create_dir_all(&directory)?;
            let path = directory.join(&owner);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)?;
            let lease = Self {
                owner,
                path,
                file: Some(file),
            };
            if let Some(file) = &lease.file {
                file.try_lock().map_err(io::Error::other)?;
            }
            Ok(lease)
        })
        .await
        .map_err(io::Error::other)?
        .map_err(StoreError::from)
    }

    async fn is_live(home: &Path, owner: &str) -> StoreResult<bool> {
        // Only canonical launch IDs may select a pathname.
        let Ok(id) = Uuid::parse_str(owner) else {
            return Ok(false);
        };
        if id.to_string() != owner {
            return Ok(false);
        }
        let path = home.join(TASK_LAUNCH_LEASE_DIR).join(owner);
        let owner = owner.to_owned();
        tokio::task::spawn_blocking(move || -> io::Result<bool> {
            let file = match OpenOptions::new().read(true).write(true).open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error),
            };
            match file.try_lock() {
                Ok(()) => {
                    // This ID cannot be acquired again: launch uses create_new
                    // on a freshly generated ID. Reclaim the unlocked marker.
                    drop(Self {
                        owner,
                        path,
                        file: Some(file),
                    });
                    Ok(false)
                }
                Err(TryLockError::WouldBlock) => Ok(true),
                Err(TryLockError::Error(error)) => Err(error),
            }
        })
        .await
        .map_err(io::Error::other)?
        .map_err(StoreError::from)
    }
}

impl Drop for TaskLaunchLease {
    fn drop(&mut self) {
        // Close before unlinking so cleanup also works on Windows.
        drop(self.file.take());
        let _ = std::fs::remove_file(&self.path);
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
    binding_updates: Arc<Mutex<AssignmentUpdates>>,
    bindings: Arc<RwLock<BindingIndex>>,
    metrics: Arc<Mutex<TaskMetricIndex>>,
    suite_budgets: Arc<Mutex<SuiteBudgets>>,
    unavailable_descendants: Arc<RwLock<HashMap<ThreadId, String>>>,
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
            records.insert(thread, "missing_or_archived_thread: retained graph obligation is unresolved; restore storage or explicitly resolve the obligation".into());
        } else {
            records.remove(&thread);
        }
    }

    pub(crate) fn record_descendant_binding_conflict(&self, thread: ThreadId) {
        self.unavailable_descendants
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(thread, "conflicting_binding: retained graph obligation is unresolved; reconcile the binding before restoring this descendant".into());
    }

    pub(crate) fn unavailable_descendants(&self) -> Vec<(ThreadId, String)> {
        let mut records = self.unavailable_descendants.read().unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter().map(|(id, reason)| (*id, reason.clone())).collect::<Vec<_>>();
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
        state_runtime: Option<Arc<StateRuntime>>,
        root_session_id: String,
    ) -> StoreResult<()> {
        let state_runtime = state_runtime.ok_or_else(|| {
            StoreError::Io(std::io::Error::other(
                "local state backend unavailable for durable task coordination",
            ))
        })?;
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

    pub(crate) async fn create_admitted_assignment(
        &self,
        repo_root: &Path,
        draft: AssignmentDraft,
        agent_path: String,
        task_name: String,
    ) -> StoreResult<(AdmittedAssignment, TaskLaunchLease)> {
        self.require_root_scope(&draft.root_session_id)?;
        let initialized = self
            .store
            .get()
            .ok_or_else(|| StoreError::InvalidAssignment("task store unavailable".into()))?;
        self.release_stale_launch_bindings(initialized, Some(&agent_path)).await?;
        let launch_lease = TaskLaunchLease::acquire(initialized.state_runtime.codex_home()).await?;
        let admitted = initialized
            .store
            .create_admitted_assignment_for_agent(
                repo_root,
                draft,
                agent_path.clone(),
                task_name.clone(),
                launch_lease.owner.clone(),
            )
            .await?;
        // No fallible await after commit: observer cancellation must leave the
        // same provisional identity available to launch rollback and maintenance.
        self.start_attempt_writes(admitted.attempt.attempt_id);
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
        self.start_task_metrics(&admitted.assignment, admitted.attempt.attempt_id);
        Ok((admitted, launch_lease))
    }

    /// Start only for a newly committed local attempt, before publishing its binding.
    fn start_attempt_writes(&self, attempt_id: AttemptId) {
        self.bindings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .attempt_writes
            .entry(attempt_id)
            .or_default();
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

    pub(crate) fn root_actor(&self) -> StoreResult<TaskActor> {
        self.required_root_session_id().map(TaskActor::RootSession)
    }

    fn required_root_session_id(&self) -> StoreResult<String> {
        self.root_session_id().ok_or_else(|| {
            StoreError::InvalidAssignment("task coordinator is not initialized".to_string())
        })
    }

    fn require_root_scope(&self, requested: &str) -> StoreResult<()> {
        let expected = self.required_root_session_id()?;
        if expected != requested {
            return Err(StoreError::RootSessionMismatch {
                expected,
                requested: requested.to_string(),
            });
        }
        Ok(())
    }

    fn required_store(&self) -> StoreResult<Arc<LocalAgentTaskStore>> {
        self.store().ok_or_else(|| {
            StoreError::CorruptData(
                "typed agent task store is unavailable for this session"
                    .to_string(),
            )
        })
    }

}
