//! Owns settling a model call that was refused before admission.

use std::sync::Arc;

use crate::FunctionCallError;
use crate::tools::context::ToolPayload;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::parallel::completion::ToolCallCompletion;
use crate::tools::parallel::timing::ToolCallTimingGuard;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolCallSource;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;

/// Longer arguments are not worth repeating.
const FILLED_ARGUMENTS_BYTES: usize = 2 * 1024;
const NOT_TOP_LEVEL: &str = "is not a top-level tool, so nothing ran.";
const FIND_NESTED_TOOL: &str =
    "Call `exec` and use `ALL_TOOL_NAMES` or `resolve_tool(name)` in the cell to find the nested tool you need.";

#[derive(Clone, Copy, Eq, PartialEq)]
enum RejectionPhase {
    NativeGroupResolution,
    CodeModeAdmission,
}

impl RejectionPhase {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::NativeGroupResolution => "native_group_resolution",
            Self::CodeModeAdmission => "code_mode_admission",
        }
    }
}

impl ToolCallRuntime {
    pub(crate) fn record_rejected_tool_call(
        &self,
        tool_name: &codex_tools::ToolName,
        payload: &ToolPayload,
        call_id: &str,
        message: &str,
    ) {
        if let Some(collector) = &self.sampling_request_signals {
            let registration = collector.register_deterministic_tool_call_with_reuse(
                &self.semantic_tool_name(tool_name),
                payload,
                call_id,
                crate::tools::registry::TerminalFailureReuse::Never,
            );
            // A parse rejection is diagnostic evidence, not task termination
            // and not permission to suppress future potentially effectful work.
            collector.record_failure(
                registration.ordinal,
                &format!("argument-parse:{message}"),
                false,
                None,
                None,
            );
        }
    }
}

impl ToolCallRuntime {
    pub(in crate::tools::parallel) fn reject_unresolved_model_tool_call(
        &self,
        call: ToolCall,
        error: FunctionCallError,
        timing: Arc<ToolDispatchTiming>,
    ) -> ToolCallCompletion {
        use codex_protocol::tool_failure::ToolFailure;
        use codex_protocol::tool_failure::ToolFailureCode;

        let failure = match error {
            FunctionCallError::RespondToModel(message) => {
                ToolFailure::no_effects(ToolFailureCode::InvalidInput, message)
            }
            error => error.failure(),
        };
        self.reject_model_tool_call_before_dispatch(call, failure, RejectionPhase::NativeGroupResolution, timing)
    }

    /// Code Mode is the only route to ordinary tools. The model may call only
    /// the core-owned top-level controls registered `DirectModelOnly` (`exec`,
    /// `wait`, user interaction and agent coordination). Any other model-origin
    /// call is refused here, before hooks, workspace admission or dispatch,
    /// and is never rerouted; its paired result says how to run it in `exec`.
    pub(in crate::tools::parallel) fn refuse_model_tool_call_outside_code_mode(
        &self,
        call: ToolCall,
        exposure: Option<crate::tools::registry::ToolExposure>,
        timing: Arc<ToolDispatchTiming>,
    ) -> ToolCallCompletion {
        use crate::tools::registry::ToolExposure;
        use codex_protocol::tool_failure::ToolFailure;
        use codex_protocol::tool_failure::ToolFailureCode;

        let name = call.tool_name.to_string();
        let nested = matches!(
            exposure,
            Some(ToolExposure::Direct | ToolExposure::Deferred)
        );
        let (message, next_action) = if nested {
            (
                format!(
                    "`{name}` {NOT_TOP_LEVEL} Ordinary tools run only inside Code Mode: call `exec` and invoke it in the cell."
                ),
                match &call.payload {
                    codex_tools::ToolPayload::Function { arguments } if arguments.len() <= FILLED_ARGUMENTS_BYTES
                        && serde_json::from_str::<serde_json::Value>(arguments).is_ok_and(|value| value.is_object()) =>
                    {
                        format!("Call `exec` with `text(await resolve_tool({name:?})({arguments}))`.")
                    }
                    _ => format!("Call `exec` with `text(await resolve_tool({name:?})(args))`, passing the same arguments."),
                },
            )
        } else {
            (
                format!(
                    "`{name}` {NOT_TOP_LEVEL} The model can call only `exec`, `wait` and the other tools listed in this request; ordinary tools run only inside Code Mode."
                ),
                FIND_NESTED_TOOL.to_string(),
            )
        };
        let mut failure = ToolFailure::no_effects(ToolFailureCode::InvalidInput, message);
        failure.safe_next_actions = vec![next_action];
        failure.details = Some(serde_json::json!({
            "tool": name,
            "route": codex_code_mode::PUBLIC_TOOL_NAME,
            "registered_nested": nested,
        }));
        self.reject_model_tool_call_before_dispatch(call, failure, RejectionPhase::CodeModeAdmission, timing)
    }

