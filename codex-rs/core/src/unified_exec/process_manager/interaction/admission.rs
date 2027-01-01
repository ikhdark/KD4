//! Owns whether an interaction may start on a retained process.

use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::OwnedMutexGuard;
use tokio::sync::futures::OwnedNotified;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::tools::context::ExecCommandToolOutput;
use crate::unified_exec::MAX_YIELD_TIME_MS;
use crate::unified_exec::MIN_YIELD_TIME_MS;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::process::UnifiedExecProcess;
use crate::unified_exec::process_manager::deadlines::output_observation_bound;

use super::PreparedProcessHandles;
use super::WriteStdinObservation;
use super::WriteStdinRequest;
use super::delivery::INTERRUPT;
use super::poll_stdin_before;

const ACKNOWLEDGE_NEEDS_PIPE: &str =
    "acknowledge_only requires piped stdin, not a terminal; input was not delivered";
const TERMINAL_HAS_NO_EOF: &str =
    "terminal input cannot be half-closed; use pipe_stdin=true with tty=false, not Ctrl-D";
/// Windows cannot interrupt one child that has no terminal of its own.
const INTERRUPT_NEEDS_TERMINAL: &str =
    "only a terminal delivers an interrupt and this process has none; nothing was sent. To stop it, use terminate=true with empty chars";

/// Sole ownership of a process's interaction, for as long as this is held.
pub(super) struct AdmittedInteraction {
    _interaction_guard: OwnedMutexGuard<()>,
    /// Wakes a poll when a writer queues behind it.
    pub(super) handoff: Option<Pin<Box<OwnedNotified>>>,
    pub(super) handles: PreparedProcessHandles,
    pub(super) queue_started_at: Instant,
    pub(super) admission_deadline: Instant,
    pub(super) max_yield: u64,
    pub(super) observation_bound: Option<Instant>,
}

impl AdmittedInteraction {
    /// The interaction was admitted but its budget ended before dispatch.
    pub(super) fn not_dispatched(&self, request: &WriteStdinRequest<'_>) -> ExecCommandToolOutput {
        UnifiedExecProcessManager::unadmitted_interaction_result(
            &self.handles,
            request,
            self.queue_started_at.elapsed(),
        )
    }
}

pub(super) enum Admission {
    Admitted(Box<AdmittedInteraction>),
    /// Nothing was dispatched: a not-admitted receipt or a finished process.
    Answered(Box<ExecCommandToolOutput>),
}

impl Admission {
    fn answered(response: ExecCommandToolOutput) -> Self {
        Self::Answered(Box::new(response))
    }
}

