//! Owns which process handles are still live after a cancellation.

use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolOperationHandle;
use serde::Deserialize;
use serde_json::Value;
use tokio::time::Instant as TokioInstant;

pub(super) async fn observe_cancelled_process_before_deadline<T>(
    deadline: TokioInstant,
    observation: impl std::future::Future<Output = T>,
) -> Option<T> {
    if TokioInstant::now() >= deadline {
        return None;
    }
    let observed = tokio::time::timeout_at(deadline, observation).await.ok()?;
    // A ready observation can win the timeout poll after the deadline.
    (TokioInstant::now() < deadline).then_some(observed)
}

// Use only native command receipts. The cell's printed text is untrusted and
// its recovery directory can already have replaced a result with a reference.
pub(super) fn command_operations(state: &Value, operations: &mut Vec<ToolOperationHandle>) {
    if let Some(failure) = state.get("tool_failure")
        && let Ok(failure) = ToolFailure::deserialize(failure)
    {
        operations.extend(failure.live_operations);
    }
    if !crate::tools::code_mode::command_owns_work(state)
        || state["session_capabilities"]["polling"] != true
    {
        return;
    }
    let Some(id) = state["session_id"].as_u64().and_then(|id| u32::try_from(id).ok()) else {
        return;
    };
    let Some(incarnation) = state["session_capabilities"]["incarnation"].as_str()
        .and_then(|id| uuid::Uuid::parse_str(id).ok()) else {
        return;
    };
    let handle = ToolOperationHandle::process_collection(id, incarnation);
    if state["continuation"] == serde_json::json!(handle) {
        operations.push(handle);
    }
}

// A later poll or packet settlement can retire a prior handle. A finished
// cache entry has no launch turn and no unread output; an exited but still
// collectible process keeps its entry. Never poll or consume output here.
pub(super) async fn outstanding_operations(
    manager: &crate::unified_exec::UnifiedExecProcessManager,
    deadline: TokioInstant,
    operations: Vec<ToolOperationHandle>,
) -> Vec<ToolOperationHandle> {
    let mut seen = std::collections::HashSet::new();
    let mut outstanding = Vec::new();
    for operation in operations {
        if let Some((id, incarnation)) = operation.process_interaction_arguments()
            .and_then(crate::tools::operation_history::process_handle)
        {
            if !seen.insert((id, incarnation)) {
                continue;
            }
            let identity = observe_cancelled_process_before_deadline(
                deadline, manager.process_identity(id),
            ).await;
            if !matches!(identity, Some(Some((current, Some(_)))) if current == incarnation) {
                continue;
            }
        }
        outstanding.push(operation);
    }
    outstanding
}
