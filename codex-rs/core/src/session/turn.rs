mod answer_delivery;
mod assistant_stream;
mod completion;
mod context_maintenance;
mod generation_budget;
mod input;
mod ordered_tool_delivery;
mod pending_plan;
mod plan_blocker;
mod prepared_prompt;
mod request_context;
mod request_scaffold;
mod sampling_attempt;
mod sampling_retry;
pub(crate) mod terminal_read_delivery;
mod tool_surface;

use completion::assess_completion_state;
use completion::completion_stop_hook_event;
use completion::run_completion_stop_hook;
use input::RecordedInputOutcome;
use input::drain_and_record_pending_inputs;
use input::inspect_inputs;
use input::record_inspected_inputs;
use input::track_turn_resolved_config_analytics;
use request_context::ContextNoticeUpdate;
use request_context::context_notice_item_if_changed;
use request_context::no_prose_authorized;
use request_context::record_context_notice_if_changed;
use request_context::record_sampling_notices;
use request_context::request_policy;
pub(crate) use request_context::validation_mode_base_instructions;

pub(super) use answer_delivery::NoProseAuthorization;
use answer_delivery::MISSING_ANSWER_REPAIR_DIRECTIVE;
use answer_delivery::TurnOutputState;
pub(crate) use generation_budget::LogicalGenerationBudget;
use generation_budget::CompletionPendingInputDisposition;
use generation_budget::ForcedTerminalReason;
use generation_budget::LogicalGenerationAdmission;
use generation_budget::completion_pending_input_disposition;
use generation_budget::generation_budget_blocks_follow_up;
use generation_budget::observe_context_pressure_event;
use generation_budget::record_forced_terminal_budget_boundary;

pub(super) use request_scaffold::RequestScaffoldCache;
pub(crate) use request_scaffold::build_projected_prompt;
pub(super) use tool_surface::SessionPreparedRouterCache;
pub(super) use tool_surface::agent_surface_stage;
pub(crate) use tool_surface::built_tools;

pub(crate) use ordered_tool_delivery::reconcile_turn_progress_event;
pub(crate) use ordered_tool_delivery::reconcile_turn_progress_event_async;
pub(crate) use prepared_prompt::ProviderReadOffers;
pub(crate) use prepared_prompt::prompt_token_estimates;

use context_maintenance::ConsumedOutputRetirement;
use context_maintenance::ContextPressureRelief;
use context_maintenance::ProjectedPromptPressure;
use context_maintenance::can_defer_compaction_once;
use context_maintenance::retire_consumed_tool_outputs_before_limit;
use context_maintenance::run_auto_compact;
use ordered_tool_delivery::BackgroundCommandCompletion;
use ordered_tool_delivery::collect_ready_validation_before_history;
use pending_plan::PendingTurnPlan;
use pending_plan::commit_pending_turn_plan_effects;
use pending_plan::stabilize_pending_turn_plan;
use pending_plan::take_stabilized_context_update;
use pending_plan::time_planning_step;
use prepared_prompt::FinishReadOfferMeasurements;
use sampling_retry::StreamInterruptionRecovery;
use sampling_retry::run_sampling_request;

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_async_utils::OrCancelExt;
use codex_context_fragments::RenderedContextFragment;
use codex_features::Feature;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::SurfacedToolResult;
use codex_protocol::protocol::TurnTimingGenerationPurpose;
use codex_protocol::protocol::WarningEvent;
use futures::FutureExt;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::error;
use tracing::info;
use tracing::instrument;
use tracing::trace;
use tracing::trace_span;

use crate::client::ModelClientSession;
use crate::client_common::Prompt;
use crate::context::ContextualUserFragment;
use crate::context_manager::ContextManager;
use crate::context_manager::PreparedPromptInput;
use crate::hook_runtime::emit_hook_stop_reason;
use crate::hook_runtime::run_pending_session_start_hooks;
use crate::responses_metadata::CodexResponsesRequestKind;
use crate::session::PreviousTurnSettings;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::AuthoritativeWaitOwnerResult;
use crate::session::turn_execution::AuthoritativeWaitResolution;
use crate::session::turn_execution::ContinuationDisposition;
use crate::session::turn_execution::ConvergenceGuardKind;
use crate::session::turn_execution::GenerationRequestDisposition;
use crate::session::turn_execution::SamplingConvergenceDecision;
use crate::session::turn_execution::SamplingRequestBaselines;
use crate::session::turn_execution::SamplingRequestSettledState;
use crate::session::turn_execution::TurnExecutionControl;
use crate::stream_events_utils::FinalizedAssistantOutput;
use crate::stream_events_utils::TurnItemContributorPolicy;
use crate::stream_events_utils::handle_non_tool_response_item;
use crate::tasks::TurnTaskResult;
use crate::tool_history::ModelGenerationId;
use crate::tools::context::RequiredToolTerminal;
use crate::tools::context::RequiredToolTerminalCause;
use crate::turn_diff_tracker::TurnDiffTracker;
use crate::turn_timing::ContinuationCause;
use crate::turn_timing::TurnLocalPhase;

const POST_SAMPLING_TOKEN_ESTIMATE_TARGET: &str = "codex_core::post_sampling_token_estimate";

fn ordinary_continuation_cause(
    tool_result: bool,
    server_end_turn_false: bool,
    pending_input: bool,
) -> Option<ContinuationCause> {
    if tool_result {
        Some(ContinuationCause::ToolResult)
    } else if server_end_turn_false {
        Some(ContinuationCause::ServerEndTurnFalse)
    } else if pending_input {
        Some(ContinuationCause::PendingInput)
    } else {
        None
    }
}

pub(crate) fn prepare_sampling_prompt_for_client(
    history: ContextManager,
    turn_context: &TurnContext,
) -> PreparedPromptInput {
    history.prepare_for_sampling_prompt(&turn_context.model_info.input_modalities)
}

pub(super) struct OpenedRemoteProject;

