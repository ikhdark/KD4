mod admission;
mod attempt_transitions;
mod bindings;
mod capsules;
mod dependencies;
mod dependency_readiness;
mod edit_intents;
mod followup_coverage;
mod gates;
mod nonproductive_recovery;
mod observations;
mod partial_results;
mod receipts;
mod source_inspection;
mod task_reads;
mod terminal_outcomes;
mod validation;
mod wake;

pub use edit_intents::{EditIntent, EditIntentRegion, EditIntentRequest, EditIntentWarning};
pub use followup_coverage::{FollowupCoverage, FollowupSettlement, FollowupStatus};
pub use partial_results::AgentPartialResult;
pub use partial_results::PartialResultDraft;
pub use partial_results::PartialResultSource;
pub use partial_results::PartialResultStatus;
pub use dependency_readiness::AcceptanceObservation;
pub use dependency_readiness::AcceptanceReadiness;
pub use dependency_readiness::AcceptanceSubscription;
pub use dependency_readiness::AcceptanceTarget;
pub use dependency_readiness::DependencyReadiness;
pub use dependency_readiness::DependencySubscription;
pub use dependency_readiness::PlanWorkerProofTarget;
pub use dependency_readiness::VerifiedPlanWorkerProof;
pub use partial_results::WorkerFinding;
pub use observations::DeferredHostCompletionWake;
pub use terminal_outcomes::PendingTerminalOutcome;

use bindings::binding_from_row;
use capsules::{hydrate_task_capsule, task_capsule_path, try_capsule_lease};
use dependencies::{
    DependencyObservation, dependency_authority_blockers_tx,
    load_dependency_admissions_tx, observe_dependency_authority_observed_tx,
    observe_dependency_authority_tx, validate_dependencies_tx,
};
use gates::pending_gate_count;
use observations::{
    append_host_completion_tx, append_observation_tx, validate_host_completion_observation,
};
use receipts::load_receipt_tx;
use terminal_outcomes::retained_terminal_exists_tx;
pub(crate) use validation::verified_evidence_kind;
use validation::{
    active_validation_leases_tx, cancel_expired_validation_leases_tx, native_command_result,
};
use wake::poller::{DurableWakePoller, DurableWakeWaiter, durable_wake_watermark};

use chrono::Utc;
use codex_state::StateRuntime;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::Digest;
use sha2::Sha256;
use sqlx::Row;
use sqlx::SqlitePool;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::sqlite::SqliteJournalMode;
use sqlx::sqlite::SqliteSynchronous;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;
use tokio::sync::watch;

use crate::AdmissionOverlapSummary;
use crate::AdmittedAssignment;
use crate::AgentGate;
use crate::AgentReceipt;
use crate::AgentStatusClaim;
use crate::AgentTask;
use crate::AgentTaskAuthorization;
use crate::AgentTaskBinding;
use crate::Assignment;
use crate::AssignmentDraft;
use crate::AssignmentId;
use crate::AssignmentKind;
use crate::Attempt;
use crate::AttemptAmendment;
use crate::AttemptId;
use crate::AttemptState;
use crate::CriterionStatus;
use crate::DependencyBlocker;
use crate::GateKind;
use crate::GateStatus;
use crate::IntegrationPlan;
use crate::MAX_OBSERVATION_LIMIT;
use crate::MAX_WAKE_EVENTS_PER_READ;
use crate::MAX_WAKE_EVENTS_PER_ROOT;
use crate::ObservationKind;
use crate::ReceiptDraft;
use crate::RuntimeObservation;
use crate::StoreError;
use crate::StoreResult;
use crate::TaskActor;
use crate::ValidationCall;
use crate::ValidationCallStatus;
use crate::WakeEventId;
use crate::WorkspaceTaskStatus;
use crate::scope::CandidateScopeCase;
use crate::scope::RepositoryIdentity;
use crate::scope::repository_identity;
use crate::scope::repository_identity_async;
use crate::scope::scopes_overlap_observed;

// Keep the original tracing filter target across the local store modules.
const LOCAL_TRACE_TARGET: &str = module_path!();
const COORDINATION_DIR: &str = "agent-task-coordination";
const DATABASE_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const EXTERNAL_WAKE_RECHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);
const DATABASE_FILENAME: &str = "agent_tasks.sqlite";
const DATABASE_MAX_CONNECTIONS: u32 = 4;
// Only the current assignment contract participates in recovery and admission.
const ASSIGNMENT_RECORD_VERSION: i64 = 2;
const RETIRED_ASSIGNMENT_RECORD_VERSION: i64 = 1;

