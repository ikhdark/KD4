//! Owns the single terminal result of a cancelled dispatch.

use std::sync::Arc;

use tokio_util::task::AbortOnDropHandle;

use crate::FunctionCallError;
use crate::tools::context::AbortedToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::lifecycle::notify_tool_aborted;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::parallel::cancellation::supervise_cancelled_dispatch_cleanup;
use crate::tools::parallel::dispatch_supervisor::DispatchSupervisor;
use crate::tools::parallel::is_ordinary_turn_interruption;
use crate::tools::parallel::workspace_hooks::TOOL_HOOK_CLOSED;
use crate::tools::parallel::workspace_hooks::TOOL_HOOK_ENTERED;
use crate::tools::registry::AnyToolResult;
use crate::tools::registry::install_synthetic_terminal_projection;
use crate::tools::registry::record_synthetic_terminal_attempt;
use crate::tools::router::ToolCall;
use crate::tools::tool_dispatch_trace::scope_tool_dispatch_timing;

impl DispatchSupervisor {
    /// Runs only for the abort that owns the terminal outcome.
    pub(in crate::tools::parallel) async fn settle_cancelled(
        &mut self,
        dispatch_handle: AbortOnDropHandle<Result<AnyToolResult, FunctionCallError>>,
        cancelled_before_admission: bool,
    ) -> Result<AnyToolResult, FunctionCallError> {
        let cleanup_policy = self.cleanup_policy;
        let abort_session = Arc::clone(&self.abort_invocation.session);
        let abort_source = self.abort_invocation.source.clone();
        let hook_entered = self.hook_effects.fetch_or(
            TOOL_HOOK_CLOSED, std::sync::atomic::Ordering::AcqRel,
        ) & TOOL_HOOK_ENTERED != 0;
        let interrupted =
            is_ordinary_turn_interruption(abort_source.cancellation_cause());
        let journal_nested_cancellation = self.dispatch_state
            .cancelled_nested_attempt(abort_source.cancellation_cause()).is_some();
        if !journal_nested_cancellation {
            drop(self.deadline_gate.take());
        }
        let mut cancellation_recovery: Option<serde_json::Value>;
        let secs = self.started.elapsed().as_secs_f32();
        self.abort_dispatch_span.record("aborted", true);
        if cancelled_before_admission {
            cancellation_recovery = Some(serde_json::json!({
                "kind": "cancellation_recovery",
                "effects_state": codex_protocol::tool_failure::ToolEffectsState::None,
                "retry_safe":false,
                "required_action":"This call did not reach admission; preserve effects of earlier calls and retry only if still authorized.",
            }));
            dispatch_handle.abort();
            match dispatch_handle.await {
                Ok(result) => return result,
                Err(err) if err.is_cancelled() => {}
                Err(err) => return Err(ToolCallRuntime::tool_task_join_error(err)),
            }
            self.timing.mark_handler_exit_if_entered();
        } else {
            if cleanup_policy.wait_for_runtime_cancellation {
                self.runtime_cancellation_token.cancel();
            }
            let cleanup = supervise_cancelled_dispatch_cleanup(
                dispatch_handle,
                cleanup_policy,
                self.abort_invocation.clone(),
                Arc::clone(&self.timing),
            );
            if cleanup_policy.requires_terminal_cleanup() || journal_nested_cancellation {
                // A retained exec process is part of the turn's terminal
                // ownership barrier. Observe the handler and process
                // retirement before publishing TurnAborted, within the
                // supervised cleanup budget.
                // State commits likewise publish their update before the response.
                // A cancelled finite nested call
                // must account for that invocation before releasing it.
                cancellation_recovery = cleanup.await;
            } else {
                // Other runtimes retain their owned dispatch future in a
                // supervised task so user-visible cancellation does not wait
                // for teardown beyond the terminal result they already own.
                cancellation_recovery = Some(serde_json::json!({
                    "kind": "cancellation_recovery",
                    "cleanup_state": "pending",
                    "effects": crate::tools::context::ToolEffectRecovery::unknown(
                        None,
                        Some("Runtime cleanup is still supervised in the background; cancellation does not establish that effects stopped."),
                    ),
                }));
                abort_session.terminal_tasks.spawn(cleanup);
            }
        }
        cleanup_policy.reconcile_effects(
            &mut cancellation_recovery,
            hook_entered,
            cancelled_before_admission,
        );
        // Required state/process cleanup has joined. Lifecycle observers
        // do not extend the turn's durable-commit barrier.
        drop(self.commit_guard.take());
        // Hook rewrites can happen before admission. The patch
        // owner retains the amended code until its single-use
        // receipt is consumed under the mutation gate.
        let patch_retry = abort_session.services.retained_patches.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .recovery_for_call(&self.call.call_id);
        if let Some(retry) = patch_retry {
            let receipt = serde_json::json!({"kind": "retained_patch_recovery", "retry": retry});
            let recovery = cancellation_recovery.get_or_insert_with(|| serde_json::json!({}));
            recovery["retained_patch_recovery"] = receipt;
        }
        let mut response = ToolCallRuntime::aborted_response(&self.call, secs, &self.abort_invocation);
        if let Some(recovery) = cancellation_recovery {
            response.result = Box::new(AbortedToolOutput {
                message: ToolCallRuntime::abort_message_for(&self.abort_invocation, &self.call, secs),
                recovery: Some(recovery),
            });
        }
        record_synthetic_terminal_attempt(
            &self.abort_invocation, &mut response, &self.dispatch_state,
        ).await;
        drop(self.deadline_gate.take());
        scope_tool_dispatch_timing(
            Arc::clone(&self.timing),
            install_synthetic_terminal_projection(
                &self.abort_invocation,
                &mut response,
            ),
        )
        .await;
        notify_tool_aborted(
            abort_session.as_ref(),
            self.abort_invocation.step_context.turn.as_ref(),
            self.call.call_id.as_str(),
            &self.call.tool_name,
            abort_source,
        )
        .await;
        // Only the abort owner, not a failed tool result or a
        // late enclosing turn terminal, can mark this outcome.
        if interrupted {
            self.timing.record_outcome(codex_turn_timing::ToolDispatchOutcome::Interrupted.as_str());
        }
        Ok(response)
    }
}