async fn finish_stopped_session_start(
    sess: &Session,
    turn_context: &TurnContext,
    input: Vec<TurnInput>,
) -> TurnTaskResult {
    // Retained input is not permission to bypass a supported startup-hook stop.
    // Only a new explicit submission may release this session-level fence.
    sess.session_start_suspended.store(true, Ordering::Release);
    let owned = if let Some(state) = sess
        .input_queue
        .turn_state_for_sub_id(&sess.active_turn, &turn_context.sub_id)
        .await
    {
        !state.lock().await.input_in_flight.is_empty()
    } else {
        false
    };
    // Installed startup already has a recovery copy. Direct/test callers do
    // not, so preserve their prior transfer behavior without duplicating it.
    if !owned {
        sess.input_queue
            .restore_transferred_startup_input(input)
            .await;
    }
    sess.send_event(turn_context, EventMsg::Error(codex_protocol::protocol::ErrorEvent {
        message: "SessionStart hook suspended this turn. Accepted input is retained; a new explicit submission is required to resume it.".to_string(),
        codex_error_info: Some(codex_protocol::protocol::CodexErrorInfo::Other),
    })).await;
    TurnTaskResult {
        defer_pending_input: true,
        ..TurnTaskResult::default()
    }
}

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
            sess.track_turn_codex_error(turn_context.as_ref(), &err);
            sess.emit_turn_error_lifecycle(turn_context.as_ref(), err.to_codex_protocol_error())
                .await;
            sess.send_event(
                turn_context.as_ref(),
                EventMsg::Error(err.to_error_event(/*message_prefix*/ None)),
            )
            .await;
            return Err(err);
        }
        let mut seen_stop_repairs = Vec::new();
        let mut validation_stop_recovery_attempted = false;
        let mut stop_hook_bookkeeping_revisions = 0_u64;
        let mut completion_evidence = None;
        let mut provider_overflow_recovery_attempted = false;
        let mut stream_interruption_recovery = StreamInterruptionRecovery::default();
        // How the overflow arm last relieved the context, until a request
        // completes. A summary leaves no smaller history to summarize.
        let mut unsampled_overflow_relief: Option<ContextPressureRelief> = None;
        let mut soft_compaction_deferred = false;
        let mut one_request_soft_limit_waiver = None;
        if run_pending_session_start_hooks(&sess, &turn_context).await {
            return Ok(finish_stopped_session_start(&sess, &turn_context, input).await);
        }
        let inspected = inspect_inputs(&sess, &turn_context, &input).await?;
        if let Some(state) = sess
            .input_queue
            .turn_state_for_sub_id(&sess.active_turn, &turn_context.sub_id)
            .await
        {
            let replay = super::InFlightTurnInput::inspected(&inspected.items);
            let mut state = state.lock().await;
            if !state.input_in_flight.is_empty() {
                state.input_in_flight = replay;
            }
        }
        let input = inspected.items;
        if inspected.outcome.should_stop {
            record_inspected_inputs(&sess, &turn_context, &input).await?;
            return Ok(TurnTaskResult::default());
        }
        if turn_context.extension_data.remove::<OpenedRemoteProject>().is_some() {
            record_inspected_inputs(&sess, &turn_context, &input).await?;
            let text = format!(
                "Opened {}. Continue here. The phone's Projects list groups recent chats by folder, so older folders can drop off. To reopen one, send /project followed by its path in a new chat.",
                turn_context.cwd().display()
            );
            let message = ResponseItem::Message {
                id: None,
                role: "assistant".into(),
                content: vec![ContentItem::OutputText { text: text.clone() }],
                phase: Some(codex_protocol::models::MessagePhase::FinalAnswer),
                internal_chat_message_metadata_passthrough: None,
            };
            let item = handle_non_tool_response_item(
                &sess,
                TurnItemContributorPolicy::Run(turn_context.extension_data.as_ref()),
                &message,
            )
            .await
            .ok_or_else(|| CodexErr::Fatal("Could not display the opened project".into()))?;
            sess.record_conversation_items(&turn_context, &[message]).await?;
            sess.emit_turn_item_started(&turn_context, &item).await;
            crate::stream_events_utils::emit_finalized_assistant_text_replay(&sess, &turn_context, &item).await;
            sess.emit_turn_item_completed(&turn_context, item).await;
            return Ok(TurnTaskResult {
                last_agent_message: Some(text),
                defer_pending_input: true,
                ..TurnTaskResult::default()
            });
        }
        let turn_diff_tracker = Arc::new(tokio::sync::Mutex::new(
            TurnDiffTracker::with_environment_display_roots([]),
        ));
        let mut preparation_timing_guard = None;
        let mut client_session =
            continuing_client_session.unwrap_or_else(|| sess.services.model_client.new_session());
        client_session.set_turn_timing(Arc::clone(&turn_context.turn_timing_state));
        // The first turn adopts the session's startup dial however far it has got, with a
        // fresh dial behind it if that one fails or stalls. An attestation-capable client
        // disables that path but is available now, and later turns have no dial left:
        // preconnect now rather than dial serially at dispatch.
        let startup_transport = if sess.services.model_client.startup_attestation_ready_hint() {
            sess.take_session_startup_transport().await
        } else {
            None
        };
        let metadata = turn_context.turn_metadata_state.to_responses_metadata(
            sess.installation_id.clone(),
            sess.current_window_id().await,
            CodexResponsesRequestKind::Turn,
        );
        let service_tier = service_tier_for_sampling(&sess, &turn_context).await;
        if let Some(startup_transport) = startup_transport {
            client_session
                .adopt_startup_preconnect(
                    startup_transport.into_dial(),
                    &turn_context.model_info,
                    service_tier,
                    &turn_context.session_telemetry,
                    &metadata,
                )
                .await;
        } else {
            client_session
                .start_websocket_preconnect(
                    &turn_context.model_info,
                    service_tier,
                    &turn_context.session_telemetry,
                    &metadata,
                )
                .await;
        }
        if !sess.has_reference_context_item().await {
            client_session
                .invalidate_provider_history_inheritance("realized context baseline is unknown");
        }
        let planning_timing_guard = turn_context
            .turn_timing_state
            .begin_local_phase(TurnLocalPhase::Planning);
        let mut planning_iterations = 0;
        let mut completed_mcp_effect = None;
        let mut completed_model_transition = None;
        let pending_turn_plan_result = loop {
            let mut pending_turn_plan = match Box::pin(stabilize_pending_turn_plan(
                &sess,
                &turn_context,
                &input,
                &mut client_session,
                &mut planning_iterations,
                &mut completed_mcp_effect,
                &mut completed_model_transition,
                &cancellation_token,
            ))
            .await
            {
                Ok(plan) => plan,
                Err(err) => break Err(err),
            };
            let prepared_context_update =
                take_stabilized_context_update(&mut pending_turn_plan.prepared_context_update)?;
            let (world_state, display_roots) = tokio::join!(
                time_planning_step("context_commit", || sess
                    .compare_and_record_context_updates(
                        prepared_context_update,
                        pending_turn_plan.planning_generation,
                    )),
                time_planning_step("diff_roots", || turn_diff_display_roots(
                    sess.as_ref(),
                    turn_context.as_ref()
                )),
            );
            let world_state = match world_state {
                Ok(world_state) => world_state,
                Err(error) => break Err(CodexErr::from(error)),
            };
            let Some(world_state) = world_state else {
                tracing::debug!(
                    turn_id = %turn_context.sub_id,
                    thread_id = %sess.thread_id,
                    maintenance_event = "publication_invalidated",
                    expected_generation = pending_turn_plan.planning_generation,
                    current_generation = sess.services.planning_generation(),
                    completed_model_transition = completed_model_transition.is_some(),
                    planning_iterations,
                    "pending-turn maintenance observation"
                );
                turn_context
                    .turn_timing_state
                    .record_planning_invalidation();
                continue;
            };
            break Ok((pending_turn_plan, world_state, display_roots));
        };
        drop(planning_timing_guard);
        let (pending_turn_plan, mut world_state, display_roots) = match pending_turn_plan_result {
            Ok(committed) => committed,
            Err(err) => {
                return finish_pending_turn_planning_failure(&sess, &turn_context, &input, err)
                    .await;
            }
        };
        commit_pending_turn_plan_effects(&sess, &turn_context, &pending_turn_plan).await;
        let PendingTurnPlan {
            step_context: first_step_context,
            first_router,
            mut pending_soft_limit_waiver,
            injection_items,
            skill_plan,
            ..
        } = pending_turn_plan;
        let selected_skill_invocations = skill_plan.invocations;

        // Pending-turn planning is stable and compare-and-commit has atomically
        // begun persistence under the session-state owner.

        let mut can_drain_pending_input = input.is_empty();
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

        let mut last_agent_message: Option<String> = None;
        let mut surfaced_result: Option<SurfacedToolResult> = None;
        let mut reconciled_final_epoch = None;
        let mut output_state = TurnOutputState::default();
        let ordinary_root = !turn_context.session_source.is_non_root_agent();
        // Keep each proof only for the immediately following admitted sample.
        let mut blocked_delivery: Option<BlockedNativeDelivery> = None;
        let mut accepted_final_message = None;
        let mut completion_assessment: Option<codex_protocol::protocol::TurnCompletionAssessment>;
        let mut stop_hook_active = false;
        let mut pending_continuation_cause = None;
        let mut pending_generation_request: Option<GenerationRequestDisposition> = None;
        let mut missing_answer_terminal_repair_revision: Option<String> = None;
        let mut has_started_generation = false;
        let mut logical_generation_ordinal = 0_u32;
        let mut generation_budget_error_reported = false;
        // Mid-turn context-limit compactions (or retirements) in this turn; they
        // bound how much a spawned agent reads before it reports to its parent.
        let mut context_pressure_events = 0_u32;
        let mut subagent_context_budget_reached = false;
        let mut defer_pending_input = false;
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
        turn_execution.rehydrate_argument_failures(sess.state.lock().await.history.raw_items());


        // `ModelClientSession` is turn-scoped and caches WebSocket + sticky routing state, so we reuse
        // one instance across retries within this turn.
        // Pending input is drained into history before building the next model request.
        // Startup input already contains older recovered work before the new prompt.
        // Only steering admitted after startup waits for the next sampling safe point;
        // compaction reopens the ordinary pending-input drain.

        let mut next_step_context = Some(first_step_context);
        let mut initial_mailbox_pending = true;
        let mut first_router = Some(first_router);
        'sampling_loop: loop {
            // Metadata belongs to this attempt, while underlying evidence stays in
            // the turn execution owner across repairs and pending-input continuations.
            completion_assessment = None;
            if cancellation_token.is_cancelled() {
                return Err(CodexErr::TurnAborted);
            }
            // Note that pending_input would be something like a message the user
            // submitted through the UI while the model was running. Though the UI
            // may support this, the model might not.
            if logical_generation_budget.is_exhausted() {
                defer_pending_input = true;
                report_logical_generation_budget_exhausted(
                    sess.as_ref(),
                    turn_context.as_ref(),
                    &mut generation_budget_error_reported,
                )
                .await;
                break 'sampling_loop;
            }
            // A final-looking item is not terminal authority. Every admitted
            // regular continuation (including provider-false and Stop repairs)
            // reopens delivery before the input snapshot. Exhausted/forced-final
            // turns leave next-turn mail alone and manufacture no drain request.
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
            let drain_pending_input = can_drain_pending_input
                || (initial_mailbox_pending && sess.input_queue.has_pending_user_intent());
            let collect_mailbox =
                !drain_pending_input && std::mem::take(&mut initial_mailbox_pending);
            let recorded_input = if logical_generation_budget.has_regular_generation_capacity()
                && (drain_pending_input || collect_mailbox)
            {
                if drain_pending_input {
                    initial_mailbox_pending = false;
                }
                drain_and_record_pending_inputs(&sess, &turn_context, collect_mailbox, &input)
                    .await?
            } else {
                RecordedInputOutcome {
                    should_stop: false,
                    accepted_context_input: false,
                    instructions_changed: false,
                    renews_generation_budget: false,
                }
            };

            if recorded_input.accepted_context_input {
                pending_soft_limit_waiver = false;
                one_request_soft_limit_waiver = None;
                seen_stop_repairs.clear();
                stop_hook_bookkeeping_revisions = 0;
                completion_evidence = None;
                provider_overflow_recovery_attempted = false;
                turn_execution.accepted_context_input(recorded_input.instructions_changed);
                // Only incorporated input revokes this turn's answer-delivery grant.
                // Request composition (including compaction) and output acceptance
                // read the same grant; rejected or deferred input leaves it alone.
                turn_context.extension_data.remove::<NoProseAuthorization>();
                output_state = TurnOutputState::default();
                blocked_delivery = None;
                turn_execution.refresh_plan(sess.services.plan_store.execution_snapshot().await);
            }
            if recorded_input.renews_generation_budget {
                logical_generation_budget.accepted_user_input();
            }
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
            let prebuilt_step_context = next_step_context.is_some();
            let mut step_context = match next_step_context.take() {
                Some(step_context) => step_context,
                None => sess.capture_step_context(Arc::clone(&turn_context)).await?,
            };
            // The prebuilt first step may predate the pending-input drain. Only
            // recorded input, not a later steering arrival, grants new authority.
            Arc::make_mut(&mut step_context).user_intent_epoch =
                sess.input_queue.incorporated_user_intent_epoch();
            if prebuilt_step_context {
                // Accepting that input resets the derived plan, so a sampling fence
                // captured before the drain rejected every turn's first plan update.
                // The model-visible plan is rendered after this point.
                Arc::make_mut(&mut step_context).plan_sampling_revision =
                    Some(sess.services.plan_store.sampling_revision().await);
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
            let mut generation_request = pending_generation_request.take().unwrap_or_else(|| {
                if !has_started_generation {
                    turn_execution.initial_generation_request(&request_baselines)
                } else {
                    GenerationRequestDisposition {
                        purpose: match pending_continuation_cause {
                            Some(ContinuationCause::Compaction) => {
                                Some(TurnTimingGenerationPurpose::CompactionRecovery)
                            }
                            Some(ContinuationCause::StopHook) => {
                                Some(TurnTimingGenerationPurpose::Repair)
                            }
                            Some(ContinuationCause::PendingInput) => {
                                Some(TurnTimingGenerationPurpose::InitialReasoning)
                            }
                            Some(ContinuationCause::ToolResult) => {
                                Some(TurnTimingGenerationPurpose::ArtifactContinuation)
                            }
                            Some(ContinuationCause::ServerEndTurnFalse) | None => {
                                Some(TurnTimingGenerationPurpose::TerminalCompletionReasoning)
                            }
                        },
                        relevant_state_fingerprint: request_baselines.relevant_state_fingerprint(),
                        failure_fingerprint: None,
                        terminal_completion_only: false,
                    }
                }
            });
            let repair_revision = missing_answer_terminal_repair_revision.take();
            if let Some(repair_revision) = repair_revision.as_deref()
                && repair_revision != request_baselines.relevant_state_fingerprint()
            {
                // New input/effects reopen ordinary work, rather than carrying a
                // delivery-only fence into a different task state.
                generation_request.terminal_completion_only = false;
                generation_request.purpose = Some(TurnTimingGenerationPurpose::Repair);
            }
            if matches!(
                pending_continuation_cause,
                Some(ContinuationCause::Compaction)
            ) {
                generation_request = rebase_generation_request_after_compaction(
                    generation_request,
                    request_baselines.relevant_state_fingerprint(),
                );
            }
            // Sealing a typed receipt revokes tool authority. Use the remaining
            // generation to hand off the result, not to advertise another tool call.
            if authored_receipt_sealed() && !generation_request.terminal_completion_only {
                generation_request = generation_request.require_terminal_completion();
            }
            let generation_budget_admission =
                logical_generation_budget.admit(generation_request.terminal_completion_only);
            let mut request_before_forced_terminal = None;
            let budget_forced_terminal = match generation_budget_admission {
                LogicalGenerationAdmission::Regular => None,
                LogicalGenerationAdmission::Terminal { forced } => {
                    if forced {
                        request_before_forced_terminal = Some(generation_request.clone());
                    }
                    generation_request = generation_request.require_terminal_completion();
                    forced.then_some(if subagent_context_budget_reached {
                        ForcedTerminalReason::SubagentContextBudget
                    } else {
                        ForcedTerminalReason::GenerationBudget
                    })
                }
                LogicalGenerationAdmission::Exhausted => {
                    defer_pending_input = true;
                    report_logical_generation_budget_exhausted(
                        sess.as_ref(),
                        turn_context.as_ref(),
                        &mut generation_budget_error_reported,
                    )
                    .await;
                    break 'sampling_loop;
                }
            };
            // A replacement for a refused terminal generation keeps its directive;
            // the boundary warning was already sent.
            let replaces_refused_terminal = logical_generation_budget.take_terminal_refund();
            if let Some(reason) = budget_forced_terminal
                && !replaces_refused_terminal
            {
                record_forced_terminal_budget_boundary(
                    sess.as_ref(),
                    turn_context.as_ref(),
                    reason,
                )
                .await;
            }

            let allows_ordinary_final_reconciliation = || {
                !generation_request.terminal_completion_only
                    && !stop_hook_active
                    && !authored_receipt_sealed()
            };
            // Answer repair, forced synthesis and completion hooks may
            // format a result, but cannot settle open requirements.
            let gate_plan_final = !authored_receipt_sealed();
            let hold_pending_validation_answer = ordinary_root
                && allows_ordinary_final_reconciliation()
                && !validation_stop_recovery_attempted
                && turn_execution.has_pending_validation_for_stop();
            // A historical proof can become stale while the provider is sampling,
            // even with no local tool mutation. Hold its candidate until settlement.
            let has_validation_receipts = !authored_receipt_sealed()
                && turn_execution.plan_snapshot().is_some_and(|plan| {
                    !plan.validation_receipts.is_empty()
                });
            // Terminal hooks can veto the provisional answer even without plan receipts.
            let hold_stop_final = completion_stop_hook_event(&turn_context.session_source)
                .is_some_and(|event| sess.hooks().has_handler_for(event));
            if ordinary_root
                || hold_stop_final
                || has_validation_receipts
                || hold_pending_validation_answer
            {
                let _ = turn_context.extension_data.get_or_init(
                    crate::stream_events_utils::DeferredFinalOutput::default,
                );
            }

            has_started_generation = true;

            let generation_id = ModelGenerationId {
                turn_id: turn_context.sub_id.clone(),
                ordinal: logical_generation_ordinal,
            };
            logical_generation_ordinal = logical_generation_ordinal.saturating_add(1);
            let prior_delivery = blocked_delivery.take().filter(|proof| {
                proof.user_intent_epoch == step_context.user_intent_epoch
                    && sess.input_queue.is_current_user_intent(proof.user_intent_epoch)
            });
            let open_plan_revision_at_dispatch = prior_delivery
                .as_ref()
                .and_then(|_| turn_execution.unresolved_plan())
                .map(|plan| plan.revision.clone());
            let sampling_request_result: CodexResult<_> = async {
                // Resolve once so checkpoint references and this request use
                // the same effective policy, including any explicit override.
                let (base_instructions, embedded_policy_source) = request_policy(&turn_context).await;
                let checkpoint_policy = match embedded_policy_source {
                    Some(source) => source,
                    None => &base_instructions.text,
                };
                if generation_id.ordinal == 0 {
                    if let Some(policy) = embedded_policy_source {
                        // The compiled reference table is immutable across all
                        // turns. Authored overrides may change between turns.
                        static EMBEDDED_POLICY_AUDIT: std::sync::Once = std::sync::Once::new();
                        EMBEDDED_POLICY_AUDIT.call_once(|| {
                            super::workflow_checkpoint::audit_effective_policy_preflight(policy);
                        });
                    } else {
                        super::workflow_checkpoint::audit_effective_policy_preflight(
                            checkpoint_policy,
                        );
                    }
                }
                // The partial/unavailable turn-diff warning tells the model not to claim
                // unchanged files; deliver it once, at this request boundary, not only to the UI.
                let (diff_warning, checkpoint_activity) = {
                    let mut tracker = turn_diff_tracker.lock().await;
                    (tracker.take_pending_model_warning(), tracker.workflow_checkpoint_activity())
                };
                if let Some(message) = diff_warning {
                    let item = ContextualUserFragment::into(RenderedContextFragment::new(
                        "developer", message,
                    ));
                    sess.record_conversation_items(turn_context.as_ref(), std::slice::from_ref(&item))
                        .await?;
                }
                super::workflow_checkpoint::maybe_record_workflow_checkpoint(
                    sess.as_ref(),
                    turn_context.as_ref(),
                    checkpoint_policy,
                    checkpoint_activity,
                    embedded_policy_source.is_some(),
                )
                .await?;

                world_state = sess
                    .record_step_world_state_if_changed(step_context.as_ref())
                    .await?;

                // Request preparation includes notices, routing, and the history snapshot. Pending-turn
                // planning, hooks, input recording, and analytics above remain owned
                // orchestration, but are not part of the model-request preparation lane.
                // The guard is consumed at dispatch, so begin it again for every
                // logical generation rather than measuring only the first request.
                turn_context
                    .turn_timing_state
                    .begin_request_preparation(&mut preparation_timing_guard);

                // Construct the input that we will send to the model.
                let mcp_snapshot = step_context.mcp_tool_snapshot().await;
                // Keep pending discovery distinct from a failed or cancelled
                // attempt. Ordering alone is not a change in availability.
                use crate::context::mcp_catalog_notice::MCP_DISCOVERY_COMPLETE_NOTICE;
                use crate::context::mcp_catalog_notice::mcp_catalog_incomplete_notice;
                if let Some(notice) = mcp_catalog_incomplete_notice(
                    mcp_snapshot.pending_servers.iter().map(String::as_str),
                    mcp_snapshot.failed_servers.iter().map(String::as_str),
                ) {
                    record_context_notice_if_changed(
                        sess.as_ref(), turn_context.as_ref(), "mcp_catalog_availability",
                        ContextNoticeUpdate::Upsert(&notice),
                    ).await?;
                } else if !mcp_snapshot.temporarily_unavailable {
                    // A coherent capture with nothing pending or failed supersedes an
                    // earlier incomplete-discovery notice; a timed-out capture proves nothing.
                    record_context_notice_if_changed(
                        sess.as_ref(),
                        turn_context.as_ref(),
                        "mcp_catalog_availability",
                        ContextNoticeUpdate::Supersede(MCP_DISCOVERY_COMPLETE_NOTICE),
                    )
                    .await?;
                }
                record_sampling_notices(
                    sess.as_ref(),
                    turn_context.as_ref(),
                    step_context
                        .mcp_tool_snapshot()
                        .await
                        .temporarily_unavailable,
                    budget_forced_terminal,
                    context_pressure_events,
                )
                .await?;
                sess.record_reasoning_effort_override(&turn_context).await?;
                // Keep this future lazy: the finalized router must record its source
                // notice before we snapshot and normalize history, so source changes
                // cannot discard a prematurely prepared snapshot.
                let sampling_request_input = Box::pin(async {
                    if turn_execution.has_pending_validation_for_stop() {
                        let receipts = collect_ready_validation_before_history(
                            &sess,
                            &turn_context,
                            turn_execution.pending_validation_process_ids(),
                        ).await?;
                        turn_execution.settle_pre_capture_validation(&receipts);
                    }
                    let history_snapshot_guard = turn_context
                        .turn_timing_state
                        .begin_local_phase(TurnLocalPhase::HistorySnapshot);
                    let history = sess.clone_history().await;
                    drop(history_snapshot_guard);
                    let normalization_guard = turn_context
                        .turn_timing_state
                        .begin_local_phase(TurnLocalPhase::Normalization);
                    let prepared = prepare_sampling_prompt_for_client(history, turn_context.as_ref());
                    drop(normalization_guard);
                    Ok::<_, CodexErr>(prepared)
                })
                .instrument(trace_span!("run_turn.prepare_sampling_request_input"))
                // A blocked history snapshot must not delay interruption until
                // the task owner's forced-abort timeout.
                .or_cancel(&cancellation_token)
                .map(|result| result.unwrap_or(Err(CodexErr::TurnAborted)));

                let responses_metadata = turn_context.turn_metadata_state.to_responses_metadata(
                    sess.installation_id.clone(),
                    window_id,
                    CodexResponsesRequestKind::Turn,
                );
                let pending_waiver = std::mem::take(&mut pending_soft_limit_waiver);
                soft_compaction_deferred |= pending_waiver;
                Box::pin(run_sampling_request(
                    Arc::clone(&sess),
                    Arc::clone(&step_context),
                    Arc::clone(&turn_extension_data),
                    Arc::clone(&turn_diff_tracker),
                    &mut client_session,
                    &responses_metadata,
                    &mut world_state,
                    sampling_request_input,
                    &selected_skill_invocations,
                    &mut first_router,
                    &base_instructions,
                    &mut preparation_timing_guard,
                    generation_request.clone(),
                    pending_waiver || one_request_soft_limit_waiver.as_ref().is_some_and(|(epoch, fingerprint)|
                        *epoch == step_context.user_intent_epoch
                            && *fingerprint == request_baselines.relevant_state_fingerprint()),
                    generation_id.clone(),
                    request_signals.clone(),
                    &mut pending_continuation_cause,
                    &mut stream_interruption_recovery,
                    cancellation_token.child_token(),
                ))
                .instrument(trace_span!("run_sampling_request",
                    turn_id = %step_context.turn.sub_id,
                    model = %step_context.turn.model_info.slug,
                    cwd = %step_context.turn.cwd().display()))
                .await
            }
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
                    one_request_soft_limit_waiver = None;
                    unsampled_overflow_relief = None;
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
                    // A worker's completed receipt closes its coverage row here,
                    // before this boundary reads the plan debt.
                    sess.settle_completed_delegations().await;
                    // An authored answer does not settle host-anchored input.
                    let plan = sess.services.plan_store.execution_snapshot().await;
                    if !authored_receipt_sealed()
                        && plan.as_ref().is_some_and(|plan| !plan.validation_receipts.is_empty())
                    {
                        let completion_possible = required_tool_terminal.is_some()
                            || generation_request.terminal_completion_only
                            || !model_needs_follow_up
                            || !logical_generation_budget.has_regular_generation_capacity()
                            || prior_delivery.is_some()
                            || request_signals.has_native_completion_candidate();
                        turn_execution.refresh_plan_for_settlement(
                            &sess, &turn_context, plan, completion_possible,
                        ).or_cancel(&cancellation_token).await.map_err(|_| CodexErr::TurnAborted)?;
                    } else {
                        turn_execution.refresh_plan(plan);
                    }
                    turn_execution.settle(&request_signals, &background_completions);
                    let progress_kinds = turn_execution.observe_progress(
                        &request_baselines,
                        &request_signals,
                        &settled_state,
                    );
                    if let Some((guard, changed)) = turn_execution.take_guard_notice_outcome() {
                        turn_context
                            .turn_timing_state
                            .record_steering_outcome(guard.steering_kind(), changed);
                    }
                    // All owner outcomes have drained. Settle them even when a
                    // required sibling stops this generation; Drop can retain
                    // only settled failures and live validation questions.
                    if let Some(mut required_tool_terminal) = required_tool_terminal {
                        let blocked = required_tool_terminal.cause == RequiredToolTerminalCause::Blocked;
                        if blocked
                            && allows_ordinary_final_reconciliation()
                            && turn_context.post_tool_stop_reason.get().is_none()
                            && turn_execution.unresolved_plan().is_some()
                            && logical_generation_budget.has_regular_generation_capacity()
                        {
                            match plan_blocker::handoff(
                                &sess, &turn_context, step_context.user_intent_epoch,
                                None, &cancellation_token,
                            ).await? {
                                plan_blocker::Handoff::Resume => {
                                    output_state.invalidate_for_repair();
                                    turn_context.extension_data.remove::<crate::stream_events_utils::DeferredFinalOutput>();
                                    last_agent_message = None;
                                    pending_generation_request = None;
                                    pending_continuation_cause = Some(ContinuationCause::PendingInput);
                                    can_drain_pending_input = true;
                                    continue 'sampling_loop;
                                }
                                plan_blocker::Handoff::Stop(detail) => {
                                    required_tool_terminal.message.push('\n');
                                    required_tool_terminal.message.push_str(&detail);
                                    sess.send_event(&turn_context, EventMsg::Warning(WarningEvent {
                                        message: required_tool_terminal.message.clone(),
                                    })).await;
                                }
                            }
                        }
                        let obligation_assessment = (gate_plan_final
                            && turn_execution.unresolved_plan().is_some())
                            .then(|| turn_execution.obligation_stop_assessment(
                                settled_state.mutation_revision, Some(&required_tool_terminal),
                            ));
                        if !blocked {
                            let error = CodexErrorInfo::Other;
                            sess.emit_turn_error_lifecycle(turn_context.as_ref(), error.clone()).await;
                            sess.send_event(&turn_context, EventMsg::Error(ErrorEvent {
                                message: required_tool_terminal.message.clone(),
                                codex_error_info: Some(error),
                            })).await;
                        }
                        return Ok(TurnTaskResult {
                            stop_cause: None,
                            last_agent_message: if obligation_assessment.is_some() { None } else { last_agent_message },
                            accepted_final_message: None,
                            surfaced_result: if obligation_assessment.is_some() { None } else { surfaced_result },
                            reconciled_final_epoch: None,
                            completion_assessment: obligation_assessment,
                            required_tool_terminal: Some(required_tool_terminal),
                            defer_pending_input: false,
                        });
                    }
                    if let Some(stop_reason) = turn_context.post_tool_stop_reason.get() {
                        // Tool outcomes are already drained and retained. A workflow
                        // stop must not invite another generation or completion repair.
                        last_agent_message =
                            sampling_request_last_agent_message.or(last_agent_message);
                        defer_pending_input = true;
                        emit_hook_stop_reason(
                            &sess,
                            &turn_context,
                            "PostToolUse",
                            Some(stop_reason),
                        )
                        .await;
                        break 'sampling_loop;
                    }
                    let terminal_feedback = sess
                        .settle_extension_terminal_intents(&turn_extension_data)
                        .or_cancel(&cancellation_token)
                        .await
                        .map_err(|_| CodexErr::TurnAborted)??;
                    let has_terminal_feedback = !terminal_feedback.is_empty();
                    for text in terminal_feedback {
                        sess.record_conversation_items(
                            &turn_context,
                            &[ResponseItem::Message {
                                id: None,
                                role: "developer".into(),
                                content: vec![ContentItem::InputText { text }],
                                phase: None,
                                internal_chat_message_metadata_passthrough: None,
                            }],
                        )
                        .await?;
                        sess.note_steering(&turn_context, "developer_message", "terminal_feedback").await;
                    }
                    let output_revision = turn_execution
                        .baselines_with_tool_exposure_revision(
                            settled_state.mutation_revision,
                            settled_state.tool_exposure_revision,
                        )
                        .relevant_state_fingerprint();
                    let sampled_assistant_output = assistant_output.is_some();
                    output_state.observe(
                        assistant_output,
                        final_message_candidate,
                        output_revision,
                        !tool_result_continuation,
                        no_prose_authorized(&turn_context),
                    );
                    if let Some(evidence) = request_signals.completion_evidence_key() {
                        completion_evidence = Some(evidence);
                    }
                    can_drain_pending_input = true;
                    let (has_pending_input, token_status) = collect_post_sampling_state(
                        sess.input_queue.has_pending_input(&sess.active_turn),
                        super::context_window::context_window_token_status(
                            sess.as_ref(),
                            turn_context.as_ref(),
                        ),
                    )
                    .instrument(trace_span!("run_turn.collect_post_sampling_state"))
                    .await;
                    // Consume a report at its own settlement, not after a later
                    // generation or newly admitted input changes the turn.
                    let blocked = turn_execution.take_blocked_prerequisite(
                        &step_context,
                        sess.input_queue.incorporated_user_intent_epoch(),
                    ).or_cancel(&cancellation_token).await.map_err(|_| CodexErr::TurnAborted)?;
                    if !has_pending_input
                        && allows_ordinary_final_reconciliation()
                        && let Some(blocked) = blocked
                    {
                        if cancellation_token.is_cancelled() {
                            return Err(CodexErr::TurnAborted);
                        }
                        let mut terminal = blocked.terminal();
                        if logical_generation_budget.has_regular_generation_capacity() {
                            match plan_blocker::handoff(
                                &sess, &turn_context, step_context.user_intent_epoch,
                                Some((blocked.plan_call_id(), blocked.question())), &cancellation_token,
                            ).await? {
                                plan_blocker::Handoff::Resume => {
                                    output_state.invalidate_for_repair();
                                    turn_context.extension_data.remove::<crate::stream_events_utils::DeferredFinalOutput>();
                                    last_agent_message = None;
                                    pending_generation_request = None;
                                    pending_continuation_cause = Some(ContinuationCause::PendingInput);
                                    can_drain_pending_input = true;
                                    continue 'sampling_loop;
                                }
                                plan_blocker::Handoff::Stop(detail) => terminal.message = detail,
                            }
                        }
                        sess.send_event(&turn_context, EventMsg::Warning(WarningEvent {
                            message: terminal.message.clone(),
                        })).await;
                        let mut assessment = turn_execution.obligation_stop_assessment(
                            settled_state.mutation_revision,
                            Some(&terminal),
                        );
                        if let Some(disposition) = assessment.task_disposition.as_mut() {
                            disposition.terminal_action = "blocked_missing_prerequisite".into();
                            disposition.evidence_refs.push(blocked.read_evidence_ref());
                        }
                        return Ok(TurnTaskResult {
                            stop_cause: None,
                            last_agent_message: None,
                            accepted_final_message: None,
                            surfaced_result: None,
                            reconciled_final_epoch: None,
                            completion_assessment: Some(assessment),
                            required_tool_terminal: Some(terminal),
                            defer_pending_input: false,
                        });
                    }
                    // Explicit owner completion and the emergency generation budget
                    // may request one final tool-free response. Repeated actions and
                    // passing validation do not establish completion of the task.
                    let mut needs_follow_up = generation_needs_follow_up(
                        &generation_request,
                        model_needs_follow_up,
                        has_pending_input,
                    );
                    if let Some(reason) = budget_forced_terminal {
                        // The budget grants one final tool-free synthesis request.
                        // Queued input remains in the mailbox for the next turn;
                        // it must not reopen this exhausted sampling loop.
                        defer_pending_input = true;
                        needs_follow_up = false;
                        // A spawned agent's context budget ends with its report as
                        // the result; a turn error would replace it for the parent.
                        if reason == ForcedTerminalReason::GenerationBudget {
                            report_logical_generation_budget_exhausted(
                                sess.as_ref(),
                                turn_context.as_ref(),
                                &mut generation_budget_error_reported,
                            )
                            .await;
                        }
                    }
                    let draft_reconciliation_eligible = ordinary_root
                        && allows_ordinary_final_reconciliation()
                        && budget_forced_terminal.is_none()
                        && !has_pending_input
                        && sess.input_queue.is_current_user_intent(step_context.user_intent_epoch)
                        && !has_terminal_feedback
                        && !server_end_turn_false
                        && !turn_execution.has_pending_validation_for_stop();
                    let settled_draft_scope = || {
                        let mut scope = turn_execution.baselines_with_tool_exposure_revision(
                            settled_state.mutation_revision,
                            settled_state.tool_exposure_revision,
                        );
                        scope.set_attributed_mutation_revision(settled_state.attributed_mutation_revision);
                        scope.set_command_mutation_intent_revision(settled_state.command_mutation_intent_revision);
                        scope
                    };
                    let carried_delivery = if draft_reconciliation_eligible
                        && needs_follow_up
                        && tool_result_continuation
                        && !sampled_assistant_output
                        && !matches!(pending_continuation_cause, Some(ContinuationCause::Compaction))
                        && let Some(proof) = prior_delivery.as_ref()
                        && open_plan_revision_at_dispatch.as_ref() == Some(&proof.plan_revision)
                        && let Some(plan) = turn_execution.plan_snapshot()
                        && plan.obligations.unresolved.is_empty()
                        && plan.obligations.superseded == proof.superseded
                        && proof.scope.same_draft_scope(&request_baselines)
                        && proof.scope.same_draft_scope(&settled_draft_scope())
                        && request_signals.reconciled_only_plan_status(&plan.revision)
                    {
                        Some(SamplingConvergenceDecision {
                            continuation: ContinuationDisposition::SurfaceExistingResult,
                            authoritative_wait: Some(AuthoritativeWaitResolution::Terminal(
                                proof.result.clone(),
                            )),
                            ..Default::default()
                        })
                    } else {
                        None
                    };
                    let next_delivery_proof = (draft_reconciliation_eligible
                        && needs_follow_up
                        && tool_result_continuation
                        && !sampled_assistant_output)
                        .then(|| {
                            let plan = turn_execution.unresolved_plan()?;
                            Some(BlockedNativeDelivery {
                                result: request_signals.explicit_completion()?,
                                user_intent_epoch: step_context.user_intent_epoch,
                                scope: settled_draft_scope(),
                                plan_revision: plan.revision.clone(),
                                superseded: plan.obligations.superseded,
                            })
                        })
                        .flatten();
                    let request_analysis = request_signals.analyze_settled_request();
                    let used_carried_delivery = carried_delivery.is_some();
                    let mut convergence_decision =
                        if used_carried_delivery {
                            carried_delivery
                        } else if needs_follow_up && !has_pending_input {
                            Some(turn_execution.evaluate_convergence_with_analysis(
                                &request_baselines,
                                &request_analysis,
                                &settled_state,
                            ))
                        } else {
                            None
                        };
                    let authoritative_wait_terminal_surface =
                        convergence_decision.as_ref().and_then(|decision| {
                            authoritative_wait_terminal_surface(
                                decision,
                                turn_context.final_output_json_schema.as_deref(),
                                // Same ceiling chain as the exec cell budget: a message
                                // that survived cell projection must not bounce to a
                                // model re-emission turn here.
                                turn_context
                                    .config
                                    .tool_output_token_limit
                                    .unwrap_or(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL)
                                    .min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL),
                            )
                        });
                    if authoritative_wait_terminal_surface.is_none()
                        && convergence_decision.as_ref().is_some_and(|decision| {
                            decision.continuation == ContinuationDisposition::SurfaceExistingResult
                        })
                    {
                        // The proposed receipt did not satisfy the final-output
                        // contract. Continue normally; do not record it as delivered.
                        convergence_decision = None;
                    }
                    let terminal_completion_required =
                        convergence_decision.as_ref().is_some_and(|decision| {
                            decision.continuation
                                == ContinuationDisposition::TerminalCompletionRequired
                        });
                    if authoritative_wait_terminal_surface.is_some() {
                        needs_follow_up = false;
                    }
                    let mut next_generation_request = needs_follow_up.then(|| {
                        turn_execution.continuation_generation_request_with_analysis(
                            &request_baselines,
                            &request_analysis,
                            &settled_state,
                            has_pending_input,
                        )
                    });
                    drop(request_analysis);
                    if terminal_completion_required {
                        next_generation_request = next_generation_request
                            .map(GenerationRequestDisposition::require_terminal_completion);
                    }
                    if needs_follow_up
                        && generation_budget_blocks_follow_up(
                            *logical_generation_budget,
                            next_generation_request.as_ref(),
                        )
                    {
                        defer_pending_input = true;
                        report_logical_generation_budget_exhausted(
                            sess.as_ref(),
                            turn_context.as_ref(),
                            &mut generation_budget_error_reported,
                        )
                        .await;
                        needs_follow_up = false;
                        next_generation_request = None;
                    }
                    turn_context.turn_timing_state.record_generation_outcome(
                        progress_kinds.clone(),
                        request_signals.structured_action_fingerprint(),
                        request_signals.has_no_structured_actions(),
                        progress_kinds.is_empty()
                            && !request_signals.observed_successful_process_monitor(),
                    );
                    pending_generation_request = next_generation_request;
                    if request_signals.is_wait_only() {
                        turn_context.turn_timing_state.record_wait_only_generation();
                    }
                    // Retire consumed, exactly recoverable evidence above the
                    // steady-state ceiling once re-sending it has cost more than
                    // the cache miss retiring it causes, rather than only at the
                    // compaction limit. A tool-free terminal continuation has no
                    // further tool loop to amortize a proactive prefix rewrite.
                    // Mandatory pressure relief and prepared-prompt admission
                    // below still apply, including to the terminal request.
                    // Admission also fences tools after a typed receipt is sealed
                    // or when the regular-generation budget is exhausted. These
                    // continuations need not already carry the terminal flag.
                    let next_request_is_tool_free = pending_generation_request
                        .as_ref()
                        .is_some_and(|request| request.terminal_completion_only)
                        || authored_receipt_sealed()
                        || (!has_pending_input
                            && !logical_generation_budget.has_regular_generation_capacity());
                    let mut token_status = token_status;
                    let cache_forecast = if needs_follow_up {
                        client_session.cache_forecast()
                    } else {
                        "unknown"
                    };
                    if needs_follow_up
                        && !next_request_is_tool_free
                        && !token_status.token_limit_reached
                        && retire_consumed_tool_outputs_before_limit(
                            sess.as_ref(),
                            turn_context.as_ref(),
                            client_session.effective_history().map(Arc::as_ref),
                            cache_forecast == "cold",
                            &cancellation_token,
                        )
                        .await
                    {
                        // Later decisions in this iteration compare against the
                        // limit, so they must see the post-retirement usage.
                        token_status = super::context_window::context_window_token_status(
                            sess.as_ref(),
                            turn_context.as_ref(),
                        )
                        .await;
                    }
                    // Canonical history includes settled native bytes, not necessarily
                    // the next provider view. Let prepared-prompt admission own the
                    // compaction decision for this continuation; it sees all siblings,
                    // notices, and fallback representations before dispatch.
                    let check_prepared_delivery = token_status.token_limit_reached
                        && needs_follow_up
                        && !has_pending_input
                        && provider_read_offers.has_entries()
                        && provider_read_offers.applies_to(sess.clone_history().await.raw_items());
                    let token_limit_reached =
                        token_status.token_limit_reached && !check_prepared_delivery;

                    trace!(
                        turn_id = %turn_context.sub_id,
                        total_usage_tokens = token_status.active_context_tokens,
                        auto_compact_scope_tokens = token_status.auto_compact_scope_tokens,
                        auto_compact_scope_limit = ?token_status.auto_compact_scope_limit,
                        auto_compact_limit_scope = ?turn_context.config.model_auto_compact_token_limit_scope,
                        auto_compact_window_prefill_tokens = ?token_status.auto_compact_window_prefill_tokens,
                        full_context_window_limit = ?token_status.full_context_window_limit,
                        full_context_window_limit_reached = token_status.full_context_window_limit_reached,
                        token_limit_reached,
                        check_prepared_delivery,
                        model_needs_follow_up,
                        has_pending_input,
                        needs_follow_up,
                        "post sampling token usage"
                    );
                    if tracing::event_enabled!(
                        target: POST_SAMPLING_TOKEN_ESTIMATE_TARGET,
                        tracing::Level::TRACE,
                        turn_id,
                        estimated_token_count,
                        message
                    ) {
                        let estimated_token_count =
                            sess.get_estimated_token_count(turn_context.as_ref()).await;
                        trace!(
                            target: POST_SAMPLING_TOKEN_ESTIMATE_TARGET,
                            turn_id = %turn_context.sub_id,
                            estimated_token_count = ?estimated_token_count,
                            "post sampling token estimate"
                        );
                    }

                    let defer_compaction = needs_follow_up
                        && !has_pending_input
                        && token_limit_reached
                        && !soft_compaction_deferred
                        && can_defer_compaction_once(
                            turn_execution.plan_completed()
                                || pending_generation_request
                                    .as_ref()
                                    .is_some_and(|request| request.terminal_completion_only)
                                // Admission will force the next request to report the
                                // budget boundary, even without a completed checklist.
                                || (!has_pending_input
                                    && !logical_generation_budget.has_regular_generation_capacity())
                                // Recheck after tool waits. Unknown and replay retain
                                // the receipt heuristic, never waive physical pressure.
                                || (match cache_forecast {
                                    "warm" => true,
                                    "cold" => false,
                                    _ => generation_cache_warm,
                                } && !token_status.full_context_window_limit_reached),
                            token_status.active_context_tokens,
                            turn_context.model_context_window(),
                        );
                    soft_compaction_deferred |= defer_compaction;
                    if defer_compaction && !has_pending_input {
                        let tracker = turn_diff_tracker.lock().await;
                        one_request_soft_limit_waiver = Some((
                            sess.input_queue.incorporated_user_intent_epoch(),
                            turn_execution.baselines_with_tool_exposure_revision(
                                tracker.current_mutation_revision(),
                                turn_context.deferred_tool_activation_revision(),
                            ).relevant_state_fingerprint(),
                        ));
                    }
                    // Automatic compaction verifies that the replacement fits before continuing.
                    if !defer_compaction && needs_follow_up && token_limit_reached {
                        record_convergence_decision(
                            sess.as_ref(),
                            turn_context.as_ref(),
                            &mut turn_execution,
                            convergence_decision.as_mut(),
                        )
                        .await?;
                        let relief = match run_auto_compact(
                            &sess,
                            Arc::clone(&step_context),
                            &selected_skill_invocations,
                            &mut client_session,
                            Some(Arc::clone(&world_state)),
                            CompactionReason::ContextLimit,
                            CompactionPhase::MidTurn,
                            ConsumedOutputRetirement::Eligible {
                                projected_pressure: None,
                            },
                            &cancellation_token,
                        )
                        .await
                        {
                            Ok(relief) => relief,
                            Err(err) => {
                                if matches!(err, CodexErr::TurnAborted) {
                                    return Err(err);
                                }
                                let error = err.to_codex_protocol_error();
                                // `run_auto_compact` reports no failure itself; this
                                // boundary owns the turn's single terminal error.
                                sess.track_turn_codex_error(turn_context.as_ref(), &err);
                                sess.emit_turn_error_lifecycle(
                                    turn_context.as_ref(),
                                    error.clone(),
                                )
                                .await;
                                sess.send_event(
                                    &turn_context,
                                    EventMsg::Error(err.to_error_event(/*message_prefix*/ None)),
                                )
                                .await;
                                last_agent_message =
                                    sampling_request_last_agent_message.or(last_agent_message);
                                defer_pending_input |= has_pending_input;
                                break 'sampling_loop;
                            }
                        };
                        can_drain_pending_input = true;
                        // Only a summary/replacement is a compaction. Routine retirement
                        // keeps the ordinary label, as proactive retirement does.
                        pending_continuation_cause = if relief == ContextPressureRelief::Compaction {
                            Some(ContinuationCause::Compaction)
                        } else {
                            ordinary_continuation_cause(
                                tool_result_continuation,
                                server_end_turn_false,
                                has_pending_input,
                            )
                        };
                        // Routine retirement is the exact, recoverable operation that
                        // proactive retirement performs uncounted; only pressure it
                        // cannot absorb spends a spawned agent's compaction budget.
                        if relief.counts_as_context_pressure_event() {
                            subagent_context_budget_reached |= observe_context_pressure_event(
                                &turn_context.session_source,
                                &mut context_pressure_events,
                                logical_generation_budget,
                            );
                        }
                        // A requested reset still commits, but it cannot revoke an
                        // already accepted answer or manufacture another generation.
                        // Completion hooks and pending-input admission remain below.
                        if needs_follow_up {
                            continue;
                        }
                    }

                    if !needs_follow_up {
                        // Terminal budgets, user Stop, and sealed receipts keep their authority.
                        let ordinary_final_reconciliation = allows_ordinary_final_reconciliation();
                        let recover_pending_validation = ordinary_root
                            && ordinary_final_reconciliation
                            && !validation_stop_recovery_attempted
                            && turn_execution.has_pending_validation_for_stop()
                            && turn_context.extension_data
                                .get::<crate::stream_events_utils::DeferredFinalOutput>()
                                .is_some()
                            && !generation_budget_error_reported
                            && logical_generation_budget.can_admit(/*terminal_requested*/ false);
                        // One bounded opportunity to collect an already launched validation
                        // through its owner. Capture loss and terminal failures do not earn a
                        // new check, and the hook has not run yet. A pending check
                        // tracked by this completion owner does not become optional at
                        // the generation limit.
                        if recover_pending_validation {
                            validation_stop_recovery_attempted = true;
                            sess.record_conversation_items(&turn_context, &[ResponseItem::Message {
                                id: None,
                                role: "developer".to_string(),
                                content: vec![ContentItem::InputText {
                                    text: "Final answer deferred: a validation check already launched in this turn has no terminal result. Collect the exact existing operation through its owner using the retained launch receipt. Do not launch or replay the check. If the owner cannot deliver a terminal result, report the pending validation honestly.".to_string(),
                                }],
                                phase: None,
                                internal_chat_message_metadata_passthrough: None,
                            }]).await?;
                            sess.note_steering(&turn_context, "developer_message", "final_answer_deferred").await;
                            output_state.invalidate_for_repair();
                            let _ = turn_context.extension_data
                                .remove::<crate::stream_events_utils::DeferredFinalOutput>();
                            last_agent_message = None;
                            pending_generation_request = Some(GenerationRequestDisposition {
                                purpose: Some(TurnTimingGenerationPurpose::Repair),
                                relevant_state_fingerprint: turn_execution
                                    .baselines_with_tool_exposure_revision(
                                        settled_state.mutation_revision,
                                        settled_state.tool_exposure_revision,
                                    ).relevant_state_fingerprint(),
                                failure_fingerprint: None,
                                terminal_completion_only: false,
                            });
                            pending_continuation_cause = Some(ContinuationCause::StopHook);
                            continue 'sampling_loop;
                        }
                        if gate_plan_final && turn_execution.has_pending_validation_for_stop() {
                            output_state.invalidate_for_repair();
                            turn_context.extension_data.remove::<crate::stream_events_utils::DeferredFinalOutput>();
                            last_agent_message = None;
                            completion_assessment = Some(turn_execution.obligation_stop_assessment(
                                settled_state.mutation_revision, None,
                            ));
                            emit_status_affecting_turn_error(
                                sess.as_ref(), turn_context.as_ref(), "remains_incomplete",
                                "Work remains incomplete: the existing validation launch has not delivered a terminal result. Resume it through its owner; do not relaunch it.",
                            ).await;
                            break 'sampling_loop;
                        }
                        // A delivery candidate has no publication authority until this
                        // completion attempt survives hooks and pending-input admission.
                        let candidate = authoritative_wait_terminal_surface;
                        // The structured-output owner gates every final before
                        // effectful completion hooks. Repair only the answer;
                        // never replay tools or silently coerce a candidate.
                        if let Some(schema) = turn_context.final_output_json_schema.as_ref() {
                            let answer = candidate.as_ref()
                                .and_then(|result| result.canonical_message.clone())
                                .or_else(|| output_state.answer_text());
                            if let Err(validation) = schema.validate_text(answer.as_deref()) {
                                output_state.invalidate_for_repair();
                                if logical_generation_budget.can_admit(true)
                                    && turn_context.claim_final_response_repair()
                                {
                                    sess.record_conversation_items(
                                        &turn_context,
                                        &[ResponseItem::Message {
                                            id: None,
                                            role: "developer".to_string(),
                                            content: vec![ContentItem::InputText {
                                                text: format!(
                                                    "Final response validation failed: {validation}\nRepair the final JSON to satisfy the explicitly requested output schema. Preserve its types and constraints; do not coerce values or replay tools. Return only the corrected final JSON. This is the single tool-free final-schema repair attempt; another failure ends this turn with a recoverable validation error."
                                                ),
                                            }],
                                            phase: None,
                                            internal_chat_message_metadata_passthrough: None,
                                        }],
                                    ).await?;
                                    sess.note_steering(&turn_context, "developer_message", "schema_repair").await;
                                    pending_generation_request = Some(GenerationRequestDisposition {
                                        purpose: Some(TurnTimingGenerationPurpose::Repair),
                                        relevant_state_fingerprint: turn_execution
                                            .baselines_with_tool_exposure_revision(
                                                settled_state.mutation_revision,
                                                settled_state.tool_exposure_revision,
                                            ).relevant_state_fingerprint(),
                                        failure_fingerprint: None,
                                        terminal_completion_only: false,
                                    }.require_terminal_completion());
                                    pending_continuation_cause = Some(ContinuationCause::StopHook);
                                    continue 'sampling_loop;
                                }
                                return Err(turn_context.final_response_validation_error(validation));
                            }
                        }
                        // Repair delivery before running potentially effectful completion
                        // hooks. Missing prose must not trigger an effectful hook.
                        if candidate.is_none()
                            && !output_state.has_answer()
                            && !generation_budget_error_reported
                        {
                            if !output_state.missing_answer_repair_attempted
                                && admit_regular_follow_up(
                                    sess.as_ref(),
                                    turn_context.as_ref(),
                                    logical_generation_budget,
                                    &mut generation_budget_error_reported,
                                )
                                .await
                            {
                                output_state.missing_answer_repair_attempted = true;
                                let repair_revision = turn_diff_tracker.lock().await.current_mutation_revision();
                                // Missing delivery grants one tool-free answer, not a
                                // new implementation or validation attempt.
                                sess.record_conversation_items(
                                    &turn_context,
                                    &[ResponseItem::Message {
                                        id: None,
                                        role: "developer".to_string(),
                                        content: vec![ContentItem::InputText {
                                            text: MISSING_ANSWER_REPAIR_DIRECTIVE.to_string(),
                                        }],
                                        phase: None,
                                        internal_chat_message_metadata_passthrough: None,
                                    }],
                                ).await?;
                                sess.note_steering(&turn_context, "developer_message", "missing_answer_repair").await;
                                let fingerprint = turn_execution.baselines_with_tool_exposure_revision(
                                    repair_revision, settled_state.tool_exposure_revision,
                                ).relevant_state_fingerprint();
                                missing_answer_terminal_repair_revision = Some(fingerprint.clone());
                                pending_generation_request = Some(GenerationRequestDisposition {
                                    purpose: Some(TurnTimingGenerationPurpose::Repair),
                                    relevant_state_fingerprint: fingerprint,
                                    failure_fingerprint: None,
                                    terminal_completion_only: false,
                                }.require_terminal_completion());
                                pending_continuation_cause = Some(ContinuationCause::StopHook);
                                continue 'sampling_loop;
                            }
                            // A budget refusal was just reported as the terminal
                            // cause; no repair was attempted to report on.
                            if !generation_budget_error_reported {
                                emit_status_affecting_turn_error(
                                    sess.as_ref(),
                                    turn_context.as_ref(),
                                    "no_final_answer",
                                    "The model stopped without delivering a final answer after the bounded answer-repair attempt.",
                                ).await;
                            }
                            return Ok(rejected_completion_result(defer_pending_input));
                        }
                        let completion_message = match candidate.as_ref() {
                            Some(result) => result.canonical_message.clone(),
                            None => output_state.answer_text(),
                        };
                        let reused_final = used_carried_delivery && candidate.is_some();
                        // The admitted modern terminal hooks settle before the
                        // final-state proof and publication boundary.
                        let completion_stop_report = run_completion_stop_hook(
                            &sess,
                            &turn_context,
                            stop_hook_active,
                            completion_message.clone(),
                            candidate.is_some() || turn_context.extension_data
                                .get::<crate::stream_events_utils::DeferredFinalOutput>()
                                .is_some(),
                            &turn_diff_tracker,
                            &cancellation_token,
                        ).await?;
                        let completion_mutation_revision =
                            turn_diff_tracker.lock().await.current_mutation_revision();
                        if let Some(message) = completion_stop_report.failure.as_deref() {
                            output_state.invalidate_for_repair();
                            turn_context.extension_data.remove::<crate::stream_events_utils::DeferredFinalOutput>();
                            last_agent_message = None;
                            let mut assessment = turn_execution.obligation_stop_assessment(
                                completion_mutation_revision, None,
                            );
                            assessment.verification_gaps.push(message.to_string());
                            completion_assessment = Some(assessment);
                            emit_status_affecting_turn_error(
                                sess.as_ref(), turn_context.as_ref(), "stop_hook_failed", message,
                            ).await;
                            break 'sampling_loop;
                        }
                        let hook_may_have_changed_state = completion_stop_report.mutation_receipt.is_some();
                        let mut validation_stale_after_hooks = false;
                        if hook_may_have_changed_state
                            && !completion_stop_report.should_block
                            && !completion_stop_report.should_stop
                            && turn_execution.plan_snapshot().is_some_and(|plan| {
                                !plan.validation_receipts.is_empty()
                            })
                        {
                            let plan = sess.services.plan_store.execution_snapshot().await;
                            turn_execution.refresh_plan_for_settlement(
                                &sess, &turn_context, plan, true,
                            ).or_cancel(&cancellation_token).await.map_err(|_| CodexErr::TurnAborted)?;
                            validation_stale_after_hooks = turn_execution.plan_snapshot()
                                .is_some_and(|plan| !plan.stale_validation_ids.is_empty());
                        }
                        completion_assessment = Some(Box::pin(assess_completion_state(
                            &sess,
                            &turn_context,
                            &turn_execution,
                            &turn_diff_tracker,
                            completion_mutation_revision,
                            hook_may_have_changed_state,
                            &cancellation_token,
                        )).or_cancel(&cancellation_token).await.map_err(|_| CodexErr::TurnAborted)?);
                        if let Some(hook_prompt_message) =
                            completion_stop_report.continuation_prompt
                        {
                            let mut repair_state = settled_state.clone();
                            let current_revision =
                                turn_diff_tracker.lock().await.current_mutation_revision();
                            if completion_stop_report
                                .mutation_receipt
                                .as_ref()
                                .is_some_and(|receipt| {
                                    receipt.covers_only_hook_effect(
                                        settled_state.mutation_revision,
                                        current_revision,
                                    )
                                })
                            {
                                stop_hook_bookkeeping_revisions =
                                    stop_hook_bookkeeping_revisions.saturating_add(1);
                            }
                            // A possible hook effect remains an unknown mutation for
                            // validation. Its own accounting is not independent repair
                            // progress, and cannot keep identical blocked answers alive.
                            // Other mutations, new input, evidence and verdicts still
                            // distinguish repairs. Repetition fails closed, never proves
                            // the hook or its descendants harmless.
                            repair_state.mutation_revision = current_revision
                                .saturating_sub(stop_hook_bookkeeping_revisions);
                            // The answer's wording is not part of the key: the first
                            // block already bought the one repair that can fix answer
                            // content. A reworded answer that draws the same feedback
                            // against the same state and evidence is the repetition.
                            let repair = (
                                completion_stop_report
                                    .continuation_feedback
                                    .iter()
                                    .map(|feedback| {
                                        crate::tools::context::normalize_observation_text(feedback)
                                    })
                                    .collect::<Vec<_>>(),
                                turn_execution.settled_revision_key(&repair_state),
                                completion_evidence.clone(),
                            );
                            if seen_stop_repairs.contains(&repair) {
                                emit_status_affecting_turn_error(
                                    sess.as_ref(), turn_context.as_ref(), "stop_hook_repeated",
                                    "Stop hook repeated the same blocking feedback without changed state or evidence after a repair attempt.",
                                ).await;
                                return Ok(rejected_completion_result(defer_pending_input));
                            }
                            seen_stop_repairs.push(repair);
                            if admit_regular_follow_up(
                                sess.as_ref(),
                                turn_context.as_ref(),
                                logical_generation_budget,
                                &mut generation_budget_error_reported,
                            )
                            .await
                            {
                                sess.record_response_item_and_emit_turn_item(
                                    &turn_context,
                                    hook_prompt_message,
                                )
                                .await?;
                                sess.note_steering(&turn_context, "hook_prompt", "stop_hook").await;
                                stop_hook_active = true;
                                pending_generation_request = None;
                                pending_continuation_cause = Some(ContinuationCause::StopHook);
                                output_state.invalidate_for_repair();
                                continue 'sampling_loop;
                            }
                        }
                        if completion_stop_report.should_block {
                            emit_status_affecting_turn_error(
                                sess.as_ref(),
                                turn_context.as_ref(),
                                "stop_hook_blocked",
                                "Stop hook blocked completion; no actionable repair could be admitted.",
                            )
                            .await;
                            return Ok(rejected_completion_result(defer_pending_input));
                        }
                        if completion_stop_report.should_stop {
                            last_agent_message = None;
                            emit_hook_stop_reason(
                                &sess,
                                &turn_context,
                                "Stop",
                                completion_stop_report.stop_reason.as_deref(),
                            )
                            .await;
                            break 'sampling_loop;
                        }
                        match completion_pending_input_disposition(
                            *logical_generation_budget,
                            sess.input_queue.has_pending_input(&sess.active_turn).await,
                        ) {
                            CompletionPendingInputDisposition::Continue => {
                                pending_continuation_cause = Some(ContinuationCause::PendingInput);
                                continue 'sampling_loop;
                            }
                            CompletionPendingInputDisposition::Defer => {
                                defer_pending_input = true;
                            }
                            CompletionPendingInputDisposition::None => {}
                        }
                        if validation_stale_after_hooks {
                            let mut assessment = turn_execution.obligation_stop_assessment(
                                completion_mutation_revision, None,
                            );
                            if let Some(prior) = completion_assessment.take() {
                                assessment.advisories = prior.advisories;
                                for gap in prior.verification_gaps {
                                    if !assessment.verification_gaps.contains(&gap) {
                                        assessment.verification_gaps.push(gap);
                                    }
                                }
                            }
                            completion_assessment = Some(assessment);
                            last_agent_message = None;
                            emit_status_affecting_turn_error(
                                sess.as_ref(),
                                turn_context.as_ref(),
                                "stopped_incomplete",
                                "Work stopped incomplete: retained native validation no longer matches the inputs after completion hooks. The hooks and validation were not replayed.",
                            ).await;
                            break 'sampling_loop;
                        }
                        // Close what the managed-patch ledger can prove. Evidence it cannot
                        // reconcile is information, never a reason to withhold the answer.
                        if let Some(diagnostic) =
                            crate::tools::source_path_repair::completion::settle_completion(
                                sess.as_ref(), turn_context.as_ref(),
                            ).or_cancel(&cancellation_token).await.map_err(|_| CodexErr::TurnAborted)?
                        {
                            tracing::debug!(%diagnostic, "managed-patch evidence left open at completion");
                        }
                        // An approved Stop command always records one unknown
                        // mutation, even when it only reports a verdict. Its
                        // receipt may preserve this candidate, never validation
                        // evidence or another writer's/context revision.
                        let answer_mutation_revision = if completion_stop_report
                            .mutation_receipt
                            .as_ref()
                            .is_some_and(|receipt| {
                                receipt.covers_only_hook_effect(
                                    settled_state.mutation_revision,
                                    completion_mutation_revision,
                                )
                            }) {
                            settled_state.mutation_revision
                        } else {
                            completion_mutation_revision
                        };
                        let completion_output_revision = turn_execution
                            .baselines_with_tool_exposure_revision(
                                answer_mutation_revision,
                                turn_context.deferred_tool_activation_revision(),
                            )
                            .relevant_state_fingerprint();
                        output_state.reconcile_revision(&completion_output_revision);
                        if candidate.is_none()
                            && !output_state.has_answer()
                            && !generation_budget_error_reported
                        {
                            emit_status_affecting_turn_error(
                                sess.as_ref(),
                                turn_context.as_ref(),
                                "completion_hooks_changed_state",
                                "Completion hooks changed the answer's task state. A current final answer is unavailable; effectful hooks were not replayed.",
                            ).await;
                            return Ok(rejected_completion_result(defer_pending_input));
                        }
                        // A native picker dismissal has the same publish-time
                        // steering race as a carried delivery. The original input
                        // still owns its eligibility through the history append.
                        if (gate_plan_final && turn_execution.plan_snapshot().is_some())
                            || ordinary_root || hold_stop_final || reused_final || has_validation_receipts
                            || turn_execution.plan_snapshot().is_some_and(|plan| {
                                !authored_receipt_sealed()
                                    && !plan.validation_receipts.is_empty()
                            })
                            || candidate.as_ref().is_some_and(|result| {
                                result.adapter == "artifact_handoff"
                            })
                        {
                            reconciled_final_epoch = Some(step_context.user_intent_epoch);
                        }
                        surfaced_result = candidate;
                        if surfaced_result.is_some() {
                            last_agent_message = completion_message;
                        }
                        accepted_final_message = if surfaced_result.is_none() {
                            last_agent_message = output_state.answer_text();
                            output_state.take_answer()
                        } else {
                            None
                        };
                        break;
                    }
                    if next_delivery_proof.is_some() {
                        sess.record_conversation_items(
                            &turn_context,
                            &[ResponseItem::Message {
                                id: None,
                                role: "developer".into(),
                                content: vec![ContentItem::InputText {
                                    text: if turn_execution.plan_snapshot().is_some_and(|plan| !plan.stale_validation_ids.is_empty()) {
                                        "Native final delivery is held: a retained validation receipt does not verify the current inputs. Keep the affected inventory IDs unresolved until current evidence is available."
                                    } else {
                                        "Native final delivery is held by open plan obligations. If the exact result is still final and the evidence already supports closing the remaining obligations, make only the native plan status update now (with no prose or cell output). The runtime can publish the original result after reconciliation. If evidence is missing, facts changed, or interpretation is needed, continue normally; do not close obligations just to release the result."
                                    }.into(),
                                }],
                                phase: None,
                                internal_chat_message_metadata_passthrough: None,
                            }],
                        )
                        .await?;
                        sess.note_steering(&turn_context, "developer_message", "delivery_held").await;
                    }
                    blocked_delivery = next_delivery_proof;
                    pending_continuation_cause = ordinary_continuation_cause(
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
                    debug_assert!(pending_continuation_cause.is_some());
                    continue;
                }
                Err(err @ CodexErr::TurnAborted) => {
                    return Err(err);
                }
                Err(CodexErr::ContextWindowExceeded)
                    if turn_context.post_tool_stop_reason.get().is_none()
                        && !unsampled_overflow_relief
                            .is_some_and(ContextPressureRelief::counts_as_context_pressure_event)
                        && (admission_refusal.is_some()
                            || !provider_overflow_recovery_attempted) =>
                {
                    let retire_consumed_outputs = match admission_refusal.as_deref() {
                        // Admission refused this projection before dispatch. Like a
                        // limit found after sampling, it is relieved for each crossing,
                        // first by exact retirement judged against that projection.
                        Some(refusal)
                            if !refusal.requires_compaction && unsampled_overflow_relief.is_none() =>
                        {
                            ConsumedOutputRetirement::Eligible {
                                projected_pressure: Some(refusal.pressure),
                            }
                        }
                        // A recovery-only offer cannot relieve a terminal request.
                        // Otherwise retirement already failed to make room.
                        Some(_) => ConsumedOutputRetirement::Unavailable,
                        // The provider rejected the prompt, so the local estimate
                        // already failed; only a real summary can be trusted here.
                        None => {
                            provider_overflow_recovery_attempted = true;
                            ConsumedOutputRetirement::Unavailable
                        }
                    };
                    // Refused before dispatch, the request produced no response, so a
                    // terminal admission must not leave its replacement Exhausted.
                    if admission_refusal.is_some() {
                        logical_generation_budget.release_undispatched(generation_budget_admission);
                    }
                    if !admit_regular_follow_up(
                        sess.as_ref(),
                        turn_context.as_ref(),
                        logical_generation_budget,
                        &mut generation_budget_error_reported,
                    )
                    .await
                    {
                        break;
                    }
                    let relief = match run_auto_compact(
                        &sess,
                        Arc::clone(&step_context),
                        &selected_skill_invocations,
                        &mut client_session,
                        Some(Arc::clone(&world_state)),
                        CompactionReason::ContextLimit,
                        CompactionPhase::MidTurn,
                        retire_consumed_outputs,
                        &cancellation_token,
                    )
                    .await
                    {
                        Ok(relief) => relief,
                        Err(err) => {
                            if matches!(err, CodexErr::TurnAborted) {
                                return Err(err);
                            }
                            sess.track_turn_codex_error(turn_context.as_ref(), &err);
                            sess.emit_turn_error_lifecycle(
                                turn_context.as_ref(),
                                err.to_codex_protocol_error(),
                            )
                            .await;
                            sess.send_event(
                                &turn_context,
                                EventMsg::Error(err.to_error_event(None)),
                            )
                            .await;
                            break;
                        }
                    };
                    unsampled_overflow_relief = Some(relief);
                    if admission_refusal.is_some() {
                        // No request reached the provider. Preserve the intended
                        // purpose and tool fence; let admission reapply any forced
                        // terminal boundary whose allowance we just refunded.
                        pending_generation_request =
                            Some(request_before_forced_terminal.unwrap_or(generation_request));
                        missing_answer_terminal_repair_revision = repair_revision;
                    } else {
                        pending_generation_request = None;
                    }
                    // Turn timing restores the refused cause after exact retirement.
                    // Only an applied summary creates a compaction continuation.
                    if relief == ContextPressureRelief::Compaction {
                        pending_continuation_cause = Some(ContinuationCause::Compaction);
                    }
                    if relief.counts_as_context_pressure_event() {
                        subagent_context_budget_reached |= observe_context_pressure_event(
                            &turn_context.session_source,
                            &mut context_pressure_events,
                            logical_generation_budget,
                        );
                    }
                    continue;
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
                    let error = e.to_codex_protocol_error();
                    sess.track_turn_codex_error(turn_context.as_ref(), &e);
                    sess.emit_turn_error_lifecycle(turn_context.as_ref(), error.clone())
                        .await;
                    let event = EventMsg::Error(e.to_error_event(/*message_prefix*/ None));
                    sess.send_event(&turn_context, event).await;
                    // let the user continue the conversation
                    break;
                }
            }
        }

        if (accepted_final_message.is_some() || surfaced_result.is_some())
            && !subagent_context_budget_reached
            && !defer_pending_input
            && turn_context.post_tool_stop_reason.get().is_none()
        {
            *final_response_client_session = Some(client_session);
        }
        Ok(TurnTaskResult {
            stop_cause: subagent_context_budget_reached
                .then_some(codex_protocol::protocol::TurnExecutionStopCause::SubagentContextBudget),
            last_agent_message,
            accepted_final_message,
            surfaced_result,
            reconciled_final_epoch,
            completion_assessment,
            required_tool_terminal: None,
            defer_pending_input: defer_pending_input
                || turn_context.post_tool_stop_reason.get().is_some(),
        })
    })
}

