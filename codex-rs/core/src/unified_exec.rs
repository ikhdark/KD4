//! Unified Exec: interactive process execution orchestrated with approvals.
//!
//! Responsibilities
//! - Manages interactive processes (create, reuse, buffer output with caps).
//! - Uses the shared ToolOrchestrator for approval; commands run with full
//!   access because KD4 has no sandbox.
//! - Spawns the PTY from a direct `ExecRequest`; a failure is returned without
//!   replaying the command.
//!
//! Flow at a glance (open process)
//! 1) Build a small request `{ command, cwd }`.
//! 2) Orchestrator: approval (bypass/cache/prompt) → run.
//! 3) Runtime: build a direct `ExecRequest` -> spawn PTY.
//! 4) Return the process handle with streaming output + metadata, or the
//!    original failure without a second launch.
//!
//! This keeps policy logic and user interaction centralized while the PTY/process
//! concerns remain isolated here. The implementation is split between:
//! - `process.rs`, `process/`: PTY lifecycle, output buffering, event filters and termination.
//! - `process_state.rs`: shared exit/failure state for native processes.
//! - `process_manager.rs`, `process_manager/`: request handling, approvals, launch, registration,
//!   startup delivery, interaction, output observation, completion and cleanup.
//! - `async_watcher.rs`, `async_watcher/`: exit observation and streaming output delivery.

use std::collections::HashMap;
use std::collections::HashSet;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;

use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::request_permissions::UriAdditionalPermissionProfile;
use codex_utils_path_uri::PathUri;
use rand::RngExt;
use rand::rng;
use tokio::sync::Mutex;

use crate::sandboxing::SandboxPermissions;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::command_execution::CommandAttemptKey;
use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::BoundSearch;
use crate::tools::context::ToolCallSource;

mod async_watcher;
mod command_end;
mod errors;
pub(crate) mod head_tail_buffer;
mod pending_spawns;
mod process;
mod process_ids;
pub(crate) mod process_inventory;
pub(crate) mod process_manager;
mod process_state;
mod process_store;
pub(crate) mod utf8_chunks;
mod yield_window;

pub(crate) use process::shutdown_receipt::{SHUTDOWN_OBSERVATION, ShutdownReceipt};
pub(crate) use errors::UnifiedExecError;
pub(crate) use process::ObservedSpawnLifecycle;
pub(crate) use process::ProcessOutputSnapshot;
pub(crate) use process::UnifiedExecProcess;
pub(crate) use process::events::ProcessEventFilter;
pub(crate) use process_manager::NESTED_POLL_MARGIN;
pub(crate) use process_manager::BoundedWait;
pub(crate) use process_manager::bounded_wait;
pub(crate) use process_manager::nested_poll_bound;

// Minimum configurable ceiling for background `write_stdin` waits.
pub(crate) use codex_features::MIN_EMPTY_YIELD_TIME_MS;
pub(crate) use codex_features::DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS;
pub(crate) use crate::unified_exec::process_inventory::managed_build_wait::ManagedBuildWaitKey;
pub(crate) use pending_spawns::PendingSpawnRegistration;
pub(crate) use process_store::MAX_UNIFIED_EXEC_PROCESSES;
pub(crate) use process_store::ProcessIdReservation;
pub(crate) use process_store::ProcessStore;
pub(crate) use yield_window::MAX_INITIAL_YIELD_TIME_MS;
pub(crate) use yield_window::MAX_YIELD_TIME_MS;
pub(crate) use yield_window::MIN_YIELD_TIME_MS;
pub(crate) use yield_window::WINDOWS_INITIAL_EXEC_YIELD_TIME_FLOOR_MS;
pub(crate) use yield_window::clamp_initial_yield_time;
pub(crate) use yield_window::cold_start_yield_allowance;
use crate::unified_exec::process_manager::interaction::WriteStdinObservation;
use crate::unified_exec::process_manager::interaction::wait_for_turn_handoff;
use process_store::ProcessEntry;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

