//! Running one exec_command call from launch to its first response.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::session::session::Session;
use crate::tools::context::ExecCommandToolOutput;
use crate::tools::context::ToolCallSource;
use crate::tools::events::CommandEvents;
use crate::tools::events::ToolEventCtx;

use crate::tools::tool_dispatch_trace::active_tool_dispatch_timing;
use crate::tools::tool_dispatch_trace::mark_exec_process_exited;
use crate::unified_exec::ExecCommandRequest;
use crate::unified_exec::ProcessEntry;
use crate::unified_exec::ProcessIdReservation;
use crate::unified_exec::UnifiedExecContext;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::async_watcher::start_streaming_output;
use crate::unified_exec::clamp_initial_yield_time;
use crate::unified_exec::cold_start_yield_allowance;
use crate::unified_exec::process::OutputHandles;
use crate::unified_exec::process::UnifiedExecProcess;
pub(crate) use codex_code_mode::command_outcome::NESTED_POLL_MARGIN;
use codex_code_mode::command_outcome::OUTPUT_FINALIZATION_RESERVE;
use codex_protocol::protocol::ToolLifecycleWakeReason;

use codex_utils_output_truncation::approx_token_count;
use codex_utils_path_uri::PathUri;

pub(crate) mod build_seeding;
pub(crate) mod checkout_build;
mod cleanup;
pub(crate) use cleanup::UNPUBLISHED_ACCOUNTING_FAILED;
pub(crate) use cleanup::ProcessTerminationError;
mod completion;
mod deadlines;
mod environment;
mod failure;
pub(crate) mod interaction;
mod launch;
mod launch_approval;
mod observation;
mod registration;
mod startup_cleanup;
mod startup_delivery;
mod terminal_append;

use startup_delivery::start_direct_completion;
use startup_delivery::wait_for_direct_completion;

use crate::unified_exec::process_manager::startup_cleanup::cleanup_pending_process_registration;
use crate::unified_exec::process_manager::startup_cleanup::enqueue_pending_process_cleanup;
use crate::unified_exec::process_manager::startup_cleanup::run_pending_process_cleanup;
use completion::finish_exited_process_result;
use completion::process_response;
pub(crate) use deadlines::BoundedWait;
pub(crate) use deadlines::bounded_wait;
pub(crate) use deadlines::nested_poll_bound;
pub(super) use cleanup::PendingProcessCleanupOwners;
pub(super) use cleanup::PendingProcessOwner;
pub(super) use registration::PendingProcessRegistration;
pub(super) use startup_cleanup::PendingProcessCleanup;
pub(super) use terminal_append::AppendFailureKind;
pub(super) use terminal_append::BackgroundAppendPending;
pub(super) use terminal_append::BackgroundTerminalAppend;
pub(super) use terminal_append::TerminalAppendOwner;
use deadlines::failure_handback_bound;
use deadlines::output_observation_bound;
use failure::FailureOutputContext;
use registration::InitialExecCommandGuard;
use startup_cleanup::PendingProcessToTerminate;
use startup_delivery::PendingStartupCompletion;
use startup_delivery::StartupBegin;

const STARTUP_CLEANUP_PENDING: &str =
    "unified exec startup cleanup remains pending; do not rerun automatically";
const COMPLETION_BEING_RECORDED: &str =
    "Process exited; command completion is still being recorded. Do not rerun the command.";

const INITIAL_OUTPUT_QUIET_PERIOD: Duration = Duration::from_millis(250);