fn rebase_generation_request_after_compaction(
    mut request: GenerationRequestDisposition,
    relevant_state_fingerprint: String,
) -> GenerationRequestDisposition {
    request.purpose = Some(if request.terminal_completion_only {
        TurnTimingGenerationPurpose::TerminalCompletionReasoning
    } else {
        TurnTimingGenerationPurpose::CompactionRecovery
    });
    request.relevant_state_fingerprint = relevant_state_fingerprint;
    request
}

fn rejected_completion_result(defer_pending_input: bool) -> TurnTaskResult {
    TurnTaskResult {
        stop_cause: None,
        last_agent_message: None,
        accepted_final_message: None,
        // Rejected output remains in tool/history evidence, not accepted output.
        surfaced_result: None,
        reconciled_final_epoch: None,
        completion_assessment: None,
        required_tool_terminal: None,
        defer_pending_input,
    }
}

fn planning_failure(message: impl Into<String>) -> CodexErr {
    CodexErr::Fatal(format!("pending-turn planning failure: {}", message.into()))
}

fn planning_failure_with_timing(
    turn_context: &TurnContext,
    message: impl Into<String>,
) -> CodexErr {
    turn_context.turn_timing_state.record_planning_failure();
    planning_failure(message)
}

async fn finish_pending_turn_planning_failure(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    input: &[TurnInput],
    err: CodexErr,
) -> CodexResult<TurnTaskResult> {
    record_inspected_inputs(sess, turn_context, input).await?;
    if matches!(err, CodexErr::TurnAborted) {
        return Err(err);
    }

    let error = err.to_codex_protocol_error();
    sess.track_turn_codex_error(turn_context.as_ref(), &err);
    sess.emit_turn_error_lifecycle(turn_context.as_ref(), error.clone())
        .await;
    sess.send_event(
        turn_context.as_ref(),
        EventMsg::Error(err.to_error_event(/*message_prefix*/ None)),
    )
    .await;
    error!("Pending-turn planning failed before persistence or model send: {err}");
    // Planning never drained the queue, so input that is still pending would
    // re-enter this task and repeat the same failure without bound.
    Ok(TurnTaskResult {
        defer_pending_input: true,
        ..TurnTaskResult::default()
    })
}

