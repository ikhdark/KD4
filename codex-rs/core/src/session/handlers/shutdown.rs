use super::*;
use tracing::info;
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;
use crate::session::rollout_persistence::PERSISTENCE_UNCONFIRMED;
use crate::session::tool_history_evidence::HISTORY_CHECKPOINT_FAILED;

const ABORT_TASK_FAILED: &str = "shutdown abort task failed";
const CLEANUP_TASK_FAILED: &str = "runtime cleanup task failed";

async fn cancel_startup_work(sess: &Arc<Session>) {
    sess.startup_timing.record_session_cancellation();
    sess.startup_cancellation.cancel();
    if let Some(startup_prewarm) = sess.take_session_startup_prewarm().await {
        startup_prewarm.abort().await;
    }
    if let Some(startup_transport) = sess.take_session_startup_transport().await {
        startup_transport.abort().await;
    }
}

pub(in crate::session) async fn shutdown_unpublished_session(sess: &Arc<Session>) {
    cancel_startup_work(sess).await;
    sess.services.turn_environments.shutdown();
    // Independent services drain concurrently: a blocked snapshot write must
    // not keep a speculative socket, code-mode lease or MCP client alive.
    let (_, processes, code_mode, _) = tokio::join!(
        sess.services.turn_environments.finish_shutdown(),
        sess.services.unified_exec_manager.terminate_all_processes(),
        sess.services.code_mode_service.shutdown(),
        sess.services.shutdown_mcp_managers(),
    );
    if let Err(error) = processes {
        warn!(target: "codex_core::session::handlers", %error, "unpublished process cleanup remains unconfirmed");
    }
    if let Err(error) = code_mode {
        warn!(target: "codex_core::session::handlers", %error, "failed to close unpublished code-mode session");
    }
}

/// Handoff from the bounded runtime observer to the retained persistence owner.
pub(super) struct RuntimeShutdown {
    pub(super) error: Option<CodexErr>,
    observation: crate::session::ShutdownObservation,
    abort: Result<Option<tokio::task::JoinHandle<()>>, String>,
    services: ShutdownServicesObservation,
    snapshot_pending: bool,
    terminal_pending: bool,
    tool_history_flush_timed_out: bool,
}

struct ShutdownServices {
    processes: Result<(), String>,
    code_mode: Result<(), String>,
}

enum ShutdownServicesObservation {
    Complete(Result<ShutdownServices, String>),
    Pending(tokio::task::JoinHandle<ShutdownServices>),
}

const TERMINAL_SHUTDOWN_PENDING: &str =
    "turn finalization did not complete before the shutdown deadline; accepted history writes remain owned, but durability is unconfirmed";
const PERSISTENCE_SHUTDOWN_PENDING: &str =
    "thread persistence shutdown remains owned and pending; durability is unconfirmed";

