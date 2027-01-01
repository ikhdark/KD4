//! Owns new and resumed selected-child completion waits.

use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use std::time::Duration;

use crate::FunctionCallError;
use crate::agent::control::completion::ChildCompletionSelection;
use crate::agent::control::completion::ChildCompletionWait;
use crate::agent::control::completion::CompletionReason;

use super::super::target::resolve_agent_target;
use super::super::task_store_errors::task_store_context_error;
use super::activity::deadline_elapsed;
use super::activity::wait_until_deadline;
use super::arguments::SelectedWait;
use super::open_wait::OpenWait;
use super::queued_targets::StartedTargets;
use super::queued_targets::started_targets;
use super::queued_targets::still_queued;
use super::receipt_batch::ReceiptBatch;
use super::receivers::observe_wait_enrichment;
use super::result::STEERED_WAKE;
use super::result::WaitAgentResult;
use super::result_mail::results_in_messages;

const SELECTED_TARGET_RESOLUTIONS: usize = 8;
const STOPPED_CHECK_INTERVAL: Duration = Duration::from_secs(2);
const STOPPED_WAKE: &str =
    "None of the pending agents is working. They were stopped and keep their work: followup_task continues one, agent_control/abandon ends its assignment.";
const PARKED_WAKE: &str = concat!(
    "None of the pending agents is working. Those listed here published the given result and wait for a message: ",
    "answer with send_message. A result too long for here has the call that reads it:",
);
const AMENDED_WAKE: &str = concat!(
    "None of the pending agents is working. The correction of an amended task was not started: ",
    "send followup_task with its new attempt_id. ",
    "followup_task also continues a stopped agent; agent_control/abandon ends an assignment.",
);
const SELECTED_WAIT_PARTIAL_RECOVERY: &str = concat!(
    "Use details.partial_completion for already observed outcomes and unresolved attempts. ",
    "Inspect or repair the failure before resuming with that exact continuation; do not silently select current attempts.",
);

pub(super) async fn wait_for_selected_targets(
    open: &mut OpenWait<'_>,
    selected: SelectedWait<'_>,
    call_id: &str,
) -> Result<WaitAgentResult, FunctionCallError> {
    let OpenWait { session, turn, cancellation_token, deadline, .. } = *open;
    let started;
    let mut left_out = Vec::new();
    let children;
    let threads;
    let selection = match selected {
        SelectedWait::New { targets, mode } => {
            started = match started_targets(open, targets, mode).await? {
                StartedTargets::Started { started, queued } => {
                    left_out = queued;
                    started
                }
                StartedTargets::Ended(result) => return Ok(*result),
            };
            let targets = started.as_slice();
            let resolved = tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => Err(CompletionReason::Cancelled),
                _ = wait_until_deadline(deadline) => Err(CompletionReason::TimedOut),
                result = resolve_threads(open, targets) => {
                    if deadline_elapsed(deadline) { Err(CompletionReason::TimedOut) } else { Ok(result?) }
                }
            };
            children = match resolved {
                Ok(children) => children,
                Err(reason) => return Ok(WaitAgentResult::selected(
                    ChildCompletionWait::unopened(reason, mode, targets), None,
                )),
            };
            threads = children.clone();
            ChildCompletionSelection::Threads { children: &children, targets, mode }
        }
        SelectedWait::Resume(continuation) => {
            threads = continuation.threads();
            ChildCompletionSelection::Resume(continuation)
        }
    };
    let caller = turn.session_source.get_agent_path().unwrap_or_else(AgentPath::root);
    let stop = cancellation_token.child_token();
    let mut early_end = None;
    let ended = {
        let mut wait = std::pin::pin!(session.services.agent_control.wait_for_child_completions(
            &caller, selection, &stop, deadline,
        ));
        tokio::select! {
            biased;
            ended = &mut wait => ended,
            wake = async {
                tokio::select! {
                    biased;
                    _ = open.input.steered() => STEERED_WAKE.to_string(),
                    wake = none_working(session, || Some(threads.clone())) => wake,
                }
            } => {
                early_end = Some(wake);
                stop.cancel();
                wait.await
            }
        }
    };
    let mut completion = ended.map_err(|error| {
        let reported = task_store_context_error("wait_agent", "selected completion wait failed", error.error);
        let Some(partial_completion) = error.partial_completion else { return reported; };
        let mut failure = ToolFailure::new(ToolFailureCode::RequiredOperationBlocked, reported.to_string())
            .with_completed_execution();
        failure.details = Some(serde_json::json!({"partial_completion": partial_completion}));
        failure.safe_next_actions.push(SELECTED_WAIT_PARTIAL_RECOVERY.into());
        FunctionCallError::structured(failure)
    })?;
    let attempts = completion.terminal_attempts();
    let in_messages = results_in_messages(open, caller.as_str(), &attempts).await;
    let batch = ReceiptBatch::new(completion.fit_receipts(&in_messages));
    let recovery = if completion.reason == CompletionReason::Completed {
        observe_wait_enrichment(
            deadline, cancellation_token, batch.retain(session, call_id),
        ).await.flatten()
    } else {
        None
    };
    // A selected wait can return a sealed receipt before the runtime
    // publishes its terminal metric. Reconcile those exact attempts
    // before the parent gets a plan revision, subject to the same
    // cancellation/deadline as other wait enrichment.
    if !attempts.is_empty() {
        let _ = observe_wait_enrichment(
            deadline, cancellation_token, session.settle_spawn_rows(Some(&attempts), Some(cancellation_token), deadline),
        ).await;
    }
    let mut result = WaitAgentResult::selected(completion, recovery);
    if let Some(wake) = early_end {
        result.message = wake;
    }
    if !left_out.is_empty() {
        result.message.push_str(&still_queued(&left_out));
    }
    Ok(result)
}

