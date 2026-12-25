//! Owns what the sampling signal collector learns from a nested call.

use crate::session::turn_execution::CodeModeToolResult;
use crate::tools::context::ToolDispatchSettlement;
use crate::tools::context::ToolPayload;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::parallel::workspace_classification::classify_workspace_call_at_admission;

impl ToolCallRuntime {
    pub(crate) fn record_code_mode_result(
        &self,
        call_id: &str,
        result: CodeModeToolResult<'_>,
        receipts: &[codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt],
    ) {
        let Some(collector) = &self.sampling_request_signals else {
            return;
        };
        // Dispatch already attached scoped evidence using the executed payload.
        // In particular, None is not an unscoped workspace observation.
        let parent = self
            .session
            .services
            .code_mode_service
            .cell_parent_call_id(&codex_code_mode::CellId::new(result.cell_id.to_string()));
        collector.record_code_mode_parent(result.cell_id, parent.as_deref());
        let semantic_tool_name = self.semantic_tool_name(result.tool_name);
        if let Some(router) = self.step_context.tool_router() {
            collector.register_runtime_semantics(
                &semantic_tool_name,
                router.semantic_capabilities(result.tool_name),
            );
        }
        let signal = self
            .step_context
            .environments
            .primary()
            .and_then(|environment| {
                crate::session::turn_execution::validation_scope_signal(
                    &semantic_tool_name,
                    result.payload,
                    result.signal.cloned(),
                    result.source_dependencies.as_ref(),
                    self.step_context.turn.config.cwd.as_path(),
                    &environment.environment_id,
                )
            })
            .or_else(|| result.signal.cloned());
        collector.record_code_mode_result_for_call(
            Some(call_id),
            CodeModeToolResult {
                tool_name: &semantic_tool_name,
                signal: signal.as_ref(),
                ..result
            },
        );
        collector.record_accepted_deterministic_continuation_receipts(receipts);
    }

    pub(crate) async fn record_code_mode_failure(
        &self,
        (cell_id, call_id, scoped_wait_recovery): (&str, &str, bool),
        tool_name: &codex_tools::ToolName,
        payload: Option<&ToolPayload>,
        settlement: Option<&ToolDispatchSettlement>,
        failure_message: &str,
        failure: Option<&codex_protocol::tool_failure::ToolFailure>,
    ) {
        let Some(collector) = &self.sampling_request_signals else {
            return;
        };
        let parent = self
            .session
            .services
            .code_mode_service
            .cell_parent_call_id(&codex_code_mode::CellId::new(cell_id.to_string()));
        collector.record_code_mode_parent(cell_id, parent.as_deref());
        // A rejected payload never reached dispatch and cannot add a workspace
        // observation. For dispatched failures, use the same command-aware
        // classification as successful results (including known writers).
        let source_dependencies = match payload {
            None => None,
            Some(payload) => match classify_workspace_call_at_admission(
                tool_name.name.to_string(),
                payload.clone(),
                &self.step_context,
            )
            .await
            {
                Ok((classification, _)) => classification
                    .observes_workspace
                    .then_some(classification.source_dependencies),
                Err(_) => Some(Default::default()),
            },
        };
        let semantic_tool_name = self.semantic_tool_name(tool_name);
        if let Some(router) = self.step_context.tool_router() {
            collector.register_runtime_semantics(
                &semantic_tool_name,
                router.semantic_capabilities(tool_name),
            );
        }
        collector.record_code_mode_failure(
            cell_id,
            call_id,
            &semantic_tool_name,
            payload,
            source_dependencies,
            settlement,
            failure_message,
            failure,
            scoped_wait_recovery,
        );
    }
}