// Archived contracts may substantiate a surviving plan, never admission or scheduling.
#[derive(Clone, Copy, Default)]
enum RecordAccess {
    #[default]
    Live,
    Settlement,
}

impl RecordAccess {
    fn additional_version(self) -> Option<i64> {
        match self {
            Self::Live => None,
            Self::Settlement => Some(RETIRED_ASSIGNMENT_RECORD_VERSION),
        }
    }
}

fn record_coordination_timing(
    operation: &'static str,
    phase: &'static str,
    started_at: Instant,
    error: Option<&sqlx::Error>,
) {
    let elapsed_ms = started_at.elapsed().as_secs_f64() * 1_000.0;
    let contention = error.and_then(crate::error::sqlite_contention);
    tracing::info!(
        target: "codex_agent_task_store::coordination",
        operation,
        phase,
        elapsed_ms,
        sqlite_contention = contention.map(|(family, _)| family.as_str()),
        sqlite_extended_code = contention.map(|(_, code)| code),
        "agent-task coordination timing"
    );
    if let Some((sqlite_contention, sqlite_extended_code)) = contention {
        tracing::warn!(
            target: "codex_agent_task_store::coordination",
            operation,
            phase,
            elapsed_ms,
            sqlite_contention = sqlite_contention.as_str(),
            sqlite_extended_code,
            "agent-task SQLite contention"
        );
    }
}






fn comparison_now() -> chrono::DateTime<Utc> {
    Utc::now()
}



#[derive(Clone)]
pub struct LocalAgentTaskStore {
    pool: SqlitePool,
    coordination_root: Arc<PathBuf>,
    wake_revision: Arc<watch::Sender<u64>>,
    durable_wake_poller: Arc<DurableWakePoller>,
}

pub type TaskStoreFuture<'a, T> = Pin<Box<dyn Future<Output = StoreResult<T>> + Send + 'a>>;

impl std::fmt::Debug for LocalAgentTaskStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalAgentTaskStore")
            .field("storage", &"private coordination storage")
            .finish_non_exhaustive()
    }
}

/// A cursor read or staged change. Dropping this value before commit rolls back
/// any staged change, including queries already handed to the SQLite worker.
#[must_use = "a prepared wake cursor change is rolled back unless committed"]
pub struct PreparedAutomaticWakeCursor<T> {
    transaction: Option<sqlx::Transaction<'static, sqlx::Sqlite>>,
    value: T,
}

impl<T> PreparedAutomaticWakeCursor<T> {
    /// Once admitted, await the commit without racing a caller deadline. Its
    /// outcome determines who owns any retained delivery artifact.
    pub async fn commit(self) -> StoreResult<T> {
        if let Some(transaction) = self.transaction {
            transaction.commit().await?;
        }
        Ok(self.value)
    }
}

impl LocalAgentTaskStore {
    pub async fn initialize(state_runtime: &StateRuntime) -> StoreResult<Self> {
        let coordination_root = state_runtime.codex_home().join(COORDINATION_DIR);
        tokio::fs::create_dir_all(&coordination_root).await?;
        let database_path = coordination_root.join(DATABASE_FILENAME);
        let options = SqliteConnectOptions::new()
            .filename(&database_path)
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(DATABASE_BUSY_TIMEOUT);
        let pool = codex_state::connect_sqlite_pool_with_retry(
            options,
            DATABASE_MAX_CONNECTIONS,
            Instant::now(),
        )
        .await
        .map_err(|error| match error.downcast::<sqlx::Error>() {
            Ok(error) => StoreError::Sql(error),
            Err(error) => StoreError::CorruptData(format!("connect task database: {error:#}")),
        })?;
        if let Err(error) = crate::migrations::run(&pool, &database_path, DATABASE_BUSY_TIMEOUT).await
        {
            pool.close().await;
            return Err(error);
        }
        let wake_revision = Arc::new(watch::channel(0).0);
        let mut wake_connection = pool.acquire().await?;
        let durable_wake_watermark = durable_wake_watermark(&mut wake_connection).await?;
        let durable_wake_poller = DurableWakePoller::spawn(
            wake_connection,
            Arc::clone(&wake_revision),
            durable_wake_watermark,
        );
        let store = Self {
            pool,
            coordination_root: Arc::new(coordination_root),
            wake_revision,
            durable_wake_poller,
        };
        store.reconcile_task_capsules().await?;
        store.rebuild_wake_streams_if_needed().await?;
        Ok(store)
    }

