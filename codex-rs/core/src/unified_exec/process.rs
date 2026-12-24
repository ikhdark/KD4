#![allow(clippy::module_inception)]

pub(super) mod events;
mod output;
pub(super) mod shutdown_receipt;
mod termination;

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::Semaphore;
use tokio::sync::broadcast;
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::watch;
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::tools::command_output_artifact::RawOutputArtifact;
use codex_utils_pty::ProcessHandle;
use codex_utils_pty::SpawnedProcess;

use super::PendingSpawnRegistration;
use super::UnifiedExecError;
use super::head_tail_buffer::HeadTailBuffer;
use super::process_state::ProcessState;

const MISSING_LOCAL_EXIT_STATUS_MESSAGE: &str = "local process exit status channel closed";

pub(crate) trait SpawnLifecycle: std::fmt::Debug + Send + Sync {
    /// Returns file descriptors that must stay open across the child `exec()`.
    ///
    /// The returned descriptors must already be valid in the parent process and
    /// stay valid until `after_spawn()` runs, which is the first point where
    /// the parent may release its copies.
    fn inherited_fds(&self) -> Vec<i32> {
        Vec::new()
    }

    fn after_spawn(&mut self) {}

    fn owns_execution_resources(&self) -> bool {
        false
    }
}

pub(crate) type SpawnLifecycleHandle = Box<dyn SpawnLifecycle>;

/// Records process creation, so an owner can tell a definite pre-creation
/// failure from a possible start.
#[derive(Debug)]
pub(crate) struct ObservedSpawnLifecycle {
    spawned: Arc<AtomicBool>,
    _validation_resource: Option<crate::validation_resources::ValidationResourceLease>,
}

impl ObservedSpawnLifecycle {
    pub(crate) fn new(
        spawned: Arc<AtomicBool>,
        validation_resource: Option<crate::validation_resources::ValidationResourceLease>,
    ) -> Self {
        Self { spawned, _validation_resource: validation_resource }
    }
}

impl SpawnLifecycle for ObservedSpawnLifecycle {
    fn after_spawn(&mut self) {
        self.spawned.store(true, Ordering::Release);
    }

    fn owns_execution_resources(&self) -> bool {
        self._validation_resource.is_some()
    }
}

pub(crate) use output::OutputBuffer;
pub(crate) use output::OutputHandles;
pub(crate) use output::ProcessOutputChunk;
pub(crate) use output::ProcessOutputSnapshot;

type TerminalCompletionReceiver = watch::Receiver<Option<Result<(), String>>>;

#[derive(Clone, Copy)]
enum ValidationInterruption {
    ExplicitCancellation,
    ExecutorCancellation,
    LocalExitObservationLost,
}

/// Dropping a confirmation future is not a successful shutdown receipt.
struct TerminationAttempt<'a>(&'a UnifiedExecProcess);

impl Drop for TerminationAttempt<'_> {
    fn drop(&mut self) {
        self.0.state_tx.send_modify(|state| {
            if state.shutdown == Some(crate::tools::context::ExecShutdownStatus::CancellationRequested) {
                state.shutdown = Some(crate::tools::context::ExecShutdownStatus::ShutdownUncertain);
                state.shutdown_error = Some("shutdown confirmation was interrupted; process owner and recovery handles remain retained".into());
            }
        });
        self.0.publish_late_shutdown();
    }
}

