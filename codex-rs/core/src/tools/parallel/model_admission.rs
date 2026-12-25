//! Model-emitted calls: eager-read eligibility, steering and admission.

use codex_protocol::error::CodexErr;
use crate::agent::task_capabilities::TypedToolClass;
use crate::scoped_workspace_gate::WORKSPACE_GATE_CALL;
use crate::scoped_workspace_gate::WorkspaceGateCall;
use crate::tools::router::ToolCall;

use super::*;
use crate::tools::parallel::direct_evidence::DirectEvidenceSlots;
use crate::tools::parallel::direct_settlement::ReturnedDirectCall;
use super::timing::ToolCallTimingGuard;
use super::timing::tool_dispatch_outcome;
use crate::tools::parallel::workspace_classification::classify_workspace_call_at_admission_with_scope;
use crate::tools::parallel::workspace_classification::refreshes_native_command_dependencies;

impl ToolCallRuntime {
    /// Reuse must not bypass either phase of a configured tool hook.
    /// Whether a hook before or after this call may see or change it.
    pub(in crate::tools) fn dispatch_hook_may_run(&self, call: &ToolCall) -> bool {
        let hooks = self.session.hooks();
        match self.step_context.tool_router() {
            Some(router) => {
                router.pre_tool_use_hook_may_run(&hooks, call)
                    || router.post_tool_use_hook_may_run(&ToolInvocation {
                        session: Arc::clone(&self.session),
                        step_context: Arc::clone(&self.step_context),
                        cancellation_token: CancellationToken::new(),
                        tracker: Arc::clone(&self.tracker),
                        call_id: call.call_id.clone(),
                        tool_name: call.tool_name.clone(),
                        source: ToolCallSource::Direct,
                        payload: call.payload.clone(),
                    })
            }
            None => {
                hooks.has_handler_for(codex_protocol::protocol::HookEventName::PreToolUse)
                    || hooks.has_handler_for(codex_protocol::protocol::HookEventName::PostToolUse)
            }
        }
    }

    /// Classify the resolved handler, not the public group envelope. Selected
    /// completion waits observe cancellation, not the ordinary input queue.
    fn tool_yields_on_steering(semantic: &codex_tools::ToolName, payload: &ToolPayload) -> bool {
        if semantic == &codex_tools::ToolName::plain("wait_agent") {
            return matches!(payload, ToolPayload::Function { arguments }
                if serde_json::from_str::<serde_json::Value>(arguments)
                    .is_ok_and(|args| args["targets"].is_null()));
        }
        crate::tools::code_mode::is_orchestration_tool_name(semantic)
            || semantic == &codex_tools::ToolName::plain("sleep")
    }

    pub(crate) fn take_eager_read_eligibility_with_proof(
        &self,
        call: &ToolCall,
        earlier_calls_eligible: &mut bool,
        read_only: bool,
    ) -> bool {
        let typed_read = self.step_context.tool_router().is_some_and(|router| {
            matches!(
                router.classify_tool_name(self.step_context.turn.as_ref(), &call.tool_name),
                TypedToolClass::ReadSearch
            )
        });
        // Hooks can change a read into a writer. Such commands must wait for
        // ordinary dispatch, where the rewritten input is classified again.
        let safe_read = typed_read
            || (read_only
                && call.tool_name.namespace.is_none()
                && call.tool_name.name.as_str() == crate::tools::EXEC_COMMAND_TOOL_NAME
                && !self.dispatch_hook_may_run(call));
        let parallel_read = safe_read
            && self
                .step_context
                .tool_router()
                .is_some_and(|router| router.tool_supports_parallel(call));
        let eligible = *earlier_calls_eligible && safe_read;
        // A serial read is still safe to overlap with the provider response.
        // Close the prefix after admitting it so later calls cannot overtake
        // the serial handler.
        *earlier_calls_eligible = eligible && parallel_read;
        eligible
    }

