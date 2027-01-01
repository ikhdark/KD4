//! Unified Exec: interactive process execution orchestrated with approvals.
//!
//! Responsibilities
//! - Manages interactive processes (create, reuse, buffer output with caps).
//! - Uses the shared ToolOrchestrator for approval; commands run with full
//!   access because KD4 has no sandbox.
//! - Spawns the PTY directly; a failure is returned without
//!   replaying the command.
//!
//! Flow at a glance (open process)
//! 1) Build a small request `{ command, cwd }`.
//! 2) Orchestrator: approval (bypass/cache/prompt) → run.
//! 3) Runtime: prepare argv and environment -> spawn PTY.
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

use std::path::PathBuf;
use std::sync::Arc;

use codex_command_analysis::checks::CommandChecks;
use codex_utils_path_uri::PathUri;
use rand::RngExt;
use rand::rng;
use tokio::sync::Mutex;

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
mod hidden_failure;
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
pub(crate) use process::ProcessOutputSnapshot;
pub(crate) use process::UnifiedExecProcess;
pub(crate) use process::events::ProcessEventFilter;
pub(crate) use process_manager::NESTED_POLL_MARGIN;
pub(crate) use process_manager::BoundedWait;
pub(crate) use process_manager::bounded_wait;
pub(crate) use process_manager::nested_poll_bound;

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

/// Shortest default wait of an empty `write_stdin` poll.
pub(crate) const MIN_EMPTY_YIELD_TIME_MS: u64 = 5_000;

/// Longest wait of an empty `write_stdin` poll. A nested tool call that can be
/// asked to wait this long needs a hard deadline above it.
pub(crate) const MAX_BACKGROUND_TERMINAL_TIMEOUT_MS: u64 = 300_000;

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
    pub checks: Option<CommandChecks>,
    pub cargo_build: Option<codex_command_analysis::launch::CargoBuild>,
    pub command: Vec<String>,
    pub command_for_safety: Vec<String>,
    pub attempt_key: CommandAttemptKey,
    pub managed_build_wait_key: Option<ManagedBuildWaitKey>,
    pub raw_output_artifact: RawOutputArtifact,
    pub shell_wrapper_is_owned: bool,
    /// Exit 1 of this script is the answer of its last search, if its programs show no failure.
    pub ends_with_search: Option<codex_command_analysis::command_search::ScriptSearch>,
    pub hook_command: String,
    pub process_id: u32,
    pub yield_time_ms: u64,
    pub stall_timeout_ms: Option<u64>,
    pub runtime_timeout_ms: Option<std::num::NonZeroU32>,
    pub max_output_tokens: Option<usize>,
    pub cargo_commands: process_manager::build_seeding::CargoCommands,
    pub cwd: PathUri,

    pub normalization_cwd: PathBuf,
    pub turn_environment: TurnEnvironment,
    pub tty: bool,
    pub pipe_stdin: bool,
    pub justification: Option<String>,
    pub prefix_rule: Option<Vec<String>>,
}

#[derive(Default)]
pub(crate) struct UnifiedExecProcessManager {
    process_store: Arc<Mutex<ProcessStore>>,
    pending_cleanup_owners: Arc<process_manager::PendingProcessCleanupOwners>,
    executor_ready: std::sync::atomic::AtomicBool,
}

impl UnifiedExecProcessManager {
    /// Whether an earlier launch had already found the executor ready.
    fn mark_executor_ready(&self) -> bool {
        self.executor_ready.swap(true, std::sync::atomic::Ordering::AcqRel)
    }
}

pub(crate) type LaunchedProcess = (Arc<UnifiedExecProcess>, Option<Arc<BoundSearch>>);

pub(crate) fn generate_chunk_id() -> String {
    format!("{:016x}", rng().random::<u64>())
}