impl ToolCallRuntime {
    pub(in crate::tools::parallel) fn aborted_response(call: &ToolCall, secs: f32, invocation: &ToolInvocation) -> AnyToolResult {
        AnyToolResult::new(
            call.call_id.clone(),
            call.payload.clone(),
            Box::new(AbortedToolOutput {
                message: Self::abort_message_for(invocation, call, secs),
                recovery: None,
            }),
        )
    }

    /// Renders a cancelled call from whatever origin recorded itself.
    ///
    /// The call's own cause wins over the turn's: a nested runtime deadline is
    /// more specific than the turn tearing down around it. Only a cancellation
    /// no origin recorded falls back to the historical user wording.
    pub(in crate::tools::parallel) fn abort_message_for(invocation: &ToolInvocation, call: &ToolCall, secs: f32) -> String {
        let cause = invocation.source.cancellation_cause().or_else(|| {
            invocation
                .step_context
                .turn
                .cancellation_cause
                .get()
                .cloned()
        });
        match cause {
            Some(cause) => Self::abort_message_with_reason(call, secs, &cause.describe()),
            None => Self::abort_message(call, secs),
        }
    }

    fn abort_message(call: &ToolCall, secs: f32) -> String {
        Self::abort_message_with_reason(call, secs, "aborted by user")
    }

    fn abort_message_with_reason(call: &ToolCall, secs: f32, reason: &str) -> String {
        if call.tool_name == codex_tools::ToolName::plain(crate::tools::EXEC_COMMAND_TOOL_NAME) {
            format!("Wall time: {secs:.1} seconds\n{reason}")
        } else {
            format!("{reason} after {secs:.1}s")
        }
    }
}