    pub async fn close(&self) {
        self.durable_wake_poller.close().await;
        self.pool.close().await;
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.pool.is_closed()
    }

    fn notify_wake_waiters(&self) {
        self.wake_revision
            .send_modify(|revision| *revision = revision.saturating_add(1));
    }

    /// Durable, dependency-aware freshness fence for one wait owner.
    pub async fn task_state_revision_for_root(&self, root: &str) -> StoreResult<i64> {
        Ok(sqlx::query_scalar("SELECT revision FROM root_task_state_revision WHERE root_session_id = ?")
            .bind(root)
            .fetch_optional(&self.pool)
            .await?
            .unwrap_or(0))
    }

    async fn heartbeat_typed_workspace_actor_impl(
        &self,
        binding: AgentTaskBinding,
        progress: bool,
    ) -> StoreResult<bool> {
        if binding
            .thread_id
            .as_deref()
            .is_none_or(|thread_id| thread_id.trim().is_empty())
        {
            return Ok(false);
        }
        // Reserve the writer before reading. Upgrading a deferred read snapshot to
        // renew the lease fails with SQLITE_BUSY at once instead of honoring busy_timeout.
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let workspace_id = sqlx::query_scalar::<_, String>(
            "SELECT workspace_id FROM assignment_repositories WHERE assignment_id = ?",
        )
        .bind(binding.assignment_id.to_string())
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(workspace_id) = workspace_id else {
            return Ok(false);
        };
        let updated =
            heartbeat_typed_workspace_actor_tx(&mut transaction, &workspace_id, &binding, progress)
                .await?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// Renew the bound actor's lease. With `progress`, also record meaningful progress,
    /// which is what defers nonproductive recovery; a lease alone only proves liveness.
    pub fn heartbeat_typed_workspace_actor(
        &self,
        binding: AgentTaskBinding,
        progress: bool,
    ) -> TaskStoreFuture<'_, bool> {
        Box::pin(async move {
            self.heartbeat_typed_workspace_actor_impl(binding, progress)
                .await
        })
    }
}

struct ValidationContext {
    assignment: Assignment,
    repo_root: PathBuf,
}

async fn validation_context(
    pool: &SqlitePool,
    attempt_id: AttemptId,
) -> StoreResult<ValidationContext> {
    let row = sqlx::query(
        "SELECT assignments.body_json, assignments.assignment_id, assignments.root_session_id,
                assignment_repositories.canonical_root,
                assignment_repositories.repository_id, assignment_repositories.workspace_id
         FROM attempts
         JOIN assignments USING (assignment_id)
         JOIN assignment_repositories USING (assignment_id)
         WHERE attempts.attempt_id = ?",
    )
    .bind(attempt_id.to_string())
    .fetch_optional(pool)
    .await?
    .ok_or(StoreError::AttemptNotFound(attempt_id))?;
    let assignment = reconcile_assignment_binding(
        decode_assignment(&row.get::<String, _>("body_json"))?,
        parse_persisted_id(&row.get::<String, _>("assignment_id"), "assignments.assignment_id")?,
        &row.get::<String, _>("root_session_id"),
        row.get("repository_id"),
        row.get("workspace_id"),
    )?;
    Ok(ValidationContext {
        assignment,
        repo_root: PathBuf::from(row.get::<String, _>("canonical_root")),
    })
}

async fn assignment_workspace_id_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT workspace_id FROM assignment_repositories WHERE assignment_id = ?",
    )
    .bind(assignment_id.to_string())
    .fetch_optional(&mut **transaction)
    .await?
    .ok_or(StoreError::RepositoryBindingMissing(assignment_id))
}

// WAL read snapshots do not reserve the home-wide writer while hashing source.
// A write cannot promote a snapshot that another connection has superseded.
// Retry only an explicitly marked promotion failure before publication, then
// retain the original eager path as a bounded progress guarantee under churn.
async fn source_sensitive_write<'a, T>(
    mut operation: impl FnMut(bool) -> Pin<Box<dyn Future<Output = StoreResult<T>> + Send + 'a>>
        + Send,
) -> StoreResult<T> {
    const OPTIMISTIC_ATTEMPTS: usize = 2;
    for _ in 0..OPTIMISTIC_ATTEMPTS {
        let started_at = Instant::now();
        match operation(false).await {
            Err(StoreError::SourceSnapshotContention(error)) => record_coordination_timing(
                "source_sensitive_write", "optimistic_promotion", started_at, Some(&error),
            ),
            result => return result,
        }
    }
    operation(true).await
}