/// Process state and output custody over a native PTY or pipe session.
pub(crate) struct UnifiedExecProcess {
    launch_observation: Option<codex_utils_pty::process_observation::ProcessObservationContext>,
    pub(crate) environment: std::sync::OnceLock<crate::session::turn_context::TurnEnvironment>,
    // Host-observed launch acknowledgement, before output readers or startup
    // reporting can wait.
    launch_observed_at: std::time::Instant,
    incarnation: std::sync::OnceLock<uuid::Uuid>,
    pub(super) result_scope: std::sync::OnceLock<Arc<crate::tools::context::BoundSearch>>,
    validation: std::sync::OnceLock<crate::validation::CommandValidation>,
    process_handle: Arc<ProcessHandle>,
    owner_runtime: std::sync::OnceLock<tokio::runtime::Handle>,
    published_owner: std::sync::OnceLock<shutdown_receipt::PublishedOwner>,
    output_tx: broadcast::Sender<ProcessOutputChunk>,
    output_progress: watch::Sender<std::time::Instant>,
    initial_output_rx: StdMutex<Option<broadcast::Receiver<ProcessOutputChunk>>>,
    output_buffer: OutputBuffer,
    completion_output_buffer: OutputBuffer,
    stdout_buffer: OutputBuffer,
    stderr_buffer: OutputBuffer,
    output_notify: Arc<Notify>,
    output_closed: Arc<AtomicBool>,
    output_closed_notify: Arc<Notify>,
    cancellation_token: CancellationToken,
    validation_interruption: std::sync::OnceLock<ValidationInterruption>,
    interrupted_check: std::sync::Mutex<Option<(Arc<crate::session::turn_context::TurnContext>, String)>>,
    silent_for_ms: AtomicU64,
    silence_notice_at: StdMutex<Option<std::time::Instant>>,
    stdin_closed: AtomicBool,
    termination_lock: Semaphore,
    output_drained: CancellationToken,
    interaction_lock: Arc<Mutex<()>>,
    interaction_requested: Arc<Notify>,
    state_tx: watch::Sender<ProcessState>,
    state_rx: watch::Receiver<ProcessState>,
    terminal_completion: StdMutex<Option<TerminalCompletionReceiver>>,
    native_validation_proof: std::sync::OnceLock<crate::validation_task::ExecCompilationProof>,
    cargo_reconciliation_probe: std::sync::Mutex<Option<crate::tools::source_path_repair::completion::CargoProbe>>,
    raw_output_artifact: Option<Arc<Mutex<RawOutputArtifact>>>,
    raw_output_target: Option<RawOutputArtifact>,
    artifact_ready: CancellationToken,
    _spawn_lifecycle: Arc<StdMutex<Option<SpawnLifecycleHandle>>>,
}

impl std::fmt::Debug for UnifiedExecProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnifiedExecProcess")
            .field("has_exited", &self.has_exited())
            .field("exit_code", &self.exit_code())
            .finish_non_exhaustive()
    }
}

impl UnifiedExecProcess {

    pub(super) fn set_owner_runtime(&self, runtime: tokio::runtime::Handle) {
        let _ = self.owner_runtime.set(runtime);
    }

    pub(super) fn set_validation(&self, context: Option<crate::validation::CommandValidation>) {
        if let Some(context) = context {
            let _ = self.validation.set(context);
        }
    }

    pub(super) fn validation(&self) -> Option<crate::validation::CommandValidation> {
        self.validation.get().cloned()
    }
    pub(super) fn take_cargo(&self) -> Option<codex_utils_pty::process_observation::CargoObservation> {
        self.launch_observation.as_ref()?.take_cargo()
    }

    pub(super) fn environment_receipt(&self) -> Option<codex_utils_pty::process_observation::ProcessStartSnapshot> {
        self.launch_observation.as_ref().map(codex_utils_pty::process_observation::ProcessObservationContext::snapshot)
    }