    /// Settles a model-origin call that was refused before admission: nothing
    /// started, the call keeps its paired result, and timing and repeated-call
    /// signals record the refusal like any other failed call.
    fn reject_model_tool_call_before_dispatch(
        &self,
        call: ToolCall,
        mut failure: codex_protocol::tool_failure::ToolFailure,
        phase: RejectionPhase,
        timing: Arc<ToolDispatchTiming>,
    ) -> ToolCallCompletion {
        use codex_protocol::tool_failure::ToolDispatchState as FailureDispatchState;

        let _timing_guard = ToolCallTimingGuard::capture_for_turn(
            Arc::clone(&timing),
            Arc::clone(&self.step_context.turn.turn_timing_state),
            &self.session.thread_id,
            &self.step_context.turn.sub_id,
            &call,
            &ToolCallSource::Direct,
        );
        timing.mark_first_poll();

        if phase == RejectionPhase::CodeModeAdmission
            || crate::tools::code_mode::is_orchestration_tool_name(&self.semantic_tool_name(&call.tool_name))
        {
            self.report_code_mode_failure(&call.tool_name, &call.call_id, None, &failure.message);
        }
        let phase = phase.as_str();
        failure.dispatch_state = Some(FailureDispatchState::NotAdmitted);
        if let Some(details) = failure
            .details
            .get_or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
        {
            details.insert("phase".into(), serde_json::json!(phase));
        }
        if let Some(collector) = &self.sampling_request_signals {
            // Key the rejected envelope separately from executable arguments.
            // An invalid top-level field is part of
            // the rejection, not a dispatch instruction. Preserve raw syntax
            // errors while canonically comparing JSON envelopes.
            let rejected_payload = match &call.payload {
                ToolPayload::Function { arguments } => {
                    let identity = match serde_json::from_str::<serde_json::Value>(arguments) {
                        Ok(envelope) => serde_json::json!([phase, envelope]),
                        Err(_) => serde_json::json!([format!("{phase}_invalid_json"), arguments]),
                    };
                    ToolPayload::Function {
                        arguments: identity.to_string(),
                    }
                }
                payload => payload.clone(),
            };
            // Record unchanged repeats without suppressing routing.
            let registration = collector.register_deterministic_tool_call_with_reuse(
                &call.tool_name,
                &rejected_payload,
                &call.call_id,
                crate::tools::registry::TerminalFailureReuse::Never,
            );
            collector.record_failure(
                registration.ordinal,
                &failure.message,
                false,
                None,
                Some(&failure),
            );
        }

        // A client `tool_search` output carries no message; the structured
        // refusal reaches the model as its bounded discovery diagnostic.
        let error = FunctionCallError::structured(failure);
        let failure_detail = Self::search_failure_detail(&call, &error);
        let response = Self::failure_response_for_message(&call, error.model_message());
        self.measure_undispatched_result(&call.call_id, &timing, &Err(error));
        timing.record_outcome(codex_turn_timing::ToolDispatchOutcome::Failure.as_str());
        timing.mark_output_collected();
        ToolCallCompletion {
            failure_detail,
            ..ToolCallCompletion::nonterminal(response)
        }
    }
}