fn source_promotion_error(error: StoreError) -> StoreError {
    match error {
        StoreError::Sql(error)
            if matches!(
                crate::error::sqlite_contention(&error),
                Some((crate::error::SqliteContention::Busy, _))
            ) =>
        {
            StoreError::SourceSnapshotContention(error)
        }
        error => error,
    }
}

async fn lock_attempt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
) -> StoreResult<()> {
    lock_attempt_for_tx(transaction, attempt_id, RecordAccess::Live).await
}

async fn lock_attempt_for_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
    access: RecordAccess,
) -> StoreResult<()> {
    let result = sqlx::query(
        "UPDATE attempts SET state = state WHERE attempt_id = ?
         AND EXISTS (SELECT 1 FROM assignments a WHERE a.assignment_id = attempts.assignment_id
                     AND CASE WHEN json_valid(a.body_json) THEN json_extract(a.body_json, '$.assignment_record_version') IN (?, ?) ELSE 0 END)",
    )
        .bind(attempt_id.to_string())
        .bind(ASSIGNMENT_RECORD_VERSION)
        .bind(access.additional_version())
        .execute(&mut **transaction)
        .await?;
    if result.rows_affected() == 0 {
        return Err(StoreError::AttemptNotFound(attempt_id));
    }
    Ok(())
}

async fn lock_assignment_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<()> {
    let result = sqlx::query(
        "UPDATE attempts SET state = state WHERE assignment_id = ?
         AND EXISTS (SELECT 1 FROM assignments a WHERE a.assignment_id = attempts.assignment_id
                     AND CASE WHEN json_valid(a.body_json) THEN json_extract(a.body_json, '$.assignment_record_version') = ? ELSE 0 END)",
    )
        .bind(assignment_id.to_string())
        .bind(ASSIGNMENT_RECORD_VERSION)
        .execute(&mut **transaction)
        .await?;
    if result.rows_affected() == 0 {
        return Err(classify_missing_current_attempt_tx(transaction, assignment_id).await?);
    }
    Ok(())
}

async fn load_assignment_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<Assignment> {
    load_assignment_for_tx(transaction, assignment_id, RecordAccess::Live).await
}

async fn load_assignment_for_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
    access: RecordAccess,
) -> StoreResult<Assignment> {
    let row = sqlx::query("SELECT a.root_session_id, a.body_json, ar.repository_id, ar.workspace_id FROM assignments a LEFT JOIN assignment_repositories ar ON ar.assignment_id = a.assignment_id WHERE a.assignment_id = ?")
        .bind(assignment_id.to_string())
        .fetch_optional(&mut **transaction)
        .await?
        .ok_or(StoreError::AssignmentNotFound(assignment_id))?;
    let assignment = decode_assignment_for(access, row.get::<String, _>("body_json").as_str())?;
    reconcile_assignment_binding(
        assignment,
        assignment_id,
        row.get::<String, _>("root_session_id").as_str(),
        row.get("repository_id"),
        row.get("workspace_id"),
    )
}

fn reconcile_assignment_binding(
    assignment: Assignment,
    assignment_id: AssignmentId,
    root_session_id: &str,
    bound_repository_id: Option<String>,
    bound_workspace_id: Option<String>,
) -> StoreResult<Assignment> {
    if assignment.assignment_id != assignment_id {
        return Err(StoreError::CorruptData(format!(
            "assignment body identity does not match {assignment_id}"
        )));
    }
    if assignment.root_session_id != root_session_id {
        return Err(StoreError::CorruptData(format!(
            "assignment root session does not match {assignment_id}"
        )));
    }
    let Some(bound_repository_id) = bound_repository_id else {
        return Err(StoreError::RepositoryBindingMissing(assignment_id));
    };
    if assignment.repository_id != bound_repository_id || assignment.repository_id.is_empty() {
        return Err(StoreError::CorruptData(format!(
            "assignment repository identity does not match {assignment_id}"
        )));
    }
    let Some(bound_workspace_id) = bound_workspace_id else {
        return Err(StoreError::RepositoryBindingMissing(assignment_id));
    };
    if assignment.workspace_id != bound_workspace_id || assignment.workspace_id.is_empty() {
        return Err(StoreError::CorruptData(format!(
            "assignment workspace identity does not match {assignment_id}"
        )));
    }
    Ok(assignment)
}

