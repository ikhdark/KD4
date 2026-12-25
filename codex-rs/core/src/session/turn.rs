//! Coordinate turn startup, sampling, pressure recovery and final publication.
//! A candidate from continuation still has to pass completion hooks and input admission.

mod answer_delivery;
mod assistant_stream;
mod background_completions;
mod client_session;
mod completion;
mod completion_repair;
mod context_maintenance;
mod continuation;
mod generation_budget;
mod held_delivery;
mod input;
mod loop_state;
mod opened_project;
mod ordered_tool_delivery;
mod pending_plan;
mod plan_blocker;
mod prepared_prompt;
mod request_context;
mod request_policy;
mod request_scaffold;
mod request_settlement;
mod resolved_config_analytics;
mod sample_readiness;
mod sampling_admission;
mod sampling_attempt;
mod sampling_request;
mod sampling_retry;
pub(crate) mod terminal_read_delivery;
mod tool_surface;
mod turn_diff;

use completion::completion_stop_hook_event;
use continuation::ordinary_continuation_cause;
use continuation::record_convergence_decision;
use input::RecordedInputOutcome;
use input::drain_and_record_pending_inputs;
use input::record_inspected_inputs;
use crate::session::turn::resolved_config_analytics::track_turn_resolved_config_analytics;
use request_context::record_developer_steering;
pub(crate) use crate::session::turn::request_policy::validation_mode_base_instructions;

pub(super) use answer_delivery::NoProseAuthorization;
pub(crate) use generation_budget::LogicalGenerationBudget;
use generation_budget::report_logical_generation_budget_exhausted;

pub(super) use request_scaffold::RequestScaffoldCache;
pub(crate) use request_scaffold::build_projected_prompt;
pub(super) use tool_surface::SessionPreparedRouterCache;
pub(super) use tool_surface::agent_surface_stage;
pub(crate) use tool_surface::built_tools;

pub(crate) use crate::session::turn::sample_readiness::reconcile_turn_progress_event;
pub(crate) use crate::session::turn::sample_readiness::reconcile_turn_progress_event_async;
pub(crate) use prepared_prompt::ProviderReadOffers;
pub(crate) use prepared_prompt::prompt_token_estimates;
pub(crate) use turn_diff::send_turn_diff;

pub(crate) use context_maintenance::CONTEXT_PRESSURE_KEPT_GENERATIONS;
use pending_plan::PendingTurnPlan;
use pending_plan::commit_pending_turn_plan_effects;
use prepared_prompt::FinishReadOfferMeasurements;

use std::sync::Arc;

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::client::ModelClientSession;
use crate::client_common::Prompt;
use crate::compact::ahead::AheadCompaction;
use crate::hook_runtime::emit_hook_stop_reason;
use crate::session::PreviousTurnSettings;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::TurnExecutionControl;
use crate::tasks::TurnTaskResult;
use crate::tool_history::ModelGenerationId;
use crate::turn_diff_tracker::TurnDiffTracker;
pub(crate) use crate::session::service_tier::service_tier_for_sampling;
use crate::session::turn_failure::emit_status_affecting_turn_error;
pub(crate) use sampling_request::prepare_sampling_prompt_for_client;
pub(super) use opened_project::OpenedRemoteProject;
use pending_plan::planning_failure_with_timing;
use prepared_prompt::AdmissionRefusedProjection;
use sampling_attempt::SamplingRequestResult;
use answer_delivery::CompletionAcceptance;
use answer_delivery::accept_completion;
use client_session::open_client_session;
use completion::CompletionChecks;
use completion::run_completion_checks;
use completion_repair::AnswerRepair;
use completion_repair::MissingAnswerRepair;
use completion_repair::StopHookRepair;
use completion_repair::recover_pending_validation;
use completion_repair::repair_after_stop_hook;
use completion_repair::repair_missing_answer;
use completion_repair::repair_rejected_schema;
use context_maintenance::overflow_relief::RefusedRequestRelief;
use context_maintenance::overflow_relief::refused_request_can_be_relieved;
use context_maintenance::overflow_relief::relieve_refused_checkpoint;
use context_maintenance::overflow_relief::relieve_refused_request;
use context_maintenance::post_sampling_relief::PostSamplingRelief;
use context_maintenance::post_sampling_relief::relieve_before_continuation;
use context_maintenance::summary_is_coming;
use continuation::SettledFollowUp;
use continuation::choose_generation_request;
use continuation::decide_follow_up;
use continuation::settle_follow_up;
use generation_budget::GenerationAdmission;
use generation_budget::admit_generation;
use held_delivery::ReconciledDelivery;
use held_delivery::announce_held_delivery;
use held_delivery::reconcile_held_delivery;
use held_delivery::take_held_delivery;
use input::InitialInput;
use input::admit_initial_input;
use loop_state::TurnLoopState;
use loop_state::apply_accepted_input;
use loop_state::reset_after_manual_compaction;
use pending_plan::PendingPlanCommit;
use pending_plan::commit_pending_turn_plan;
use plan_blocker::BlockedPlanStop;
use plan_blocker::stop_on_missing_prerequisite;
use plan_blocker::stop_on_required_tool;
use request_settlement::SampledOutput;
use request_settlement::observe_sampled_output;
use request_settlement::settle_request_evidence;
use sampling_request::dispatch_logical_request;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