impl UnifiedExecProcessManager {
    pub(crate) async fn exec_command(
        &self,
        mut request: ExecCommandRequest,
        mut process_id_reservation: ProcessIdReservation,
        build: Option<checkout_build::Launch>,
        context: &UnifiedExecContext,
        cancellation_token: &CancellationToken,
    ) -> Result<ExecCommandToolOutput, UnifiedExecError> {
        debug_assert_eq!(request.process_id, process_id_reservation.process_id());
        let mut registration = PendingProcessRegistration::new(
            Arc::clone(&self.process_store),
            context,
            request.attempt_key.clone(),
            request.process_id,
        );
        // Transfer the existing reservation to provisional custody before the
        // first await. Cleanup, commit, or a confirmed exit now releases it.
        process_id_reservation.transfer_to_store();
        let request_started_at = Instant::now();
        let mut cancelled = false;
        let launch = registration.pending_spawns();
        let mut result = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => {
                cancelled = true;
                if !launch.launch_attempted() {
                    // The launch owner never reached its spawn boundary, so
                    // this request ran nothing. Say so instead of the generic
                    // failure, whose unknown effects refuse an unchanged reissue.
                    Err(UnifiedExecError::CancelledBeforeLaunch)
                } else {
                    Err(UnifiedExecError::process_failed(
                        "unified exec cancelled".to_string(),
                    ))
                }
            }
            result = self.exec_command_inner(
                &mut request,
                &mut process_id_reservation,
                build,
                context,
                &mut registration,
            ) => result,
        };
        let failure_bound = failure_handback_bound(context.source.nested_deadline());
        let startup_delivery_pending = registration
            .pending_startup_completion
            .as_ref()
            .is_some_and(|startup| !matches!(startup.begin, StartupBegin::Accepted));
        // If delivery is still pending, Drop transfers the pending Begin,
        // unique End and cleanup without joining a backpressured live send.
        if !startup_delivery_pending
            && let Err(error) = &result
            && let Some(startup) = registration.pending_startup_completion.take()
        {
            // Begin was accepted, but registration never assigned an exit
            // watcher. Hand its unique End and cleanup to the session tracker.
            let completion = start_direct_completion(
                &mut registration,
                context,
                &request,
                startup.cwd,
                false,
                Some(error.to_string()),
                startup.started_at.elapsed(),
                false,
            );
            if let Some(Err(persistence_error)) = wait_for_direct_completion(completion, failure_bound).await {
                result = Err(UnifiedExecError::process_failed(format!(
                    "{error}; failed to persist command completion: {persistence_error}"
                )));
            }
        } else if cancelled && registration.committed {
            if let Some(process) = registration.primary_process.as_ref() {
                result = Err(self
                    .fail_process_with_message(
                        request.process_id,
                        process,
                        "unified exec cancelled".into(),
                        FailureOutputContext::for_exec(context, &request),
                        Some(&context.session.terminal_tasks),
                        failure_bound,
                    )
                    .await);
                if process.has_exited() {
                    mark_exec_process_exited();
                }
            }
        } else if !startup_delivery_pending && !registration.committed {
            // No Begin obligation remains. If provisional shutdown or its
            // bookkeeping cannot finish soon, Drop hands it to its tracked owner.
            let cleanup = tokio::time::timeout_at(failure_bound, registration.cleanup()).await;
            let cleanup_error = match cleanup {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(format!("unified exec startup cleanup failed: {error}")),
                Err(_) => Some(STARTUP_CLEANUP_PENDING.into()),
            };
            if let Some(cleanup_error) = cleanup_error {
                match &mut result {
                    Err(UnifiedExecError::ToolHistoryPersistence { message, .. }) => {
                        message.push_str(&format!("; {cleanup_error}"));
                    }
                    _ => {
                        let message = result
                            .as_ref()
                            .err()
                            .map_or_else(|| cleanup_error.clone(), |error| format!("{error}; {cleanup_error}"));
                        result = Err(UnifiedExecError::process_failed(message));
                    }
                }
            }
            if cancelled
                && registration.primary_process.as_ref().is_some_and(|process| process.has_exited())
            {
                mark_exec_process_exited();
            }
        }
        let result = if startup_delivery_pending || result.is_ok() {
            result
        } else {
            finish_exited_process_result(
                registration.primary_process.as_ref(),
                result,
                Instant::now().saturating_duration_since(request_started_at),
                registration
                    .observation_deadline
                    .or_else(|| nested_poll_bound(context.source.nested_deadline())),
            )
            .await
            .0
        };
        tracing::info!(event.name = "codex.exec.handler_completed",
            operation = "exec_command", call_id = %context.call_id,
            handler_elapsed_ms = u64::try_from(request_started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
            success = result.is_ok(),
            "handler elapsed includes launch, observation and result finalization");
        result
    }