async fn load_attempt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
) -> StoreResult<Attempt> {
    let row = sqlx::query(
        "SELECT assignment_id, ordinal, amendment_json, state, attempts.created_at, sealed_at
         FROM attempts JOIN assignments a USING (assignment_id)
         WHERE attempt_id = ? AND CASE WHEN json_valid(a.body_json) THEN json_extract(a.body_json, '$.assignment_record_version') = ? ELSE 0 END",
    )
        .bind(attempt_id.to_string())
        .bind(ASSIGNMENT_RECORD_VERSION)
        .fetch_optional(&mut **transaction)
        .await?
        .ok_or(StoreError::AttemptNotFound(attempt_id))?;
    attempt_from_row(attempt_id, &row)
}

async fn load_current_attempt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<Attempt> {
    load_current_attempt_for_tx(transaction, assignment_id, RecordAccess::Live).await
}

async fn load_current_attempt_for_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
    access: RecordAccess,
) -> StoreResult<Attempt> {
    let Some(row) = sqlx::query(
        "SELECT attempt_id, assignment_id, ordinal, amendment_json, state,
                attempts.created_at, sealed_at FROM attempts JOIN assignments a USING (assignment_id)
         WHERE assignment_id = ? AND CASE WHEN json_valid(a.body_json) THEN json_extract(a.body_json, '$.assignment_record_version') IN (?, ?) ELSE 0 END
         ORDER BY ordinal DESC LIMIT 1",
    )
        .bind(assignment_id.to_string())
        .bind(ASSIGNMENT_RECORD_VERSION)
        .bind(access.additional_version())
        .fetch_optional(&mut **transaction)
        .await?
    else {
        return Err(classify_missing_current_attempt_tx(transaction, assignment_id).await?);
    };
    let attempt_id = parse_persisted_id(&row.get::<String, _>("attempt_id"), "attempts.attempt_id")?;
    attempt_from_row(attempt_id, &row)
}

async fn classify_missing_current_attempt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<StoreError> {
    let exists = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM assignments a WHERE assignment_id = ?
                       AND CASE WHEN json_valid(a.body_json) THEN json_extract(a.body_json, '$.assignment_record_version') = ? ELSE 0 END)",
    )
    .bind(assignment_id.to_string())
    .bind(ASSIGNMENT_RECORD_VERSION)
    .fetch_one(&mut **transaction)
    .await?;
    Ok(if exists {
        missing_current_attempt(assignment_id)
    } else {
        StoreError::AssignmentNotFound(assignment_id)
    })
}

fn missing_current_attempt(assignment_id: AssignmentId) -> StoreError {
    StoreError::CorruptData(format!("assignment {assignment_id} has no current attempt"))
}

async fn require_active_current_attempt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
) -> StoreResult<Attempt> {
    let attempt = load_attempt_tx(transaction, attempt_id).await?;
    require_loaded_active_current_attempt_tx(transaction, &attempt).await?;
    Ok(attempt)
}

async fn require_loaded_active_current_attempt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt: &Attempt,
) -> StoreResult<()> {
    let current = load_current_attempt_tx(transaction, attempt.assignment_id).await?;
    if current.attempt_id != attempt.attempt_id
        || attempt.state != AttemptState::Active
        || attempt.sealed_at.is_some()
    {
        return Err(StoreError::AttemptNotActive(attempt.attempt_id));
    }
    Ok(())
}

// Unlike attempts.state, workspace_actors.state is unquoted SQLite text.
#[derive(Clone, Copy)]
enum WorkspaceActorState {
    Active,
    Terminal,
}

impl WorkspaceActorState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Terminal => "terminal",
        }
    }
}

