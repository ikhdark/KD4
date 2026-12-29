//! Owns the tasks of the nested calls of a cell, and how they end with it.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use codex_code_mode_protocol::CancellationCause;
use codex_code_mode_protocol::NestedCancellation;
use codex_code_mode_protocol::NestedTransportOutcome;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use futures::FutureExt;
use tokio::task::JoinSet;
use tracing::info;
use tracing::warn;

use super::CellHost;
use super::CellToolCall;
use crate::TaskFailureHandler;
use crate::runtime::RuntimeCommand;

const COMPLETED_AFTER_TIMEOUT: &str =
    "; completed evidence is in error.results.completed.value; do not replay its effects";

const OUTCOME_FOLLOWS: &str =
    "Only this wait ended. What became of the call follows in this cell's output: read that before you repeat it.";
const STILL_RUNNING: &str =
    "The wait ended, not the process: it may still run. Resume the live operation instead of starting it again.";

const CALLBACK_CANCELLATION_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

// The first recorded cause decides the failure, even when a timeout races
// cancellation. Only a late owner receipt establishes completed execution.
fn deadline_failure(
    cause: Option<CancellationCause>,
    tool_name: &str,
    timeout: std::time::Duration,
    completed: bool,
) -> String {
    let mut failure = match cause {
        Some(CancellationCause::NestedDeadline) => ToolFailure::new(
            ToolFailureCode::TimedOut,
            format!("nested tool `{tool_name}` exceeded its {}ms timeout", timeout.as_millis()),
        ),
        other => ToolFailure::new(
            ToolFailureCode::Cancelled,
            other.map(|cause| cause.describe()).unwrap_or_else(|| "nested tool cancelled".into()),
        ),
    };
    let timed_out = failure.code == ToolFailureCode::TimedOut;
    if completed {
        if timed_out {
            failure.message.push_str(COMPLETED_AFTER_TIMEOUT);
        }
        failure = failure.with_completed_execution();
    } else if timed_out {
        failure.safe_next_actions.push(OUTCOME_FOLLOWS.into());
    }
    failure.model_message()
}

