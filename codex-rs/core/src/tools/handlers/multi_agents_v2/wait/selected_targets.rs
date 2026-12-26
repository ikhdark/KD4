//! Owns new and resumed selected-child completion waits.

use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;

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
use super::receipt_batch::ReceiptBatch;
use super::receivers::observe_wait_enrichment;
use super::result::WaitAgentResult;

const SELECTED_TARGET_RESOLUTIONS: usize = 8;
const SELECTED_WAIT_PARTIAL_RECOVERY: &str = concat!(
    "Use details.partial_completion for already observed outcomes and unresolved attempts. ",
    "Inspect or repair the failure before resuming with that exact continuation; do not silently select current attempts.",
);

pub(super) async fn wait_for_selected_targets(
    open: &OpenWait<'_>,
    selected: SelectedWait<'_>,
    call_id: &str,
) -> Result<WaitAgentResult, FunctionCallError> {
    let OpenWait { session, turn, cancellation_token, deadline, .. } = *open;
    let children;
    let selection = match selected {
        SelectedWait::New { targets, mode } => {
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
            ChildCompletionSelection::Threads { children: &children, targets, mode }
        }
        SelectedWait::Resume(continuation) => ChildCompletionSelection::Resume(continuation),
    };
    let mut batch = ReceiptBatch::new();
    let completion = session.services.agent_control.wait_for_child_completions(
        &turn.session_source.get_agent_path().unwrap_or_else(AgentPath::root),
        selection, cancellation_token, deadline, |receipt| batch.push(receipt),
    ).await.map_err(|error| {
        let reported = task_store_context_error("wait_agent", "selected completion wait failed", error.error);
        let Some(partial_completion) = error.partial_completion else { return reported; };
        let mut failure = ToolFailure::new(ToolFailureCode::RequiredOperationBlocked, reported.to_string())
            .with_completed_execution();
        failure.details = Some(serde_json::json!({"partial_completion": partial_completion}));
        failure.safe_next_actions.push(SELECTED_WAIT_PARTIAL_RECOVERY.into());
        FunctionCallError::structured(failure)
    })?;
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
    let attempts = completion.terminal_attempts();
    if !attempts.is_empty() {
        let _ = observe_wait_enrichment(
            deadline, cancellation_token, session.settle_spawn_rows(Some(&attempts), Some(cancellation_token), deadline),
        ).await;
    }
    Ok(WaitAgentResult::selected(completion, recovery))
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
