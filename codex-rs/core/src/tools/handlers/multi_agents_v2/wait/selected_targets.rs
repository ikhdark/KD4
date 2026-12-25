//! Owns waiting for the completion of the agents a caller names.

use codex_agent_task_store::WakeEventId;
use codex_protocol::AgentPath;

use crate::FunctionCallError;
use crate::agent::control::completion::CompletionReason;

use super::super::target::resolve_agent_target;
use super::super::task_store_errors::task_store_context_error;
use super::activity::deadline_elapsed;
use super::activity::wait_until_deadline;
use super::arguments::WaitArgs;
use super::open_wait::OpenWait;
use super::receipt_batch::ReceiptBatch;
use super::receivers::observe_wait_enrichment;
use super::result::WaitAgentResult;
use super::result::unopened_wait_result;

const SELECTED_TARGET_RESOLUTIONS: usize = 8;

pub(super) async fn wait_for_selected_targets(
    open: &OpenWait<'_>,
    args: &WaitArgs,
    targets: &[String],
    parsed_cursor: Option<WakeEventId>,
    call_id: &str,
) -> Result<WaitAgentResult, FunctionCallError> {
    let OpenWait { session, turn, cancellation_token, deadline, wait_started, .. } = *open;
    let resolve = async {
        // Each target resolves on its own; overlap any cold
        // recoveries, but keep the caller's order and report the
        // first failing target in that order.
        use futures::StreamExt as _;
        let mut unresolved = targets.iter();
        let mut resolving = futures::stream::FuturesOrdered::new();
        let mut children = Vec::with_capacity(targets.len());
        loop {
            while resolving.len() < SELECTED_TARGET_RESOLUTIONS {
                let Some(target) = unresolved.next() else { break };
                resolving.push_back(resolve_agent_target(session, turn, target));
            }
            let Some(child) = resolving.next().await else { break };
            children.push(child?);
        }
        Ok::<_, FunctionCallError>(children)
    };
    let resolved = tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => Err(CompletionReason::Cancelled),
        _ = wait_until_deadline(deadline) => Err(CompletionReason::TimedOut),
        result = resolve => {
            if deadline_elapsed(deadline) { Err(CompletionReason::TimedOut) } else { Ok(result?) }
        }

    };
    let mut batch = ReceiptBatch::new();
    let completion = match resolved {
        Ok(children) => session.services.agent_control.wait_for_child_completions(
            &turn.session_source.get_agent_path().unwrap_or_else(AgentPath::root),
            &children, args.completion_mode.unwrap_or_default(), cancellation_token, deadline,
            |receipt| batch.push(receipt),
        ).await.map_err(|error| task_store_context_error("wait_agent", "selected completion wait failed", error))?,
        Err(reason) => return unopened_wait_result(turn, args, parsed_cursor, wait_started, reason),
    };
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
