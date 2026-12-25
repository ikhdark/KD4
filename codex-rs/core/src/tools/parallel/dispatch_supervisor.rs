//! Owns the election between a dispatch that finished and its cancellation.

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU8;

use tokio::time::Instant as TokioInstant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::FunctionCallError;
use crate::session::DurableHistoryCommitInFlight;
use crate::tools::context::ToolDispatchAbort;
use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolInvocation;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::parallel::cancellation::CancelledDispatchCleanupPolicy;
use crate::tools::parallel::workspace_gate::WorkspaceGateGuard;
use crate::tools::registry::AnyToolResult;
use crate::tools::router::ToolCall;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;

/// The side of a dispatch that outlives its caller and publishes one terminal result.
pub(super) struct DispatchSupervisor {
    pub(super) call: ToolCall,
    pub(super) abort_invocation: ToolInvocation,
    pub(super) dispatch_state: Arc<ToolDispatchState>,
    pub(super) cancellation_token: CancellationToken,
    pub(super) runtime_cancellation_token: CancellationToken,
    pub(super) cleanup_policy: CancelledDispatchCleanupPolicy,
    pub(super) hook_effects: Arc<AtomicU8>,
    pub(super) timing: Arc<ToolDispatchTiming>,
    pub(super) started: TokioInstant,
    pub(super) abort_dispatch_span: tracing::Span,
    pub(super) measurement_tool_name: Option<String>,
    // Dropped in this order once the result is measured, unless a cancelled
    // outcome released them earlier.
    pub(super) deadline_gate: Option<Arc<OnceLock<Arc<WorkspaceGateGuard>>>>,
    pub(super) commit_guard: Option<DurableHistoryCommitInFlight>,
}

impl DispatchSupervisor {
    pub(super) async fn supervise(
        mut self,
        mut dispatch_handle: AbortOnDropHandle<Result<AnyToolResult, FunctionCallError>>,
    ) -> Result<AnyToolResult, FunctionCallError> {
        let result = tokio::select! {
            res = &mut dispatch_handle => ToolCallRuntime::joined_tool_result(res, &self.dispatch_state).await,
            _ = self.cancellation_token.cancelled() => {
                if self.dispatch_state.is_terminal() || dispatch_handle.is_finished() {
                    ToolCallRuntime::joined_tool_result(dispatch_handle.await, &self.dispatch_state).await
                } else {
                    match self.dispatch_state.try_abort() {
                        abort @ (ToolDispatchAbort::BeforeAdmission | ToolDispatchAbort::AfterAdmission) => {
                            self.settle_cancelled(dispatch_handle, matches!(abort, ToolDispatchAbort::BeforeAdmission)).await
                        }
                        ToolDispatchAbort::AlreadyTerminal => {
                            ToolCallRuntime::joined_tool_result(dispatch_handle.await, &self.dispatch_state).await
                        }
                    }
                }
            },
        };
        crate::tools::registry::record_tool_result_measurement(
            &self.abort_invocation.step_context.turn,
            self.timing.execution_id().0.as_str(),
            &self.call.call_id,
            self.measurement_tool_name.as_deref(),
            self.dispatch_state.settled_history(&self.call.call_id),
            &result,
        );
        result
    }
}