    fn new(
        process_handle: Arc<ProcessHandle>,
        spawn_lifecycle: Option<SpawnLifecycleHandle>,
        raw_output_artifact: Option<RawOutputArtifact>,
    ) -> Self {
        let launch_observed_at = std::time::Instant::now();
        let output_buffer = Arc::new(Mutex::new(HeadTailBuffer::streamed()));
        let completion_output_buffer = Arc::new(Mutex::new(HeadTailBuffer::default()));
        let stdout_buffer = Arc::new(Mutex::new(HeadTailBuffer::default()));
        let stderr_buffer = Arc::new(Mutex::new(HeadTailBuffer::default()));
        let output_notify = Arc::new(Notify::new());
        let output_closed = Arc::new(AtomicBool::new(false));
        let output_closed_notify = Arc::new(Notify::new());
        let cancellation_token = CancellationToken::new();
        let output_drained = CancellationToken::new();
        let (output_tx, output_rx) = broadcast::channel(64);
        let (output_progress, _) = watch::channel(launch_observed_at);
        let (state_tx, state_rx) = watch::channel(ProcessState::default());
        let owns_execution_resources = spawn_lifecycle.as_ref()
            .is_some_and(|lifecycle| lifecycle.owns_execution_resources());
        let spawn_lifecycle = Arc::new(StdMutex::new(spawn_lifecycle));
        if owns_execution_resources {
            let lifecycle = Arc::clone(&spawn_lifecycle);
            let mut state = state_rx.clone();
            let closed = Arc::clone(&output_closed);
            let closed_notify = Arc::clone(&output_closed_notify);
            // Retained process handles outlive execution for output recovery.
            // Release only after native exit AND output custody have settled,
            // without waiting for those retained handles to be dropped.
            tokio::spawn(async move {
                loop {
                    let output_ready = closed_notify.notified();
                    tokio::pin!(output_ready);
                    output_ready.as_mut().enable();
                    let exited = {
                        let state = state.borrow();
                        state.has_exited && !state.shutdown_is_pending()
                    };
                    let drained = closed.load(Ordering::Acquire);
                    if exited && drained {
                        let released = lifecycle.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner).take();
                        drop(released);
                        break;
                    }
                    tokio::select! {
                        _ = output_ready, if !drained => {},
                        changed = state.changed(), if !exited => {
                            if changed.is_err() {
                                // Lost observation is not a proven child exit.
                                // Keep resource custody rather than admit an
                                // overlapping test with an unknown live owner.
                                std::future::pending::<()>().await;
                            }
                        },
                    }
                }
            });
        }

