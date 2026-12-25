//! The Session type with its identity accessors.

use super::input_queue::InputQueue;
use super::*;
use crate::startup_timing::StartupTimingState;
use crate::state::ActiveTurn;
use codex_protocol::SessionId;
use std::sync::OnceLock;
use tokio::sync::Semaphore;
use tokio::sync::watch;

mod configuration;
mod startup;
mod storage_ownership;
pub(super) mod tool_history_persistence;

pub(crate) use configuration::SessionConfiguration;
pub(crate) use configuration::SessionSettingsUpdate;
pub(super) use tool_history_persistence::*;
pub(crate) use crate::session::subagent_start_analytics::AppServerClientMetadata;
pub(super) use storage_ownership::SessionStorageOwnership;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

/// Context for an initialized model agent
///
/// A session has at most 1 running task at a time, and can be interrupted by user input.
pub(crate) struct Session {
    pub(super) self_weak: std::sync::Weak<Session>,
    pub(super) turn_mcp_elicitation_lifetimes:
        std::sync::Mutex<std::collections::HashMap<String, tokio_util::sync::CancellationToken>>,
    pub(crate) thread_id: ThreadId,
    pub(super) _storage_ownership: std::sync::Mutex<Option<Arc<SessionStorageOwnership>>>,
    pub(crate) installation_id: String,
    pub(super) tx_event: Sender<Event>,
    pub(super) agent_status: watch::Sender<AgentStatus>,
    /// Serializes ownership checks with watch publication, never across I/O.
    pub(super) agent_status_turn: std::sync::Mutex<Option<String>>,
    pub(crate) agent_report_snapshot: std::sync::Mutex<Option<Arc<crate::agent::control::AgentReportSnapshot>>>,
    pub(crate) fallback_activity_at: std::sync::atomic::AtomicI64,
    pub(super) state: Mutex<SessionState>,
    /// Serializes cancellation-shielded rollout/history commits.
    pub(super) durable_history_commit_gate: Arc<Semaphore>,
    /// Counts cancellation-shielded ordered commits so terminal flush cannot overtake one.
    pub(super) durable_history_commits_in_flight: std::sync::atomic::AtomicUsize,
    pub(super) durable_history_commits_changed: tokio::sync::Notify,
    /// Serializes completed-tool ledger snapshots with artifact protection changes so
    /// compaction cannot remove a marker while a concurrent candidate is being persisted.
    pub(super) tool_history_io_gate: Arc<Semaphore>,
    /// Serializes live ledger mutations with reconciliation without keeping the
    /// broader session-state mutex locked across file I/O.
    pub(super) tool_history_reconciliation_gate: Arc<Semaphore>,
    /// Keeps ledger durability ordered without delaying nested result relay.
    pub(super) tool_history_persistence: ToolHistoryPersistenceQueue,
    pub(super) durable_process_cache:
        std::sync::Mutex<Option<super::resume_inventory::DurableProcessCache>>,
    /// Serializes accepted configuration changes and runtime refreshes.
    pub(super) configuration_update_lock: Semaphore,
    /// The set of enabled features should be invariant for the lifetime of the
    /// session.
    pub(super) features: ManagedFeatures,
    pub(super) pending_mcp_server_refresh_config: Mutex<Option<Arc<McpServerRefreshConfig>>>,
    /// Serializes turn replacement/startup and rollback history publication.
    /// Owned permits keep rollback admission protected after observer cancellation.
    pub(crate) task_start_gate: Arc<Semaphore>,
    /// At most one capacity waiter for this session's retained trigger mail.
    pub(crate) pending_work_retry: Arc<std::sync::atomic::AtomicBool>,
    /// Bounds ordinary submissions across channels and deferred preparation,
    /// without preventing controls from reaching a blocked preparation.
    pub(crate) submission_preparation_slots: Arc<Semaphore>,
    /// Stores reserved-ID admissions without keeping a mutex guard across startup awaits.
    pub(crate) task_start_state: Mutex<TaskStartState>,
    // A queued submission owns its admission; the index never keeps dropped work alive.
    pub(super) manual_compactions:
        std::sync::Mutex<HashMap<String, std::sync::Weak<super::ManualCompactAdmission>>>,
    pub(crate) input_receipt_gate: Mutex<()>,
    pub(crate) active_turn: Mutex<Option<ActiveTurn>>,
    /// Correlated pre-turn startup phases, frozen at the first model send.
    pub(crate) startup_timing: Arc<StartupTimingState>,
    pub(super) startup_diagnostics_id: uuid::Uuid,
    pub(super) startup_diagnostics_writer: tokio::sync::Semaphore,
    pub(super) persisted_startup_diagnostics: std::sync::Mutex<(usize, bool)>,
    pub(crate) startup_cancellation: CancellationToken,
    /// One-shot startup-prepared router handoff to the first pending-turn plan.
    pub(crate) startup_prepared_router: crate::session_startup_prewarm::StartupPreparedRouterCache,
    /// Stable request artifacts retained across turns and invalidated by their exact owners.
    pub(super) prepared_tool_router: super::turn::SessionPreparedRouterCache,
    pub(super) request_scaffold_cache: std::sync::Mutex<super::turn::RequestScaffoldCache>,
    pub(super) turn_config_cache:
        std::sync::Mutex<Option<(std::sync::Weak<Config>, Arc<Config>)>>,
    /// Last tool-surface definition queued for this rollout. Repeated requests persist a compact
    /// reference while the terminal barrier remains the durability owner.
    pub(super) queued_tool_manifest_hash: std::sync::Mutex<Option<String>>,
    /// Owns terminal coordinators so request cancellation cannot strand a claimed turn.
    pub(crate) terminal_tasks: tokio_util::task::TaskTracker,
    /// Writer retirement can outlive the loop's bounded shutdown observation.
    pub(crate) persistence_tasks: tokio_util::task::TaskTracker,
    pub(crate) request_capture_tasks: tokio_util::task::TaskTracker,
    pub(crate) materialize_rollout_on_shutdown: std::sync::atomic::AtomicBool,
    pub(crate) persistence_retirement_result: std::sync::Mutex<Option<Result<(), String>>>,
    /// The submission loop exits after its bounded observation, without
    /// waiting for terminal work that can still outlive the observation.
    pub(super) submission_loop_termination: OnceLock<SessionLoopTermination>,
    pub(crate) shutdown_observation: std::sync::Mutex<Option<ShutdownObservation>>,
    /// Only another real durable barrier may clear a failed checkpoint.
    pub(crate) rollout_durability_error: tokio::sync::Mutex<Option<String>>,
    /// Admission stays closed while the prior turn is between terminal claim and the
    /// interaction-released milestone, even if its raw active-turn slot is being detached.
    pub(crate) terminal_interaction_pending: std::sync::atomic::AtomicBool,
    /// Unsettled failed turns with agents a Stop can still reach. An unnamed
    /// Stop uses the newest entry; named requests claim only the exact ID.
    pub(crate) agents_left_running_by_failed_turn: std::sync::Mutex<crate::tasks::FailedTurnStops>,
    /// Startup-hook stops retain input but forbid automatic pending-work starts.
    pub(crate) session_start_suspended: std::sync::atomic::AtomicBool,
    /// Prevents terminal cleanup from waking queued work after shutdown begins.
    pub(crate) shutting_down: std::sync::atomic::AtomicBool,
    /// Whether any attached consumer asked for `RawResponseItem` events.
    ///
    /// Raw events mirror every recorded history item, so producing them clones each tool
    /// output and spends a bounded event-channel slot. Consumers opt in per thread and the
    /// flag is monotonic for the thread's lifetime, matching the app-server's own
    /// `experimental_raw_events` semantics.
    pub(crate) raw_response_items_requested: std::sync::atomic::AtomicBool,
    /// Internal history consumers need accepted-input provenance, not every
    /// potentially large tool result. This opt-in is also lifetime-monotonic.
    pub(crate) raw_user_turn_boundaries_requested: std::sync::atomic::AtomicBool,
    pub(crate) input_queue: Arc<InputQueue>,
    pub(crate) services: SessionServices,
    pub(super) next_internal_sub_id: AtomicU64,
}

#[derive(Default)]
pub(crate) struct TaskStartState {
    pub(crate) pending_start_only_admissions:
        HashMap<String, (oneshot::Sender<CodexResult<()>>, CancellationToken)>,
}

impl Session {
    /// Returns the concrete identity for this thread.
    pub(crate) fn thread_id(&self) -> ThreadId {
        self.thread_id
    }

    /// Returns the identity shared by the root thread and all descendant threads.
    pub(crate) fn session_id(&self) -> SessionId {
        self.services.agent_control.session_id()
    }

    pub(crate) async fn originator(&self) -> String {
        let state = self.state.lock().await;
        state.session_configuration.originator.clone()
    }

}
