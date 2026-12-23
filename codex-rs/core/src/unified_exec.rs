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
use std::collections::VecDeque;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::Weak;

use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::request_permissions::UriAdditionalPermissionProfile;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_path_uri::PathUri;
use rand::RngExt;
use rand::rng;
use sha2::Digest;
use sha2::Sha256;
use tokio::sync::Mutex;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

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
mod errors;
pub(crate) mod head_tail_buffer;
mod process;
pub(crate) mod process_inventory;
mod process_manager;
mod process_state;

pub(crate) use process::shutdown_receipt::{SHUTDOWN_OBSERVATION, ShutdownReceipt};
pub(crate) use errors::UnifiedExecError;
pub(crate) use process::ObservedSpawnLifecycle;
pub(crate) use process::ProcessOutputSnapshot;
pub(crate) use process::UnifiedExecProcess;
pub(crate) use process::events::ProcessEventFilter;
pub(crate) use process_manager::NESTED_POLL_MARGIN;
pub(crate) use process_manager::nested_poll_bound;

pub(crate) const MIN_YIELD_TIME_MS: u64 = 250;
pub(crate) const WINDOWS_INITIAL_EXEC_YIELD_TIME_FLOOR_MS: u64 = 2_000;
// Minimum configurable ceiling for background `write_stdin` waits.
pub(crate) use codex_features::MIN_EMPTY_YIELD_TIME_MS;
pub(crate) const MAX_YIELD_TIME_MS: u64 = 30_000;
pub(crate) const MAX_INITIAL_YIELD_TIME_MS: u64 = 300_000;
pub(crate) use codex_features::DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS;

pub(crate) const UNIFIED_EXEC_OUTPUT_MAX_BYTES: usize = 1024 * 1024; // 1 MiB
pub(crate) const MAX_UNIFIED_EXEC_PROCESSES: usize = 64;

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

    pub(crate) fn apply_env_overrides(&self, env: &mut std::collections::HashMap<String, String>) {
        for (key, value) in &self.env_overrides {
            if cfg!(windows) {
                env.retain(|existing, _| !existing.eq_ignore_ascii_case(key));
            }
            env.insert(key.clone(), value.clone());
        }
    }

    pub(crate) fn explicit_env_overrides(&self) -> std::collections::HashMap<String, String> {
        let mut env = self
            .turn
            .config
            .permissions
            .shell_environment_policy
            .r#set
            .clone();
        self.apply_env_overrides(&mut env);
        env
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

/// Retains processes created during provisional startup until it is either
/// committed to the process store/ledger or cancelled and cleaned up.
#[derive(Clone, Default)]
pub(crate) struct PendingSpawnRegistration {
    processes: Arc<StdMutex<Vec<Arc<UnifiedExecProcess>>>>,
    owner_runtime: Option<tokio::runtime::Handle>,
    /// Set by the launch owner before its first native spawn. Unset means
    /// this request created no process;
    /// set says nothing about how the launch ended.
    launch_attempted: Arc<std::sync::atomic::AtomicBool>,
}


impl PendingSpawnRegistration {
    fn with_owner_runtime(owner: tokio::runtime::Handle) -> Self {
        Self {
            processes: Arc::default(),
            owner_runtime: Some(owner),
            launch_attempted: Arc::default(),
        }
    }

    pub(crate) fn mark_launch_attempted(&self) {
        self.launch_attempted
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn launch_attempted(&self) -> bool {
        self.launch_attempted
            .load(std::sync::atomic::Ordering::Acquire)
    }


    pub(crate) fn register(&self, process: Arc<UnifiedExecProcess>) {
        if let Some(owner) = self.owner_runtime.as_ref() {
            process.set_owner_runtime(owner.clone());
        }
        self.processes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(process);
    }

    pub(crate) fn snapshot(&self) -> Vec<Arc<UnifiedExecProcess>> {
        self.processes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) async fn clear(&self) {
        let processes = {
            let mut registered = self
                .processes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *registered)
        };
        if processes.is_empty() {
            return;
        }
        // The final process owner can run native destructors. Keep those
        // destructors and their nested locks off the asynchronous caller.
        // The worker owns the vector even if the awaiting caller is cancelled.
        if let Err(error) = tokio::task::spawn_blocking(move || {
            drop(processes);
        })
        .await
        {
            // Registration is already committed or cleaned up. A retirement
            // worker failure must not turn a published process into a failed
            // startup result. The worker owns disposal of its captured values.
            tracing::warn!(%error, "pending process retirement worker failed");
        }
    }
}

#[derive(Debug)]
pub(crate) struct WriteStdinRequest<'a> {
    pub process_id: u32,
    pub input: &'a str,
    pub close_stdin: bool,
    pub acknowledge_only: bool,
    pub yield_time_ms: u64,
    pub max_output_tokens: Option<usize>,
    pub truncation_policy: TruncationPolicy,
    /// Instant a code-mode wrapper timeout fires for the enclosing nested call.
    ///
    /// Lock queueing and output observation are both charged against it, so the
    /// poll can return a yielded process handle before the wrapper drops the
    /// call. `None` for a direct model call, which the wrapper does not bound.
    pub nested_deadline: Option<std::time::Instant>,
    /// Only nested observers belong to a cell that may outlive this turn.
    pub turn_handoff: Option<&'a CancellationToken>,
}