        Self {
            launch_observed_at,
            launch_observation: codex_utils_pty::process_observation::ProcessObservationContext::current(),
            environment: std::sync::OnceLock::new(),
            validation: std::sync::OnceLock::new(),
            incarnation: std::sync::OnceLock::new(),
            result_scope: std::sync::OnceLock::new(),
            process_handle,
            owner_runtime: std::sync::OnceLock::new(),
            published_owner: std::sync::OnceLock::new(),
            output_tx,
            output_progress,
            initial_output_rx: StdMutex::new(Some(output_rx)),
            output_buffer,
            completion_output_buffer,
            stdout_buffer,
            stderr_buffer,
            output_notify,
            output_closed,
            output_closed_notify,
            cancellation_token,
            validation_interruption: std::sync::OnceLock::new(),
            interrupted_check: std::sync::Mutex::new(None),
            silent_for_ms: AtomicU64::new(0),
            silence_notice_at: StdMutex::new(None),
            stdin_closed: AtomicBool::new(false),
            termination_lock: Semaphore::new(1),
            output_drained,
            interaction_lock: Arc::new(Mutex::new(())),
            interaction_requested: Arc::new(Notify::new()),
            state_tx,
            state_rx,
            terminal_completion: StdMutex::new(None),
            native_validation_proof: std::sync::OnceLock::new(),
            cargo_reconciliation_probe: std::sync::Mutex::new(None),
            raw_output_target: raw_output_artifact.clone(),
            raw_output_artifact: raw_output_artifact.map(|artifact| Arc::new(Mutex::new(artifact))),
            artifact_ready: CancellationToken::new(),
            _spawn_lifecycle: spawn_lifecycle,
        }
    }

    pub(super) fn register_terminal_completion(&self) -> watch::Sender<Option<Result<(), String>>> {
        let (sender, receiver) = watch::channel(None);
        let previous = self
            .terminal_completion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(receiver);
        assert!(previous.is_none(), "a process has only one exit watcher");
        sender
    }

    pub(super) fn terminal_completion_is_ready(&self) -> bool {
        self.terminal_completion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_none_or(|receiver| receiver.borrow().is_some())
    }

    /// Terminal publication and pipe closure are independent of whether
    /// the caller has acknowledged the last report.
    pub(super) fn terminal_output_is_ready(&self) -> bool {
        self.has_exited()
            && !self.shutdown_is_pending()
            && self.output_is_closed()
            && self.terminal_completion_is_ready()
    }

    pub(super) async fn wait_for_terminal_completion(&self) -> Result<(), String> {
        self.release_finished_execution_resources();
        let receiver = self
            .terminal_completion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(mut receiver) = receiver else {
            // A short-lived process is finalized directly by process_manager.
            return Ok(());
        };
        let result = receiver.wait_for(Option::is_some).await.map_err(|_| {
            "unified exec exit watcher closed before terminal finalization".to_string()
        })?;
        self.release_finished_execution_resources();
        result
            .clone()
            .ok_or_else(|| "unified exec terminal completion is missing".to_string())?
    }

    fn release_finished_execution_resources(&self) {
        // An exited root cannot release its execution lease while tree cleanup
        // is still pending or uncertain; match the background lifecycle owner.
        if self.has_exited() && !self.shutdown_is_pending() && self.output_closed.load(Ordering::Acquire) {
            let released = self._spawn_lifecycle.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner).take();
            drop(released);
        }
    }

    pub(super) fn set_stdin_enabled(&self, enabled: bool) {
        self.stdin_closed.store(!enabled, Ordering::Release);
    }

    pub(super) async fn close_stdin(&self) -> Result<(), UnifiedExecError> {
        // Commit before awaiting: cancellation must not reopen input or permit
        // later writes while an already-requested close continues at its owner.
        self.stdin_closed.store(true, Ordering::Release);
        self.process_handle.close_stdin_ordered().await
            .map_err(|error| UnifiedExecError::CloseStdin { message: error.to_string() })
    }

    pub(super) async fn write(&self, data: &[u8]) -> Result<(), UnifiedExecError> {
        if self.stdin_closed.load(Ordering::Acquire) {
            return Err(UnifiedExecError::StdinClosed);
        }
        self.process_handle
            .writer_sender()
            .send_slice(data)
            .await
            .map_err(|error| match error {
                codex_utils_pty::StdinSendError::Closed(()) => {
                    self.stdin_closed.store(true, Ordering::Release);
                    UnifiedExecError::StdinClosed
                }
                codex_utils_pty::StdinSendError::TooLarge { actual, limit, .. } => {
                    UnifiedExecError::StdinInputTooLarge { actual, limit }
                }
            })
    }

    pub(super) fn cancellation_token(&self) -> CancellationToken {
        self.cancellation_token.clone()
    }

    pub(super) fn output_drained_token(&self) -> CancellationToken {
        self.output_drained.clone()
    }

    pub(super) fn interaction_lock(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.interaction_lock)
    }

    pub(super) fn interaction_requested(&self) -> Arc<Notify> {
        Arc::clone(&self.interaction_requested)
    }

    /// Bind the manager-issued identity before making the process observable as
    /// a managed handle. An already observed identity must never change.
    pub(super) fn bind_managed_incarnation(&self, incarnation: uuid::Uuid) {
        assert!(
            self.incarnation.set(incarnation).is_ok(),
            "managed process incarnation must be bound before its first observation"
        );
    }

    pub(super) fn incarnation(&self) -> uuid::Uuid {
        // Unmanaged processes, including short-lived commands, retain a v4 UUID.
        *self.incarnation.get_or_init(uuid::Uuid::new_v4)
    }

    /// Observe the native exit fallback without promoting it to a confirmed
    /// shutdown. All watch-owned fields come from one lifecycle snapshot.
    pub(super) fn observed_state(&self) -> ProcessState {
        let exited = self.has_exited();
        let mut state = self.state_rx.borrow().clone();
        state.has_exited |= exited;
        if state.has_exited && state.exit_code.is_none() {
            state.exit_code = self.process_handle.exit_code();
        }
        state
    }

    pub(super) fn has_exited(&self) -> bool {
        let (exited, observed) = {
            let state = self.state_rx.borrow();
            (state.has_exited, state.exit_observed_at.is_some())
        };
        let exited = exited || self.process_handle.has_exited();
        if exited && !observed {
            self.state_tx.send_if_modified(|state| {
                if state.exit_observed_at.is_some() {
                    return false;
                }
                state.exit_observed_at = Some(std::time::Instant::now());
                true
            });
        }
        exited
    }

    pub(super) fn observed_lifetime(&self) -> Option<Duration> {
        self.has_exited();
        self.state_rx
            .borrow()
            .exit_observed_at
            .map(|exited_at| exited_at.saturating_duration_since(self.launch_observed_at))
    }

    pub(super) fn exit_code(&self) -> Option<i32> {
        let state = self.state_rx.borrow().clone();
        state.exit_code.or_else(|| self.process_handle.exit_code())
    }

    pub(super) async fn from_spawned(
        spawned: SpawnedProcess,
        spawn_lifecycle: SpawnLifecycleHandle,
        raw_output_artifact: Option<RawOutputArtifact>,
        pending_spawns: &PendingSpawnRegistration,
    ) -> Result<Arc<Self>, UnifiedExecError> {
        let SpawnedProcess {
            session: process_handle,
            stdout_rx,
            stderr_rx,
            mut exit_rx,
        } = spawned;
        let capture = process_handle.output_capture();
        let managed = Self::new(
            Arc::new(process_handle),
            Some(spawn_lifecycle),
            raw_output_artifact,
        );
        let output_handles = managed.output_handles();
        // Output completion is tracked by closure/drain signals; detach the task.
        drop(Self::spawn_local_output_task(
            stdout_rx,
            stderr_rx,
            capture,
            output_handles,
            managed.output_tx.clone(),
            managed.output_progress.clone(),
            managed.raw_output_artifact.clone(),
            managed.artifact_ready.clone(),
            managed.raw_output_target.clone(),
        ));
        let managed = Arc::new(managed);
        pending_spawns.register(Arc::clone(&managed));

        match exit_rx.try_recv() {
            Ok(exit_code) => {
                managed.signal_exit(Some(exit_code));
                managed.finish_termination();
                return Ok(managed);
            }
            Err(TryRecvError::Closed) => {
                managed.signal_exit_failure(MISSING_LOCAL_EXIT_STATUS_MESSAGE.to_string());
                // Observation loss is not root exit. Keep native termination
                // custody with pending startup cleanup instead of releasing it.
                return Err(UnifiedExecError::process_failed(
                    MISSING_LOCAL_EXIT_STATUS_MESSAGE.to_string(),
                ));
            }
            Err(TryRecvError::Empty) => {}
        }

        tokio::spawn({
            let managed = Arc::clone(&managed);
            async move {
                match exit_rx.await {
                    Ok(exit_code) => {
                        // EOF can precede exit or win the streaming grace race.
                        // Transfer tree custody without shortening reader grace.
                        managed.process_handle.prepare_replay();
                        managed.signal_exit(Some(exit_code));
                        // The waiter independently owns the native console.
                        // Session release closes input and schedules native close
                        // without waiting on the blocking pool.
                        #[cfg(windows)]
                        managed.process_handle.release_pty_after_exit();
                    }
                    Err(_) => {
                        managed.signal_exit_failure(MISSING_LOCAL_EXIT_STATUS_MESSAGE.to_string())
                    }
                }
            }
        });

        // Commands are observed by the manager's output/deadline wait.
        Ok(managed)
    }

    fn signal_exit(&self, exit_code: Option<i32>) {
        self.state_tx
            .send_modify(|state| *state = state.exited(exit_code));
        self.cancellation_token.cancel();
    }

    fn signal_exit_failure(&self, message: String) {
        // This private path is fed only by a closed local exit-status channel.
        // Cleanup must independently confirm termination before enabling retry.
        let _ = self.validation_interruption.set(ValidationInterruption::LocalExitObservationLost);
        self.state_tx.send_modify(|state| {
            *state = state.failed(message);
            self.process_handle.record_exit_observation_lost();
        });
        self.cancellation_token.cancel();
    }

}

impl Drop for UnifiedExecProcess {
    fn drop(&mut self) {
        if !self.has_exited() {
            self.terminate();
        } else if !self.state_rx.borrow().has_exited && !self.termination_was_requested() {
            // Runtime teardown can cancel the receiver after native exit
            // publication. Preserve that same normal-exit disposition.
            self.process_handle.prepare_replay();
        }
    }
}
