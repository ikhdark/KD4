use std::sync::Arc;
use tokio::time::Instant as TokioInstant;
use tracing::info;
use crate::FunctionCallError;
use crate::tools::registry::AnyToolResult;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolCallSource;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;
use crate::turn_timing::ToolCallTimingLineage;
use crate::turn_timing::TurnTimingState;
use codex_protocol::protocol::TurnTimingToolCallSource;
use codex_turn_timing::ToolDispatchOutcome;

use super::ToolCallRuntime;

impl ToolCallRuntime {
    pub(crate) fn create_tool_dispatch_timing(
        &self,
        item_accepted_at: TokioInstant,
        eager: bool,
    ) -> Arc<ToolDispatchTiming> {
        Arc::new(ToolDispatchTiming::new_with_turn_clock(
            Arc::clone(&self.step_context.turn.turn_timing_state),
            item_accepted_at,
            eager,
        ))
    }
}

pub(super) fn tool_dispatch_outcome(result: &Result<AnyToolResult, FunctionCallError>) -> ToolDispatchOutcome {
    match result {
        Ok(result) => match result.outcome_for_logging() {
            codex_tools::ToolOutputOutcome::Success => ToolDispatchOutcome::Success,
            codex_tools::ToolOutputOutcome::Failure => ToolDispatchOutcome::Failure,
            codex_tools::ToolOutputOutcome::TimedOut => ToolDispatchOutcome::TimedOut,
            codex_tools::ToolOutputOutcome::Yielded => ToolDispatchOutcome::Yielded,
            codex_tools::ToolOutputOutcome::Skipped => ToolDispatchOutcome::Skipped,
        },
        Err(
            FunctionCallError::DeniedToModel(_) | FunctionCallError::RequiredOperationBlocked(_),
        ) => ToolDispatchOutcome::Blocked,
        Err(FunctionCallError::Structured(failure)) => match failure.code {
            codex_protocol::tool_failure::ToolFailureCode::PermissionDenied
            | codex_protocol::tool_failure::ToolFailureCode::RequiredOperationBlocked => ToolDispatchOutcome::Blocked,
            codex_protocol::tool_failure::ToolFailureCode::Cancelled => ToolDispatchOutcome::Cancelled,
            _ => ToolDispatchOutcome::Failure,
        },
        Err(FunctionCallError::RespondToModel(_)) => ToolDispatchOutcome::Failure,
        Err(FunctionCallError::Fatal(_)) => ToolDispatchOutcome::Fatal,
    }
}

pub(super) struct ToolCallTimingGuard {
    timing: Arc<ToolDispatchTiming>,
    turn_timing_state: Option<Arc<TurnTimingState>>,
    conversation_id: String,
    turn_id: String,
    call_id: String,
    tool_name: codex_tools::ToolName,
    tool_source: TurnTimingToolCallSource,
    parent_cell_id: String,
    parent_model_call_id: Option<String>,
    runtime_tool_call_id: String,
    emit_log: bool,
}

pub(super) struct ModelToolGateTimingGuard {
    turn_timing_state: Option<Arc<TurnTimingState>>,
}

pub(super) enum LifecycleCounter {
    ParallelGateWaiter,
    ActiveTool,
}

pub(super) struct LifecycleCounterGuard {
    turn_timing_state: Arc<TurnTimingState>,
    counter: LifecycleCounter,
}

impl LifecycleCounterGuard {
    pub(super) fn increment(turn_timing_state: &Arc<TurnTimingState>, counter: LifecycleCounter) -> Self {
        match counter {
            LifecycleCounter::ParallelGateWaiter => {
                turn_timing_state.adjust_parallel_gate_waiters(1);
            }
            LifecycleCounter::ActiveTool => turn_timing_state.adjust_active_tools(1),
        }
        Self {
            turn_timing_state: Arc::clone(turn_timing_state),
            counter,
        }
    }
}

