//! Runtime session readiness, cell lifecycle, and per-turn dispatch worker.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_code_mode::CellId;
use codex_code_mode::CodeModeSession;
use codex_code_mode::CodeModeSessionProvider;
use tokio::sync::OnceCell;

use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::tools::context::SharedTurnDiffTracker;

use super::CodeModePacketAdmission;
use super::CodeModeService;
use super::ExecContext;
use super::delegate::CodeModeDispatchBroker;
use super::delegate::CodeModeDispatchWorker;

const UNAVAILABLE_CONSEQUENCE: &str =
    "Cells and ordinary nested tool calls fail closed until this is fixed; check that the matching `codex-code-mode-host` is installed and Code Mode is permitted.";
const UNOBSERVED_CELL_CAPACITY: &str =
    "Code Mode has 256 unobserved cells; use wait on returned cell IDs to collect their receipts before starting new work. No new cell started.";

pub(super) const CANCELLED_BEFORE_CELL_START: &str = "Code Mode execution was cancelled; no cell was started.";
use codex_code_mode::SESSION_SHUTTING_DOWN;
const RUNTIME_REPLACED_EARLIER_IN_STEP: &str = "This cell did not run: an earlier `exec` call in this response reported that the Code Mode runtime was replaced. Follow that result's recovery guidance before retrying this unstarted cell if still needed.";

impl CodeModeService {
    pub(crate) fn new(session_provider: Arc<dyn CodeModeSessionProvider>) -> Self {
        let dispatch_broker = Arc::new(CodeModeDispatchBroker::new());
        let availability = session_provider.availability();
        Self {
            session: OnceCell::new(),
            recovery_path: None,
            session_provider,
            availability,
            unavailable_warning_emitted: AtomicBool::new(false),
            replacement_step: Mutex::new(std::sync::Weak::new()),
            dispatch_broker,
            packet_admission: Mutex::new(CodeModePacketAdmission::default()),
            receipt_capacity: Arc::new(tokio::sync::Semaphore::new(256)),
            shutting_down: AtomicBool::new(false),
        }
    }

    pub(crate) fn with_recovery_path(mut self, path: impl AsRef<std::path::Path>) -> Self {
        self.recovery_path = Some(path.as_ref().to_path_buf());
        self
    }

    /// Whether the host could be located at startup. When it cannot, cells
    /// report the startup failure; no tool runs any other way.
    pub(crate) fn is_available(&self) -> bool {
        self.availability.is_ok()
    }

    /// Returns the unavailability warning the first time it is requested.
    pub(crate) fn take_unavailable_warning(&self) -> Option<String> {
        let error = self.availability.as_ref().err()?;
        (!self.unavailable_warning_emitted.swap(true, Ordering::Relaxed)).then(|| {
            format!(
                "Code Mode is unavailable because {error}. {UNAVAILABLE_CONSEQUENCE}"
            )
        })
    }


    /// Runs a cell the model requested in `step_context`. Once one cell of a
    /// step receives the runtime-replacement notice, the step's later cells
    /// were written without seeing it, so they do not run either.
    pub(crate) async fn execute_for_step(
        &self,
        request: codex_code_mode::ExecuteRequest,
        persist: Option<bool>,
        step_context: &Arc<StepContext>,
        owner: &Arc<Session>,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<codex_code_mode::StartedCell, String> {
        if cancellation.is_cancelled() {
            return Err(CANCELLED_BEFORE_CELL_START.into());
        }
        self.seal_completed_cells();
        // Terminal custody cannot grow without bound when callers abandon
        // yielded cells. Refuse only new execution; never evict known effects.
        let permit = Arc::clone(&self.receipt_capacity).try_acquire_owned().map_err(|_| {
            UNOBSERVED_CELL_CAPACITY.to_string()
        })?;
        let replaced_earlier_in_step = self
            .replacement_step
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .upgrade()
            .is_some_and(|step| Arc::ptr_eq(&step, step_context));
        if replaced_earlier_in_step {
            return Err(RUNTIME_REPLACED_EARLIER_IN_STEP.to_string());
        }
        // Worker construction does not make the runtime ready. Measure the
        // actual shared initialization wait, including cancelled waiters.
        let readiness = step_context
            .turn
            .turn_timing_state
            .begin_local_phase(crate::turn_timing::TurnLocalPhase::ExecutorReadinessWait);
        let session = if self.session.get().is_some() {
            self.session().await
        } else {
            // Keep shared session initialization owned if this caller stops
            // waiting, but do not let that task submit this caller's cell.
            let owner_session = Arc::clone(owner);
            let ready = owner.terminal_tasks.spawn(async move {
                owner_session.services.code_mode_service.session().await
            });
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => Err(CANCELLED_BEFORE_CELL_START.into()),
                result = ready => result.map_err(|error| format!("Code Mode startup task failed: {error}"))?,
            }
        };
        drop(readiness);
        let result = match session {
            Ok(_) if cancellation.is_cancelled() => Err(CANCELLED_BEFORE_CELL_START.into()),
            // Once execution is submitted, keep polling to acquire its handle.
            Ok(session) => {
                let turn = &step_context.turn;
                let path = self.recovery_path.as_ref().filter(|path| {
                    turn.file_system_sandbox_policy().can_write_path_with_cwd(path.as_path(), turn.cwd().as_path())
                });
                match persist {
                    None => session.execute_with_default_state(request, path.cloned()).await,
                    Some(true) => {
                        let mut request = request;
                        request.state_path = path.cloned();
                        session.execute(request).await
                    }
                    Some(false) => session.execute(request).await,
                }
            }
            Err(error) => Err(error),
        };
        if matches!(&result, Err(error) if error == codex_code_mode::RUNTIME_REPLACED_NOTICE) {
            *self
                .replacement_step
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(step_context);
        }
        if let Ok(started) = &result {
            self.lock_packets()
                .cells.entry(started.cell_id.to_string()).or_default().receipt_permit = Some(Arc::new(permit));
        }
        result
    }

