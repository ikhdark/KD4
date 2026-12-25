//! Owns the order in which a direct call is settled once its dispatch returned.

use std::sync::Arc;
use std::time::Instant;

use codex_protocol::error::CodexErr;
use codex_tools::ToolName;

use crate::FunctionCallError;
use crate::tools::context::ToolDispatchState;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::parallel::completion::ToolCallCompletion;
use crate::tools::parallel::direct_evidence::DirectEvidence;
use crate::tools::parallel::required_terminal::RequiredToolTerminal;
use crate::tools::parallel::required_terminal::required_tool_error_terminal_cause;
use crate::tools::parallel::required_terminal::required_tool_terminal;
use crate::tools::registry::AnyToolResult;
use crate::tools::router::ToolCall;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;

/// What every settlement step of one returned direct call shares.
pub(super) struct ReturnedDirectCall<'a> {
    pub(super) runtime: &'a ToolCallRuntime,
    /// As the model issued it. A hook may have run other arguments.
    pub(super) call: ToolCall,
    pub(super) semantic_tool_name: ToolName,
    pub(super) code_mode: bool,
    pub(super) passive_poll: bool,
    pub(super) authoritative_direct_wait: bool,
    pub(super) signal_ordinal: Option<u64>,
    pub(super) timing: Arc<ToolDispatchTiming>,
    pub(super) dispatch_state: Arc<ToolDispatchState>,
    pub(super) evidence: DirectEvidence,
}

impl ReturnedDirectCall<'_> {
    pub(super) async fn settle(
        self,
        result: Result<AnyToolResult, FunctionCallError>,
    ) -> Result<ToolCallCompletion, CodexErr> {
        match result {
            Ok(response) => self.settle_result(response).await,
            Err(FunctionCallError::Fatal(message)) => {
                self.record_fatal_signal(&message);
                Err(CodexErr::Fatal(message))
            }
            Err(other) => Ok(self.settle_error(other).await),
        }
    }

    async fn settle_result(mut self, mut response: AnyToolResult) -> Result<ToolCallCompletion, CodexErr> {
        let captured_current = !response.workspace_source_invalidated;
        let outcome_context = response.outcome_context();
        let signal = self.result_signal(&response);
        let required_terminal =
            required_tool_terminal(&self.call, outcome_context, signal.as_ref());
        let owner_key = response.deterministic_continuation_owner_key();
        if self.code_mode {
            self.report_unsuccessful_result(
                &response,
                signal.as_ref(),
                required_terminal.is_some(),
                owner_key.as_deref(),
            );
        }
        let pending_continuation_ack = self.take_continuations(&mut response, owner_key.as_deref());
        let canonical_artifact_required = response.requires_canonical_artifact();
        let sources = self
            .observed_sources(
                &response.payload,
                response.projected_source_dependencies(),
                captured_current,
                owner_key.as_deref(),
            )
            .await?;
        // Ordinary tool results install their canonical projection in the
        // registry, where this phase is already recorded. Cancellation
        // owns a synthesized terminal result and intentionally bypasses
        // the remaining registry pipeline, so materializing its raw
        // model-visible response is the projection boundary. The timing
        // slot is write-once, preserving the registry measurement for
        // ordinary results while closing the abort path's attribution.
        let projection_started = Instant::now();

        let delivery_limited = response.cell_output_starved();
        let failure_detail = response.result.model_delivery_unavailable().then(|| {
            crate::tools::registry::model_delivery_unavailable_receipt(&self.call.call_id)
        });
        let dispatch_state = Arc::clone(&self.dispatch_state);
        let handler_started = dispatch_state.handler_started();
        // Read once: a supervised cleanup may still settle the dispatch later.
        let result_settlement = dispatch_state.result_settlement();
        let settled_for_interruption = handler_started
            && required_terminal.is_none()
            && failure_detail.is_none()
            && self.result_settles_interruption(result_settlement, outcome_context.outcome, signal.as_ref());
        // A recovery locator does not invalidate the command owner's
        // independent settlement proof on an interrupt.
        let failure_detail = failure_detail.or_else(|| response.take_cell_recovery_receipt());
        response.reconcile_settled_history_candidate(&self.runtime.session).await;
        let producer_response = (self.runtime.sampling_request_signals.is_some()
            && self.signal_ordinal.is_some()
            && response.operation_history.is_some())
        .then(|| response.response_before_operation_history());
        let response = response.into_response();
        self.timing.record_output_projection(projection_started.elapsed());
        self.register_result_evidence(&response, sources, handler_started).await;
        if delivery_limited {
            self.note_starved_signal();
        }
        self.record_result_signal(
            outcome_context,
            signal,
            &response,
            producer_response.as_ref(),
            canonical_artifact_required,
            result_settlement,
        );
        Ok(ToolCallCompletion {
            response,
            failure_detail,
            required_terminal,
            settled_for_interruption,
            pending_continuation_ack,
        })
    }

    async fn settle_error(mut self, other: FunctionCallError) -> ToolCallCompletion {
        let terminal_cause = required_tool_error_terminal_cause(&other);
        let handler_started = self.dispatch_state.handler_started();
        let error_settlement = self.dispatch_state.error_settlement();
        let settled_for_interruption = handler_started
            && terminal_cause.is_none()
            && self.error_settles_interruption(error_settlement);
        self.record_error_signal(&other, terminal_cause.is_some(), error_settlement);
        let failure_detail = ToolCallRuntime::search_failure_detail(&self.call, &other);
        let terminal_reason = other.failure().message;
        let response = ToolCallRuntime::failure_response(self.call.clone(), other);
        self.register_error_evidence(&response, handler_started).await;
        ToolCallCompletion {
            response,
            failure_detail,
            settled_for_interruption,
            pending_continuation_ack: None,
            required_terminal: terminal_cause.map(|cause| RequiredToolTerminal {
                call_id: self.call.call_id.clone(),
                cause,
                message: format!(
                    "required tool `{}` {}: {terminal_reason}",
                    self.call.tool_name,
                    cause.label(),
                ),
            }),
        }
    }
}
