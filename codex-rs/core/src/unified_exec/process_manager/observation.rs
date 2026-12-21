use codex_protocol::protocol::NextSampleBlockReason;
use codex_protocol::protocol::ToolLifecycleTimerWait;
use codex_protocol::protocol::ToolLifecycleWakeReason;
use crate::tools::tool_dispatch_trace::active_tool_dispatch_timing;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::process::OutputBuffer;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use super::CollectedOutput;
use super::INITIAL_OUTPUT_QUIET_PERIOD;
use super::OUTPUT_FINALIZATION_RESERVE;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

impl UnifiedExecProcessManager {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn collect_output_until_deadline_with_quiet_yield(
        output_buffer: &OutputBuffer,
        output_notify: &Arc<Notify>,
        output_closed: &Arc<AtomicBool>,
        output_closed_notify: &Arc<Notify>,
        cancellation_token: &CancellationToken,
        mut pause_state: Option<watch::Receiver<bool>>,
        mut deadline: Instant,
        hard_deadline: Option<Instant>,
        finalization_bound: Option<Instant>,
        quiet_period: Option<Duration>,
        mut cold_start_allowance: Duration,
        handoff: &mut Option<std::pin::Pin<Box<tokio::sync::futures::OwnedNotified>>>,
        turn_handoff: Option<&CancellationToken>,
    ) -> CollectedOutput {
        // Draining frees producer capacity, so the entire collection window needs
        // its own bound. Raw output is still captured by the process artifact writer.
        let tool_dispatch_timing = active_tool_dispatch_timing();
        let mut wait_attempt = 0_u32;
        let mut exit_signal_received = cancellation_token.is_cancelled();
        let mut post_exit_deadline: Option<Instant> = None;
        // Silence alone is not progress. Honor the requested deadline until
        // meaningful output starts the shorter quiet-period deadline.
        let mut early_yield_deadline = None;
        // Newest output, which shows a cold shell is past startup.
        let mut last_output_at: Option<Instant> = None;
        // A yielded cell can still be observing a process when the turn
        // closes. Use the ordinary handoff drain and acknowledgment below:
        // the dispatch commit must finish, but need not wait for process exit.
        let yield_observation = async {
            tokio::select! {
                _ = Self::wait_for_interaction(handoff) => {},
                _ = crate::unified_exec::wait_for_turn_handoff(turn_handoff) => {},
            }
        };
        tokio::pin!(yield_observation);
        let wake_reason = loop {
            tokio::select! {
                biased;
                _ = &mut yield_observation => break ToolLifecycleWakeReason::Retry,
                _ = async {
                    match hard_deadline {
                        Some(bound) => tokio::time::sleep_until(bound).await,
                        None => std::future::pending::<()>().await,
                    }
                } => break ToolLifecycleWakeReason::Timeout,
                _ = Self::extend_deadlines_while_paused(
                    &mut pause_state,
                    &mut deadline,
                    &mut post_exit_deadline,
                    &mut early_yield_deadline,
                ) => {}
            }
            if let Some(bound) = hard_deadline {
                deadline = deadline.min(bound);
            }
            // Register before inspecting the buffer. `notify_waiters` does not
            // retain a permit, so registering after an empty drain would leave
            // a race where output can arrive between the drain and the first
            // poll of `notified()`, stranding an owner-held wait until its
            // deadline.
            let output_notified = output_notify.notified();
            tokio::pin!(output_notified);
            output_notified.as_mut().enable();
            let closed = output_closed_notify.notified();
            tokio::pin!(closed);
            closed.as_mut().enable();
            let (output_arrived, meaningful_output_arrived, output_was_closed) = {
                let buffer_bound = deadline + cold_start_allowance;
                let buffer_bound = hard_deadline.map_or(buffer_bound, |bound| buffer_bound.min(bound));
                let Ok(mut guard) = tokio::time::timeout_at(buffer_bound, output_buffer.lock()).await
                else {
                    break ToolLifecycleWakeReason::Timeout;
                };
                // Observe closure before the drain under the producer's buffer
                // lock. If it is closed, this drain includes every final byte.
                let closed = output_closed.load(Ordering::Acquire);
                // A cancelled observation can leave its unacknowledged report
                // here after consuming the producer notification. Count that
                // progress once, not on every loop before acknowledgement.
                let resumed = quiet_period.is_some()
                    && last_output_at.is_none()
                    && guard.pending_output().is_some_and(|report| report.has_meaningful_output());
                let arrived = resumed || guard.has_uncollected_output();
                let meaningful = guard.collect_pending_output() || resumed;
                (arrived, meaningful && quiet_period.is_some(), closed)
            };
            if output_arrived {
                last_output_at = Some(Instant::now());
            }

            if !output_arrived {
                exit_signal_received |= cancellation_token.is_cancelled();
                if exit_signal_received && output_was_closed {
                    break ToolLifecycleWakeReason::Completed;
                }
                let effective_deadline = if exit_signal_received {
                    deadline
                } else {
                    early_yield_deadline
                        .map(|early_deadline| early_deadline.min(deadline))
                        .unwrap_or(deadline)
                };
                let remaining = effective_deadline.saturating_duration_since(Instant::now());
                if remaining == Duration::ZERO {
                    if effective_deadline >= deadline
                        && !exit_signal_received
                        && let Some(step) = Self::cold_start_extension(
                            cold_start_allowance,
                            last_output_at,
                            deadline,
                            hard_deadline,
                        )
                    {
                        deadline += step;
                        cold_start_allowance -= step;
                        continue;
                    }
                    break if effective_deadline < deadline {
                        ToolLifecycleWakeReason::Completed
                    } else {
                        ToolLifecycleWakeReason::Timeout
                    };
                }

                if exit_signal_received {
                    let now = Instant::now();
                    let close_wait_deadline = *post_exit_deadline.get_or_insert_with(|| {
                        let period = quiet_period.unwrap_or(INITIAL_OUTPUT_QUIET_PERIOD);
                        (now + period).min(deadline)
                    });
                    let close_wait_remaining = close_wait_deadline.saturating_duration_since(now);
                    if close_wait_remaining == Duration::ZERO {
                        break ToolLifecycleWakeReason::Timeout;
                    }
                    if wait_attempt > 0
                        && let Some(timing) = tool_dispatch_timing.as_ref()
                    {
                        // Re-entering an output wait does not retry the command.
                        timing.increment_reentry_count();
                    }
                    wait_attempt = wait_attempt.saturating_add(1);
                    let requested_timeout_ms =
                        u64::try_from(close_wait_remaining.as_millis()).unwrap_or(u64::MAX);
                    let lifecycle_deadline_at_ms = tool_dispatch_timing
                        .as_ref()
                        .and_then(|timing| timing.turn_timing_state())
                        .and_then(|timing| {
                            timing.observe_process_wait_before(
                                close_wait_deadline.into_std(),
                                NextSampleBlockReason::WaitingForProcessCleanup,
                            )
                        });
                    let wake_reason = tokio::select! {
                        _ = &mut yield_observation => break ToolLifecycleWakeReason::Retry,
                        _ = &mut output_notified => ToolLifecycleWakeReason::Completed,
                        _ = &mut closed => ToolLifecycleWakeReason::Completed,
                        _ = tokio::time::sleep_until(close_wait_deadline) => ToolLifecycleWakeReason::Timeout,
                        _ = Self::wait_for_pause_change(&mut pause_state) => ToolLifecycleWakeReason::Retry,
                    };
                    if let Some(timing) = tool_dispatch_timing.as_ref() {
                        timing.record_timer_wait(ToolLifecycleTimerWait {
                            wait_kind: "post_exit_output_drain".to_string(),
                            requested_timeout_ms: Some(requested_timeout_ms),
                            effective_timeout_ms: Some(requested_timeout_ms),
                            deadline_at_ms: lifecycle_deadline_at_ms,
                            wake_reason,
                            sequence: 0,
                        });
                    }
                    if wake_reason == ToolLifecycleWakeReason::Timeout {
                        break wake_reason;
                    }
                    continue;
                }

                let exit_notified = cancellation_token.cancelled();
                tokio::pin!(exit_notified);
                if wait_attempt > 0
                    && let Some(timing) = tool_dispatch_timing.as_ref()
                {
                    timing.increment_reentry_count();
                }
                wait_attempt = wait_attempt.saturating_add(1);
                let requested_timeout_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
                let lifecycle_deadline_at_ms = tool_dispatch_timing
                    .as_ref()
                    .and_then(|timing| timing.turn_timing_state())
                    .and_then(|timing| {
                        timing.observe_process_wait_before(
                            effective_deadline.into_std(),
                            NextSampleBlockReason::WaitingForTool,
                        )
                    });
                let wake_reason = tokio::select! {
                    _ = &mut yield_observation => break ToolLifecycleWakeReason::Retry,
                    _ = &mut output_notified => ToolLifecycleWakeReason::Completed,
                    _ = &mut exit_notified => {
                        exit_signal_received = true;
                        ToolLifecycleWakeReason::Completed
                    },
                    _ = tokio::time::sleep_until(effective_deadline) => ToolLifecycleWakeReason::Timeout,
                    _ = Self::wait_for_pause_change(&mut pause_state) => ToolLifecycleWakeReason::Retry,
                };
                if let Some(timing) = tool_dispatch_timing.as_ref() {
                    timing.record_timer_wait(ToolLifecycleTimerWait {
                        wait_kind: "owner_output_wait".to_string(),
                        requested_timeout_ms: Some(requested_timeout_ms),
                        effective_timeout_ms: Some(requested_timeout_ms),
                        deadline_at_ms: lifecycle_deadline_at_ms,
                        wake_reason,
                        sequence: 0,
                    });
                }
                if wake_reason == ToolLifecycleWakeReason::Timeout {
                    if effective_deadline >= deadline
                        && !exit_signal_received
                        && let Some(step) = Self::cold_start_extension(
                            cold_start_allowance,
                            last_output_at,
                            deadline,
                            hard_deadline,
                        )
                    {
                        deadline += step;
                        cold_start_allowance -= step;
                        continue;
                    }
                    break if effective_deadline < deadline {
                        ToolLifecycleWakeReason::Completed
                    } else {
                        wake_reason
                    };
                }
                continue;
            }

            if meaningful_output_arrived {
                let quiet_deadline = Instant::now() + quiet_period.unwrap_or_default();
                // A quiet period may outlast the requested deadline within a
                // cold start's allowance; the deadline itself extends to meet it.
                early_yield_deadline =
                    Some(quiet_deadline.min(deadline + cold_start_allowance));
            }

            exit_signal_received |= cancellation_token.is_cancelled();
            if exit_signal_received && output_arrived {
                // Pipe closure can lag process exit on Windows. Give each
                // post-exit output burst one quiet period, rather than falling
                // back to the caller's full initial yield deadline.
                post_exit_deadline = None;
            }
            let effective_deadline = if exit_signal_received {
                deadline
            } else {
                early_yield_deadline
                    .map(|early_deadline| early_deadline.min(deadline))
                    .unwrap_or(deadline)
            };
            if Instant::now() >= effective_deadline {
                if effective_deadline >= deadline
                    && !exit_signal_received
                    && let Some(step) = Self::cold_start_extension(
                        cold_start_allowance,
                        last_output_at,
                        deadline,
                        hard_deadline,
                    )
                {
                    deadline += step;
                    cold_start_allowance -= step;
                    continue;
                }
                break if effective_deadline < deadline {
                    ToolLifecycleWakeReason::Completed
                } else {
                    ToolLifecycleWakeReason::Timeout
                };
            }
        };

        let finalization_deadline = deadline + cold_start_allowance + OUTPUT_FINALIZATION_RESERVE;
        let finalization_deadline =
            finalization_bound.map_or(finalization_deadline, |bound| finalization_deadline.min(bound));
        let Ok(mut guard) = tokio::time::timeout_at(
            finalization_deadline - OUTPUT_FINALIZATION_RESERVE / 2,
            output_buffer.lock(),
        ).await else {
            // No output cursor advances without a projected result. Pending
            // bytes (including a partially collected report) remain pollable.
            return CollectedOutput {
                bytes: Vec::new(),
                stream_ranges: None,
                ranges: None,
                collector_complete: None,
                wake_reason,
                finalization_deadline,
                observed: false,
            };
        };
        // A handoff can win the select before the ordinary output drain. Include
        // its diagnostic and any bytes already committed by the producer.
        guard.collect_pending_output();
        let (output, ranges) =
            guard.projected_pending_output(output_closed.load(Ordering::Acquire));
        CollectedOutput {
            bytes: output,
            stream_ranges: guard.pending_stream_ranges(),
            ranges,
            collector_complete: guard.pending_output().map(|report| report.output_is_exact()),
            wake_reason,
            finalization_deadline,
            observed: true,
        }
    }