impl UnifiedExecProcessManager {
    pub(super) async fn admit_interaction(
        &self,
        request: &WriteStdinRequest<'_>,
        locked_process: &Arc<UnifiedExecProcess>,
        observation: WriteStdinObservation,
        cancellation: Option<&CancellationToken>,
        observation_deadline: Option<Instant>,
    ) -> Result<Admission, UnifiedExecError> {
        let process_id = request.process_id;

        // The background candidate scan cannot reserve the interaction.
        // Recheck without joining the queue, before updating last_used; a
        // user poll admitted since the scan owns this process for this drain.
        let background_interaction = if observation == WriteStdinObservation::BackgroundCompletion {
            Some(locked_process.interaction_lock().try_lock_owned().map_err(|_| {
                UnifiedExecError::process_failed("background completion skipped a busy process".into())
            })?)
        } else {
            None
        };

        // Capture stable controls before spending the interaction-queue budget.
        // Timeout handback must not reacquire store or artifact readiness locks.
        let prepared_handles = match self
            .prepare_process_handles(process_id, locked_process)
            .await
        {
            Ok(handles) => handles,
            Err(error) => {
                if observation == WriteStdinObservation::BackgroundCompletion {
                    return Err(error);
                }
                let store = self.process_store.lock().await;
                return Self::finished_stdin_response(&store, request).unwrap_or(Err(error)).map(Admission::answered);
            }
        };

        // Register polls before joining the FIFO lock queue. A writer first
        // joins that queue, then wakes registered polls; no notification can be
        // lost between acquiring the lock and starting output collection.
        let interaction_requested = locked_process.interaction_requested();
        let input_operation = !request.input.is_empty() || request.close_stdin;
        let handoff = (!input_operation).then(|| {
            let mut notified = Box::pin(Arc::clone(&interaction_requested).notified_owned());
            notified.as_mut().enable();
            notified
        });
        let queue_started_at = Instant::now();
        // Queueing shares the requested yield window even for direct calls.
        // An empty admitted poll may still use its existing idle minimum; we
        // cannot inspect its output until it owns the interaction.
        let max_yield = if input_operation {
            MAX_YIELD_TIME_MS
        } else {
            crate::unified_exec::MAX_BACKGROUND_TERMINAL_TIMEOUT_MS
        };
        let observation_bound = output_observation_bound(observation_deadline);
        let requested_admission_ms = request.yield_time_ms.max(MIN_YIELD_TIME_MS).min(max_yield);
        let admission_deadline = queue_started_at + Duration::from_millis(requested_admission_ms);
        let admission_deadline =
            observation_bound.map_or(admission_deadline, |bound| admission_deadline.min(bound));
        let lock = locked_process.interaction_lock().lock_owned();
        tokio::pin!(lock);
        let guard = async {
            if !input_operation {
                lock.await
            } else {
                match futures::poll!(&mut lock) {
                    std::task::Poll::Ready(guard) => guard,
                    std::task::Poll::Pending => {
                        interaction_requested.notify_waiters();
                        lock.await
                    }
                }
            }
        };
        let guard = if background_interaction.is_some() {
            background_interaction
        } else if input_operation {
            poll_stdin_before(Some(admission_deadline), cancellation, guard).await
        } else {
            tokio::select! {
                biased;
                result = tokio::time::timeout_at(admission_deadline, guard) => result.ok(),
                _ = crate::unified_exec::wait_for_turn_handoff(request.turn_handoff) => None,
            }
        };
        locked_process.settle_search().await;
        let not_admitted = || {
            Self::unadmitted_interaction_result(
                &prepared_handles,
                request,
                queue_started_at.elapsed(),
            )
        };
        let Some(interaction_guard) = guard else {
            tracing::debug!(target: "codex_core::unified_exec::process_manager",
                process_id,
                interaction_queue_wait_ms = queue_started_at.elapsed().as_millis(),
                "unified exec interaction not admitted within the owner budget"
            );
            return Ok(Admission::answered(not_admitted()));
        };
        tracing::debug!(target: "codex_core::unified_exec::process_manager",
            process_id,
            interaction_queue_wait_ms = queue_started_at.elapsed().as_millis(),
            "unified exec interaction lock acquired"
        );

        // A preceding poll may have retired this process while we queued.
        {
            let store = self.process_store.lock();
            let store = if input_operation {
                let Some(store) = poll_stdin_before(Some(admission_deadline), cancellation, store).await else {
                    return Ok(Admission::answered(not_admitted()));
                };
                store
            } else {
                let Ok(store) = tokio::time::timeout_at(admission_deadline, store).await else {
                    return Ok(Admission::answered(not_admitted()));
                };
                store
            };
            if observation == WriteStdinObservation::BackgroundCompletion {
                if !store.processes.get(&process_id).is_some_and(|entry| {
                    Arc::ptr_eq(&entry.process, locked_process)
                        && Self::background_completion_ready(entry)
                }) {
                    return Err(UnifiedExecError::UnknownProcessId { process_id });
                }
            } else if let Some(response) = Self::finished_stdin_response(&store, request) {
                return response.map(Admission::answered);
            }
        }
        if request.acknowledge_only && prepared_handles.tty {
            return Err(UnifiedExecError::StdinModeRefused {
                message: ACKNOWLEDGE_NEEDS_PIPE,
            });
        }
        if request.close_stdin && prepared_handles.tty {
            return Err(UnifiedExecError::StdinModeRefused {
                message: TERMINAL_HAS_NO_EOF,
            });
        }
        if !request.input.is_empty() && locked_process.has_exited() {
            return Err(UnifiedExecError::StdinProcessExited { process_id });
        }
        if !request.input.is_empty() && locked_process.termination_was_requested() {
            return Err(UnifiedExecError::StdinModeRefused {
                message: "process shutdown requested; input was not delivered",
            });
        }
        if request.input == INTERRUPT && !prepared_handles.tty {
            return Err(UnifiedExecError::StdinModeRefused {
                message: INTERRUPT_NEEDS_TERMINAL,
            });
        }
        Ok(Admission::Admitted(Box::new(AdmittedInteraction {
            _interaction_guard: interaction_guard,
            handoff,
            handles: prepared_handles,
            queue_started_at,
            admission_deadline,
            max_yield,
            observation_bound,
        })))
    }
}