    pub(crate) async fn wait(
        &self,
        mut request: codex_code_mode::WaitRequest,
    ) -> Result<codex_code_mode::WaitOutcome, String> {
        self.seal_completed_cells();
        self.restore_terminal_packet(request.cell_id.as_str());
        request.recovery =
            self.recovery_path
                .clone()
                .map(|path| codex_code_mode::ReceiptRecovery {
                    path,
                    terminal_only: false,
                });
        self.session().await?.wait(request).await
    }

    pub(crate) async fn wait_for_decision(
        &self,
        cell_id: codex_code_mode::CellId,
    ) -> Result<codex_code_mode::WaitOutcome, String> {
        self.wait(codex_code_mode::WaitRequest {
            recovery: None,
            cell_id,
            yield_time_ms: codex_code_mode::OWNER_HELD_DECISION_YIELD_TIME_MS,
        })
        .await
    }

    /// Starts the code-mode host before the first turn needs it so the first
    /// cell does not pay for isolate and host startup. It also loads the model
    /// tokenizer vocabulary, a per-process cost (about 70-90 ms measured
    /// offline) that the first cell's result projection otherwise pays when its
    /// output is too large for the byte shortcut. Neither runs cell code, takes
    /// a cell id, or spends output budget.
    pub(crate) async fn prewarm(&self) -> Result<(), String> {
        // Detached: the load completes even if this prewarm is cancelled. A
        // projection that needs the vocabulary meanwhile waits on this single
        // process-wide load rather than repeating it.
        drop(tokio::task::spawn_blocking(
            codex_utils_output_truncation::warm_model_tokenizer,
        ));
        self.session().await.map(|_| ())
    }

    pub(super) async fn terminate_with_interrupt_cause(
        &self,
        cell_id: CellId,
        interrupt_cause: Option<codex_code_mode::CancellationCause>,
    ) -> Result<codex_code_mode::WaitOutcome, String> {
        self.session()
            .await?
            .terminate_with_interrupt_cause(cell_id, interrupt_cause)
            .await
    }

    pub(crate) async fn shutdown(&self) -> Result<(), String> {
        self.shutting_down.store(true, Ordering::Release);
        // Join any initialization already in progress without initializing an unused service.
        match self
            .session
            .get_or_try_init(|| async {
                Err::<Arc<dyn CodeModeSession>, String>(
                    SESSION_SHUTTING_DOWN.to_string(),
                )
            })
            .await
        {
            Ok(session) => session.shutdown().await,
            Err(_) => Ok(()),
        }
    }

    pub(crate) fn mark_cell_ready_for_dispatch(&self, cell_id: &codex_code_mode::CellId) {
        self.dispatch_broker.mark_cell_ready_for_dispatch(cell_id);
    }

    pub(crate) fn bind_cell_environments(&self, cell_id: &CellId, step: &StepContext) {
        self.dispatch_broker.bind_cell_step(cell_id, step);
    }

    pub(crate) fn record_owner_drained_continuation(
        &self,
        cell_id: &CellId,
        ordinal: usize,
        continuation: crate::session::turn_execution::PendingOwnerDrainedContinuation,
    ) {
        // Transfer custody under the same packet → broker lock order as admission.
        // The call remains pending for result retention, but cannot produce another receipt.
        let mut admission = self.lock_packets();
        self.dispatch_broker
            .record_continuation(cell_id, continuation);
        if let Some(call) = admission.metrics_mut(cell_id.as_str())
            .and_then(|metrics| metrics.pending_calls.get_mut(&ordinal))
        {
            call.continuation_reserved = false;
        }
    }

    pub(crate) fn owner_drained_continuation_snapshot(
        &self,
        owner_key: &str,
    ) -> Vec<crate::session::turn_execution::PendingOwnerDrainedContinuation> {
        self.dispatch_broker
            .continuation_snapshot(&CellId::new(owner_key.to_string()))
    }

    pub(crate) fn acknowledge_owner_drained_continuations(
        &self,
        owner_key: &str,
        accepted: &[codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt],
    ) {
        self.dispatch_broker
            .acknowledge_continuations(&CellId::new(owner_key.to_string()), accepted);
    }

    pub(crate) fn start_turn_worker(
        &self,
        session: &Arc<Session>,
        step_context: Arc<StepContext>,
        tracker: SharedTurnDiffTracker,
        request_signals: crate::session::turn_execution::SamplingRequestSignalCollector,
    ) -> CodeModeDispatchWorker {
        self.seal_completed_cells();
        let exec = ExecContext {
            session: Arc::clone(session),
            turn: Arc::clone(&step_context.turn),
        };
        self.dispatch_broker
            .start_turn_worker(exec, step_context, tracker, request_signals)
    }

    async fn session(&self) -> Result<Arc<dyn CodeModeSession>, String> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(SESSION_SHUTTING_DOWN.to_string());
        }
        let session = self
            .session
            .get_or_try_init(|| async {
                if self.shutting_down.load(Ordering::Acquire) {
                    return Err(SESSION_SHUTTING_DOWN.to_string());
                }
                // Publish successful creation even if shutdown races it. The shutdown
                // waiter owns cleanup and must receive any error from that cleanup.
                self.session_provider
                    .create_session(self.dispatch_broker.clone())
                    .await
            })
            .await?;
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(SESSION_SHUTTING_DOWN.to_string());
        }
        Ok(Arc::clone(session))
    }
}