    /// Windows cold-start protection for the first command in the session:
    /// how much of the unspent allowance to wait now that the requested
    /// `deadline` has passed with the process alive. A shell that has shown no
    /// output may still be starting, so it keeps the whole allowance. Output
    /// still arriving within one quiet period may be about to end (shell exit
    /// follows its last output), so wait out that period. A process that
    /// printed and went quiet has proven the shell is up and yields now.
    fn cold_start_extension(
        allowance: Duration,
        last_output_at: Option<Instant>,
        deadline: Instant,
        hard_deadline: Option<Instant>,
    ) -> Option<Duration> {
        if allowance.is_zero() || hard_deadline.is_some_and(|bound| deadline >= bound) {
            return None;
        }
        match last_output_at {
            None => Some(allowance),
            Some(last_output_at) => (last_output_at + INITIAL_OUTPUT_QUIET_PERIOD)
                .checked_duration_since(deadline)
                .filter(|wait| !wait.is_zero())
                .map(|wait| wait.min(allowance)),
        }
    }

    async fn wait_for_interaction(
        handoff: &mut Option<std::pin::Pin<Box<tokio::sync::futures::OwnedNotified>>>,
    ) {
        if let Some(notified) = handoff.as_mut() {
            notified.await;
        } else {
            std::future::pending::<()>().await;
        }
    }

