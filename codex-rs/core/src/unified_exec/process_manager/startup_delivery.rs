use super::*;
use futures::FutureExt;
use crate::tools::tool_dispatch_trace::scope_tool_dispatch_timing;
use crate::unified_exec::command_end::emit_exec_end_for_unified_exec;
use crate::unified_exec::async_watcher::wait_for_process_output_drain;
use codex_protocol::protocol::ToolLifecycleTimerWait;
use codex_protocol::protocol::EventMsg;
use codex_utils_path_uri::PathUri;
use crate::session::turn_context::TurnContext;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolCallSource;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use super::terminal_append::AppendFailureKind;
use tokio::time::Duration;
use tokio::time::Instant;

impl PendingStartupCompletion {
    pub(super) async fn deliver_begin(&mut self, session: &Arc<Session>) {
        if let StartupBegin::Appending(append) = &mut self.begin {
            self.begin = match append.await {
                Ok(Ok(())) => StartupBegin::Persisted,
                Ok(Err(error)) => StartupBegin::Unconfirmed {
                    kind: AppendFailureKind::Failed,
                    message: format!("startup Begin rollout append failed: {error}"),
                },
                Err(error) => StartupBegin::Unconfirmed {
                    kind: AppendFailureKind::Unknown,
                    message: format!("startup Begin rollout append outcome is unknown: {error}"),
                },
            };
        }
        if matches!(self.begin, StartupBegin::LiveOnly | StartupBegin::Persisted)
            && let Some(event) = self.event.take()
        {
            let accepted = Arc::new(AtomicBool::new(matches!(self.begin, StartupBegin::Persisted)));
            let dispatch = {
                let session = Arc::clone(session);
                let turn = Arc::clone(&self.turn);
                let accepted = Arc::clone(&accepted);
                let timing = self.timing.clone();
                async move {
                    let emit = session.dispatch_unified_exec_command_start(&turn, event, || {
                        accepted.store(true, Ordering::Release);
                    });
                    match timing {
                        Some(timing) => scope_tool_dispatch_timing(timing, emit).await,
                        None => emit.await,
                    }
                }
            };
            // Poll the same live send after handback if cancellation
            // wins. Dropping the foreground borrow does not drop or replay it.
            self.begin = StartupBegin::Dispatching {
                dispatch: Box::pin(std::panic::AssertUnwindSafe(dispatch).catch_unwind()),
                accepted,
            };
        }
        if let StartupBegin::Dispatching { dispatch, accepted } = &mut self.begin {
            self.begin = match dispatch.as_mut().await {
                Ok(()) => StartupBegin::Accepted,
                Err(_) if accepted.load(Ordering::Acquire) => {
                    tracing::warn!(target: "codex_core::unified_exec::process_manager", "unified exec Begin dispatch panicked after acceptance");
                    StartupBegin::Accepted
                }
                Err(_) => StartupBegin::Unconfirmed {
                    kind: AppendFailureKind::Unknown,
                    message: "startup Begin dispatch panicked before its outcome was observed".into(),
                },
            };
        }
    }

    pub(super) async fn finish_abandoned(
        mut self,
        session: Arc<Session>,
        process: Arc<UnifiedExecProcess>,
        append: BackgroundTerminalAppend,
    ) {
        self.deliver_begin(&session).await;
        match self.begin {
            StartupBegin::Accepted => {}
            StartupBegin::Unconfirmed { kind, message } => {
                append.settle(Some((kind, message)));
                return;
            }
            StartupBegin::LiveOnly
            | StartupBegin::Appending(_)
            | StartupBegin::Persisted
            | StartupBegin::Dispatching { .. } => return,
        }
        let record_append = |receipt| append.record(receipt);
        let emit = emit_exec_end_for_unified_exec(
            session,
            self.turn,
            self.call_id,
            self.command,
            self.cwd,
            Some(append.process_id.to_string()),
            process.as_ref(),
            self.tty,
            false,
            Some("unified exec startup was abandoned before registration".to_string()),
            false,
            self.started_at.elapsed(),
            self.source,
            self.tracker,
            None,
            Some(&record_append),
        );
        // Preserve the original Begin's dispatch identity without taking on
        // the promoted watcher's command-execution ledger responsibilities.
        let result = match self.timing {
            Some(timing) => scope_tool_dispatch_timing(timing, emit).await,
            None => emit.await,
        };
        if let Err(error) = result {
            append.record_unknown(error.to_string());
        }
    }
}