pub(crate) async fn heartbeat_typed_workspace_actor_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    workspace_id: &str,
    binding: &AgentTaskBinding,
    progress: bool,
) -> StoreResult<bool> {
    let Some(thread_id) = binding
        .thread_id
        .as_deref()
        .filter(|thread_id| !thread_id.trim().is_empty())
    else {
        return Ok(false);
    };

    lock_assignment_tx(transaction, binding.assignment_id).await?;

    let now = Utc::now();
    let lease_expires_at = now + chrono::Duration::seconds(crate::DEFAULT_WORKSPACE_LEASE_SECONDS);
    // Liveness alone renews the lease. Progress also restarts the nonproductive-recovery
    // clock and its one-nudge budget, like a meaningful observation, without a wake event.
    let progress_at = progress.then(|| encode(&now)).transpose()?;
    let updated = sqlx::query(
        "UPDATE workspace_actors
         SET state = ?, lease_expires_at = ?,
             last_progress_at = COALESCE(?, last_progress_at),
             nudge_sent_at = CASE WHEN ? IS NULL THEN nudge_sent_at ELSE NULL END
         WHERE workspace_id = ?
           AND actor_id = ?
           AND root_session_id = ?
           AND kind = ?
           AND assignment_id = ?
           AND attempt_id = ?
           AND state <> ?
           AND EXISTS (
               SELECT 1
               FROM agent_task_bindings bindings
               JOIN attempts ON attempts.attempt_id = bindings.attempt_id
               JOIN assignments ON assignments.assignment_id = bindings.assignment_id
               JOIN assignment_repositories repositories
                 ON repositories.assignment_id = bindings.assignment_id
               WHERE bindings.assignment_id = ?
                 AND bindings.attempt_id = ?
                 AND bindings.root_session_id = ?
                 AND bindings.agent_path = ?
                 AND bindings.task_name = ?
                 AND bindings.thread_id = ?
                 AND attempts.assignment_id = bindings.assignment_id
                 AND attempts.state = ?
                 AND attempts.sealed_at IS NULL
                 AND attempts.ordinal = (
                     SELECT MAX(current.ordinal)
                     FROM attempts current
                     WHERE current.assignment_id = bindings.assignment_id
                 )
                 AND assignments.root_session_id = ?
                 AND repositories.workspace_id = ?
                 AND CASE WHEN json_valid(assignments.body_json)
                          THEN json_extract(assignments.body_json, '$.assignment_record_version') = ?
                          ELSE 0 END
           )",
    )
    .bind(WorkspaceActorState::Active.as_str())
    .bind(encode(&lease_expires_at)?)
    .bind(&progress_at)
    .bind(&progress_at)
    .bind(workspace_id)
    .bind(format!("attempt:{}", binding.attempt_id))
    .bind(&binding.root_session_id)
    .bind(encode(&crate::WorkspaceActorKind::Typed)?)
    .bind(binding.assignment_id.to_string())
    .bind(binding.attempt_id.to_string())
    .bind(WorkspaceActorState::Terminal.as_str())
    .bind(binding.assignment_id.to_string())
    .bind(binding.attempt_id.to_string())
    .bind(&binding.root_session_id)
    .bind(&binding.agent_path)
    .bind(&binding.task_name)
    .bind(thread_id)
    .bind(encode(&AttemptState::Active)?)
    .bind(&binding.root_session_id)
    .bind(workspace_id)
    .bind(ASSIGNMENT_RECORD_VERSION)
    .execute(&mut **transaction)
    .await?;
    Ok(updated.rows_affected() == 1)
}