impl Drop for LifecycleCounterGuard {
    fn drop(&mut self) {
        match self.counter {
            LifecycleCounter::ParallelGateWaiter => {
                self.turn_timing_state.adjust_parallel_gate_waiters(-1);
            }
            LifecycleCounter::ActiveTool => self.turn_timing_state.adjust_active_tools(-1),
        }
    }
}

impl ModelToolGateTimingGuard {
    pub(super) fn admitted(turn_timing_state: &Arc<TurnTimingState>, model_issued: bool) -> Self {
        let turn_timing_state = model_issued.then(|| {
            turn_timing_state.record_model_tool_gate_admitted();
            Arc::clone(turn_timing_state)
        });
        Self { turn_timing_state }
    }
}

impl Drop for ModelToolGateTimingGuard {
    fn drop(&mut self) {
        if let Some(turn_timing_state) = self.turn_timing_state.as_ref() {
            turn_timing_state.record_model_tool_gate_released();
        }
    }
}

impl ToolCallTimingGuard {
    pub(super) fn capture_for_turn(
        timing: Arc<ToolDispatchTiming>,
        turn_timing_state: Arc<TurnTimingState>,
        conversation_id: &impl std::fmt::Display,
        turn_id: &str,
        call: &ToolCall,
        source: &ToolCallSource,
    ) -> Self {
        Self::new(
            timing,
            Some(turn_timing_state),
            conversation_id,
            turn_id,
            call,
            source,
            tracing::enabled!(target: "codex_core::tools::parallel", tracing::Level::INFO),
        )
    }

    fn new(
        timing: Arc<ToolDispatchTiming>,
        turn_timing_state: Option<Arc<TurnTimingState>>,
        conversation_id: &impl std::fmt::Display,
        turn_id: &str,
        call: &ToolCall,
        source: &ToolCallSource,
        emit_log: bool,
    ) -> Self {
        let (tool_source, parent_cell_id, parent_model_call_id, runtime_tool_call_id) = match source
        {
            ToolCallSource::Direct => (TurnTimingToolCallSource::Direct, String::new(), None, String::new()),
            ToolCallSource::CodeMode {
                cell_id,
                parent_call_id,
                runtime_tool_call_id,
                ..
            } => (
                TurnTimingToolCallSource::CodeMode,
                cell_id.clone(),
                parent_call_id.clone(),
                runtime_tool_call_id.clone(),
            ),
        };

        Self {
            timing,
            turn_timing_state,
            conversation_id: conversation_id.to_string(),
            turn_id: turn_id.to_string(),
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            tool_source,
            parent_cell_id,
            parent_model_call_id,
            runtime_tool_call_id,
            emit_log,
        }
    }
}

