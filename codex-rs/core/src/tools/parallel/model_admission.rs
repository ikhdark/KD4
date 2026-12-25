//! Model-emitted calls: eager-read eligibility, steering, admission and ordered result evidence.

use codex_protocol::error::CodexErr;
use codex_tools::ToolOutputOutcome;
use crate::agent::task_capabilities::TypedToolClass;
use crate::scoped_workspace_gate::WORKSPACE_GATE_CALL;
use crate::session::turn_execution::AuthoritativeWaitDisposition;
use crate::scoped_workspace_gate::WorkspaceGateCall;
use crate::tools::parallel::required_terminal::RequiredToolTerminal;
use crate::tools::router::ToolCall;

use super::*;
use crate::tools::parallel::required_terminal::required_tool_terminal;
use crate::tools::parallel::repeat_suppression::reused_failure_diagnosis;
use super::completion::settles_interrupted_tool_call;
use super::timing::ToolCallTimingGuard;
use super::timing::tool_dispatch_outcome;
use crate::tools::parallel::workspace_classification::classify_workspace_call_at_admission_with_scope;
use crate::tools::parallel::workspace_classification::refreshes_native_command_dependencies;

impl ToolCallRuntime {
    /// Reuse must not bypass either phase of a configured tool hook.
    pub(super) fn pre_tool_use_hook_may_run(&self, call: &ToolCall) -> bool {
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
                && !self.pre_tool_use_hook_may_run(call));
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
        let failure_reuse = self.step_context.tool_router().map_or(
            crate::tools::registry::TerminalFailureReuse::Never,
            |router| router.terminal_failure_reuse(&call.tool_name),
        );
        let signal_registration = self.sampling_request_signals.as_ref().map(|collector| {
            if let Some(router) = self.step_context.tool_router() {
                collector.register_runtime_semantics(
                    &semantic_tool_name,
                    router.semantic_capabilities(&call.tool_name),
                );
            }
            collector.register_deterministic_tool_call_with_reuse(
                &semantic_tool_name,
                &call.payload,
                &call.call_id,
                failure_reuse,
            )
        });
        let signal_collector = self.sampling_request_signals.clone();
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
            let pre_tool_use_hook_may_run = self.pre_tool_use_hook_may_run(&call);
            if !pre_tool_use_hook_may_run
                && let Some(registration) = signal_registration.as_ref()
                && let Some(guard) = registration.suppressed_failure.as_ref()
            {
                let message = reused_failure_diagnosis(&call.tool_name, &guard.failure_fingerprint);
                let response = self.suppressed_function_response(call, &timing, message, None);
                if let Some(signal_collector) = signal_collector.as_ref() {
                    signal_collector.record_suppressed_failure(
                        registration.ordinal,
                        &guard.failure_fingerprint,
                    );
                }
                return Ok(ToolCallCompletion::nonterminal(response));
            }