    async fn exec_command_inner(
        &self,
        request: &mut ExecCommandRequest,
        process_id_reservation: &mut ProcessIdReservation,
        build: Option<checkout_build::Launch>,
        context: &UnifiedExecContext,
        registration: &mut PendingProcessRegistration,
    ) -> Result<ExecCommandToolOutput, UnifiedExecError> {
        let cwd = request.cwd.clone();
        let hook_cwd = Some(cwd.clone());
        let mut tool_history_error = None;
        self.reserve_process_capacity(process_id_reservation)
            .await?;
        let executor_started_at = Instant::now();
        let tool_execution_timing_guard = context.turn.turn_timing_state.begin_tool_execution();
        let launch = self
            .open_session_after_approval(request, cwd.clone(), context, registration.pending_spawns())
            .await;

        let (process, search_scope) = launch?;
        let build = build.map(|build| build.started(&process));
        process.set_stdin_enabled(request.tty || request.pipe_stdin);
        process.set_checks(request.checks.clone());
        let _ = process.environment.set(request.turn_environment.clone());
        let mut stall_handoff = Some(Box::pin(process.interaction_requested().notified_owned()));
        if let Some(notified) = stall_handoff.as_mut() {
            notified.as_mut().enable();
        }
        process.start_stall_watchdog(request.stall_timeout_ms);
        registration.attach_process(Arc::clone(&process));
        let executor_was_ready = self.mark_executor_ready();

        let item = CommandEvents {
            ctx: ToolEventCtx {
                session: context.session.as_ref(),
                turn: context.turn.as_ref(),
                call_id: &context.call_id,
                turn_diff_tracker: context.tracker.as_ref(),
            },
            source: &context.source,
            execution_id: None,
            environment: Some(&request.turn_environment),
            command: &request.command_for_safety,
            cwd: &cwd,
            process_id: request.process_id,
        }
        .started_item();
        let (event, append) = context
            .session
            .prepare_unified_exec_command_start(&context.turn, item);
        // Install custody before the first await. Dropping this call can no
        // longer drop the exact ordered receipt, even before it is observed.
        let startup = registration.pending_startup_completion.insert(PendingStartupCompletion {
            begin: append.map_or(StartupBegin::LiveOnly, StartupBegin::Appending),
            event: Some(event),
            turn: Arc::clone(&context.turn),
            call_id: context.call_id.clone(),
            command: request.command_for_safety.clone(),
            cwd: cwd.clone(),
            started_at: Instant::now(),
            tty: request.tty,
            source: context.source.clone(),
            tracker: context.tracker.clone(),
            timing: active_tool_dispatch_timing(),
        });
        startup.deliver_begin(&context.session).await;
        if let StartupBegin::Unconfirmed { kind, message } = &startup.begin {
            let kind = *kind;
            let message = message.clone();
            let append = {
                let mut owners = registration
                    .cleanup_owners
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                registration.register_startup_append(&mut owners, &process)
            };
            append.settle(Some((kind, message.clone())));
            registration.pending_startup_completion = None;
            return Err(UnifiedExecError::process_failed(message));
        }
        let start = Instant::now();
        startup.started_at = start;
        start_streaming_output(&process, context)?;
        // Persist live sessions before the initial yield wait so handler cancellation cannot
        // orphan the process. Mutating sessions are explicitly terminated when their owning turn
        // reaches a terminal state; non-mutating sessions remain resumable across turns.
        let finalization_bound = nested_poll_bound(context.source.nested_deadline());
        let observation_bound = output_observation_bound(finalization_bound);
        // A nested direct return must have exact terminal custody already
        // available without a further poll. Otherwise retain the managed path.
        let nested_direct_output = observation_bound
            .filter(|bound| Instant::now() < *bound)
            .and_then(|_| process.try_terminal_output(request.tty));
        let process_started_alive = (!process.has_exited() && process.exit_code().is_none())
            || !process.output_is_closed()
            || process.shutdown_status().is_some()
            || (finalization_bound.is_some() && nested_direct_output.is_none());
        // Reserve output custody before publishing the handle. The registration
        // outlives this future, so cancellation handback still owns the cursor.
        // Queued writers can still wake the initial collector through handoff.
        if process_started_alive {
            registration.hold_initial_interaction(process.interaction_lock().lock_owned().await);
        }
        // A command's eligibility must not change when it yields. The receipt
        // and End event still need a real exit 1 and exact terminal evidence.
        let mut classified_search = request.attempt_key.search_no_match_eligible()
            || crate::tools::shell_output_summary::ends_with_native_search(&request.hook_command);
        if !classified_search && let Some(search) = request.ends_with_search.clone() {
            let _ = process.script_search.set(search);
            classified_search = true;
        }
        let _initial_exec_command_guard = if process_started_alive {
            let initial_exec_command_active = Arc::new(AtomicBool::new(true));
            registration.set_initial_exec_command_active(Arc::clone(&initial_exec_command_active));
            let initial_exec_command_guard = InitialExecCommandGuard {
                active: Arc::clone(&initial_exec_command_active),
            };
            let store_result = self
                .store_process(
                    Arc::clone(&process),
                    context,
                    &request.command_for_safety,
                    search_scope.clone(),
                    request.hook_command.clone(),
                    hook_cwd.clone(),
                    cwd.clone(),
                    start,
                    request.process_id,
                    process_id_reservation,
                    request.tty,
                    request.attempt_key.clone(),
                    request.managed_build_wait_key.take(),
                    build,
                    request.raw_output_artifact.clone(),
                    Arc::clone(&initial_exec_command_active),
                    registration,
                    classified_search,
                    process.is_check().then_some(executor_started_at),
                )
                .await;
            store_result?;
            Some(initial_exec_command_guard)
        } else {
            None
        };

        let yield_time_ms = clamp_initial_yield_time(request.yield_time_ms);
        let cold_start_allowance = cold_start_yield_allowance(yield_time_ms, executor_was_ready);
        // A launch that still needs a continuation was registered above, so
        // reaching the nested observation budget here cannot orphan it.
        // For the initial exec_command call, we both stream output to events
        // (via start_streaming_output above) and collect a snapshot here for
        // the tool response body.
        let OutputHandles {
            output_buffer,
            output_notify,
            output_closed,
            output_closed_notify,
            cancellation_token,
            ..
        } = process.output_handles();
        let deadline = start + Duration::from_millis(yield_time_ms);
        if process.shutdown_status() == Some(crate::tools::context::ExecShutdownStatus::ShutdownUncertain) {
            // Confirmation could fail before the initial handoff was armed.
            process.interaction_requested().notify_waiters();
        }
        // A burst from a noninteractive command is progress, not completion.
        // Keep its existing observation window attached across quiet periods;
        // interactive terminals still yield promptly when a prompt is ready.
        let quiet_period = request.tty.then_some(INITIAL_OUTPUT_QUIET_PERIOD);
        let collected = Self::collect_output_until_deadline_with_quiet_yield(
            &output_buffer,
            &output_notify,
            &output_closed,
            &output_closed_notify,
            &cancellation_token,
            Some(context.session.subscribe_elicitation_pause_state()),
            deadline,
            observation_bound,
            finalization_bound,
            quiet_period,
            cold_start_allowance,
            &mut stall_handoff,
            matches!(context.source, ToolCallSource::CodeMode { .. })
                .then(|| context.turn.tool_call_acceptance.process_handoff()),
        )
        .await;
        let deadline = collected.finalization_deadline;
        registration.observation_deadline = Some(deadline);
        let output_ranges = collected.ranges;
        let collector_complete = collected.collector_complete;
        let stream_ranges = collected.stream_ranges;
        let observed = collected.observed;
        let collected = collected.bytes;
        // Observer shutdown wakes the collector but is not an exit receipt.
        // The independent watcher records a later confirmed termination.
        if process.has_exited() {
            mark_exec_process_exited();
        }
        if !process_started_alive && process.is_check() {
            context
                .turn
                .turn_timing_state
                .record_validation_exit(
                    Some(&context.call_id),
                    executor_started_at.elapsed(),
                    process.exit_code(),
                );
        }
        drop(tool_execution_timing_guard);
        let wall_time = Instant::now().saturating_duration_since(start);

        let text = String::from_utf8_lossy(&collected).into_owned();
        let failure = process.failure_message();
        if process_started_alive && let Some(message) = failure.as_ref() {
            return Err(self
                .fail_process_with_message(
                    request.process_id,
                    &process,
                    message.clone(),
                    FailureOutputContext::for_exec(context, request),
                    Some(&context.session.terminal_tasks),
                    failure_handback_bound(context.source.nested_deadline()),
                )
                .await);
        }
        use crate::tools::command_execution::EndPublication;
        let mut end_publication = None;
        let process_id = request.process_id;
        let (response_process_id, exit_code, process_exited) = if process_started_alive {
            let (exit_code, exited) = self
                .refresh_process_state(process_id, &process)
                .await
                .observed_exit()
                .ok_or(UnifiedExecError::UnknownProcessId { process_id })?;
            (Some(process_id), exit_code, exited)
        } else {
            let exit_code = process.exit_code();
            let startup = registration
                .pending_startup_completion
                .take()
                .unwrap_or_else(|| unreachable!("a direct process still owns its accepted Begin"));
            let completion = start_direct_completion(
                registration,
                context,
                request,
                startup.cwd,
                failure.is_none() && classified_search,
                failure.clone(),
                wall_time,
                true,
            );
            match wait_for_direct_completion(completion, deadline).await {
                Some(Ok(publication)) => end_publication = Some(publication),
                Some(Err(error)) => tool_history_error = Some(error),
                None => end_publication = Some(EndPublication::Pending),
            }

            (None, exit_code, true)
        };

        let original_token_count = approx_token_count(&text);
        let stream_chunks = if !process_started_alive {
            if let Some((snapshot, _)) = &nested_direct_output {
                snapshot.stream_chunks(stream_ranges.as_ref())
            } else {
                tokio::time::timeout_at(deadline, process.stream_chunks(stream_ranges.as_ref(), request.tty))
                    .await
                    .ok()
                    .flatten()
            }
        } else {
            None
        };
        let process_output = if !process_started_alive {
            if let Some((snapshot, _)) = &nested_direct_output {
                Some(Arc::clone(snapshot))
            } else {
                tokio::time::timeout_at(deadline, process.snapshot_tool_output(request.tty))
                    .await
                    .ok()
            }
        } else {
            None
        };
        process.settle_search().await;
        // Observe the process before waiting for its artifact.
        let mut response = ExecCommandToolOutput {
            stream_chunks,
            process_output,
            error: failure.clone(),
            raw_output: collected,
            output_ranges,
            collector_complete,
            stream_ranges,
            process_id: response_process_id,
            original_token_count: Some(original_token_count),
            search_scope,
            hook_command: Some(request.hook_command.clone()),
            tool_cwd: hook_cwd,
            end_publication,
            ..process_response(
                &process,
                context.call_id.clone(),
                start.elapsed(),
                context.turn.model_info.truncation_policy.into(),
                request.max_output_tokens,
                exit_code,
                process_exited,
                classified_search,
            )
        };
        if end_publication == Some(EndPublication::Pending) {
            response.repair_notice = Some(match response.repair_notice.take() {
                Some(notice) => format!("{notice}\n{COMPLETION_BEING_RECORDED}"),
                None => COMPLETION_BEING_RECORDED.into(),
            });
        }
        response.session_capabilities =
            response_process_id.map(|_| process.session_capabilities(request.tty));
        response.raw_output_artifact = if let Some((_, artifact)) = nested_direct_output {
            artifact
        } else {
            let artifact_bound = if process_started_alive {
                deadline - OUTPUT_FINALIZATION_RESERVE / 2
            } else {
                deadline
            };
            tokio::time::timeout_at(artifact_bound, process.raw_output_artifact())
                .await
                .ok()
                .flatten()
                .or_else(|| process.try_raw_output_artifact())
        };

        if process_started_alive
            && let Some(finalized_artifact) = response.raw_output_artifact.clone()
        {
            let update = context
                .session
                .services
                .command_execution
                .update_running_artifact(process_id, process.incarnation(), finalized_artifact);
            let _ = tokio::time::timeout_at(deadline - OUTPUT_FINALIZATION_RESERVE / 2, update).await;
        }

        if let Some(error) = tool_history_error {
            return Err(UnifiedExecError::ToolHistoryPersistence {
                message: error,
                exit_code: response.exit_code,
                duration: response.wall_time,
                event_call_id: Some(response.event_call_id.clone()),
                output: Some(Box::new(response)),
            });
        }
        // Direct output has no store consumer or replay cursor. Return the
        // captured response even when its tracked End has not persisted yet.
        if !process_started_alive {
            return match failure {
                Some(message) => Err(UnifiedExecError::ProcessFailedWithOutput {
                    message,
                    output: Box::new(response),
                }),
                None => Ok(response),
            };
        }
        self.finish_and_acknowledge(
            &process, &output_buffer, request.tty, response, observed, start.elapsed(), deadline,
        ).await
    }

}