    pub(crate) async fn handle_model_tool_call_with_admission(
        self,
        call: ToolCall,
        cancellation_token: CancellationToken,
        timing: Arc<ToolDispatchTiming>,
        admission_hint: Option<WorkspaceAdmission>,
        authoring_epoch: u64,
    ) -> Result<ToolCallCompletion, CodexErr> {
        // Admit the exact registered outer control before resolving its operation.
        // A grouped control may select a private member; naming that member
        // directly does not confer the group's authority.
        let router = self.step_context.tool_router();
        let exposure = router.and_then(|router| router.tool_exposure(&call.tool_name));
        let Some(router) = router.filter(|_| {
            exposure == Some(crate::tools::registry::ToolExposure::DirectModelOnly)
        }) else {
            return Ok(self.refuse_model_tool_call_outside_code_mode(call, exposure, timing));
        };
        let resolved = match router.resolve_tool_call(call.clone()) {
            Ok(resolved) => resolved,
            Err(error) => return Ok(self.reject_unresolved_model_tool_call(call, error, timing)),
        };
        // An eager classification of the group envelope is not evidence for
        // the selected operation. Reclassify its original argument contract.
        let admission_hint = if resolved.call() == &call { admission_hint } else { None };
        let call = resolved.call().clone();
        let tool_call_timing_guard = ToolCallTimingGuard::capture_for_turn(
            Arc::clone(&timing),
            Arc::clone(&self.step_context.turn.turn_timing_state),
            &self.session.thread_id,
            &self.step_context.turn.sub_id,
            &call,
            &ToolCallSource::Direct,
        );
        let tool_class = self
            .step_context
            .tool_router()
            .map_or(TypedToolClass::Unknown, |router| {
                router.classify_tool_name(self.step_context.turn.as_ref(), &call.tool_name)
            });
        let authoritative_direct_wait = matches!(&tool_class, TypedToolClass::AgentCommunication);
        let semantic_tool_name = self.semantic_tool_name(&call.tool_name);
        let passive_poll = self
            .step_context
            .tool_router()
            .is_some_and(|router| is_passive_workspace_poll(router, &call));
        let signal_registration = self.register_direct_signal(&call, &semantic_tool_name);
        let gate_call = WorkspaceGateCall {
            tool_name: call.tool_name.to_string(),
            call_id: call.call_id.clone(),
        };
        let steering = (!Self::tool_yields_on_steering(&semantic_tool_name, &call.payload))
            .then(|| (Arc::clone(&self.session), cancellation_token.clone()));
        let execution = WORKSPACE_GATE_CALL.scope(gate_call, crate::tools::tool_dispatch_trace::scope_tool_blocking_timing(Arc::clone(&timing), async move {
            self.ensure_execution_allowed().map_err(|error| CodexErr::Fatal(error.to_string()))?;
            timing.mark_first_poll();
            let _tool_call_timing_guard = tool_call_timing_guard;
            let command_dependencies_at_dispatch =
                refreshes_native_command_dependencies(semantic_tool_name.name.as_str());
            let (workspace_call_classification, command_access) = match admission_hint {
                Some(classification) => classification,
                None => classify_workspace_call_at_admission_with_scope(
                    call.tool_name.name.to_string(),
                    call.payload.clone(),
                    &self.step_context,
                    !command_dependencies_at_dispatch,
                ).await.map_err(|error| CodexErr::Fatal(workspace_admission_error(error)))?,
            };
            let workspace_call_classification = native_file_classification(
                workspace_call_classification, call.tool_name.name.as_str(), &call.payload,
                // Dispatch owns the one late native dependency refresh.
                &self.step_context, false,
            ).await.map_err(|error| CodexErr::Fatal(error.to_string()))?;
            let dispatch_hook_may_run = self.dispatch_hook_may_run(&call);
            // A matching hook can change the wait or require its own effects.
            // The owner snapshot alone cannot stand in for that dispatch.
            if !dispatch_hook_may_run
                && let Some(registration) = signal_registration.as_ref()
                && let Some(completion) = self.answer_redundant_call(&call, &timing, registration).await
            {
                return Ok(completion);
            }
            let signal_ordinal = signal_registration
                .as_ref()
                .map(|registration| registration.ordinal);
            let evidence_slots = DirectEvidenceSlots::open(
                workspace_call_classification.observes_workspace,
                dispatch_hook_may_run,
                passive_poll,
                command_dependencies_at_dispatch,
            );
            let dispatch_state = Arc::new(ToolDispatchState::new());
            let future = self.clone().handle_tool_call_with_source_and_timing(
                &call.call_id,
                Ok(resolved),
                ToolCallSource::Direct,
                cancellation_token,
                Arc::clone(&timing),
                evidence_slots.context((workspace_call_classification.clone(), command_access), &dispatch_state),
            );
            let result = future.await;
            let code_mode = crate::tools::code_mode::is_orchestration_tool_name(&semantic_tool_name);
            if code_mode && let Err(error) = &result {
                self.report_code_mode_failure(&semantic_tool_name, &call.call_id, None, &error.to_string());
            }
            let mut evidence = evidence_slots.collect(workspace_call_classification);
            timing.record_outcome(tool_dispatch_outcome(&result).as_str());
            timing.mark_output_collected();
            evidence.observe_mutation(&self.tracker, matches!(&result, Err(FunctionCallError::Fatal(_)))).await;
            ReturnedDirectCall {
                runtime: &self,
                call,
                semantic_tool_name,
                code_mode,
                passive_poll,
                authoritative_direct_wait,
                signal_ordinal,
                timing,
                dispatch_state,
                evidence,
            }
            .settle(result)
            .await
        }))
        .in_current_span();
        let Some((session, cancellation_token)) = steering else {
            return execution.await;
        };
        tokio::pin!(execution);
        tokio::select! {
            biased;
            _ = session.input_queue.wait_for_user_intent_change(authoring_epoch) => {
                cancellation_token.cancel();
                // Keep the same owner for completed results and effect/commit cleanup.
                execution.await
            }
            result = &mut execution => result,
        }
    }
}
