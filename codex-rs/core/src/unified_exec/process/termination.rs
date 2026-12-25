use super::*;
use codex_utils_pty::ProcessSignal as PtyProcessSignal;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use super::UnifiedExecProcess;
use tokio::time::Duration;
use codex_utils_pty::TREE_SHUTDOWN_UNCONFIRMED;

const CONFIRMED_TERMINATION_TIMEOUT: Duration = Duration::from_secs(30);

impl UnifiedExecProcess {
    pub(in crate::unified_exec) fn start_stall_watchdog(self: &Arc<Self>, stall_timeout_ms: Option<u64>) {
        let Some(stall_timeout_ms) = stall_timeout_ms.filter(|timeout| *timeout != 0) else {
            return;
        };
        let mut progress = self.output_progress.subscribe();
        let cancelled = self.cancellation_token.clone();
        let process = Arc::downgrade(self);
        let watchdog = async move {
            let mut last_output_at = *progress.borrow_and_update();
            let timeout = Duration::from_millis(stall_timeout_ms);
            let deadline = tokio::time::sleep_until(tokio::time::Instant::from_std(last_output_at) + timeout);
            tokio::pin!(deadline);
            let mut notice_armed = true;
            loop {
                tokio::select! {
                    biased;
                    _ = cancelled.cancelled() => return,
                    changed = progress.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        last_output_at = *progress.borrow_and_update();
                        if let Some(process) = process.upgrade() {
                            process.silent_for_ms.store(0, Ordering::Release);
                            *process.silence_notice_at.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                        }
                        deadline.as_mut().reset(tokio::time::Instant::from_std(last_output_at) + timeout);
                        notice_armed = true;
                    }
                    _ = &mut deadline, if notice_armed => {
                        let Some(process) = process.upgrade() else {
                            return;
                        };
                        if process.has_exited() || process.termination_was_requested() {
                            return;
                        }
                        let mut output_buffer = process.output_buffer.lock().await;
                        if cancelled.is_cancelled() {
                            return;
                        }
                        if progress.has_changed().unwrap_or(true) {
                            continue;
                        }
                        notice_armed = false;
                        // One notice per silent interval; only real output re-arms it.
                        // Keep diagnostics out of stdout/stderr and the retained artifact.
                        process.silent_for_ms.store(stall_timeout_ms, Ordering::Release);
                        *process.silence_notice_at.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(last_output_at);
                        let message = format!(
                            "\n[harness: no output observed for {stall_timeout_ms} milliseconds; process exit not observed, termination not requested. Resume this session; do not restart the command.]\n"
                        );
                        output_buffer.push_display_notice(message.as_bytes());
                        drop(output_buffer);
                        process.output_notify.notify_waiters();
                        process.interaction_requested.notify_waiters();
                    }
                }
            }
        };
        // An idle observer owns no shutdown-barrier slot.
        if let Some(runtime) = self.owner_runtime.get() {
            runtime.spawn(watchdog);
        } else {
            tokio::spawn(watchdog);
        }
    }

    pub(in crate::unified_exec) fn finish_termination(&self) {
        // Closing the PTY helpers drops the output senders. Let the output task observe
        // that closure so it can finalize the raw-output artifact before publishing the
        // output-closed lifecycle signal.
        if self.process_handle.termination_is_confirmed() {
            self.process_handle.finish();
        } else {
            // Root exit and the output grace deadline do not prove
            // that the native tree is empty. Keep cleanup control for
            // stored-process shutdown, releasing it only on the native
            // empty-tree observation used by replay retirement.
            self.process_handle.finish_for_replay();
        }
        self.cancellation_token.cancel();
    }

    pub(in crate::unified_exec) fn terminate(&self) {
        self.process_handle.schedule_termination();
        self.cancellation_token.cancel();
    }

    pub(in crate::unified_exec) async fn terminate_confirmed(&self) -> Result<(), UnifiedExecError> {
        self.request_cancellation();
        tokio::time::timeout(CONFIRMED_TERMINATION_TIMEOUT, async {
            let _termination_permit = self.termination_lock.acquire().await.map_err(|_| {
                UnifiedExecError::process_failed("termination gate is closed".to_string())
            })?;
            if self.shutdown_status() == Some(crate::tools::context::ExecShutdownStatus::ShutdownConfirmed) {
                return Ok(());
            }
            self.state_tx.send_modify(|state| {
                state.shutdown = Some(crate::tools::context::ExecShutdownStatus::CancellationRequested);
                state.shutdown_error = None;
            });
            let _attempt = TerminationAttempt(self);
            let result = self.terminate_confirmed_inner().await;
            self.state_tx.send_modify(|state| {
                state.shutdown = Some(if result.is_ok() {
                    crate::tools::context::ExecShutdownStatus::ShutdownConfirmed
                } else {
                    crate::tools::context::ExecShutdownStatus::ShutdownUncertain
                });
                state.shutdown_error = result.as_ref().err().map(ToString::to_string);
            });
            result
        }).await.map_err(|_| UnifiedExecError::process_failed(format!(
            "shutdown uncertain: timed out confirming process-tree termination after {CONFIRMED_TERMINATION_TIMEOUT:?}; owner and recovery handles retained"
        )))?
    }

    async fn terminate_confirmed_inner(&self) -> Result<(), UnifiedExecError> {
        // Even an exited root can leave live descendants in the retained job.
        let process_handle = &self.process_handle;
        let termination_handle = Arc::clone(process_handle);
        tokio::task::spawn_blocking(move || termination_handle.request_terminate())
            .await
            .map_err(|err| {
                UnifiedExecError::process_failed(format!(
                    "process termination worker failed: {err}"
                ))
            })?
            .map_err(|err| UnifiedExecError::process_failed(err.to_string()))?;

        let mut state_rx = self.state_rx.clone();
        // A closed waiter cannot produce another status. Native empty-tree
        // confirmation below can still settle custody, never the missing code.
        while !self.has_exited() && !process_handle.exit_observation_lost() {
            state_rx.changed().await.map_err(|_| {
                UnifiedExecError::process_failed(
                    "process state channel closed before termination was confirmed"
                        .to_string(),
                )
            })?;
        }
        if !process_handle.termination_is_confirmed() {
            self.finish_termination();
            return Err(UnifiedExecError::process_failed(
                TREE_SHUTDOWN_UNCONFIRMED.to_string(),
            ));
        }
        let native_exit_code = process_handle.exit_code();
        // The collector can publish an exit code while termination is in
        // flight. Prefer that observation under the same lock as the update.
        self.state_tx.send_modify(|state| {
            *state = state.exited(state.exit_code.or(native_exit_code));
        });
        self.cancellation_token.cancel();
        self.finish_termination();
        Ok(())
    }

    /// An interrupt is not a termination request: the process may handle it and
    /// keep running, so stall notices and observations stay live.
    pub(in crate::unified_exec) async fn interrupt(&self) -> Result<(), UnifiedExecError> {
        let process_handle = Arc::clone(&self.process_handle);
        tokio::task::spawn_blocking(move || {
            process_handle.signal(PtyProcessSignal::Interrupt)
        })
        .await
        .map_err(|err| {
            UnifiedExecError::process_failed(format!(
                "process interrupt worker failed: {err}"
            ))
        })?
        .map_err(|err| UnifiedExecError::process_failed(err.to_string()))
    }

    pub(in crate::unified_exec) fn session_capabilities(
        &self,
        tty: bool,
    ) -> crate::tools::context::ExecSessionCapabilities {
        self.capabilities_for_state(tty, &self.observed_state())
    }

    pub(in crate::unified_exec) fn capabilities_for_state(
        &self,
        tty: bool,
        state: &super::ProcessState,
    ) -> crate::tools::context::ExecSessionCapabilities {
        let running = !state.has_exited;
        let pending = state.shutdown_is_pending();
        let output_drained = self.output_is_closed();
        // Non-PTY Windows does not guarantee interrupt delivery.
        let interrupt = tty || !cfg!(windows);
        let silent_for_ms = self.silent_for_ms.load(Ordering::Acquire);
        let silent_for_ms = if silent_for_ms == 0 { 0 } else {
            self.silence_notice_at.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                .map_or(silent_for_ms, |at| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX))
        };
        crate::tools::context::ExecSessionCapabilities {
            incarnation: self.incarnation(),
            output_drained,
            stdin: running && !pending && !self.stdin_closed.load(Ordering::Acquire),
            close_stdin: !tty,
            interrupt: running && !pending && interrupt,
            cancellation: running || pending || !output_drained,
            polling: true,
            shutdown: state.shutdown,
            observation: (silent_for_ms != 0).then_some(
                crate::tools::context::ExecSilenceObservation {
                    silent_for_ms,
                    reason: crate::tools::context::ExecObservationReason::NoOutputObserved,
                    process_exited: !running,
                    termination_requested: self.termination_was_requested(),
                },
            ),
        }
    }

    pub(in crate::unified_exec) fn termination_was_requested(&self) -> bool {
        self.process_handle.termination_was_requested()
    }

    /// Native exit can become visible before the receiver handles it. Probe
    /// the drained job before classifying its retirement as cancellation.
    fn passive_retirement(&self) -> bool {
        if !self.has_exited() || !self.output_is_closed()
            || self.shutdown_status().is_some() || self.termination_was_requested()
        {
            return false;
        }
        if !self.process_handle.termination_is_confirmed() {
            self.process_handle.prepare_replay();
        }
        self.process_handle.termination_is_confirmed()
    }

    pub(in crate::unified_exec) fn request_cleanup(&self) {
        if !self.passive_retirement() {
            self.request_cancellation();
        }
    }

    pub(in crate::unified_exec) async fn confirm_cleanup(&self) -> Result<(), UnifiedExecError> {
        if self.passive_retirement() { return Ok(()); }
        self.terminate_confirmed().await
    }

    /// Called while the manager still holds its store gate, before handing
    /// confirmation to an async worker. Retirement cannot race that handoff.
    pub(in crate::unified_exec) fn request_cancellation(&self) {
        self.request_cancellation_inner(None);
    }

    pub(in crate::unified_exec) fn request_validation_cancellation(&self) {
        self.request_cancellation_inner(Some(ValidationInterruption::ExplicitCancellation));
    }

    pub(in crate::unified_exec) fn request_executor_cancellation(&self) {
        self.request_cancellation_inner(Some(ValidationInterruption::ExecutorCancellation));
    }

    fn request_cancellation_inner(&self, interruption: Option<ValidationInterruption>) {
        let was_live = interruption.is_some() && !self.has_exited();
        self.process_handle.begin_termination();
        self.state_tx.send_if_modified(|state| {
            if state.shutdown.is_some() { return false; }
            if was_live && !state.has_exited
                && state.failure_message.is_none()
                && let Some(interruption) = interruption
            {
                let _ = self.validation_interruption.set(interruption);
            }
            state.shutdown = Some(crate::tools::context::ExecShutdownStatus::CancellationRequested);
            true
        });
    }

    /// EOF can precede the tree owner's confirmation. Never infer shutdown
    /// from root exit; retain the pending disposition if the wait expires.
    pub(in crate::unified_exec) async fn settle_shutdown(&self) {
        use crate::tools::context::ExecShutdownStatus;
        let mut state = self.state_rx.clone();
        if state.borrow().shutdown == Some(ExecShutdownStatus::CancellationRequested) {
            let _ = tokio::time::timeout(CONFIRMED_TERMINATION_TIMEOUT,
                state.wait_for(|state| state.shutdown != Some(ExecShutdownStatus::CancellationRequested))
            ).await;
        }
    }

    /// A root exit or cancellation request alone is not retry authority.
    pub(in crate::unified_exec) fn confirmed_validation_interruption(&self) -> bool {
        use crate::tools::context::ExecShutdownStatus;
        let Some(interruption) = self.validation_interruption.get().copied() else {
            return false;
        };
        let state = self.observed_state();
        state.shutdown == Some(ExecShutdownStatus::ShutdownConfirmed)
            && state.has_exited
            && match interruption {
                ValidationInterruption::ExplicitCancellation => {
                    state.exit_code != Some(0) && state.failure_message.is_none()
                }
                // The executor's typed cancellation branch also sets its
                // existing compatibility failure message.
                ValidationInterruption::ExecutorCancellation => state.exit_code != Some(0),
                ValidationInterruption::LocalExitObservationLost => {
                    state.exit_code.is_none()
                }
            }
    }

    pub(in crate::unified_exec) fn native_validation_passed(&self) -> bool {
        let state = self.state_rx.borrow();
        state.has_exited && state.exit_code == Some(0) && state.shutdown.is_none()
            && state.failure_message.is_none()
    }

    pub(in crate::unified_exec) fn retain_native_validation_proof(
        &self,
        proof: crate::validation_task::ExecCompilationProof,
    ) {
        let inserted = self.native_validation_proof.set(proof).is_ok();
        debug_assert!(inserted, "only the original exit watcher can publish validation proof");
    }

    pub(in crate::unified_exec) fn attach_native_validation_proof(
        &self,
        response: &mut crate::tools::context::ExecCommandToolOutput,
    ) {
        if self.native_validation_passed() && response.process_id.is_none()
            && response.process_exited && response.exit_code == Some(0) && response.error.is_none()
            && response.process_output.as_ref().is_some_and(|output| {
                output.output_closed && output.aggregated_output_is_exact && output.streams_are_exact
            })
            && let Some(proof) = self.native_validation_proof.get()
        {
            proof.attach(response);
        }
    }

    pub(in crate::unified_exec) fn shutdown_status(&self) -> Option<crate::tools::context::ExecShutdownStatus> {
        self.state_rx.borrow().shutdown
    }

    pub(in crate::unified_exec) fn shutdown_is_pending(&self) -> bool {
        self.state_rx.borrow().shutdown_is_pending()
    }

    pub(in crate::unified_exec) fn record_failure(&self, message: String) {
        let changed = self.state_tx.send_if_modified(|state| {
            if state.failure_message.is_some() {
                return false;
            }
            state.failure_message = Some(message);
            true
        });
        // A pending attempt publishes the latest state when it settles.
        // If it already settled, its snapshot may predate this failure.
        if changed && self.shutdown_status().is_some_and(|shutdown| {
            shutdown != crate::tools::context::ExecShutdownStatus::CancellationRequested
        }) {
            self.publish_late_shutdown();
        }
    }

    pub(in crate::unified_exec) fn failure_message(&self) -> Option<String> {
        self.state_rx.borrow().failure_message.clone()
    }
}

#[derive(Clone, Copy)]
pub(super) enum ValidationInterruption {
    ExplicitCancellation,
    ExecutorCancellation,
    LocalExitObservationLost,
}

/// Dropping a confirmation future is not a successful shutdown receipt.
pub(super) struct TerminationAttempt<'a>(&'a UnifiedExecProcess);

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