async fn wait_for_turn_handoff(handoff: Option<&CancellationToken>) {
    match handoff {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteStdinObservation {
    Poll,
    UntilOutput,
    BackgroundCompletion,
}

const FIRST_PROCESS_ID: u32 = 1_000;
const PROCESS_ID_COUNT: u64 = (u32::MAX - FIRST_PROCESS_ID) as u64 + 1;

/// Issue every numeric handle at most once, without a tombstone per launch.
/// The random starting point separates independent managers' handle ranges;
/// restored IDs outside the issued range are explicitly skipped.
struct ProcessIdHistory {
    start: u32,
    consumed: u64,
    restored: HashSet<u32>,
    incarnation_key: [u8; 32],
}

impl Default for ProcessIdHistory {
    fn default() -> Self {
        let mut rng = rng();
        Self {
            start: rng.random_range(FIRST_PROCESS_ID..=u32::MAX),
            consumed: 0,
            restored: HashSet::new(),
            incarnation_key: rng.random(),
        }
    }
}

impl ProcessIdHistory {
    fn offset(&self, id: u32) -> Option<u64> {
        if id < FIRST_PROCESS_ID {
            return None;
        }
        let id = u64::from(id);
        let start = u64::from(self.start);
        Some((id + PROCESS_ID_COUNT - start) % PROCESS_ID_COUNT)
    }

    fn exclude_restored(&mut self, id: u32) {
        // Already consumed candidates can never be reassigned. Don't invalidate
        // a handle that this manager already issued.
        if self.offset(id).is_some_and(|offset| offset >= self.consumed) {
            self.restored.insert(id);
        }
    }

    fn allocate(&mut self) -> Option<u32> {
        let start = u64::from(self.start - FIRST_PROCESS_ID);
        while self.consumed < PROCESS_ID_COUNT {
            let id = FIRST_PROCESS_ID + ((start + self.consumed) % PROCESS_ID_COUNT) as u32;
            self.consumed += 1;
            if !self.restored.contains(&id) {
                return Some(id);
            }
        }
        None
    }

    fn incarnation(&self, id: u32) -> uuid::Uuid {
        // The keyed digest over a fixed-width ID lets an issued incarnation
        // authenticate even after its output expires, without accepting IDs
        // paired with an arbitrary UUID. Only a stored process gets this tag.
        let digest = Sha256::new()
            .chain_update(self.incarnation_key)
            .chain_update(id.to_be_bytes())
            .finalize();
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&digest[..16]);
        uuid::Builder::from_random_bytes(bytes).into_uuid()
    }

    fn issued_incarnation(&self, id: u32) -> Option<uuid::Uuid> {
        (self.offset(id)? < self.consumed && !self.restored.contains(&id))
            .then(|| self.incarnation(id))
    }
}

#[derive(Default)]
pub(crate) struct ProcessStore {
    processes: HashMap<u32, ProcessEntry>,
    reserved_process_ids: HashSet<u32>,
    process_id_history: ProcessIdHistory,
    finished: VecDeque<(u32, crate::tools::context::ExecCommandToolOutput, Option<[u64; 2]>)>,
    // Capacity admitted before launch, not yet transferred to `processes`.
    reserved_process_slots: HashSet<u32>,
}

/// Owns a reserved process id and its pre-launch capacity admission until they
/// are atomically transferred into the process store. Dropping the transfer
/// sender wakes the manager's cleanup task, including when the caller is cancelled.
pub(crate) struct ProcessIdReservation {
    process_id: u32,
    capacity_reserved: bool,
    transfer_sender: Option<oneshot::Sender<()>>,
}

impl ProcessIdReservation {
    fn new(process_id: u32, transfer_sender: oneshot::Sender<()>) -> Self {
        Self {
            process_id,
            capacity_reserved: false,
            transfer_sender: Some(transfer_sender),
        }
    }

    pub(crate) fn process_id(&self) -> u32 {
        self.process_id
    }

    fn transfer_to_store(&mut self) {
        if let Some(sender) = self.transfer_sender.take() {
            let _ = sender.send(());
        }
    }
}

impl ProcessStore {
    // This proves identity, not that a live owner or result is still retained.
    fn issued_process_incarnation(&self, id: u32) -> Option<uuid::Uuid> {
        self.process_id_history.issued_incarnation(id)
    }

    fn release_reservation(&mut self, id: u32) {
        self.reserved_process_ids.remove(&id);
        self.reserved_process_slots.remove(&id);
    }

    fn remember_finished(
        &mut self,
        id: u32,
        response: &crate::tools::context::ExecCommandToolOutput,
    ) {
        const MAX_FINISHED: usize = 32;
        if self.finished.len() == MAX_FINISHED {
            self.finished.pop_front();
        }
        // Keep cursor bounds and the bounded snapshot for non-consuming literal
        // observers. Ordinary completion replays must not redeliver its streams.
        let stream_totals = response.process_output.as_ref().map(|snapshot| [
            head_tail_buffer::RetainedStream::frozen(&snapshot.stdout, &snapshot.stdout_layout).total() as u64,
            head_tail_buffer::RetainedStream::frozen(&snapshot.stderr, &snapshot.stderr_layout).total() as u64,
        ]).or_else(|| response.stream_ranges.as_ref().map(|ranges| [ranges[0].end, ranges[1].end]));
        // Replays retain the terminal facts and immutable snapshot, not any
        // consumed ranges or payload, and must not run PostToolUse again.
        let response = crate::tools::context::ExecCommandToolOutput {
            search_scope: response.search_scope.clone(),
            environment_receipt: response.environment_receipt.clone(),
            process_output: response.process_output.clone(),
            sandbox_denied: response.sandbox_denied,
            error: response.error.clone(),
            validation: response.validation.clone(),
            event_call_id: response.event_call_id.clone(),
            chunk_id: response.chunk_id.clone(),
            wall_time: response.wall_time,
            raw_output: Vec::new(),
            output_ranges: None,
            collector_complete: None,
            stream_ranges: None,
            stream_chunks: None,
            truncation_policy: response.truncation_policy,
            max_output_tokens: response.max_output_tokens,
            quiet_on_success: response.quiet_on_success,
            process_id: response.process_id,
            session_capabilities: response.session_capabilities,
            exit_code: response.exit_code,
            process_exited: response.process_exited,
            search_no_match: response.search_no_match,
            original_token_count: Some(0),
            hook_command: None,
            tool_cwd: response.tool_cwd.clone(),
            raw_output_artifact: response.raw_output_artifact.clone(),
            repair_notice: response.repair_notice.clone(),
            validation_receipt_id: response.validation_receipt_id.clone(),
            criterion_evidence: response.criterion_evidence.clone(),
            pending_deferred_completions: response.pending_deferred_completions.clone(),
        };
        self.finished.push_back((id, response, stream_totals));
        // Bound retained output as well as record count; never retain process
        // handles/tasks just to support an idempotent terminal poll.
        while self.finished.len() > 1
            && self
                .finished
                .iter()
                .map(|(_, output, _)| {
                    output.raw_output.len()
                        + output.process_output.as_ref().map_or(0, |snapshot| {
                            snapshot.aggregated_output.len()
                                + snapshot.stdout.len()
                                + snapshot.stderr.len()
                        })
                })
                .sum::<usize>()
                > 8 * 1024 * 1024
        {
            self.finished.pop_front();
        }
    }

    fn finished_response(
        &self,
        request: &WriteStdinRequest<'_>,
    ) -> Option<Result<crate::tools::context::ExecCommandToolOutput, UnifiedExecError>> {
        let (_, response, _) = self
            .finished
            .iter()
            .find(|(id, _, _)| *id == request.process_id)?;
        if !request.input.is_empty() {
            return Some(Err(UnifiedExecError::StdinProcessExited {
                process_id: request.process_id,
            }));
        }
        // Keep the closed owner snapshot for lifecycle facts and opt-in stream
        // recovery. remember_finished already removed the consumed ranges.
        let mut response = response.clone();
        response.truncation_policy = request.truncation_policy;
        response.max_output_tokens = request.max_output_tokens;
        Some(Ok(response))
    }

    fn occupied_slots(&self) -> usize {
        self.processes.len() + self.reserved_process_slots.len()
    }

    fn remove(&mut self, process_id: u32) -> Option<ProcessEntry> {
        self.release_reservation(process_id);
        let entry = self.processes.remove(&process_id)?;
        // A transport ID can never authorize a previous owner's completion.
        // Retirement republishes this owner's result after removal.
        self.finished.retain(|(id, _, _)| *id != process_id);
        Some(entry)
    }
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

// The process manager supplies thread ownership; the turn's request id
// remains stable across its Code Mode cells without joining unrelated turns.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ManagedBuildWaitKey {
    pub request_id: String,
    pub environment_owner: String,
    pub fingerprint: String,
}

pub(crate) type LaunchedProcess = (Arc<UnifiedExecProcess>, Option<Arc<BoundSearch>>);

#[derive(Clone)]
struct ProcessEntry {
    search_scope: Option<Arc<BoundSearch>>,
    process: Arc<UnifiedExecProcess>,
    command_execution_id: crate::tools::command_execution::CommandExecutionId,
    parent_tool_execution_id: codex_protocol::protocol::ToolExecutionId,
    call_id: String,
    launch_turn_id: String,
    process_id: u32,
    cwd: PathUri,
    initial_exec_command_active: Arc<std::sync::atomic::AtomicBool>,
    hook_command: String,
    /// `PostToolUse` cwd captured at launch. Later polls may run in other turns.
    hook_cwd: Option<PathUri>,
    search_exit_one_is_no_match: bool,
    tty: bool,
    /// This process was launched as a noninteractive validation run.
    ///
    /// Build and test output arrives in bursts with long silences between them.
    /// A quiet period would end an empty poll at the first gap and bill another
    /// model round trip, so later polls keep waiting for the requested yield.
    validation_launch: bool,
    managed_build_wait: Option<(ManagedBuildWaitKey, bool)>,
    session: Weak<Session>,
    last_used: tokio::time::Instant,
}


pub(crate) fn clamp_initial_yield_time(yield_time_ms: u64) -> u64 {
    yield_time_ms.clamp(MIN_YIELD_TIME_MS, MAX_INITIAL_YIELD_TIME_MS)
}

/// Extra observation the first Windows command in an environment may receive
/// beyond its requested (already clamped) yield. A cold shell can spend most of
/// a 1 s request starting, so a still-silent process would otherwise yield an
/// empty handle and cost a polling generation. The collector spends this only
/// while the process has shown no output or is still printing; output followed
/// by quiet, or exit, ends the wait at the requested time.
pub(crate) fn cold_start_yield_allowance(
    clamped_yield_time_ms: u64,
    executor_ready: bool,
) -> std::time::Duration {
    if cfg!(windows) && !executor_ready {
        std::time::Duration::from_millis(
            WINDOWS_INITIAL_EXEC_YIELD_TIME_FLOOR_MS.saturating_sub(clamped_yield_time_ms),
        )
    } else {
        std::time::Duration::ZERO
    }
}

pub(crate) fn generate_chunk_id() -> String {
    format!("{:016x}", rng().random::<u64>())
}