pub(super) async fn shutdown_session_runtime(sess: &Arc<Session>) -> RuntimeShutdown {
    sess.services.model_client.retire_transport_cache();
    let terminal_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let admission_incomplete = tokio::time::timeout_at(terminal_deadline, sess.begin_shutdown())
        .await
        .is_err();
    sess.startup_cancellation.cancel();
    let startup = sess.persistence_tasks.spawn({
        let sess = Arc::clone(sess);
        async move { cancel_startup_work(&sess).await }
    });
    // The abort waiter and finalizer keep their own session ownership when the
    // shutdown observation expires. Accepted writes must not be cancelled.
    let mut abort = sess.terminal_tasks.spawn({
        let sess = Arc::clone(sess);
        async move { sess.abort_all_tasks(TurnAbortReason::SessionShutdown).await }
    });
    let abort = match tokio::time::timeout_at(terminal_deadline, &mut abort).await {
        Ok(Ok(())) => Ok(None),
        Ok(Err(error)) => Err(format!("{ABORT_TASK_FAILED}: {error}")),
        Err(_) => Ok(Some(abort)),
    };
    sess.services.turn_environments.shutdown();
    sess.terminal_tasks.close();
    let terminal_incomplete = tokio::time::timeout_at(terminal_deadline, async {
        sess.terminal_tasks.wait().await;
        sess.wait_for_ordered_history_commits().await;
    })
    .await
    .is_err();
    let terminal_pending =
        admission_incomplete || matches!(&abort, Ok(Some(_))) || terminal_incomplete;
    if terminal_pending {
        warn!(target: "codex_core::session::handlers", "timed out waiting for turn terminal finalization during session shutdown");
    }
    // Match unpublished cleanup only after the admission/producer barrier has
    // actually drained. On uncertain finalization retain the conservative order.
    let conservative_order = terminal_pending || abort.is_err();
    let mut snapshot_pending = if conservative_order {
        tokio::time::timeout_at(
            terminal_deadline,
            sess.services.turn_environments.finish_shutdown(),
        )
        .await
        .is_err()
    } else {
        false
    };
    // Keep ownership of non-cancellation-safe shutdown operations after the
    // observer's deadline. Retirement joins this exact task before proceeding.
    let mut services = sess.persistence_tasks.spawn({
        let sess = Arc::clone(sess);
        async move {
            let mcp_shutdown = async {
                // Managers are the startup work's dependency; the command and
                // code-mode shutdowns do not need to wait for startup cleanup.
                let startup_result = startup.await;
                sess.services.shutdown_mcp_managers().await;
                startup_result
            };
            let (processes, code_mode, startup_result) = if conservative_order {
                let processes = sess.services.unified_exec_manager.terminate_all_processes().await;
                let code_mode = sess.services.code_mode_service.shutdown().await;
                (processes, code_mode, mcp_shutdown.await)
            } else {
                tokio::join!(
                    sess.services.unified_exec_manager.terminate_all_processes(),
                    sess.services.code_mode_service.shutdown(),
                    mcp_shutdown,
                )
            };
            let code_mode = code_mode.map_err(|error| format!("failed to shutdown code mode session: {error}"));
            let code_mode = match (startup_result, code_mode) {
                (Ok(()), result) => result,
                (Err(error), Ok(())) => Err(format!("startup cleanup task failed: {error}")),
                (Err(error), Err(code_mode)) => Err(format!("startup cleanup task failed: {error}; {code_mode}")),
            };
            ShutdownServices { processes, code_mode }
        }
    });
    let service_observation = tokio::time::timeout_at(terminal_deadline, &mut services);
    let observed = if conservative_order {
        service_observation.await
    } else {
        let (observed, snapshot) = tokio::join!(
            service_observation,
            tokio::time::timeout_at(terminal_deadline, sess.services.turn_environments.finish_shutdown()),
        );
        snapshot_pending = snapshot.is_err();
        observed
    };
    let services = match observed {
        Ok(result) => ShutdownServicesObservation::Complete(
            result.map_err(|error| format!("{CLEANUP_TASK_FAILED}: {error}")),
        ),
        Err(_) => ShutdownServicesObservation::Pending(services),
    };
    if snapshot_pending {
        warn!(target: "codex_core::session::handlers", "timed out waiting for remote snapshot cleanup during session shutdown");
    }
    // Accepted cleanup can remain owned and pending; do not turn that into a
    // confirmed shutdown merely because the final checkpoint can be flushed.
    let tool_history_flush = tokio::time::timeout(
        TOOL_HISTORY_SHUTDOWN_FLUSH_TIMEOUT,
        sess.flush_tool_history_persistence(),
    )
    .await;
    let tool_history_flush_timed_out = tool_history_flush.is_err();
    let persistence_error = match tool_history_flush {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(error),
        Err(_) => Some(CodexErr::Fatal(
            "timed out flushing completed-tool history during shutdown; durability remains pending"
                .to_string(),
        )),
    };
    let mut failures = Vec::new();
    if let Err(error) = &abort {
        failures.push(error.clone());
    }
    let process_failure = match &services {
        ShutdownServicesObservation::Complete(Ok(cleanup)) => {
            failures.extend(cleanup.code_mode.as_ref().err().cloned());
            cleanup.processes.as_ref().err().cloned()
        }
        ShutdownServicesObservation::Complete(Err(error)) => {
            failures.push(error.clone());
            None
        }
        ShutdownServicesObservation::Pending(_) => None,
    };
    let observation = if !failures.is_empty() {
        crate::session::ShutdownObservation::Failed(failures.join("; "))
    } else if terminal_pending {
        crate::session::ShutdownObservation::Pending(TERMINAL_SHUTDOWN_PENDING)
    } else if process_failure.is_some() {
        crate::session::ShutdownObservation::Pending("initial process cleanup failed; the retained owner will retry")
    } else if matches!(&services, ShutdownServicesObservation::Pending(_)) {
        crate::session::ShutdownObservation::Pending("runtime service cleanup remains owned and pending")
    } else if snapshot_pending {
        crate::session::ShutdownObservation::Pending("remote snapshot cleanup remains pending")
    } else if tool_history_flush_timed_out {
        crate::session::ShutdownObservation::Pending(PERSISTENCE_SHUTDOWN_PENDING)
    } else {
        crate::session::ShutdownObservation::Complete
    };
    let error = persistence_error.or_else(|| match &observation {
        crate::session::ShutdownObservation::Failed(error) => Some(CodexErr::Fatal(error.clone())),
        crate::session::ShutdownObservation::Pending(message) if terminal_pending => {
            Some(CodexErr::Fatal((*message).to_string()))
        }
        _ => process_failure.map(CodexErr::Fatal),
    });
    RuntimeShutdown {
        error,
        observation,
        abort,
        services,
        snapshot_pending,
        terminal_pending,
        tool_history_flush_timed_out,
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum PersistenceShutdownError {
    #[error("{0}")]
    Pending(&'static str),
    #[error("{0}")]
    Failed(String),
}

pub(super) async fn shutdown_thread_persistence(
    sess: &Arc<Session>,
    runtime: RuntimeShutdown,
) -> Result<(), PersistenceShutdownError> {
    let RuntimeShutdown {
        mut observation,
        abort,
        services,
        snapshot_pending,
        tool_history_flush_timed_out,
        ..
    } = runtime;
    let live_thread = sess.live_thread().clone();
    // Never close the writer underneath accepted commits. This owner must be
    // outside terminal_tasks: it waits for that tracker itself to drain.
    let owner = sess.persistence_tasks.spawn({
        let sess = Arc::clone(sess);
        async move {
            // The bounded runtime observer may have timed out acquiring the
            // admission gate. Join it here before the last producer drain.
            sess.begin_shutdown().await;
            // TaskTracker quiescence does not prove that the abort task ran
            // successfully. Join the exact handle left by the observer.
            let abort_result = match abort {
                Ok(Some(abort)) => abort.await.map_err(|error| {
                    format!("{ABORT_TASK_FAILED}: {error}")
                }),
                Ok(None) => Ok(()),
                Err(error) => Err(error),
            };
            if let Err(error) = abort_result {
                // We cannot prove the turn was stopped; do not close its writer.
                *sess.persistence_retirement_result.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Err(error.clone()));
                return Err(error);
            }
            sess.terminal_tasks.wait().await;
            sess.request_capture_tasks.close();
            sess.request_capture_tasks.wait().await;
            sess.wait_for_ordered_history_commits().await;
            let cleanup = match services {
                ShutdownServicesObservation::Complete(result) => result,
                ShutdownServicesObservation::Pending(task) => task
                    .await
                    .map_err(|error| format!("{CLEANUP_TASK_FAILED}: {error}")),
            };
            let runtime_failure = match cleanup {
                Ok(ShutdownServices { processes, code_mode }) => {
                    if let Err(error) = processes {
                        warn!(target: "codex_core::session::handlers", %error, "initial process cleanup failed; the retained owner will reconcile it");
                    }
                    code_mode.err()
                }
                Err(error) => Some(error),
            };
            let mut snapshot_pending = snapshot_pending;
            let mut background_append_result = None;
            let mut history_retired = false;
            let mut rollout_checkpointed = false;
            let mut rollout_materialized = false;
            let mut retry_delay = Duration::from_secs(1);
            loop {
                // A returned shutdown error is not process-tree confirmation.
                // Keep the writer and resource locks fenced while the same
                // retained process owners reconcile a failed termination.
                if let Err(error) = sess.services.unified_exec_manager.terminate_all_processes().await {
                    warn!(target: "codex_core::session::handlers", %error, "owned process cleanup remains unconfirmed; retaining thread persistence");
                    tokio::time::sleep(retry_delay).await;
                    retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
                    continue;
                }
                if snapshot_pending {
                    sess.services.turn_environments.finish_shutdown().await;
                    snapshot_pending = false;
                }
                // A native cleanup receipt says nothing about the canonical
                // command End. Wait for the ordered append, not the shared tool
                // completion memo or either live event send.
                if background_append_result.is_none() {
                    background_append_result = Some(
                        sess.services.unified_exec_manager.wait_for_background_terminal_appends().await,
                    );
                }
                // Do not close the thread writer while a retryable history
                // checkpoint can still require its durable rollout barrier.
                let history = if history_retired {
                    Ok(())
                } else {
                    sess.tool_history_persistence.shutdown().await
                        .map_err(|error| format!("{HISTORY_CHECKPOINT_FAILED}: {error}"))
                };
                history_retired = history.is_ok();
                let writer_retirement = async {
                    history?;
                    let thread = &live_thread;
                    if !rollout_materialized
                        && sess.materialize_rollout_on_shutdown.load(std::sync::atomic::Ordering::Acquire)
                    {
                        sess.try_ensure_rollout_materialized().await
                            .map_err(|error| format!("failed to materialize rollout on agent shutdown: {error}"))?;
                        rollout_materialized = true;
                    }
                    if !rollout_checkpointed
                        && matches!(background_append_result.as_ref(), Some(Ok(())))
                    {
                        // The canonical append acknowledges acceptance, not stable
                        // storage. Flush it before retiring the real writer.
                        sess.flush_rollout_with_durability(/*durable*/ true).await
                            .map_err(|error| format!("final rollout checkpoint failed: {error}"))?;
                        rollout_checkpointed = true;
                    }
                    thread.shutdown().await.map_err(|error| error.to_string())
                }.await;
                if writer_retirement.is_ok() {
                    let storage_ownership = sess._storage_ownership.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner).take();
                    drop(storage_ownership);
                }
                let append_result = background_append_result.as_ref()
                    .unwrap_or_else(|| unreachable!("background terminal append wait precedes writer retirement"));
                let is_retired = writer_retirement.is_ok();
                let result = match (append_result, writer_retirement) {
                    (Err(append), Err(writer)) => Err(format!("{append}; {writer}")),
                    (Err(append), Ok(())) => Err(append.clone()),
                    (Ok(()), result) => result,
                };
                if is_retired {
                    // Writer shutdown cannot recover a missing append or
                    // erase a genuine runtime cleanup failure.
                    let result = match (result, runtime_failure.as_ref()) {
                        (Ok(()), Some(error)) => Err(error.clone()),
                        (Err(error), Some(runtime)) => Err(format!("{runtime}; {error}")),
                        (result, None) => result,
                    };
                    let result = if result.is_ok() {
                        match sess.rollout_durability_error.lock().await.as_ref() {
                            Some(error) => Err(format!("{PERSISTENCE_UNCONFIRMED}: {error}")),
                            None => Ok(()),
                        }
                    } else {
                        result
                    };
                    if result.is_ok() {
                        // Only a positive producer/append/writer receipt releases
                        // the generation's session resource locks.
                        sess.services.agent_control.registry().resource_locks.release_session(&sess);
                    }
                    *sess.persistence_retirement_result.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result.clone());
                    return result;
                }
                *sess.persistence_retirement_result.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result.clone());
                if let Err(error) = result {
                    warn!(target: "codex_core::session::handlers", %error, "owned thread persistence shutdown failed; retaining ownership for retry");
                }
                tokio::time::sleep(retry_delay).await;
                retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
            }
        }
    });
    sess.persistence_tasks.close();
    // Retirement queues behind a history flush that already timed out; waiting
    // on that same stalled writer again only delays the pending report. The
    // owner keeps running either way and drain waiters still observe it.
    let store_observation = |observation| {
        *sess.shutdown_observation.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(observation);
    };
    // Preserve the handoff before later event delivery, even if the session
    // loop fails after the retained owner starts.
    store_observation(observation.clone());
    let timeout = if tool_history_flush_timed_out {
        Duration::ZERO
    } else {
        TOOL_HISTORY_SHUTDOWN_FLUSH_TIMEOUT
    };
    let result = match tokio::time::timeout(timeout, owner).await {
        Ok(Ok(result)) => result.map_err(PersistenceShutdownError::Failed),
        Ok(Err(error)) => {
            let error = format!("thread persistence shutdown owner failed: {error}");
            observation = crate::session::ShutdownObservation::Failed(error.clone());
            Err(PersistenceShutdownError::Failed(error))
        }
        Err(_) => {
            if matches!(observation, crate::session::ShutdownObservation::Complete) {
                observation = crate::session::ShutdownObservation::Pending(PERSISTENCE_SHUTDOWN_PENDING);
            }
            Err(PersistenceShutdownError::Pending(PERSISTENCE_SHUTDOWN_PENDING))
        }
    };
    store_observation(observation);
    result
}