    async fn extend_deadlines_while_paused(
        pause_state: &mut Option<watch::Receiver<bool>>,
        deadline: &mut Instant,
        post_exit_deadline: &mut Option<Instant>,
        early_yield_deadline: &mut Option<Instant>,
    ) {
        let Some(receiver) = pause_state.as_mut() else {
            return;
        };
        if !*receiver.borrow_and_update() {
            return;
        }

        let paused_at = Instant::now();
        while *receiver.borrow_and_update() {
            if receiver.changed().await.is_err() {
                *pause_state = None;
                break;
            }
        }

        let paused_for = paused_at.elapsed();
        *deadline += paused_for;
        if let Some(post_exit_deadline) = post_exit_deadline.as_mut() {
            *post_exit_deadline += paused_for;
        }
        if let Some(early_yield_deadline) = early_yield_deadline.as_mut() {
            *early_yield_deadline += paused_for;
        }
    }

    async fn wait_for_pause_change(pause_state: &mut Option<watch::Receiver<bool>>) {
        if let Some(receiver) = pause_state.as_mut() {
            if receiver.changed().await.is_ok() {
                return;
            }
            // A closed watch is permanently ready. Stop observing it so output
            // and the existing deadline can wake this wait without a busy loop.
            *pause_state = None;
        }
        std::future::pending::<()>().await;
    }
}