async fn collect_post_sampling_state<A, B>(
    pending_input: impl Future<Output = A> + Send,
    token_status: impl Future<Output = B> + Send,
) -> (A, B) {
    tokio::join!(pending_input, token_status)
}

/// Tool-owned final text held for one ordinary plan-only reconciliation.
struct BlockedNativeDelivery {
    result: AuthoritativeWaitOwnerResult,
    user_intent_epoch: u64,
    scope: SamplingRequestBaselines,
    plan_revision: String,
    superseded: usize,
}

fn authoritative_wait_terminal_surface(
    decision: &SamplingConvergenceDecision,
    schema: Option<&super::turn_context::PreparedOutputSchema>,
    token_limit: usize,
) -> Option<SurfacedToolResult> {
    if decision.continuation != ContinuationDisposition::SurfaceExistingResult {
        return None;
    }
    match &decision.authoritative_wait {
        Some(AuthoritativeWaitResolution::Terminal(result)) => {
            if let Some(message) = result.surfaceable_message.as_deref() {
                // A Code Mode result carries the native text charge. Counting
                // its rendered Markdown would charge admitted image URLs as text.
                let text_tokens = result.surfaceable_text_tokens.unwrap_or_else(|| {
                    codex_utils_output_truncation::model_token_count(message)
                });
                if message.trim().is_empty() || text_tokens > token_limit {
                    return None;
                }
                if let Some(schema) = schema
                    && !schema.is_valid_text(message)
                {
                    return None;
                }
            } else if schema.is_some() {
                return None;
            }
            Some(SurfacedToolResult {
                adapter: result.adapter.clone(),
                value: result.value.clone(),
                source_call_id: result.source_call_id.clone(),
                canonical_message: result.surfaceable_message.clone(),
            })
        }
        Some(AuthoritativeWaitResolution::Blocked(_)) | None => None,
    }
}