            // A matching hook can change the wait or require its own effects.
            // The owner snapshot alone cannot stand in for that dispatch.
            if !pre_tool_use_hook_may_run
                && let Some(registration) = signal_registration.as_ref()
                && let Some(guard) = registration.blocked_wait_guard.as_ref()
                && let Some(snapshot) = crate::tools::handlers::multi_agents_v2::wait::inspect_authoritative_wait_snapshot(
                        self.session.as_ref(),
                        self.step_context.turn.as_ref(),
                        &guard.assignment_ids,
                    )
                    .await
            {
                if snapshot.owner == guard.owner
                    && snapshot.state_revision == guard.state_revision
                {
                    let response = self.suppressed_function_response(
                        call,
                        &timing,
                        serde_json::json!({
                            "kind": "authoritative_wait_suppression",
                            "disposition": AuthoritativeWaitDisposition::Blocked.as_str(),
                            "owner": guard.owner,
                            "state_revision": guard.state_revision,
                            "reason": "the exact authoritative wait remains blocked at the same owner revision; act on the blocker or report it",
                        })
                        .to_string(),
                        Some(false),
                    );
                    if let Some(signal_collector) = signal_collector.as_ref() {
                        signal_collector
                            .record_suppressed_result(registration.ordinal, &response);
                    }
                    // The owner revision proves this retry is redundant;
                    // it cannot terminate the caller or its other work.
                    return Ok(ToolCallCompletion::nonterminal(response));
                }
                if let Some(signal_collector) = signal_collector.as_ref() {
                    signal_collector
                        .clear_blocked_wait_guard(&guard.owner, &guard.state_revision);
                }
            }
            let signal_ordinal = signal_registration
                .as_ref()
                .map(|registration| registration.ordinal);
            let observes_workspace = workspace_call_classification.observes_workspace;
            // The dispatch lane fills this slot only after it owns the
            // repository lease. The outer direct-call path then retains
            // evidence registration without observing a pre-admission state.
            let workspace_evidence_baseline_slot = (observes_workspace || pre_tool_use_hook_may_run).then(|| {
                Arc::new(Mutex::new(None))
            });
            let history_gate_slot = (observes_workspace && !passive_poll)
                .then(|| Arc::new(Mutex::new(None)));
            let mutation_tracker = Arc::clone(&self.tracker);
            let error_call = call.clone();
            let owner_tool_name = call.tool_name.clone();
            let owner_payload = call.payload.clone();
            let direct_workspace_classifications =
                command_dependencies_at_dispatch.then(|| Arc::new(Mutex::new(None)));
            let evidence_timing = Arc::clone(&timing);
            let dispatch_state = Arc::new(ToolDispatchState::new());
            let future = self.clone().handle_tool_call_with_source_and_timing(
                &call.call_id,
                Ok(resolved),
                ToolCallSource::Direct,
                cancellation_token,
                timing,
                ToolCallWorkspaceEvidenceContext {
                    workspace_admission_hint: Some((workspace_call_classification.clone(), command_access)),
                    direct_workspace_classifications: direct_workspace_classifications.clone(),
                    baseline_slot: workspace_evidence_baseline_slot.clone(),
                    history_gate_slot: history_gate_slot.clone(),
                    admitted_revision: None,
                    dispatch_state: Some(Arc::clone(&dispatch_state)),
                },
            );
            let result = future.await;
            let code_mode = crate::tools::code_mode::is_orchestration_tool_name(&semantic_tool_name);
            if code_mode && let Err(error) = &result {
                self.report_code_mode_failure(&semantic_tool_name, &error_call.call_id, None, &error.to_string());
            }
            let (workspace_call_classification, rewritten_classification) =
                direct_workspace_classifications
                    .and_then(|slot| {
                        slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
                    })
                    .unwrap_or((workspace_call_classification, None));
            let mut history_gate = history_gate_slot.and_then(|slot| {
                slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
            });
            let captured_workspace_baseline = workspace_evidence_baseline_slot.and_then(|slot| {
                let mut slot = slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                slot.take()
            });
            let (workspace_revision_before, mutation_revision_before) =
                captured_workspace_baseline.unzip();
            evidence_timing.record_outcome(tool_dispatch_outcome(&result).as_str());
            evidence_timing.mark_output_collected();
            let fatal = matches!(&result, Err(FunctionCallError::Fatal(_)));
            let mutation_advanced = match (fatal, mutation_revision_before) {
                (true, _) | (_, None) => false,
                (false, Some(before)) => crate::tools::tool_dispatch_trace::observe_resource_wait(
                    "resource:diff_tracker",
                    mutation_tracker.lock(),
                ).await.current_mutation_revision() > before,
            };
            match result {
                Ok(mut response) => {
                    let captured_current = !response.workspace_source_invalidated;
                    let outcome_context = response.outcome_context();
                    let mut original_signal = response.sampling_request_signal();
                    if let Some(revision) = mutation_revision_before {
                        original_signal.get_or_insert_with(|| serde_json::json!({}))
                            ["validation_mutation_revision"] = serde_json::json!(revision);
                    }
                    let signal = self.step_context.environments.primary()
                        .and_then(|environment| crate::session::turn_execution::validation_scope_signal(
                            &semantic_tool_name, &response.payload, original_signal.clone(),
                            response.source_dependencies.as_ref(),
                            self.step_context.turn.config.cwd.as_path(),
                            &environment.environment_id,
                        )).or(original_signal);
                    let required_terminal =
                        required_tool_terminal(&error_call, outcome_context, signal.as_ref());
                    let owner_key = response.deterministic_continuation_owner_key();
                    if code_mode {
                        // Runtime packets already publish their cell and nested
                        // items. Wrapper failures and aborted dispatches do not.
                        let report = |message: &str| self.report_code_mode_failure(
                            &semantic_tool_name, &error_call.call_id, owner_key.as_deref(), message,
                        );
                        if let Some(signal) = &signal {
                            for key in ["post_tool_context_error", "required_accounting_error"] {
                                if let Some(message) = signal[key].as_str() {
                                    report(message);
                                }
                            }
                        }
                        if response.result.model_delivery_unavailable() {
                            report(crate::tools::registry::UNAVAILABLE_MODEL_PROJECTION);
                        }
                        if owner_key.is_none()
                            && (matches!(outcome_context.outcome, ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut)
                                || required_terminal.is_some())
                        {
                            let reason = response.result.tool_failure().map(|failure| failure.message)
                                .unwrap_or_else(|| response.result.log_preview());
                            report(&reason);
                        }
                    }
                    let mut pending_receipts = Vec::new();
                    let carried_identities = response.deterministic_continuation_receipts()
                        .iter()
                        .filter_map(codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt::runtime_identity)
                        .collect::<std::collections::HashSet<_>>();
                    if let Some(owner_key) = owner_key.as_deref() {
                        let mut continuations = self
                            .session
                            .services
                            .code_mode_service
                            .owner_drained_continuation_snapshot(owner_key);
                        // A clean cell already consumed these pages into its
                        // computed answer. Retain custody until admission, but
                        // do not reattach their raw pages to that same carrier.
                        continuations.retain(|continuation| continuation.receipt.runtime_identity()
                            .is_none_or(|identity| !carried_identities.contains(&identity)));
                        let accepted = response.merge_owner_drained_continuations(continuations);
                        if let Some(collector) = &signal_collector {
                            collector
                                .record_accepted_deterministic_continuation_receipts(&accepted);
                        }
                        pending_receipts.extend(accepted);
                    }
                    let receipts = response.deterministic_continuation_receipts();
                    if let Some(collector) = &signal_collector {
                        collector.record_accepted_deterministic_continuation_receipts(&receipts);
                    }
                    pending_receipts.extend(receipts);
                    let pending_continuation_ack = owner_key.as_ref()
                        .filter(|_| !pending_receipts.is_empty())
                        .map(|owner_key| crate::tools::code_mode::PendingContinuationAcknowledgment {
                            owner_key: owner_key.clone(),
                            receipts: pending_receipts,
                        });
                    let canonical_artifact_required = response.requires_canonical_artifact();
                    let rewritten = Some(&response.payload)
                        .filter(|payload| *payload != &owner_payload);
                    let executed_workspace_call_classification =
                        if let Some(classification) = rewritten_classification.filter(|_| rewritten.is_some()) {
                            classification
                        } else {
                            executed_workspace_classification(
                                &workspace_call_classification,
                                owner_tool_name.name.as_str(),
                                rewritten,
                                &self.step_context,
                            ).await.map_err(|error| CodexErr::Fatal(error.to_string()))?
                        };
                    let code_mode_exec = crate::tools::code_mode::is_exec_tool_name(&owner_tool_name);
                    let source_dependencies_override = owner_key.as_deref().and_then(|owner_key| {
                        signal_collector.as_ref().and_then(|collector| {
                            collector.code_mode_source_dependencies(owner_key)
                        })
                    })
                    .or_else(|| {
                        // A completed cell's nested observations are authoritative.
                        // Generic projection of the carrier cannot distinguish
                        // no repository reads from an unscoped repository read.
                        if code_mode_exec && owner_key.is_some() && signal_collector.is_some() {
                            None
                        } else {
                            response.projected_source_dependencies().cloned()
                        }
                    });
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
                        crate::tools::registry::model_delivery_unavailable_receipt(&error_call.call_id)
                    });
                    let handler_started = dispatch_state.handler_started();
                    let result_settlement = dispatch_state.result_settlement();
                    let settled_for_interruption = handler_started
                        && required_terminal.is_none()
                        && failure_detail.is_none()
                        && signal.as_ref().is_none_or(|signal| {
                            signal.get("post_tool_context_error").is_none()
                                && signal.get("required_accounting_error").is_none()
                        })
                        && settles_interrupted_tool_call(
                            &error_call,
                            result_settlement,
                            outcome_context.outcome,
                            !crate::tools::code_mode::is_orchestration_tool_name(&owner_tool_name)
                                || signal.as_ref().is_some_and(|signal| {
                                    signal[crate::tools::code_mode::INTERRUPTION_CHECKPOINT_SIGNAL] == true
                                }),
                        );
                    // A recovery locator does not invalidate the command owner's
                    // independent settlement proof on an interrupt.
                    let failure_detail = failure_detail.or_else(|| response.take_cell_recovery_receipt());
                    response.reconcile_settled_history_candidate(&self.session).await;
                    let producer_response = (signal_collector.is_some()
                        && signal_ordinal.is_some()
                        && response.operation_history.is_some())
                    .then(|| response.response_before_operation_history());
                    let response = response.into_response();
                    evidence_timing.record_output_projection(projection_started.elapsed());
                    // Code-mode carriers capture their baseline after the handler.
                    // Include that wait, not just the following registration, in
                    // the post-handler workspace-evidence phase.
                    let evidence_capture_started = Instant::now();
                    let (workspace_revision_before, evidence_classification) =
                        if code_mode_exec {
                            match source_dependencies_override.as_ref() {
                                Some(source_dependencies) => {
                                    let classification =
                                        crate::tool_history::WorkspaceCallClassification {
                                            observes_workspace: true,
                                            // A union of paths carries no completeness proof:
                                            // failed or unretained children can be absent from
                                            // the nested ledger. Exact children stay independently current.
                                            source_scope_complete: false,
                                            workspace_cwd: self
                                                .step_context
                                                .turn
                                                .config
                                                .cwd
                                                .clone()
                                                .to_path_buf(),
                                            source_dependencies: source_dependencies.clone(),
                                        };
                                    let baseline = WorkspaceEvidenceBaseline;
                                    (Some(baseline), classification)
                                }
                                None => {
                                    self.session
                                        .register_non_workspace_code_mode_call(
                                            error_call.call_id.clone(),
                                        )
                                        .await;
                                    (None, workspace_call_classification.clone())
                                }
                            }
                        } else {
                            let workspace_revision_before = workspace_revision_before.filter(|_| {
                                workspace_evidence_baseline_is_compatible(
                                    &workspace_call_classification,
                                    &executed_workspace_call_classification,
                                )
                            });
                            (
                                workspace_revision_before,
                                executed_workspace_call_classification,
                            )
                        };