// Keep a short command on the direct path: there is no live session to poll,
// but its already-accepted Begin still has exactly one End owner. Start that
// owner before waiting, so timing out cannot interrupt event persistence.
#[allow(clippy::too_many_arguments)]
pub(super) fn start_direct_completion(
    registration: &mut PendingProcessRegistration,
    context: &UnifiedExecContext,
    request: &ExecCommandRequest,
    cwd: PathUri,
    classified_search: bool,
    failure: Option<String>,
    wall_time: Duration,
    drain_relay: bool,
) -> tokio::sync::oneshot::Receiver<Result<crate::tools::command_execution::EndPublication, String>> {
    let process = registration
        .primary_process
        .as_ref()
        .unwrap_or_else(|| unreachable!("completion follows an attached process and accepted command Begin"))
        .clone();
    let cleanup = registration.retain_cleanup(failure.is_some());
    registration.committed = true;
    let cleanup = if failure.is_some() && !drain_relay {
        for pending in &cleanup.processes {
            if pending.requires_confirmed_termination {
                pending.process.request_cancellation();
            }
        }
        context.session.terminal_tasks.spawn(run_pending_process_cleanup(cleanup));
        None
    } else {
        Some(cleanup)
    };
    let session = Arc::clone(&context.session);
    let turn = Arc::clone(&context.turn);
    let call_id = context.call_id.clone();
    // An exited direct reply can beat the durable End when the relay drain
    // exceeds its deadline. Queue the observation before returning custody.
    if drain_relay && let Some(environment) = process.environment.get() {
        crate::tools::handlers::workspace::compilation::schedule(&turn, &session, &call_id, environment);
    }
    let command = request.command_for_safety.clone();
    let process_id = request.process_id.to_string();
    let tty = request.tty;
    let source = context.source.clone();
    let tracker = context.tracker.clone();
    let timing = active_tool_dispatch_timing();
    let (completed, completion) = tokio::sync::oneshot::channel();
    context.session.terminal_tasks.spawn(async move {
        if drain_relay {
            let started_at = Instant::now();
            wait_for_process_output_drain(&process.output_drained_token()).await;
            if let Some(timing) = timing.as_ref() {
                timing.record_timer_wait(ToolLifecycleTimerWait {
                    wait_kind: "initial_process_output_drain".to_string(),
                    effective_timeout_ms: Some(
                        u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
                    ),
                    wake_reason: ToolLifecycleWakeReason::Completed,
                    ..Default::default()
                });
            }
        }
        let publication = crate::tools::command_execution::EndAppendObservation::default();
        let record_append = |receipt| publication.record(&receipt);
        let emit = emit_exec_end_for_unified_exec(
            Arc::clone(&session),
            Arc::clone(&turn),
            call_id,
            command,
            cwd,
            Some(process_id),
            process.as_ref(),
            tty,
            classified_search,
            failure,
            false,
            wall_time,
            source,
            tracker,
            None,
            Some(&record_append),
        );
        // Preserve the accepted Begin's dispatch execution identity. Passing it
        // as a registered watcher execution id would incorrectly touch the ledger.
        let emitted = match timing {
            Some(timing) => scope_tool_dispatch_timing(timing, emit).await,
            None => emit.await,
        };
        let result = publication.settle(emitted);
        if let Err(Err(message)) = completed.send(result) {
            // A caller that already yielded cannot report a late durability
            // failure. The session remains the owner of that failure.
            session
                .send_event(
                    turn.as_ref(),
                    codex_protocol::protocol::EventMsg::Error(
                        codex_protocol::protocol::ErrorEvent {
                            message,
                            codex_error_info: Some(codex_protocol::protocol::CodexErrorInfo::Other),
                        },
                    ),
                )
                .await;
        }
        if let Some(cleanup) = cleanup {
            run_pending_process_cleanup(cleanup).await;
        }
    });
    completion
}

pub(super) async fn wait_for_direct_completion(
    completion: tokio::sync::oneshot::Receiver<Result<crate::tools::command_execution::EndPublication, String>>,
    bound: Instant,
) -> Option<Result<crate::tools::command_execution::EndPublication, String>> {
    tokio::time::timeout_at(bound, completion)
        .await
        .ok()
        .map(|result| {
            result.unwrap_or_else(|_| {
                Err("direct command completion owner closed before finalization".into())
            })
        })
}

type StartupDispatch =
    std::pin::Pin<Box<dyn std::future::Future<Output = std::thread::Result<()>> + Send>>;

pub(super) enum StartupBegin {
    LiveOnly,
    Appending(tokio::task::JoinHandle<std::io::Result<()>>),
    Persisted,
    Dispatching {
        dispatch: StartupDispatch,
        accepted: Arc<AtomicBool>,
    },
    Accepted,
    Unconfirmed { kind: AppendFailureKind, message: String },
}

pub(super) struct PendingStartupCompletion {
    pub(super) begin: StartupBegin,
    pub(super) event: Option<EventMsg>,
    pub(super) turn: Arc<TurnContext>,
    pub(super) call_id: String,
    pub(super) command: Vec<String>,
    pub(super) cwd: PathUri,
    pub(super) started_at: Instant,
    pub(super) tty: bool,
    pub(super) source: ToolCallSource,
    pub(super) tracker: Option<SharedTurnDiffTracker>,
    pub(super) timing: Option<Arc<ToolDispatchTiming>>,
}