pub(crate) async fn emit_status_affecting_turn_error(
    sess: &Session,
    turn_context: &TurnContext,
    kind: &'static str,
    message: impl Into<String>,
) {
    let error = CodexErrorInfo::Other;
    sess.emit_turn_error_lifecycle(turn_context, error.clone())
        .await;
    sess.send_event(
        turn_context,
        EventMsg::Error(ErrorEvent {
            message: message.into(),
            codex_error_info: Some(error),
        }),
    )
    .await;
    sess.note_steering(turn_context, "error", kind).await;
}

async fn report_logical_generation_budget_exhausted(
    sess: &Session,
    turn_context: &TurnContext,
    reported: &mut bool,
) {
    if std::mem::replace(reported, true) {
        return;
    }
    emit_status_affecting_turn_error(
        sess,
        turn_context,
        "terminal_response_used",
        "This turn already used its required terminal response. Work is suspended before all requested work completed. Send another message to resume.",
    )
    .await;
}

async fn admit_regular_follow_up(
    sess: &Session,
    turn_context: &TurnContext,
    budget: &LogicalGenerationBudget,
    exhaustion_reported: &mut bool,
) -> bool {
    if *exhaustion_reported || !budget.can_admit(/*terminal_requested*/ false) {
        report_logical_generation_budget_exhausted(sess, turn_context, exhaustion_reported).await;
        false
    } else {
        true
    }
}