pub async fn shutdown(sess: &Arc<Session>, sub_id: String) -> bool {
    let runtime = shutdown_session_runtime(sess).await;
    finish_shutdown(sess, sub_id, runtime).await
}

pub(super) async fn finish_shutdown(sess: &Arc<Session>, sub_id: String, mut runtime: RuntimeShutdown) -> bool {
    if let Some(error) = runtime.error.take() {
        // A timed-out terminal producer or history checkpoint may still own
        // the rollout append lock. Do not re-enter it before the handoff.
        sess.send_event_raw_with_persistence(
            Event {
                id: sub_id.clone(),
                msg: EventMsg::Error(error.to_error_event(/*message_prefix*/ None)),
            },
            !runtime.terminal_pending
                && !runtime.tool_history_flush_timed_out
                // The final submission drain can register late queued aborts.
                && sess.terminal_tasks.is_empty(),
        )
        .await;
    }
    info!(target: "codex_core::session::handlers", "Shutting down Codex instance");
    let turn_count = {
        let state = sess.state.lock().await;
        state
            .history
            .raw_items()
            .iter()
            .filter(|item| is_user_turn_boundary(item))
            .count()
    };
    sess.services.session_telemetry.counter(
        "codex.conversation.turn.count",
        i64::try_from(turn_count).unwrap_or(0),
        &[],
    );

    // Gracefully flush and shutdown thread persistence on session end so later
    // durable-state reads do not race with the background writer.
    if let Err(outcome) = shutdown_thread_persistence(sess, runtime).await {
        warn!(target: "codex_core::session::handlers", thread_id = %sess.thread_id, %sub_id, %outcome, "thread persistence shutdown unconfirmed");
        let msg = match outcome {
            PersistenceShutdownError::Pending(message) => EventMsg::Warning(WarningEvent {
                message: message.to_string(),
            }),
            PersistenceShutdownError::Failed(error) => EventMsg::Error(ErrorEvent {
                message: format!("Failed to confirm thread persistence shutdown: {error}"),
                codex_error_info: Some(CodexErrorInfo::Other),
            }),
        };
        // Like ShutdownComplete, this is a live observation. A diagnostic
        // append here could block behind the timed-out writer or land after
        // its final durable checkpoint.
        sess.deliver_event_raw(Event { id: sub_id.clone(), msg }).await;
    }

    let event = Event {
        id: sub_id,
        msg: EventMsg::ShutdownComplete,
    };
    sess.deliver_event_raw(event).await;
    true
}

pub(in crate::session) const TOOL_HISTORY_SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