pub(crate) const UNIFIED_EXEC_OUTPUT_MAX_BYTES: usize = 1024 * 1024; // 1 MiB

pub(crate) struct UnifiedExecContext {
    pub session: Arc<Session>,
    pub turn: Arc<TurnContext>,
    pub call_id: String,
    pub tracker: Option<SharedTurnDiffTracker>,
    pub source: ToolCallSource,
    pub env_overrides: std::collections::HashMap<String, String>,
}

impl UnifiedExecContext {

    pub fn with_tracker(
        session: Arc<Session>,
        turn: Arc<TurnContext>,
        call_id: String,
        tracker: SharedTurnDiffTracker,
        source: ToolCallSource,
    ) -> Self {
        Self {
            session,
            turn,
            call_id,
            tracker: Some(tracker),
            source,
            env_overrides: Default::default(),
        }
    }

}

// Contains the full launch environment; do not derive Debug.
pub(crate) struct ExecCommandRequest {
    pub effective_environment: HashMap<String, String>,
    pub validation: Option<crate::validation::CommandValidation>,
    pub command: Vec<String>,
    pub command_for_safety: Vec<String>,
    pub attempt_key: CommandAttemptKey,
    pub managed_build_wait_key: Option<ManagedBuildWaitKey>,
    pub raw_output_artifact: RawOutputArtifact,
    pub shell_wrapper_is_owned: bool,
    pub hook_command: String,
    pub process_id: u32,
    pub yield_time_ms: u64,
    pub stall_timeout_ms: Option<u64>,
    pub max_output_tokens: Option<usize>,
    pub cwd: PathUri,

    pub normalization_cwd: Option<PathBuf>,
    pub turn_environment: TurnEnvironment,
    pub tty: bool,
    pub pipe_stdin: bool,
    pub sandbox_permissions: SandboxPermissions,
    pub additional_permissions: Option<AdditionalPermissionProfile>,
    pub additional_permissions_uri: Option<UriAdditionalPermissionProfile>,
    pub additional_permissions_preapproved: bool,
    pub justification: Option<String>,
    pub prefix_rule: Option<Vec<String>>,
    pub validation_launch: bool,
}

pub(crate) struct UnifiedExecProcessManager {
    process_store: Arc<Mutex<ProcessStore>>,
    pending_cleanup_owners: Arc<process_manager::PendingProcessCleanupOwners>,
    max_write_stdin_yield_time_ms: u64,
    executor_ready_environments: StdMutex<HashSet<String>>,
}

impl UnifiedExecProcessManager {
    pub(crate) fn new(max_write_stdin_yield_time_ms: u64) -> Self {
        Self {
            process_store: Arc::new(Mutex::new(ProcessStore::default())),
            pending_cleanup_owners: Arc::new(StdMutex::new(Vec::new())),
            max_write_stdin_yield_time_ms: max_write_stdin_yield_time_ms
                .max(MIN_EMPTY_YIELD_TIME_MS),
            executor_ready_environments: StdMutex::new(HashSet::new()),
        }
    }

    /// Effective ceiling for an empty `write_stdin` poll. A nested tool call
    /// that can be asked to wait this long needs a hard deadline above it.
    pub(crate) fn max_write_stdin_yield_time_ms(&self) -> u64 {
        self.max_write_stdin_yield_time_ms
    }

    fn mark_executor_ready(&self, environment_id: &str) -> bool {
        let mut ready = self
            .executor_ready_environments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !ready.insert(environment_id.to_string())
    }
}

impl Default for UnifiedExecProcessManager {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS)
    }
}

pub(crate) type LaunchedProcess = (Arc<UnifiedExecProcess>, Option<Arc<BoundSearch>>);

pub(crate) fn generate_chunk_id() -> String {
    format!("{:016x}", rng().random::<u64>())
}