                    if handler_started && !passive_poll {
                        self.register_workspace_evidence_for_response(
                            WorkspaceEvidenceAfterCall {
                                response: &response,
                                captured_current,
                                baseline: workspace_revision_before,
                                source_dependencies_override,
                                classification: &evidence_classification,
                                workspace_gate_guard: history_gate.take(),
                            },
                            mutation_advanced,
                        ).await;
                    }
                    if evidence_classification.observes_workspace {
                        evidence_timing
                            .record_workspace_evidence_after(evidence_capture_started.elapsed());
                    }
                    if let (Some(collector), Some(ordinal)) = (&signal_collector, signal_ordinal) {
                        if delivery_limited {
                            collector.note_starved_cell_output();
                        }
                        collector.record_direct_wait_owner_result(
                            authoritative_direct_wait,
                            &semantic_tool_name,
                            &owner_payload,
                            signal.as_ref(),
                            &response,
                        );
                        collector.record_response_result(
                            ordinal,
                            outcome_context,
                            signal,
                            producer_response.as_ref().unwrap_or(&response),
                            canonical_artifact_required,
                            result_settlement,
                        );
                    }
                    Ok(ToolCallCompletion {
                        response,
                        failure_detail,
                        required_terminal,
                        settled_for_interruption,
                        pending_continuation_ack,
                    })
                }
                Err(FunctionCallError::Fatal(message)) => {
                    if let (Some(collector), Some(ordinal)) = (&signal_collector, signal_ordinal) {
                        collector.record_failure(
                            ordinal, &format!("fatal:{message}"), true, None, None,
                        );
                    }
                    Err(CodexErr::Fatal(message))
                }
                Err(other) => {
                    let terminal_cause = required_tool_error_terminal_cause(&other);
                    let handler_started = dispatch_state.handler_started();
                    let error_settlement = dispatch_state.error_settlement();
                    let settled_for_interruption = handler_started
                        && terminal_cause.is_none()
                        && settles_interrupted_tool_call(
                            &error_call,
                            error_settlement,
                            ToolOutputOutcome::Failure,
                            !crate::tools::code_mode::is_orchestration_tool_name(&owner_tool_name),
                        );
                    if let (Some(collector), Some(ordinal)) = (&signal_collector, signal_ordinal) {
                        let owner_failure = other.failure();
                        collector.record_failure(
                            ordinal,
                            &owner_failure.model_message(),
                            terminal_cause.is_some(),
                            error_settlement,
                            Some(&owner_failure),
                        );
                    }
                    let failure_detail = Self::search_failure_detail(&error_call, &other);
                    let terminal_reason = other.failure().message;
                    let response = Self::failure_response(error_call.clone(), other);
                    let evidence_capture_started = Instant::now();
                    if handler_started && !passive_poll {
                        self.register_workspace_evidence_for_response(
                            WorkspaceEvidenceAfterCall {
                                response: &response,
                                captured_current: false,
                                baseline: workspace_revision_before,
                                source_dependencies_override: None,
                                classification: &workspace_call_classification,
                                workspace_gate_guard: history_gate.take(),
                            },
                            mutation_advanced,
                        ).await;
                    }
                    if observes_workspace {
                        evidence_timing
                            .record_workspace_evidence_after(evidence_capture_started.elapsed());
                    }
                    Ok(ToolCallCompletion {
                        response,
                        failure_detail,
                        settled_for_interruption,
                        pending_continuation_ack: None,
                        required_terminal: terminal_cause.map(|cause| RequiredToolTerminal {
                            call_id: error_call.call_id,
                            cause,
                            message: format!(
                                "required tool `{}` {}: {terminal_reason}",
                                error_call.tool_name,
                                cause.label(),
                            ),
                        }),
                    })
                }
            }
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