/// Ends when nothing can complete the wait any more: no agent works, and one was stopped, lost
/// its process, has an amended task that was never sent to it or waits on the root itself. Two
/// looks in a row leave a follow-up or message that was just sent the time to start.
/// `None` from `awaited` means that something can still start by itself.
pub(super) async fn none_working(
    session: &crate::session::session::Session,
    awaited: impl Fn() -> Option<Vec<ThreadId>>,
) -> String {
    let coordinator = session.services.agent_control.task_coordinator();
    let mut seen_before = false;
    loop {
        let awaited = awaited();
        let (mut working, mut stopped) = (awaited.is_none(), false);
        let threads = awaited.unwrap_or_default();
        let waiting = coordinator.waiting_on_root(|worker| threads.contains(&worker.thread_id)).await;
        for thread in &threads {
            match session.services.agent_control.get_status(*thread).await {
                AgentStatus::PendingInit | AgentStatus::Running => {
                    working |= !waiting.iter().any(|worker| worker.thread_id == *thread);
                }
                AgentStatus::Interrupted => stopped = true,
                _ => {}
            }
        }
        let wake = if working {
            None
        } else if !waiting.is_empty() {
            let shown = if seen_before { coordinator.show_waiting(&waiting).await } else { Vec::new() };
            coordinator.record_shown(&shown);
            let workers = shown.into_iter().map(|worker| worker.row).collect::<Vec<_>>();
            Some(format!("{PARKED_WAKE} {}", serde_json::Value::from(workers)))
        } else if correction_unsent(session, &threads).await {
            Some(AMENDED_WAKE.to_string())
        } else {
            stopped.then(|| STOPPED_WAKE.to_string())
        };
        let nothing_works = wake.is_some();
        if let Some(wake) = wake && seen_before {
            return wake;
        }
        seen_before = nothing_works;
        tokio::time::sleep(STOPPED_CHECK_INTERVAL).await;
    }
}

async fn correction_unsent(session: &crate::session::session::Session, threads: &[ThreadId]) -> bool {
    let coordinator = session.services.agent_control.task_coordinator();
    let (Some(store), Some(root)) = (coordinator.store(), coordinator.root_session_id()) else {
        return false;
    };
    let threads = threads.iter().map(ToString::to_string).collect::<Vec<_>>();
    match store.has_correction_without_followup(&root, &threads).await {
        Ok(unsent) => unsent,
        Err(error) => {
            tracing::warn!(target: super::WAIT_TRACE_TARGET, %error, "could not check for amended tasks without a follow-up");
            false
        }
    }
}

async fn resolve_threads(open: &OpenWait<'_>, targets: &[String]) -> Result<Vec<ThreadId>, FunctionCallError> {
    // Overlap cold recoveries, but report the first failing target in caller order.
    use futures::StreamExt as _;
    let mut unresolved = targets.iter();
    let mut resolving = futures::stream::FuturesOrdered::new();
    let mut children = Vec::with_capacity(targets.len());
    loop {
        while resolving.len() < SELECTED_TARGET_RESOLUTIONS {
            let Some(target) = unresolved.next() else { break };
            resolving.push_back(resolve_agent_target(open.session, open.turn, target));
        }
        let Some(child) = resolving.next().await else { break };
        children.push(child?);
    }
    Ok(children)
}