fn generation_needs_follow_up(
    generation_request: &GenerationRequestDisposition,
    model_needs_follow_up: bool,
    has_pending_input: bool,
) -> bool {
    if generation_request.terminal_completion_only {
        has_pending_input
    } else {
        model_needs_follow_up || has_pending_input
    }
}

fn take_convergence_observation(
    decision: Option<&mut SamplingConvergenceDecision>,
) -> (bool, Option<String>, Option<ConvergenceGuardKind>) {
    decision
        .map(|decision| {
            (
                std::mem::take(&mut decision.proven_loop_activated),
                decision.directive.take(),
                decision.guard.take(),
            )
        })
        .unwrap_or_default()
}



async fn record_convergence_decision(
    sess: &Session,
    turn_context: &TurnContext,
    turn_execution: &mut TurnExecutionControl,
    decision: Option<&mut SamplingConvergenceDecision>,
) -> std::io::Result<()> {
    let (proven_loop_activated, directive, guard) = take_convergence_observation(decision);
    if proven_loop_activated {
        turn_context
            .turn_timing_state
            .record_proven_loop_activation();
    }
    // Guard notices carry their own cadence (re-armed assessment, one-shot
    // advice); exact-text deduplication would drop a due repeat assessment.
    // A proven-loop notice is already limited to one per relevant-state
    // epoch by the repeated-cycle owner; an authoritative wait starts a new
    // epoch, so its re-proven notice is delivered rather than deduplicated.
    if let Some(text) = directive
        && (guard.is_some() || proven_loop_activated || turn_execution.admit_directive(&text))
    {
        sess.record_conversation_items(
            turn_context,
            &[ResponseItem::Message {
                id: None,
                role: "developer".into(),
                content: vec![ContentItem::InputText { text }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }],
        )
        .await?;
        sess.note_steering(turn_context, "developer_message", match guard {
            Some(ConvergenceGuardKind::ProgressAssessment) => "progress_assessment",
            Some(ConvergenceGuardKind::BatchingAdvice) => "batching_advice",
            Some(ConvergenceGuardKind::WaitAdvice) => "wait_advice",
            None if proven_loop_activated => "loop_recovery",
            None => "owner_notice",
        }).await;
        turn_context
            .turn_timing_state
            .record_no_progress_directive();
        if let Some(guard) = guard {
            turn_execution.guard_notice_delivered(guard);
            turn_context
                .turn_timing_state
                .record_convergence_guard_notice(match guard {
                    ConvergenceGuardKind::ProgressAssessment => {
                        codex_turn_timing::ConvergenceGuardNotice::ProgressAssessment
                    }
                    ConvergenceGuardKind::BatchingAdvice => {
                        codex_turn_timing::ConvergenceGuardNotice::BatchingAdvice
                    }
                    ConvergenceGuardKind::WaitAdvice => {
                        codex_turn_timing::ConvergenceGuardNotice::WaitAdvice
                    }
                });
        }
    }
    Ok(())
}

#[instrument(level = "trace", skip_all)]
async fn turn_diff_display_roots(
    sess: &Session,
    turn_context: &TurnContext,
) -> Vec<(String, PathBuf)> {
    let mut roots = sess
        .services
        .git_workspace
        .snapshot(&turn_context.environments)
        .await
        .display_roots();
    if roots.is_empty()
        && let Some(cwd) = turn_context.environments.cwd()
    {
        roots.push((
            codex_exec_server::LOCAL_ENVIRONMENT_ID.to_owned(),
            cwd.to_path_buf(),
        ));
    }
    roots
}

pub(super) async fn persist_sampling_prefix_before_dispatch(
    sess: &Session,
    manifest: Option<codex_protocol::protocol::ToolManifestItem>,
    boundary: codex_protocol::protocol::SamplingBoundaryItem,
) -> CodexResult<()> {
    let manifest_hash = manifest.as_ref().map(|manifest| manifest.hash.clone());
    let has_manifest = manifest.is_some();
    let mut prefix = Vec::with_capacity(if has_manifest { 2 } else { 1 });
    if let Some(manifest) = manifest {
        prefix.push(codex_protocol::protocol::RolloutItem::ToolManifest(
            manifest,
        ));
    }
    prefix.push(codex_protocol::protocol::RolloutItem::SamplingBoundary(
        boundary,
    ));
    sess.persist_rollout_items_ordered(prefix.as_slice())
        .await
        .map_err(|err| {
            CodexErr::Fatal(if has_manifest {
                format!("failed to order tool manifest before provider dispatch: {err}")
            } else {
                format!("failed to order sampling boundary before provider dispatch: {err}")
            })
        })?;
    if let Some(manifest_hash) = manifest_hash {
        *sess
            .queued_tool_manifest_hash
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(manifest_hash);
    }
    Ok(())
}

fn enforce_terminal_prompt_contract(
    prompt: &mut Prompt,
    terminal_completion_only: bool,
    provider_enforced: bool,
) {
    // Dispatch also rejects unexpected calls; do not rewrite the cached schema
    // prefix or parallel-call setting just to request a final answer.
    prompt.tool_calls_disabled = terminal_completion_only;
    // `tool_choice: none` makes the provider rebuild the prompt without earlier
    // reasoning, which leaves everything after the first reasoning item
    // uncached. Ask with `auto` first; the provider enforces the ban only on
    // the retry after the model still emitted a call.
    prompt.tool_ban_local_only = terminal_completion_only && !provider_enforced;
}

#[derive(Debug)]
struct SamplingRequestResult {
    needs_follow_up: bool,
    generation_cache_warm: bool,
    last_agent_message: Option<String>,
    assistant_output: Option<FinalizedAssistantOutput>,
    final_message_candidate: Option<codex_protocol::protocol::AcceptedFinalMessage>,
    settled_state: SamplingRequestSettledState,
    tool_result_continuation: bool,
    server_end_turn_false: bool,
    required_tool_terminal: Option<RequiredToolTerminal>,
    background_completions: Vec<BackgroundCommandCompletion>,
}

pub(crate) async fn service_tier_for_sampling(
    sess: &Session,
    turn: &TurnContext,
) -> Option<String> {
    // Settings bursts may settle while planning or tools are running. Collapse
    // them at the request boundary instead of pinning every request to the
    // transient value captured when the turn was constructed.
    let configured_service_tier = sess.configured_service_tier().await;
    sess.maybe_emit_service_tier_warning(turn, configured_service_tier.as_deref())
        .await;
    super::get_service_tier(
        configured_service_tier,
        turn.config.features.enabled(Feature::FastMode),
        &turn.model_info,
    )
}

/// A prompt that sampling admission refused before dispatch, so the provider
/// never measured it. The projection uses local estimates: relief rewrites the
/// observed prefix, after which admission has no calibration for the prompt.
#[derive(Clone, Copy, Debug)]
struct AdmissionRefusedProjection {
    pressure: ProjectedPromptPressure,
    requires_compaction: bool,
}