impl Drop for ToolCallTimingGuard {
    fn drop(&mut self) {
        // This is also the fallback for a dropped future. Update timing here,
        // but only queue overflow events; never wait for the archive writer.
        let completed_at = TokioInstant::now();
        // Snapshot once so concurrent boundary updates cannot make one event
        // internally inconsistent. Keep the legacy dispatch field as a
        // compatibility alias for parallel-gate wait.
        let (snapshot, source_label) = match self.tool_source {
            TurnTimingToolCallSource::Direct => (self.timing.snapshot(completed_at), "direct"),
            TurnTimingToolCallSource::CodeMode => (self.timing.snapshot_for_nested_result(completed_at), "code_mode"),
        };
        if let Some(turn_timing_state) = self.turn_timing_state.as_ref() {
            turn_timing_state.record_tool_dispatch_timing(
                &self.call_id,
                &self.tool_name.to_string(),
                self.tool_source,
                ToolCallTimingLineage {
                    parent_call_id: self.parent_model_call_id.as_deref(),
                    parent_cell_id: (!self.parent_cell_id.is_empty())
                        .then_some(self.parent_cell_id.as_str()),
                    runtime_tool_call_id: (!self.runtime_tool_call_id.is_empty())
                        .then_some(self.runtime_tool_call_id.as_str()),
                },
                snapshot.clone(),
            );
            crate::session::turn::reconcile_turn_progress_event(
                turn_timing_state,
                1,
                "tool lifecycle completion",
            );
        }
        if !self.emit_log {
            return;
        }
        info!(target: "codex_core::tools::parallel", {
            event.name = "codex.tool_call",
            trace_id = %codex_otel::current_span_trace_id().unwrap_or_default(),
            conversation.id = %self.conversation_id,
            turn_id = %self.turn_id,
            tool_name = %self.tool_name,
            call_id = %self.call_id,
            tool_source = source_label,
            parent_cell_id = %self.parent_cell_id,
            parent_model_call_id = self.parent_model_call_id.as_deref().unwrap_or_default(),
            runtime_tool_call_id = %self.runtime_tool_call_id,
            eager = snapshot.eager,
            outcome = snapshot.outcome.unwrap_or("unknown"),
            timing_log_version = 2,
            parallel_gate_admitted = snapshot.parallel_gate_admitted,
            execution_started = snapshot.handler_duration_ms.is_some(),
            item_to_first_poll_ms = snapshot.item_to_first_poll_ms,
            parallel_gate_wait_ms = snapshot.parallel_gate_wait_ms,
            authorization_state_coordination_ms = snapshot
                .authorization_state_coordination_ms
                ,
            first_poll_to_handler_entry_ms = snapshot
                .first_poll_to_handler_entry_ms
                ,
            dispatch_duration_ms = snapshot.parallel_gate_wait_ms,
            handler_duration_ms = snapshot.handler_duration_ms,
            workspace_evidence_before_ms = snapshot.workspace_evidence_before_ms,
            workspace_evidence_before_cache_hit = snapshot
                .workspace_evidence_before_cache_hit
                ,
            workspace_evidence_before_timed_out_git_dependencies =
                ?snapshot.workspace_evidence_before_timed_out_git_dependencies,
            workspace_evidence_after_ms = snapshot.workspace_evidence_after_ms,
            pre_tool_hook_ms = snapshot.pre_tool_hook_ms,
            post_tool_hook_ms = snapshot.post_tool_hook_ms,
            output_projection_ms = snapshot.output_projection_ms,
            history_persistence_ms = snapshot.history_persistence_ms,
            first_poll_to_output_collected_ms = snapshot
                .first_poll_to_output_collected_ms
                ,
            exec_request_to_spawn_ms = snapshot.exec_request_to_spawn_ms,
            exec_spawn_to_exit_ms = snapshot.exec_spawn_to_exit_ms,
            exec_exit_to_delivery_ms = snapshot.exec_exit_to_delivery_ms,
            exec_spawn_to_delivery_ms = snapshot.exec_spawn_to_delivery_ms,
            exec_process_alive_at_delivery = snapshot.exec_process_alive_at_delivery,
            exec_cleanup_state_observed = snapshot.exec_cleanup_state_observed,
            exec_background_process_expected = snapshot.exec_background_process_expected,
            exec_running_process_after_cleanup = snapshot.exec_running_process_after_cleanup,
            exec_running_process_stale = snapshot.exec_running_process_after_cleanup
                && !snapshot.exec_background_process_expected,
            post_handler_ms = snapshot.post_handler_ms,
            total_duration_ms = snapshot.total_duration_ms,
        }, "tool call completed"
        );
    }
}

impl ToolCallRuntime {
    /// Only for accepted calls that never enter the dispatch supervisor.
    /// They have an output, but no native operation or settled history.
    pub(in crate::tools::parallel) fn measure_undispatched_result(
        &self,
        call_id: &str,
        timing: &ToolDispatchTiming,
        result: &Result<crate::tools::parallel::AnyToolResult, FunctionCallError>,
    ) {
        crate::tools::registry::record_tool_result_measurement(
            &self.step_context.turn,
            timing.execution_id().0.as_str(),
            call_id,
            None,
            None,
            result,
        );
    }
}