pub(super) fn spawn_tool<H: CellHost>(
    tasks: &mut JoinSet<()>,
    host: Arc<H>,
    invocation: CellToolCall,
    runtime_tx: std::sync::mpsc::Sender<RuntimeCommand>,
    cancellation: NestedCancellation,
    task_failure_handler: TaskFailureHandler,
) {
    tasks.spawn(async move {
        let mut invocation = invocation;
        let id = invocation.id.clone();
        let tool_name = invocation.name.to_string();
        let timeout_tool_name = tool_name.clone();
        let timeout = invocation.timeout;
        let timeout_cancellation = cancellation.clone();
        let receipt_cancellation = cancellation.clone();
        // Publish the same instant the wrapper enforces, so every stage before
        // observation is charged against one budget and a handler that can
        // yield cooperatively knows exactly how long it has.
        let deadline = (!timeout.is_zero()).then(|| tokio::time::Instant::now() + timeout);
        invocation.deadline = deadline.map(tokio::time::Instant::into_std);
        let timer_cancellation = cancellation.clone();
        let callback = AssertUnwindSafe(async move {
            tokio::select! {
                response = host.invoke_tool(invocation, cancellation) => response,
                _ = async {
                    if let Some(deadline) = deadline {
                        // Future construction and its first poll may consume
                        // time. Never restart the already-published budget.
                        let mut pause = timer_cancellation.subscribe_timeout_pause();
                        loop {
                            let adjusted = pause.borrow_and_update().deadline(deadline.into_std());
                            tokio::select! {
                                biased;
                                changed = pause.changed() => {
                                    if changed.is_err() { std::future::pending::<()>().await; }
                                }
                                _ = async {
                                    if let Some(adjusted) = adjusted {
                                        tokio::time::sleep_until(adjusted.into()).await;
                                    } else {
                                        std::future::pending::<()>().await;
                                    }
                                } => break,
                            }
                        }
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    // Record before signalling: an observer woken by the
                    // cancellation must already be able to read why.
                    timeout_cancellation.cancel_with(CancellationCause::NestedDeadline);
                    Err(deadline_failure(timeout_cancellation.cause(), &timeout_tool_name, timeout, false))
                }
            }
        })
        .catch_unwind()
        .await;
        // A callback's construction or first poll can synchronously cross the
        // deadline and still return Ready. Recheck when accepting its receipt.
        let overdue = deadline.and_then(|deadline| receipt_cancellation.subscribe_timeout_pause()
            .borrow().deadline(deadline.into_std()))
            .is_some_and(|deadline| std::time::Instant::now() >= deadline);
        if overdue {
            receipt_cancellation.cancel_with(CancellationCause::NestedDeadline);
        }
        let wrapper_received_at = std::time::Instant::now();
        let outcome = match &callback {
            Ok(result) => NestedTransportOutcome::from_result(result),
            Err(_) => NestedTransportOutcome::Panicked,
        }.as_str();
        info!(
            event.name = "codex.code_mode_nested_tool.wrapper_receipt",
            runtime_tool_call_id = %id,
            tool_name = %tool_name,
            outcome,
            "code mode wrapper received nested tool result"
        );
        let (command, failure_reason) = match callback {
            Ok(Ok(result)) if overdue => (
                RuntimeCommand::ToolResponseAfterDeadline {
                    id: id.clone(),
                    result,
                    error_text: deadline_failure(receipt_cancellation.cause(), &tool_name, timeout, true),
                },
                None,
            ),
            Ok(Ok(result)) => (
                RuntimeCommand::ToolResponse {
                    id: id.clone(),
                    result,
                },
                None,
            ),
            Ok(Err(error_text)) => (
                RuntimeCommand::ToolError {
                    id: id.clone(),
                    error_text: if let Some(mut failure) = serde_json::from_str::<serde_json::Value>(&error_text).ok()
                        .and_then(|value| value.get("tool_failure").cloned())
                        .and_then(|value| serde_json::from_value::<ToolFailure>(value).ok())
                    {
                        // The delegate may observe the cancellation signal before
                        // the wrapper's timer branch wins. Keep its owner-issued
                        // handles, output references and effect certainty intact.
                        if failure.code == ToolFailureCode::Cancelled
                            && receipt_cancellation.cause() == Some(CancellationCause::NestedDeadline)
                        {
                            failure.code = ToolFailureCode::TimedOut;
                            if !failure.live_operations.is_empty() {
                                failure.safe_next_actions.push(STILL_RUNNING.into());
                            }
                        }
                        failure.model_message()
                    } else {
                        ToolFailure::new(ToolFailureCode::Failed, error_text).model_message()
                    },
                },
                None,
            ),
            Err(_) => {
                let failure_reason = "code mode tool task panicked".to_string();
                (
                    RuntimeCommand::ToolError {
                        id: id.clone(),
                        error_text: ToolFailure::new(ToolFailureCode::UncertainEffects, &failure_reason).model_message(),
                    },
                    Some(failure_reason),
                )
            }
        };
        let delivered = runtime_tx.send(command).is_ok();
        info!(
            event.name = "codex.code_mode_nested_tool.tool_result_delivery",
            runtime_tool_call_id = %id,
            tool_name = %tool_name,
            outcome,
            wrapper_to_enqueue_ms = u64::try_from(wrapper_received_at.elapsed().as_millis())
                .unwrap_or(u64::MAX),
            delivered,
            "code mode nested tool result enqueued for runtime"
        );
        if let Some(failure_reason) = failure_reason {
            report_task_failure(&task_failure_handler, failure_reason);
        }
    });
}

pub(super) async fn finish_callbacks(
    tool_cancellation: &NestedCancellation,
    tool_tasks: &mut JoinSet<()>,
    task_failure_handler: &TaskFailureHandler,
) {
    // The cell is going away, so every call still running under it is stopped
    // by the runtime rather than by the user. A call that already recorded its
    // own cause keeps it.
    tool_cancellation.cancel_with(CancellationCause::RuntimeShutdown);
    drain_tasks_bounded(tool_tasks, task_failure_handler).await;
}

pub(super) fn report_task_result(
    task_result: Option<Result<(), tokio::task::JoinError>>,
    task_failure_handler: &TaskFailureHandler,
) {
    if let Some(Err(err)) = task_result
        && !err.is_cancelled()
    {
        report_task_failure(
            task_failure_handler,
            format!("code mode tool task failed: {err}"),
        );
    }
}

fn report_task_failure(task_failure_handler: &TaskFailureHandler, failure_reason: String) {
    warn!("{failure_reason}");
    task_failure_handler(failure_reason);
}

async fn drain_tasks(
    tasks: &mut JoinSet<()>,
    task_failure_handler: &TaskFailureHandler,
) {
    while let Some(result) = tasks.join_next().await {
        report_task_result(Some(result), task_failure_handler);
    }
}

async fn drain_tasks_bounded(
    tasks: &mut JoinSet<()>,
    task_failure_handler: &TaskFailureHandler,
) {
    if tasks.is_empty() {
        return;
    }
    if tokio::time::timeout(
        CALLBACK_CANCELLATION_GRACE,
        drain_tasks(tasks, task_failure_handler),
    )
    .await
    .is_ok()
    {
        return;
    }

    // A callback that outlives the grace is a slow peer, not a failed task.
    // Aborting drops its future, which cancels any work it delegated. Owners
    // treat reported failures as fatal (a host drops every session on its
    // connection), so this bounded cleanup is not reported to them.
    warn!(
        "code mode tool callback cleanup exceeded {}ms; aborting remaining callbacks",
        CALLBACK_CANCELLATION_GRACE.as_millis(),
    );
    tasks.abort_all();
    drain_tasks(tasks, task_failure_handler).await;
}