/// Takes initial turn input and runs a loop where, at each sampling request,
/// the model replies with either:
///
/// - requested function calls
/// - an assistant message
///
/// While it is possible for the model to return multiple of these items in a
/// single sampling request, in practice, we generally one item per sampling request:
///
/// - If the model requests a function call, we execute it and send the output
///   back to the model in the next sampling request.
/// - If the model sends only an assistant message, we record it in the
///   conversation history and consider the turn complete.
///
pub(crate) fn run_turn<'a>(
    sess: Arc<Session>,
    (turn_context, turn_extension_data): (Arc<TurnContext>, Arc<codex_extension_api::ExtensionData>),
    input: Vec<TurnInput>,
    continuing_client_session: Option<ModelClientSession>,
    final_response_client_session: &'a mut Option<ModelClientSession>,
    logical_generation_budget: &'a mut LogicalGenerationBudget,
    cancellation_token: CancellationToken,
) -> impl std::future::Future<Output = CodexResult<TurnTaskResult>> + 'a {
    // Return pointer-sized storage so callers do not reserve a second copy of
    // this state machine in their own polling frames before Box::pin runs.
    Box::pin(async move {
        if cancellation_token.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }
        let provider_read_offers = turn_context.extension_data.get_or_init(ProviderReadOffers::default);
        let _finish_read_measurements = FinishReadOfferMeasurements {
            offers: Arc::clone(&provider_read_offers),
            timing: Arc::clone(&turn_context.turn_timing_state),
        };
        let agent_turn_preparation = sess
            .services
            .agent_control
            .task_coordinator()
            .prepare_bound_agent_turn(&turn_context, sess.thread_id, &cancellation_token)
            .await;
        if cancellation_token.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }
        if let Err(error) = agent_turn_preparation {
            let err = CodexErr::Fatal(format!(
                "Failed to prepare the agent's follow-up task: {error}"
            ));
            sess.report_turn_codex_error(&turn_context, &err).await;
            return Err(err);
        }
        // The submitted batch lives as long as the turn: its mail holds wake leases.
        let (input, _submitted_input) =
            match Box::pin(admit_initial_input(&sess, &turn_context, input)).await? {
                InitialInput::Ready { input, submitted } => (input, submitted),
                InitialInput::Finished(result) => return Ok(result),
            };
        // A late input can re-enter run_turn on this very same root turn.
        // Reuse the hook and tool owner, including any incomplete patch state.
        let history = sess.services.session_extension_data.get_or_init(
            crate::turn_diff_tracker::SessionEditHistory::default,
        );
        let new_tracker = || Arc::new(tokio::sync::Mutex::new(
            TurnDiffTracker::with_environment_display_roots([]).with_edit_history(history.as_ref().clone()),
        ));
        let turn_diff_tracker = if turn_context.session_source.is_non_root_agent() {
            new_tracker()
        } else {
            Arc::clone(turn_context.extension_data.get_or_init(new_tracker).as_ref())
        };
        let mut preparation_timing_guard = None;
        let mut client_session =
            Box::pin(open_client_session(&sess, &turn_context, continuing_client_session)).await;
        let (pending_turn_plan, mut world_state, display_roots) = match Box::pin(
            commit_pending_turn_plan(
                &sess,
                &turn_context,
                &input,
                &mut client_session,
                &cancellation_token,
            ),
        )
        .await?
        {
            PendingPlanCommit::Committed {
                pending_turn_plan,
                world_state,
                display_roots,
            } => (pending_turn_plan, world_state, display_roots),
            PendingPlanCommit::Finished(result) => return Ok(result),
        };
        commit_pending_turn_plan_effects(&sess, &turn_context, &pending_turn_plan).await;
        let PendingTurnPlan {
            step_context: first_step_context,
            first_router,
            pending_soft_limit_waiver,
            injection_items,
            ..
        } = pending_turn_plan;

        // Pending-turn planning is stable and compare-and-commit has atomically
        // begun persistence under the session-state owner.

        record_inspected_inputs(&sess, &turn_context, &input).await?;

        sess.set_previous_turn_settings(Some(PreviousTurnSettings {
            model: turn_context.model_info.slug.clone(),
            comp_hash: turn_context.model_info.comp_hash.clone(),
        }))
        .await;
        if !injection_items.is_empty() {
            sess.record_conversation_items(&turn_context, &injection_items)
                .await?;
        }

        track_turn_resolved_config_analytics(&sess, &turn_context, &input).await;

        let ordinary_root = !turn_context.session_source.is_non_root_agent();
        // Although from the perspective of codex.rs, TurnDiffTracker has the lifecycle of a Task which contains
        // many turns, from the perspective of the user, it is a single turn.
        turn_diff_tracker
            .lock()
            .await
            .set_environment_display_roots(display_roots);
        crate::tools::source_path_repair::completion::restore(
            sess.as_ref(), turn_context.as_ref(),
        ).await;
        let authored_receipt_sealed = || {
            turn_context
                .extension_data
                .get::<crate::agent::task_coordinator::AuthoredReceiptSealed>()
                .is_some()
        };

        let mut turn_execution =
            TurnExecutionControl::new_with_timing(Arc::clone(&turn_context.turn_timing_state))
                .with_active_plan(sess.services.plan_store.execution_snapshot().await);
        super::candidate_review::remember_inherited(
            &sess, &turn_context, turn_execution.plan_snapshot(), &mut *turn_diff_tracker.lock().await,
        );
        turn_execution.rehydrate_argument_failures(sess.state.lock().await.history.raw_items());


        // `ModelClientSession` is turn-scoped and caches WebSocket + sticky routing state, so we reuse
        // one instance across retries within this turn.
        // Pending input is drained into history before building the next model request.
        // Startup input already contains older recovered work before the new prompt.
        // Only steering admitted after startup waits for the next sampling safe point;
        // compaction reopens the ordinary pending-input drain.

        let mut state = TurnLoopState::new(
            first_step_context,
            first_router,
            pending_soft_limit_waiver,
            /*subagent_context_budget_reached*/ !logical_generation_budget.has_regular_generation_capacity(),
        );
        let compaction = turn_context.extension_data
            .get::<crate::compact::inline::InlineCompaction>();
        // Every way out of this turn drops it, which stops its request.
        let mut ahead = AheadCompaction::default();
        'sampling_loop: loop {
            // Metadata belongs to this attempt, while underlying evidence stays in
            // the turn execution owner across repairs and pending-input continuations.
            state.completion_assessment = None;
            if cancellation_token.is_cancelled() {
                return Err(CodexErr::TurnAborted);
            }
            // Note that pending_input would be something like a message the user
            // submitted through the UI while the model was running. Though the UI
            // may support this, the model might not.
            if logical_generation_budget.is_exhausted() {
                state.defer_pending_input = true;
                report_logical_generation_budget_exhausted(
                    sess.as_ref(),
                    turn_context.as_ref(),
                    &mut state.generation_budget_error_reported,
                )
                .await;
                break 'sampling_loop;
            }
            // Dispatch explicit maintenance before draining steering or preparing
            // another request. The prior response and all its tool outputs have
            // settled; no generation, new user input or turn restart is required.
            // It asks for a checkpoint of now, not of an earlier snapshot.
            let explicit_compaction = compaction.as_ref().is_some_and(|queue| queue.pending());
            if explicit_compaction {
                ahead.abandon();
            }
            if explicit_compaction
                && Box::pin(crate::compact::inline::compact_at_boundary(
                    &sess,
                    &turn_context,
                    &mut client_session,
                    &cancellation_token,
                ))
                .await?
            {
                reset_after_manual_compaction(&mut state, &sess, &turn_context).await;
            }
            // A final-looking item is not terminal authority. Every admitted
            // regular continuation (including provider-false and Stop repairs)
            // reopens delivery before the input snapshot. Exhausted/forced-final
            // turns leave next-turn mail alone and manufacture no drain request.
            let has_started_generation = logical_generation_budget.has_started_generation();
            if has_started_generation && logical_generation_budget.has_regular_generation_capacity()
            {
                sess.input_queue
                    .accept_mailbox_delivery_for_current_turn(
                        &sess.active_turn,
                        &turn_context.sub_id,
                    )
                    .await;
            }
            // Steering admitted during startup belongs in the first request. Use
            // the ordinary ordered recorder rather than building an obsolete
            // sampling attempt just to have the steering fence discard it.
            // Every retry after pressure relief is also a safe point, even
            // when the very first projection was refused before dispatch.
            let recorded_input = if logical_generation_budget.has_regular_generation_capacity() {
                let initial_mailbox_only = !has_started_generation
                    && !input.is_empty()
                    && !sess.input_queue.has_pending_user_intent();
                drain_and_record_pending_inputs(&sess, &turn_context, initial_mailbox_only, &input)
                    .await?
            } else {
                RecordedInputOutcome::default()
            };

            apply_accepted_input(
                &mut state,
                &sess,
                &turn_context,
                &recorded_input,
                has_started_generation,
                &mut turn_execution,
                &turn_diff_tracker,
                logical_generation_budget,
            )
            .await;
            if recorded_input.should_stop {
                emit_status_affecting_turn_error(
                    sess.as_ref(),
                    turn_context.as_ref(),
                    "hook_stopped_turn",
                    "The UserPromptSubmit hook stopped the turn before a model response was produced.",
                )
                .await;
                break;
            }

            let window_id = sess.current_window_id().await;
            // Capture once so context, advertised tools, and tool calls share one request view.
            let prebuilt_step_context = state.next_step_context.is_some();
            let mut step_context = match state.next_step_context.take() {
                Some(step_context) => step_context,
                None => sess.capture_step_context(Arc::clone(&turn_context)).await?,
            };
            // Only the prebuilt step predates the drain. Fresh captures
            // already include both fences from the incorporated input.
            if prebuilt_step_context {
                let step = Arc::make_mut(&mut step_context);
                step.user_intent_epoch = sess.input_queue.incorporated_user_intent_epoch();
                // Accepting input resets the derived plan. Its model-visible
                // snapshot is rendered after the new fence is captured.
                step.plan_sampling_revision = Some(sess.services.plan_store.sampling_revision().await);
            }
            let request_baselines = {
                let tracker = turn_diff_tracker.lock().await;
                let mut baselines = turn_execution.baselines_with_tool_exposure_revision(
                    tracker.current_mutation_revision(),
                    turn_context.deferred_tool_activation_revision(),
                );
                baselines.set_attributed_mutation_revision(tracker.attributed_mutation_revision());
                baselines.set_command_mutation_intent_revision(
                    tracker.command_mutation_intent_revision(),
                );
                baselines
            };
            let request_signals = turn_execution.collector(&request_baselines);
            let (generation_request, repair_revision) = choose_generation_request(
                &mut state,
                prebuilt_step_context,
                &recorded_input,
                &request_baselines,
                authored_receipt_sealed,
            );
            let (
                generation_request,
                generation_budget_admission,
                request_before_forced_terminal,
                budget_forced_terminal,
            ) = match admit_generation(
                &mut state,
                &sess,
                &turn_context,
                generation_request,
                logical_generation_budget,
            )
            .await
            {
                GenerationAdmission::Admitted {
                    generation_request,
                    generation_budget_admission,
                    request_before_forced_terminal,
                    budget_forced_terminal,
                } => (
                    generation_request,
                    generation_budget_admission,
                    request_before_forced_terminal,
                    budget_forced_terminal,
                ),
                GenerationAdmission::Exhausted => break 'sampling_loop,
            };

            // Only a Stop-hook repair sets this, and that restarts the loop.
            let stop_hook_active = state.stop_hook_active;
            let allows_ordinary_final_reconciliation = || {
                !generation_request.terminal_completion_only
                    && !stop_hook_active
                    && !authored_receipt_sealed()
            };
            // Answer repair, forced synthesis and completion hooks may
            // format a result, but cannot settle open requirements.
            let gate_plan_final = !authored_receipt_sealed();
            // A historical proof can become stale while the provider is sampling,
            // even with no local tool mutation. Hold its candidate until settlement.
            let has_validation_receipts = !authored_receipt_sealed()
                && turn_execution.plan_snapshot().is_some_and(|plan| {
                    !plan.validation_receipts.is_empty()
                });
            // Terminal hooks can veto the provisional answer even without plan receipts.
            let request_hooks = sess.hooks();
            let hold_stop_final = completion_stop_hook_event(&turn_context.session_source)
                .is_some_and(|event| {
                    crate::hook_runtime::lifecycle_hooks(&turn_context)
                        .as_ref().unwrap_or(&request_hooks).has_handler_for(event)
                });
            let hold_final_at_dispatch = ordinary_root || hold_stop_final || has_validation_receipts;
            if hold_final_at_dispatch {
                let _ = turn_context.extension_data.get_or_init(
                    crate::output_item_completion::DeferredFinalOutput::default,
                );
            }

            let generation_id = ModelGenerationId {
                turn_id: turn_context.sub_id.clone(),
                ordinal: logical_generation_budget.take_generation_ordinal(),
            };
            let (prior_delivery, open_plan_revision_at_dispatch) =
                take_held_delivery(&mut state, &sess, &step_context, &turn_execution);
            let sampling_request_result: CodexResult<_> = Box::pin(dispatch_logical_request(
                &mut state,
                &sess,
                &turn_context,
                &turn_extension_data,
                &step_context,
                &recorded_input,
                generation_id,
                &generation_request,
                budget_forced_terminal,
                logical_generation_budget,
                window_id,
                &mut turn_execution,
                &turn_diff_tracker,
                &request_baselines,
                &request_signals,
                &mut client_session,
                &mut world_state,
                &mut preparation_timing_guard,
                &cancellation_token,
            ))
            .await;
            // Dispatch normally consumes this guard. A request that fails before
            // dispatch must close it here so error lifecycle and cancellation work
            // remain orchestration rather than request preparation.
            turn_context
                .turn_timing_state
                .finish_request_preparation(&mut preparation_timing_guard);
            let admission_refusal = turn_context
                .extension_data
                .remove::<AdmissionRefusedProjection>();
            match sampling_request_result {
                Ok((sampling_request_output, _)) => {
                    crate::compact::ahead::confirm(&sess);
                    state.soft_limit_waiver.request_completed();
                    state.unsampled_overflow_relief = None;
                    state.unsampled_checkpoint = None;
                    let SamplingRequestResult {
                        needs_follow_up: model_needs_follow_up,
                        generation_cache_warm,
                        last_agent_message: sampling_request_last_agent_message,
                        assistant_output,
                        final_message_candidate,
                        settled_state,
                        tool_result_continuation,
                        server_end_turn_false,
                        required_tool_terminal,
                        background_completions,
                    } = sampling_request_output;
                    let (progress_kinds, progressed) = Box::pin(settle_request_evidence(
                        &sess,
                        &turn_context,
                        &mut turn_execution,
                        &turn_diff_tracker,
                        &request_baselines,
                        &request_signals,
                        &settled_state,
                        &background_completions,
                        &required_tool_terminal,
                        &generation_request,
                        model_needs_follow_up,
                        logical_generation_budget,
                        &prior_delivery,
                        &assistant_output,
                        authored_receipt_sealed,
                        &cancellation_token,
                    ))
                    .await?;
                    match Box::pin(stop_on_required_tool(
                        &mut state,
                        &sess,
                        &turn_context,
                        &step_context,
                        required_tool_terminal,
                        allows_ordinary_final_reconciliation,
                        gate_plan_final,
                        &turn_execution,
                        logical_generation_budget,
                        &settled_state,
                        &cancellation_token,
                    ))
                    .await?
                    {
                        BlockedPlanStop::Resume => continue 'sampling_loop,
                        BlockedPlanStop::Finish(result) => return Ok(result),
                        BlockedPlanStop::Continue => {}
                    }
                    if let Some(stop_reason) = turn_context.post_tool_stop_reason.get() {
                        // Tool outcomes are already drained and retained. A workflow
                        // stop must not invite another generation or completion repair.
                        state.last_agent_message =
                            sampling_request_last_agent_message.or(state.last_agent_message);
                        state.defer_pending_input = true;
                        emit_hook_stop_reason(
                            &sess,
                            &turn_context,
                            "PostToolUse",
                            Some(stop_reason),
                        )
                        .await;
                        break 'sampling_loop;
                    }
                    let SampledOutput {
                        has_terminal_feedback,
                        sampled_assistant_output,
                        has_pending_input,
                        token_status,
                    } = Box::pin(observe_sampled_output(
                        &mut state,
                        &sess,
                        &turn_context,
                        &turn_extension_data,
                        &turn_execution,
                        &request_signals,
                        &settled_state,
                        assistant_output,
                        final_message_candidate,
                        tool_result_continuation,
                        model_needs_follow_up,
                        &generation_request,
                        &cancellation_token,
                    ))
                    .await?;
                    match Box::pin(stop_on_missing_prerequisite(
                        &mut state,
                        &sess,
                        &turn_context,
                        &step_context,
                        has_pending_input,
                        allows_ordinary_final_reconciliation,
                        &turn_execution,
                        logical_generation_budget,
                        &settled_state,
                        &cancellation_token,
                    ))
                    .await?
                    {
                        BlockedPlanStop::Resume => continue 'sampling_loop,
                        BlockedPlanStop::Finish(result) => return Ok(result),
                        BlockedPlanStop::Continue => {}
                    }
                    let needs_follow_up = decide_follow_up(
                        &mut state,
                        &sess,
                        &turn_context,
                        &generation_request,
                        model_needs_follow_up,
                        has_pending_input,
                        budget_forced_terminal,
                    )
                    .await;
                    let ReconciledDelivery {
                        delivery_scope,
                        carried_delivery,
                        next_delivery_proof,
                    } = Box::pin(reconcile_held_delivery(
                        &state,
                        &sess,
                        &turn_context,
                        &step_context,
                        &prior_delivery,
                        &open_plan_revision_at_dispatch,
                        &turn_execution,
                        &turn_diff_tracker,
                        &request_baselines,
                        &request_signals,
                        &settled_state,
                        &request_hooks,
                        &generation_request,
                        allows_ordinary_final_reconciliation,
                        budget_forced_terminal,
                        ordinary_root,
                        gate_plan_final,
                        has_pending_input,
                        has_terminal_feedback,
                        server_end_turn_false,
                        needs_follow_up,
                        tool_result_continuation,
                        sampled_assistant_output,
                    ))
                    .await;
                    let SettledFollowUp {
                        needs_follow_up,
                        used_carried_delivery,
                        mut convergence_decision,
                        authoritative_wait_terminal_surface,
                    } = settle_follow_up(
                        &mut state,
                        &sess,
                        &turn_context,
                        &mut turn_execution,
                        &request_baselines,
                        &request_signals,
                        &settled_state,
                        carried_delivery,
                        needs_follow_up,
                        has_pending_input,
                        logical_generation_budget,
                        &progress_kinds,
                        progressed,
                    )
                    .await;
                    let (token_status, next_request_is_tool_free, final_answer_next) =
                        match Box::pin(relieve_before_continuation(
                        &mut state,
                        &sess,
                        &turn_context,
                        &step_context,
                        &world_state,
                        &mut client_session,
                        &mut turn_execution,
                        &turn_diff_tracker,
                        logical_generation_budget,
                        &provider_read_offers,
                        &request_signals,
                        authored_receipt_sealed,
                        &compaction,
                        &mut ahead,
                        &next_delivery_proof,
                        &mut convergence_decision,
                        token_status,
                        sampling_request_last_agent_message,
                        generation_cache_warm,
                        model_needs_follow_up,
                        needs_follow_up,
                        has_pending_input,
                        &cancellation_token,
                    ))
                    .await?
                    {
                        PostSamplingRelief::Proceed {
                            token_status,
                            next_request_is_tool_free,
                            final_answer_next,
                        } => (token_status, next_request_is_tool_free, final_answer_next),
                        PostSamplingRelief::NextRequest => continue 'sampling_loop,
                        PostSamplingRelief::EndTurn => break 'sampling_loop,
                    };

                    if !needs_follow_up {
                        match Box::pin(recover_pending_validation(
                            &mut state,
                            &sess,
                            &turn_context,
                            ordinary_root,
                            allows_ordinary_final_reconciliation,
                            &turn_execution,
                            logical_generation_budget,
                            &settled_state,
                        ))
                        .await?
                        {
                            AnswerRepair::Repair => continue 'sampling_loop,
                            AnswerRepair::Proceed => {}
                        }
                        // A delivery candidate has no publication authority until this
                        // completion attempt survives hooks and pending-input admission.
                        let candidate = authoritative_wait_terminal_surface;
                        match Box::pin(repair_rejected_schema(
                            &mut state,
                            &sess,
                            &turn_context,
                            &candidate,
                            &turn_execution,
                            logical_generation_budget,
                            &settled_state,
                        ))
                        .await?
                        {
                            AnswerRepair::Repair => continue 'sampling_loop,
                            AnswerRepair::Proceed => {}
                        }
                        match Box::pin(repair_missing_answer(
                            &mut state,
                            &sess,
                            &turn_context,
                            &candidate,
                            &turn_execution,
                            &turn_diff_tracker,
                            logical_generation_budget,
                            &settled_state,
                        ))
                        .await?
                        {
                            MissingAnswerRepair::Repair => continue 'sampling_loop,
                            MissingAnswerRepair::Rejected(result) => return Ok(result),
                            MissingAnswerRepair::Proceed => {}
                        }
                        let CompletionChecks {
                            completion_message,
                            reused_final,
                            completion_stop_report,
                        } = Box::pin(run_completion_checks(
                            &mut state,
                            &sess,
                            &turn_context,
                            &step_context,
                            &candidate,
                            used_carried_delivery,
                            &prior_delivery,
                            &delivery_scope,
                            &mut turn_execution,
                            &turn_diff_tracker,
                            &settled_state,
                            &cancellation_token,
                        ))
                        .await?;
                        match Box::pin(repair_after_stop_hook(
                            &mut state,
                            &sess,
                            &turn_context,
                            completion_stop_report,
                            &turn_execution,
                            &turn_diff_tracker,
                            logical_generation_budget,
                            &settled_state,
                        ))
                        .await?
                        {
                            StopHookRepair::Repair => continue 'sampling_loop,
                            StopHookRepair::Rejected(result) => return Ok(result),
                            StopHookRepair::EndTurn => break 'sampling_loop,
                            StopHookRepair::Proceed => {}
                        }
                        match Box::pin(accept_completion(
                            &mut state,
                            &sess,
                            &turn_context,
                            &step_context,
                            candidate,
                            completion_message,
                            reused_final,
                            gate_plan_final,
                            hold_final_at_dispatch,
                            &turn_execution,
                            logical_generation_budget,
                            authored_receipt_sealed,
                            &cancellation_token,
                        ))
                        .await?
                        {
                            CompletionAcceptance::ReopenForInput => continue 'sampling_loop,
                            CompletionAcceptance::Accepted => break 'sampling_loop,
                        }
                    }
                    announce_held_delivery(&mut state, &sess, &turn_context, next_delivery_proof, &turn_execution).await?;
                    state.pending_continuation_cause = ordinary_continuation_cause(
                        tool_result_continuation,
                        server_end_turn_false,
                        has_pending_input,
                    );
                    record_convergence_decision(
                        sess.as_ref(),
                        turn_context.as_ref(),
                        &mut turn_execution,
                        convergence_decision.as_mut(),
                    )
                    .await?;
                    debug_assert!(state.pending_continuation_cause.is_some());
                    // The turn goes on and everything this generation did is
                    // recorded. If the window will soon need a summary, let the
                    // provider write it while the turn works.
                    if ordinary_root
                        && !next_request_is_tool_free
                        && !final_answer_next
                        && let Some(status) = token_status.as_ref()
                        && let Some(tool_router) = state.first_router.as_ref()
                        && ahead.can_start(&sess).await
                        && summary_is_coming(&sess, status).await
                    {
                        ahead.start(&sess, &step_context, &client_session, tool_router).await;
                    }
                    continue;
                }
                Err(err @ CodexErr::TurnAborted) => {
                    return Err(err);
                }
                Err(CodexErr::ContextWindowExceeded)
                    if refused_request_can_be_relieved(
                        &state,
                        &turn_context,
                        &admission_refusal,
                        &generation_request,
                        logical_generation_budget,
                    ) =>
                {
                    match Box::pin(relieve_refused_request(
                        &mut state,
                        &sess,
                        &turn_context,
                        &step_context,
                        &world_state,
                        &mut client_session,
                        logical_generation_budget,
                        &compaction,
                        &mut ahead,
                        &admission_refusal,
                        generation_budget_admission,
                        request_before_forced_terminal,
                        generation_request,
                        repair_revision,
                        prior_delivery,
                        &cancellation_token,
                    ))
                    .await?
                    {
                        RefusedRequestRelief::Retry => continue 'sampling_loop,
                        RefusedRequestRelief::EndTurn => break 'sampling_loop,
                    }
                }
                // The provider does not take the history that an early checkpoint
                // left. Compact the one before it instead, as without the attempt.
                Err(refusal)
                    if turn_context.post_tool_stop_reason.get().is_none()
                        && crate::compact::ahead::refused(&sess, &turn_context, &refusal).await =>
                {
                    match Box::pin(relieve_refused_checkpoint(
                        &mut state,
                        &sess,
                        &turn_context,
                        &step_context,
                        &world_state,
                        &mut client_session,
                        logical_generation_budget,
                        generation_request,
                        refusal,
                        &cancellation_token,
                    ))
                    .await?
                    {
                        RefusedRequestRelief::Retry => continue 'sampling_loop,
                        RefusedRequestRelief::EndTurn => break 'sampling_loop,
                    }
                }
                Err(codex_error @ CodexErr::InvalidImageRequest()) => {
                    // This provider error has no item/index attribution. Do not
                    // destroy valid siblings or make a retry/resume see different
                    // canonical evidence by guessing which image was rejected.
                    sess.track_turn_codex_error(turn_context.as_ref(), &codex_error);
                    let error = CodexErrorInfo::BadRequest;
                    sess.emit_turn_error_lifecycle(turn_context.as_ref(), error.clone())
                        .await;
                    let event = EventMsg::Error(ErrorEvent {
                        message: "The provider rejected an image but did not identify which one. No images were removed. Please review the attached images before retrying."
                            .to_string(),
                        codex_error_info: Some(error),
                    });
                    sess.send_event(&turn_context, event).await;
                    break;
                }
                Err(e) => {
                    info!("Turn error: {e:#}");
                    sess.report_turn_codex_error(&turn_context, &e).await;
                    // let the user continue the conversation
                    break;
                }
            }
        }

        if (state.accepted_final_message.is_some() || state.surfaced_result.is_some() || state.accepted_no_prose)
            && !state.subagent_context_budget_reached
            && !state.defer_pending_input
            && turn_context.post_tool_stop_reason.get().is_none()
        {
            *final_response_client_session = Some(client_session);
        }
        Ok(TurnTaskResult {
            stop_cause: state.subagent_context_budget_reached
                .then_some(codex_protocol::protocol::TurnExecutionStopCause::SubagentContextBudget),
            last_agent_message: state.last_agent_message,
            accepted_final_message: state.accepted_final_message,
            surfaced_result: state.surfaced_result,
            reconciled_final_epoch: state.reconciled_final_epoch,
            completion_assessment: state.completion_assessment,
            required_tool_terminal: None,
            defer_pending_input: state.defer_pending_input
                || turn_context.post_tool_stop_reason.get().is_some(),
        })
    })
}
