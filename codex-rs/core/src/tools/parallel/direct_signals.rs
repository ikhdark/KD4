//! Owns what the sampling signal collector learns from a direct call.

use codex_protocol::models::ResponseInputItem;
use codex_tools::ToolName;
use codex_tools::ToolOutputOutcomeContext;
use serde_json::Value;

use crate::FunctionCallError;
use crate::session::turn_execution::SamplingToolCallRegistration;
use crate::tools::context::ToolDispatchSettlement;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::parallel::direct_settlement::ReturnedDirectCall;
use crate::tools::registry::AnyToolResult;
use crate::tools::router::ToolCall;

impl ToolCallRuntime {
    pub(super) fn register_direct_signal(
        &self,
        call: &ToolCall,
        semantic_tool_name: &ToolName,
    ) -> Option<SamplingToolCallRegistration> {
        let failure_reuse = self.step_context.tool_router().map_or(
            crate::tools::registry::TerminalFailureReuse::Never,
            |router| router.terminal_failure_reuse(&call.tool_name),
        );
        self.sampling_request_signals.as_ref().map(|collector| {
            if let Some(router) = self.step_context.tool_router() {
                collector.register_runtime_semantics(
                    semantic_tool_name,
                    router.semantic_capabilities(&call.tool_name),
                );
            }
            collector.register_deterministic_tool_call_with_reuse(
                semantic_tool_name,
                &call.payload,
                &call.call_id,
                failure_reuse,
            )
        })
    }
}

impl ReturnedDirectCall<'_> {
    pub(super) fn result_signal(&self, response: &AnyToolResult) -> Option<Value> {
        let mut original_signal = response.sampling_request_signal();
        if let Some(revision) = self.evidence.mutation_revision_before {
            original_signal.get_or_insert_with(|| serde_json::json!({}))
                ["validation_mutation_revision"] = serde_json::json!(revision);
        }
        self.runtime.step_context.environments.primary()
            .and_then(|environment| crate::session::turn_execution::validation_scope_signal(
                &self.semantic_tool_name, &response.payload, original_signal.clone(),
                response.source_dependencies.as_ref(),
                self.runtime.step_context.turn.config.cwd.as_path(),
                &environment.environment_id,
            )).or(original_signal)
    }

    pub(super) fn note_starved_signal(&self) {
        if let (Some(collector), Some(_)) = (&self.runtime.sampling_request_signals, self.signal_ordinal) {
            collector.note_starved_cell_output();
        }
    }

    pub(super) fn record_result_signal(
        &self,
        outcome_context: ToolOutputOutcomeContext,
        signal: Option<Value>,
        response: &ResponseInputItem,
        producer_response: Option<&ResponseInputItem>,
        canonical_artifact_required: bool,
        result_settlement: Option<&ToolDispatchSettlement>,
    ) {
        if let (Some(collector), Some(ordinal)) = (&self.runtime.sampling_request_signals, self.signal_ordinal) {
            collector.record_direct_wait_owner_result(
                self.authoritative_direct_wait,
                &self.semantic_tool_name,
                &self.call.payload,
                signal.as_ref(),
                response,
            );
            collector.record_response_result(
                ordinal,
                outcome_context,
                signal,
                producer_response.unwrap_or(response),
                canonical_artifact_required,
                result_settlement,
            );
        }
    }

    pub(super) fn record_fatal_signal(&self, message: &str) {
        if let (Some(collector), Some(ordinal)) = (&self.runtime.sampling_request_signals, self.signal_ordinal) {
            collector.record_failure(
                ordinal, &format!("fatal:{message}"), true, None, None,
            );
        }
    }

    pub(super) fn record_error_signal(
        &self,
        other: &FunctionCallError,
        terminal: bool,
        error_settlement: Option<&ToolDispatchSettlement>,
    ) {
        if let (Some(collector), Some(ordinal)) = (&self.runtime.sampling_request_signals, self.signal_ordinal) {
            let owner_failure = other.failure();
            collector.record_failure(
                ordinal,
                &owner_failure.model_message(),
                terminal,
                error_settlement,
                Some(&owner_failure),
            );
        }
    }
}
