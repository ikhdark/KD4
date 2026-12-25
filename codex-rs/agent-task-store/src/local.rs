//! Opens, closes and shares one store handle: LocalAgentTaskStore, initialize, close, the wake revision, the trace target.

mod admission;
mod assignment_records;
mod attempt_records;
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
mod persisted_values;
mod plan_worker_proofs;
mod receipts;
mod source_inspection;
mod source_writes;
mod task_reads;
mod terminal_outcomes;
mod validation;
mod wake;
mod workspace_actors;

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
pub use crate::local::plan_worker_proofs::PlanWorkerProofTarget;
pub use crate::local::plan_worker_proofs::VerifiedPlanWorkerProof;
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
use assignment_records::ASSIGNMENT_RECORD_VERSION;
use assignment_records::RETIRED_ASSIGNMENT_RECORD_VERSION;
use assignment_records::RecordAccess;
use assignment_records::StoredAssignment;
use assignment_records::assignment_workspace_id_tx;
use assignment_records::decode_assignment;
use assignment_records::decode_assignment_for;
use assignment_records::effective_criteria;
use assignment_records::load_assignment_for_tx;
use assignment_records::load_assignment_tx;
use assignment_records::reconcile_assignment_binding;
use assignment_records::validation_context;
use attempt_records::attempt_from_row;
use attempt_records::insert_attempt;
use attempt_records::load_attempt_tx;
use attempt_records::load_current_attempt_for_tx;
use attempt_records::load_current_attempt_tx;
use attempt_records::lock_assignment_tx;
use attempt_records::lock_attempt_for_tx;
use attempt_records::lock_attempt_tx;
use attempt_records::missing_current_attempt;
use attempt_records::require_active_current_attempt_tx;
use attempt_records::require_loaded_active_current_attempt_tx;
use persisted_values::decode;
use persisted_values::encode;
use persisted_values::hash_bytes;
use persisted_values::parse_persisted_id;
use source_writes::source_promotion_error;
use source_writes::source_sensitive_write;
use workspace_actors::WorkspaceActorState;
use workspace_actors::admit_task_actor_tx;
use workspace_actors::finish_task_actor;
use workspace_actors::move_actor_to_attempt_tx;
use workspace_actors::record_actor_progress_tx;
use workspace_actors::record_actor_validation_tx;

// Keep the original tracing filter target across the local store modules.
const LOCAL_TRACE_TARGET: &str = module_path!();
const COORDINATION_DIR: &str = "agent-task-coordination";
const DATABASE_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const EXTERNAL_WAKE_RECHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);
const DATABASE_FILENAME: &str = "agent_tasks.sqlite";
const DATABASE_MAX_CONNECTIONS: u32 = 4;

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

}