async fn insert_attempt(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt: &Attempt,
) -> StoreResult<()> {
    sqlx::query("INSERT INTO attempts (attempt_id, assignment_id, ordinal, amendment_json, state, created_at, sealed_at) VALUES (?, ?, ?, ?, ?, ?, ?)")
        .bind(attempt.attempt_id.to_string())
        .bind(attempt.assignment_id.to_string())
        .bind(i64::from(attempt.ordinal))
        .bind(attempt.amendment.as_ref().map(encode).transpose()?)
        .bind(encode(&attempt.state)?)
        .bind(encode(&attempt.created_at)?)
        .bind(attempt.sealed_at.map(|value| encode(&value)).transpose()?)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

fn attempt_from_row(attempt_id: AttemptId, row: &sqlx::sqlite::SqliteRow) -> StoreResult<Attempt> {
    Ok(Attempt {
        attempt_id,
        assignment_id: parse_persisted_id(
            &row.get::<String, _>("assignment_id"),
            "attempts.assignment_id",
        )?,
        ordinal: u8::try_from(row.get::<i64, _>("ordinal"))
            .map_err(|_| StoreError::CorruptData("attempt ordinal is out of range".to_string()))?,
        amendment: row
            .get::<Option<String>, _>("amendment_json")
            .map(|value| decode(&value))
            .transpose()?,
        state: decode(row.get::<String, _>("state").as_str())?,
        created_at: decode(row.get::<String, _>("created_at").as_str())?,
        sealed_at: row
            .get::<Option<String>, _>("sealed_at")
            .map(|value| decode(&value))
            .transpose()?,
    })
}

async fn record_actor_progress_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    created_at: chrono::DateTime<Utc>,
) -> StoreResult<()> {
    let workspace_id = assignment_workspace_id_tx(transaction, assignment_id).await?;
    sqlx::query(
        "UPDATE workspace_actors SET last_progress_at = ?, state = ?,
             nudge_sent_at = NULL, lease_expires_at = ?
         WHERE workspace_id = ? AND attempt_id = ?",
    )
    .bind(encode(&created_at)?)
    .bind(WorkspaceActorState::Active.as_str())
    .bind(encode(
        &(created_at
            + chrono::Duration::seconds(crate::DEFAULT_WORKSPACE_LEASE_SECONDS)),
    )?)
    .bind(workspace_id)
    .bind(attempt_id.to_string())
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

async fn finish_task_actor(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE workspace_actors SET state = ?, last_progress_at = ?,
         lease_expires_at = NULL WHERE assignment_id = ?",
    )
    .bind(WorkspaceActorState::Terminal.as_str())
    .bind(encode(&Utc::now())?)
    .bind(assignment_id.to_string())
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

fn effective_criteria<'a>(
    assignment: &'a Assignment,
    amendment: Option<&'a AttemptAmendment>,
) -> std::borrow::Cow<'a, [crate::AcceptanceCriterion]> {
    assignment.effective_criteria(amendment)
}

fn parse_persisted_id<T>(value: &str, column: &str) -> StoreResult<T>
where
    T: std::str::FromStr<Err = StoreError>,
{
    value
        .parse()
        .map_err(|_| StoreError::CorruptData(format!("invalid UUIDv7 in {column}")))
}

fn hash_bytes(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

// The version is storage-only. Keep the assignment in the same JSON object
// so the existing capsule slot and SQL indexes retain their layout.
#[derive(Serialize)]
struct StoredAssignment<A> {
    assignment_record_version: i64,
    #[serde(flatten)]
    assignment: A,
}

fn decode_assignment(body: &str) -> StoreResult<Assignment> {
    decode_assignment_for(RecordAccess::Live, body)
}

fn decode_assignment_for(access: RecordAccess, body: &str) -> StoreResult<Assignment> {
    #[derive(serde::Deserialize)]
    struct AssignmentRecord {
        assignment_record_version: i64,
        // Decode the version and fields separately. A flattened strict
        // Assignment would mix incompatible serde deserialization attributes.
        #[serde(flatten)]
        assignment: serde_json::Map<String, serde_json::Value>,
    }

    let mut stored: AssignmentRecord = decode(body)?;
    if Some(stored.assignment_record_version) == access.additional_version() {
        if stored.assignment.get("architecture_contract_ref").is_some_and(serde_json::Value::is_null) {
            stored.assignment.remove("architecture_contract_ref");
        }
        if stored.assignment.get("assignment_kind").is_some_and(|kind| kind == "review") {
            return Err(StoreError::RetiredReview);
        }
        // Only ordinary assignments had no review relation. The same strict
        // contract decoder below rejects the retired review kind and unknown fields.
        for field in ["independent_review", "independent_verification"] {
            if stored.assignment.remove(field).is_some_and(|value| value != false) {
                return Err(StoreError::RetiredReview);
            }
        }
        if stored.assignment.remove("relation").is_some_and(|value| !value.is_null()) {
            return Err(StoreError::RetiredReview);
        }
    } else if stored.assignment_record_version != ASSIGNMENT_RECORD_VERSION {
        return Err(StoreError::CorruptData("unsupported assignment record version".into()));
    }
    Ok(serde_json::from_value(serde_json::Value::Object(stored.assignment))?)
}

fn encode<T: Serialize + ?Sized>(value: &T) -> StoreResult<String> {
    Ok(serde_json::to_string(value)?)
}

fn decode<T: DeserializeOwned>(value: &str) -> StoreResult<T> {
    Ok(serde_json::from_str(value)?)
}
