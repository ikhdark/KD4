mod answer_delivery;
mod assistant_stream;
mod generation_budget;
mod request_scaffold;
pub(crate) mod terminal_read_delivery;
mod tool_surface;

pub(super) use answer_delivery::NoProseAuthorization;
use answer_delivery::MISSING_ANSWER_REPAIR_DIRECTIVE;
use answer_delivery::TurnOutputState;
use answer_delivery::final_message_candidate_from_output;
use answer_delivery::update_final_message_candidate;
pub(crate) use generation_budget::LogicalGenerationBudget;
use generation_budget::CompletionPendingInputDisposition;
use generation_budget::ForcedTerminalReason;
use generation_budget::LOGICAL_GENERATION_BUDGET_FORCED_TERMINAL_DIRECTIVE;
use generation_budget::LogicalGenerationAdmission;
use generation_budget::MAX_SUBAGENT_CONTEXT_PRESSURE_EVENTS;
use generation_budget::SUBAGENT_CONTEXT_BUDGET_FORCED_TERMINAL_DIRECTIVE;
use generation_budget::completion_pending_input_disposition;
use generation_budget::generation_budget_blocks_follow_up;
use generation_budget::observe_context_pressure_event;
use generation_budget::record_forced_terminal_budget_boundary;

pub(super) use assistant_stream::AssistantMessageStreamParsers;
use assistant_stream::ParsedAssistantTextDelta;
use assistant_stream::PlanModeStreamState;
use assistant_stream::append_partial_reasoning_text;
use assistant_stream::apply_partial_agent_message_delta;
use assistant_stream::complete_partial_plan_items;
use assistant_stream::emit_streamed_assistant_text_delta;
use assistant_stream::flush_assistant_text_segments_all;
use assistant_stream::flush_assistant_text_segments_for_item;
use assistant_stream::handle_assistant_item_done_in_plan_mode;
pub(super) use request_scaffold::RequestScaffoldCache;
pub(crate) use request_scaffold::build_projected_prompt;
use request_scaffold::build_projected_prompt_from_scaffold;
pub(super) use tool_surface::SessionPreparedRouterCache;
pub(super) use tool_surface::agent_surface_stage;
pub(crate) use tool_surface::built_tools;
use tool_surface::built_tools_for_pending_turn;
use tool_surface::finalized_router_matches_current_exposure;

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use crate::apply_skill_injection_observability;
use crate::client::AttemptPreparedCallback;
use crate::client::ModelClientSession;
use crate::client::StartupPrewarmClaim;
use crate::client_common::Prompt;
use crate::client_common::ResponseEvent;
use crate::collect_explicit_skill_mentions;
use crate::compact::InitialContextInjection;
use crate::compact::InlineAutoCompactReuse;
use crate::compact::run_inline_auto_compact_task;
use crate::compact::should_use_remote_compact_task;
use crate::compact_model_fallback::record_model_fallback;
use crate::compact_model_fallback::should_retry_with_current_model;
use crate::compact_remote_v2::run_inline_remote_auto_compact_task as run_inline_remote_auto_compact_task_v2;
use crate::connectors;
use crate::context::ContextualUserFragment;
use crate::context::RecommendedPluginsInstructions;
use crate::context::is_startup_contextual_user_fragment;
use crate::context::world_state::WorldState;
use crate::context_manager::ContextManager;
use crate::context_manager::PreparedPromptInput;
use crate::feedback_tags;
use crate::hook_runtime::emit_hook_stop_reason;
use crate::hook_runtime::inspect_pending_input;
use crate::hook_runtime::prepare_additional_context_items;
use crate::hook_runtime::record_pending_input;
use crate::hook_runtime::run_legacy_after_agent_hook;
use crate::hook_runtime::run_pending_session_start_hooks;
use crate::hook_runtime::run_turn_stop_hooks;
use crate::injection::ToolMentionKind;
use crate::injection::app_id_from_path;
use crate::injection::tool_kind_for_path;
use crate::invariants::error_or_panic;
use crate::mcp_skill_dependencies::McpDependencyEffectOutcome;
use crate::mcp_skill_dependencies::PlannedMcpDependencyEffect;
use crate::mcp_skill_dependencies::apply_mcp_dependency_effect;
use crate::mcp_skill_dependencies::inventory_contains_expected;
use crate::mcp_skill_dependencies::plan_mcp_dependencies;
use crate::mentions::build_connector_slug_counts;
use crate::mentions::build_skill_name_counts;
use crate::mentions::collect_explicit_app_ids;
use crate::mentions::collect_explicit_plugin_mentions;
use crate::mentions::collect_tool_mentions_from_messages;
use crate::plugins::PluginCapabilitySummary;
use crate::plugins::build_plugin_injections;
use crate::responses_metadata::CodexResponsesMetadata;
use crate::responses_metadata::CodexResponsesRequestKind;
use crate::responses_retry::AccountChangeWait;
use crate::responses_retry::ResponsesRecoveryWait;
use crate::responses_retry::ResponsesStreamRequest;
use crate::responses_retry::ResponsesStreamRetryState;
use crate::responses_retry::handle_retryable_response_stream_error;
use crate::responses_retry::wait_for_account_change;
use crate::session::EXTENSION_CONTEXT_CONTRIBUTOR_TIMEOUT;
use crate::session::PreparedContextUpdate;
use crate::session::PreviousTurnSettings;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::AuthoritativeWaitOwnerResult;
use crate::session::turn_execution::AuthoritativeWaitResolution;
use crate::session::turn_execution::ContinuationDisposition;
use crate::session::turn_execution::ConvergenceGuardKind;
use crate::session::turn_execution::GenerationRequestDisposition;
use crate::session::turn_execution::ObligationStoppingDecision;
use crate::session::turn_execution::SamplingConvergenceDecision;
use crate::session::turn_execution::SamplingRequestBaselines;
use crate::session::turn_execution::SamplingRequestSettledState;
use crate::session::turn_execution::SamplingRequestSignalCollector;
use crate::session::turn_execution::TurnExecutionControl;
use crate::session_startup_prewarm::SessionStartupPrewarmResolution;
use crate::stable_context::StableContextTarget;
use crate::stable_context::filter_unchanged_stable_context_items;
use crate::stable_context::mark_trusted_stable_context_item;
use crate::state::SamplingAdmission;
use crate::state::TerminalWakeResult;
use crate::stream_events_utils::FinalizedAssistantOutput;
use crate::stream_events_utils::HandleOutputCtx;
use crate::stream_events_utils::InFlightToolCall;
use crate::stream_events_utils::InFlightToolResult;
use crate::stream_events_utils::OrderedResponseItemRecorder;
use crate::stream_events_utils::TurnItemContributorPolicy;
use crate::stream_events_utils::handle_non_tool_response_item;
use crate::stream_events_utils::handle_output_item_done;
use crate::stream_events_utils::last_assistant_message_from_item;
use crate::stream_events_utils::raw_assistant_output_text_from_item;
use crate::tasks::TurnTaskResult;
use crate::tasks::emit_compact_metric;
use crate::tool_history::ModelGenerationId;
use crate::tools::ToolRouter;
use crate::tools::context::RequiredToolTerminal;
use crate::tools::context::RequiredToolTerminalCause;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::registry::ProviderReadOffer;
use crate::tools::registry::ToolArgumentDiffConsumer;
use crate::tools::spec_plan::tool_suggest_enabled;
use crate::turn_diff_tracker::TurnDiffTracker;
use crate::turn_timing::ContinuationCause;
use crate::turn_timing::TurnLocalPhase;
use crate::turn_timing::TurnTimingGuard;
use crate::turn_timing::TurnTimingState;
use crate::turn_timing::record_turn_ttft_metric;
use codex_analytics::AppInvocation;
use codex_analytics::CompactionImplementation;
use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_analytics::InvocationType;
use codex_analytics::SkillInvocation;
use codex_analytics::TrackEventsContext;
use codex_analytics::TurnResolvedConfigFact;
use codex_analytics::TurnSubmissionType;
use codex_analytics::build_track_events_context;
use codex_async_utils::OrCancelExt;
use codex_config::config_toml::AfterAgentPolicy;
use codex_context_fragments::ModelContextBudget;
use codex_context_fragments::RenderedContextFragment;
use codex_core_plugins::PluginLoadOutcome;
use codex_core_plugins::PluginsConfigInput;
use codex_core_plugins::RecommendedPluginCandidatesInput;
use codex_core_skills::injection::InjectedHostSkillPrompts;
use codex_core_skills::injection::PlannedSkillInjections;
use codex_core_skills::injection::plan_skill_injections_with_resolved;
use codex_extension_api::TurnInputContext;
use codex_extension_api::TurnInputEnvironment;
use codex_features::Feature;
use codex_protocol::ResponseItemId;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::TurnItem;
use codex_protocol::items::build_hook_prompt_message;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AgentMessageContentDeltaEvent;
use codex_protocol::protocol::AgentReasoningSectionBreakEvent;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::NextSampleBlockReason;
use codex_protocol::protocol::ReasoningContentDeltaEvent;
use codex_protocol::protocol::ReasoningRawContentDeltaEvent;
use codex_protocol::protocol::SafetyBufferingEvent;
use codex_protocol::protocol::SamplingBoundaryItem;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SurfacedToolResult;
use codex_protocol::protocol::ToolLifecycleTimerWait;
use codex_protocol::protocol::ToolLifecycleWakeReason;
use codex_protocol::protocol::TurnDiffEvent;
use codex_protocol::protocol::TurnTimingGenerationDisposition;
use codex_protocol::protocol::TurnTimingGenerationPurpose;
use codex_protocol::protocol::WarningEvent;
use codex_protocol::user_input::UserInput;
use codex_tools::DiscoverableTool;
use codex_tools::ToolName;
use futures::future::BoxFuture;
use futures::prelude::*;
use futures::stream::FuturesOrdered;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;
use tracing::error;
use tracing::field;
use tracing::info;
use tracing::instrument;
use tracing::trace;
use tracing::trace_span;
use tracing::warn;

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

pub(crate) async fn prepare_sampling_prompt_for_client(
    history: ContextManager,
    turn_context: &TurnContext,
    git_workspace: &crate::git_workspace::GitWorkspaceCache,
) -> PreparedPromptInput {
    prepare_sampling_prompt_with_workspace_identity(history, turn_context, None, git_workspace)
}

pub(crate) fn prepare_sampling_prompt_with_workspace_identity(
    history: ContextManager,
    turn_context: &TurnContext,
    workspace_identity: Option<&crate::git_workspace::WorkspaceEvidenceIdentity>,
    git_workspace: &crate::git_workspace::GitWorkspaceCache,
) -> PreparedPromptInput {
    if turn_context.config.completed_tool_history_projection {
        history.prepare_for_sampling_prompt_with_completed_tool_projection(
            &turn_context.model_info.input_modalities,
            StableContextTarget::Sampling,
            workspace_identity,
            git_workspace,
        )
    } else {
        history.prepare_for_sampling_prompt_with_workspace_freshness(
            &turn_context.model_info.input_modalities,
            StableContextTarget::Sampling,
            workspace_identity,
            git_workspace,
        )
    }
}

/// Project plan debt into the existing repair request. The plan tool still
/// owns all acceptance, evidence checks, and revision-guarded writes.
async fn completion_recovery_notice(
    session: &Session,
    turn: &TurnContext,
    plan: &crate::plan_store::PlanExecutionSnapshot,
    previous_input: &[ResponseItem],
    mut notice: String,
) -> String {
    let mut recovery = serde_json::Map::new();
    let has_visible_plan = previous_input
        .iter()
        .rev()
        .find_map(crate::plan_store::plan_snapshot_from_item)
        .is_some_and(|snapshot| snapshot.revision == plan.revision);
    let user_messages = previous_input
        .iter()
        .rev()
        .filter_map(|item| match item {
            ResponseItem::Message { id, role, content, .. } if role == "user" => {
                Some((id.as_ref(), content.as_slice()))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let mut referenced_inputs = HashSet::new();
    if !has_visible_plan {
        let requirements = plan
            .requirement_texts
            .iter()
            .map(|(id, requirement)| {
                let locator = user_messages.iter().enumerate().find_map(
                    |(offset, (input_id, content))| {
                        let input_id = (*input_id)?;
                        let index = content.iter().position(|part| {
                            matches!(part, ContentItem::InputText { text } if text == requirement)
                        })?;
                        referenced_inputs.insert(input_id.as_str());
                        // Some provider transports strip message IDs. The
                        // position makes the existing text visible without a copy.
                        Some(serde_json::json!({
                            "input_id": input_id,
                            "user_message_from_deferral": offset,
                            "content_index": index,
                        }))
                    },
                );
                (id.clone(), locator.unwrap_or_else(|| serde_json::json!(requirement)))
            })
            .collect::<serde_json::Map<_, _>>();
        if !requirements.is_empty() {
            recovery.insert("unresolved_requirements".into(), requirements.into());
        }
        if !plan.has_steps {
            recovery.insert("current_checklist".into(), serde_json::json!([]));
        } else if let Some((current, lineage)) =
            session.services.plan_store.snapshot_with_lineage().await
            && crate::plan_store::plan_revision_with_lineage(Some(&current), &lineage)
                == plan.revision
        {
            let steps = current.plan.iter().map(|row| serde_json::json!({
                "step_id": lineage.step_id(&row.step),
                "step": row.step,
                "status": row.status,
            })).collect::<Vec<_>>();
            recovery.insert("current_checklist".into(), serde_json::json!(steps));
        }
    }

    if plan.obligations.unresolved.iter().any(|id| !id.starts_with("inventory:")) {
        // These are citation aids, not authority. Show locators and recent
        // anchors rather than resending the complete authenticated history.
        if let Ok((_guard, scope)) = session.plan_scope_inputs().await {
            let provenance = scope.reconciliation_value();
            if let Some(refs) = provenance["scope_change_refs"].as_array() {
                let recent = user_messages.iter().take(2)
                    .filter_map(|(id, _)| id.map(|id| id.as_str()))
                    .collect::<HashSet<_>>();
                let referenced = |r: &&serde_json::Value| {
                    r["input_id"].as_str().is_some_and(|id| referenced_inputs.contains(id))
                };
                let anchors = refs.iter().rev().filter(referenced).chain(
                    refs.iter().rev().filter(|r| {
                        !referenced(r) && r["input_id"].as_str().is_some_and(|id| recent.contains(id))
                    }).take(4)
                ).collect::<Vec<_>>();
                if !anchors.is_empty() {
                    recovery.insert("scope_input_provenance".into(), serde_json::json!({
                        "recent_refs": anchors,
                        "scope_change_reviewed_revision": provenance["scope_change_reviewed_revision"],
                    }));
                }
            }
        }
        if crate::tools::effective_tool_mode(turn)
            == codex_protocol::openai_models::ToolMode::CodeModeOnly
            && let codex_tools::ToolSpec::Function(spec) =
                codex_tools::builtin_specs::create_update_plan_tool()
            && let Some(mut properties) = spec.parameters.properties
        {
            // Add only the scope fields withheld from the eager projection.
            properties.retain(|field, _| matches!(
                field.as_str(), "superseded" | "scope_change_instructions" | "scope_change_refs"
            ));
            recovery.insert("update_plan_schema_additions".into(), serde_json::json!(properties));
        }
    }
    if !plan.stale_validation_ids.is_empty() {
        recovery.insert("stale_validation_ids".into(), serde_json::json!(plan.stale_validation_ids));
    }

    let supplement = format!(
        "\nUse the revision above as update_plan.expected_revision. If retained evidence already supports a disposition, make the applicable update directly rather than probing the plan. Preserve current rows and finish mapped descendants before resolving original IDs. For an unmapped pin use the unchanged plan plus resolve; for inventory use inventory.dispositions with current native proof when required. Scope retirement requires superseded and authentic accepted user authorization; reconcile any later input before citing earlier authority. Leave unsupported work unresolved. A user_message_from_deferral locator counts user messages backward from this notice (0 is the latest preceding one); content_index selects the matching part.\n<completion_recovery>\n{}\n</completion_recovery>",
        serde_json::Value::Object(recovery),
    );
    let already_visible = previous_input.iter().rev().any(|item| {
        matches!(item, ResponseItem::Message { role, content, .. }
            if role == "developer" && content.iter().any(|part| {
                matches!(part, ContentItem::InputText { text }
                    if text.strip_prefix(notice.as_str()) == Some(supplement.as_str()))
            }))
    });
    if !already_visible {
        notice.push_str(&supplement);
    }
    notice
}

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
    turn_context: Arc<TurnContext>,
    turn_extension_data: Arc<codex_extension_api::ExtensionData>,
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
            .prepare_legacy_agent_turn(&turn_context, sess.thread_id, &cancellation_token)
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
        let mut finalized_mutation_revision = None;
        let mut seen_stop_repairs = Vec::new();
        let mut validation_stop_recovery_attempted = false;
        let mut stop_hook_bookkeeping_revisions = 0_u64;
        let mut completion_evidence = None;
        let mut provider_overflow_recovery_attempted = false;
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
            let mut state = state.lock().await;
            if !state.input_in_flight.is_empty() {
                state.input_in_flight = inspected.items.iter().cloned().collect();
            }
        }
        let input = inspected.items;
        if inspected.outcome.should_stop {
            record_inspected_inputs(&sess, &turn_context, &input).await?;
            return Ok(TurnTaskResult::default());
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
        let startup_transport = if sess.services.model_client.startup_websocket_enabled() {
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
            explicitly_enabled_connectors,
            skill_plan,
            ..
        } = pending_turn_plan;
        let selected_skill_invocations = skill_plan.invocations;

        // Pending-turn planning is stable and compare-and-commit has atomically
        // begun persistence under the session-state owner.

        let mut can_drain_pending_input = input.is_empty();
        record_inspected_inputs(&sess, &turn_context, &input).await?;

        sess.merge_connector_selection(explicitly_enabled_connectors.clone())
            .await;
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
        let kd4_runtime = turn_context.config.features.enabled(Feature::Kd4Runtime);
        let authored_receipt_sealed = || {
            turn_context
                .extension_data
                .get::<crate::agent::task_coordinator::AuthoredReceiptSealed>()
                .is_some()
        };

        let mut turn_execution =
            TurnExecutionControl::new_with_timing(Arc::clone(&turn_context.turn_timing_state))

                .with_active_plan(if turn_context.collaboration_mode.mode == ModeKind::Plan {
                    None
                } else {
                    sess.services.plan_store.execution_snapshot().await
                });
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
                if kd4_runtime && turn_context.collaboration_mode.mode != ModeKind::Plan {
                    turn_execution.refresh_plan(sess.services.plan_store.execution_snapshot().await);
                }
            }
            if recorded_input.renews_generation_budget {
                logical_generation_budget.accepted_user_input();
            }
            if recorded_input.should_stop {
                emit_status_affecting_turn_error(
                    sess.as_ref(),
                    turn_context.as_ref(),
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
            let request_signals = if kd4_runtime {
                turn_execution.collector(&request_baselines)
            } else {
                SamplingRequestSignalCollector::default()
            };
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
                kd4_runtime
                    && !generation_request.terminal_completion_only
                    && !stop_hook_active
                    && finalized_mutation_revision.is_none()
                    && !authored_receipt_sealed()
            };
            // A forced terminal generation still cannot publish a success
            // candidate while ordinary gated work has unresolved owner debt.
            // Sealed workers and an active completion hook retain authority.
            let gate_budget_final = kd4_runtime
                && budget_forced_terminal == Some(ForcedTerminalReason::GenerationBudget)
                && !stop_hook_active
                && finalized_mutation_revision.is_none()
                && !authored_receipt_sealed();
            let ordinary_root = !matches!(&turn_context.session_source, SessionSource::SubAgent(_));
            let hold_pending_validation_answer = ordinary_root
                && allows_ordinary_final_reconciliation()
                && !validation_stop_recovery_attempted
                && turn_execution.has_pending_validation_for_stop();
            // A historical proof can become stale while the provider is sampling,
            // even with no local tool mutation. Hold its candidate until settlement.
            let has_validation_receipts = kd4_runtime && !authored_receipt_sealed()
                && turn_execution.plan_snapshot().is_some_and(|plan| {
                    !plan.validation_receipts.is_empty()
                });
            if has_validation_receipts
                || ((allows_ordinary_final_reconciliation() || gate_budget_final)
                    && turn_execution.unresolved_plan().is_some())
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
                let base_instructions = validation_mode_base_instructions(&turn_context).await;
                if generation_id.ordinal == 0 {
                    super::workflow_checkpoint::audit_effective_policy_preflight(&base_instructions.text);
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
                    &base_instructions.text,
                    checkpoint_activity,
                )
                .await?;

                world_state = sess
                    .record_step_world_state_if_changed(&world_state, step_context.as_ref())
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
                    let prepared = prepare_sampling_prompt_for_client(
                        history,
                        turn_context.as_ref(),
                        sess.services.git_workspace.as_ref(),
                    )
                    .await;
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
                Ok((sampling_request_output, sampling_request_input)) => {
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
                    let plan = if turn_context.collaboration_mode.mode == ModeKind::Plan {
                        None
                    } else {
                        sess.services.plan_store.execution_snapshot().await
                    };
                    if kd4_runtime && !authored_receipt_sealed()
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
                    // All owner outcomes have drained. Settle them even when a
                    // required sibling stops this generation; Drop can retain
                    // only settled failures and live validation questions.
                    if let Some(required_tool_terminal) = required_tool_terminal {
                        let blocked = required_tool_terminal.cause == RequiredToolTerminalCause::Blocked;
                        let obligation_assessment = (kd4_runtime && blocked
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
                            surfaced_result,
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
                        turn_context.as_ref(),
                        settled_state.mutation_revision,
                        sess.input_queue.incorporated_user_intent_epoch(),
                    );
                    if !has_pending_input
                        && allows_ordinary_final_reconciliation()
                        && let Some(blocked) = blocked
                    {
                        if cancellation_token.is_cancelled() {
                            return Err(CodexErr::TurnAborted);
                        }
                        let terminal = blocked.terminal();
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
                            if gate_budget_final && turn_execution.unresolved_plan().is_some() {
                                completion_assessment = Some(turn_execution.obligation_stop_assessment(
                                    settled_state.mutation_revision, None,
                                ));
                                last_agent_message = None;
                                break 'sampling_loop;
                            }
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
                        } else if kd4_runtime && needs_follow_up && !has_pending_input {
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
                    if needs_follow_up
                        && !next_request_is_tool_free
                        && !token_status.token_limit_reached
                        && retire_consumed_tool_outputs_before_limit(
                            sess.as_ref(),
                            turn_context.as_ref(),
                            client_session.effective_history().map(Arc::as_ref),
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
                                // A known warm prefix can make one more request cheaper than
                                // invalidating it now. Never waive physical-window pressure.
                                || (generation_cache_warm
                                    && !token_status.full_context_window_limit_reached),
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
                            /*fallback_step_context*/ None,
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
                        // Gate ordinary completion before answer-only repair or effectful hooks.
                        // Terminal budgets, user Stop, and sealed receipts keep their authority.
                        let ordinary_final_reconciliation = allows_ordinary_final_reconciliation();
                        if !ordinary_final_reconciliation
                            && turn_execution.plan_snapshot().is_some_and(|plan| {
                                !plan.stale_validation_ids.is_empty()
                            })
                        {
                            // A tool-free finalizer or schema repair may synthesize a
                            // final, but cannot renew an invalidated native receipt.
                            completion_assessment = Some(turn_execution.obligation_stop_assessment(
                                settled_state.mutation_revision, None,
                            ));
                            last_agent_message = None;
                            emit_status_affecting_turn_error(
                                sess.as_ref(),
                                turn_context.as_ref(),
                                "Work stopped incomplete: retained native validation no longer matches the current inputs.",
                            ).await;
                            break 'sampling_loop;
                        }
                        if ordinary_final_reconciliation {
                            let user_intent_epoch = sess.input_queue.incorporated_user_intent_epoch();
                            let retry = match turn_execution.decide_obligation_stop(
                                turn_context.as_ref(),
                                settled_state.mutation_revision,
                                user_intent_epoch,
                            ) {
                                ObligationStoppingDecision::Allow => None,
                                ObligationStoppingDecision::Continue(text) => {
                                    if let Some(plan) = turn_execution.unresolved_plan() {
                                        super::turn_execution::hold_exact_read_for_obligation(
                                            sess.as_ref(),
                                            turn_context.as_ref(),
                                            plan,
                                            user_intent_epoch,
                                        ).await;
                                    }
                                    Some(text)
                                }
                                ObligationStoppingDecision::Suspend => {
                                    completion_assessment = Some(turn_execution.obligation_stop_assessment(
                                        settled_state.mutation_revision, None,
                                    ));
                                    defer_pending_input |= has_pending_input;
                                    let message = "Work stopped incomplete: the plan still contains unresolved obligations after the bounded continuation opportunities.";
                                    last_agent_message = None;
                                    emit_status_affecting_turn_error(
                                        sess.as_ref(),
                                        turn_context.as_ref(),
                                        message,
                                    ).await;
                                    break 'sampling_loop;
                                }
                            };
                            if let Some(text) = retry {
                                if !admit_regular_follow_up(
                                    sess.as_ref(),
                                    turn_context.as_ref(),
                                    logical_generation_budget,
                                    &mut generation_budget_error_reported,
                                ).await {
                                    completion_assessment = Some(turn_execution.obligation_stop_assessment(
                                        settled_state.mutation_revision, None,
                                    ));
                                    defer_pending_input |= has_pending_input;
                                    last_agent_message = None;
                                    break 'sampling_loop;
                                }
                                let text = if let Some(plan) = turn_execution.unresolved_plan() {
                                    completion_recovery_notice(
                                        &sess, &turn_context, plan, &sampling_request_input, text,
                                    ).await
                                } else {
                                    text
                                };
                                sess.record_conversation_items(&turn_context, &[ResponseItem::Message {
                                    id: None,
                                    role: "developer".to_string(),
                                    content: vec![ContentItem::InputText { text }],
                                    phase: None,
                                    internal_chat_message_metadata_passthrough: None,
                                }]).await?;
                                let _ = turn_context.extension_data
                                    .remove::<crate::stream_events_utils::DeferredFinalOutput>();
                                output_state.invalidate_for_repair();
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
                        }
                        // One bounded opportunity to collect an already launched validation
                        // through its owner. Capture loss and terminal failures do not earn a
                        // new check, and the hook has not run yet. Only a still-unpublished
                        // (deferred) answer is held; without generation capacity the authored
                        // answer publishes as before and the assessment keeps the pending check.
                        if ordinary_root
                            && allows_ordinary_final_reconciliation()
                            && !validation_stop_recovery_attempted
                            && turn_execution.has_pending_validation_for_stop()
                            && turn_context.extension_data
                                .get::<crate::stream_events_utils::DeferredFinalOutput>()
                                .is_some()
                            && !generation_budget_error_reported
                            && logical_generation_budget.can_admit(/*terminal_requested*/ false)
                        {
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
                        // hooks. Missing prose must not replay an after-agent command.
                        if candidate.is_none()
                            && !output_state.has_answer()
                            && !matches!(turn_context.session_source, SessionSource::Internal(_))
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
                                    "The model stopped without delivering a final answer after the bounded answer-repair attempt.",
                                ).await;
                            }
                            return Ok(after_agent_abort_result(None, None, defer_pending_input));
                        }
                        let completion_message = match candidate.as_ref() {
                            Some(result) => result.canonical_message.clone(),
                            None => output_state.answer_text(),
                        };
                        let reused_final = used_carried_delivery && candidate.is_some();
                        // Hooks may inspect a provisional final, but an aborted
                        // or redirected attempt must not leak it as terminal text.
                        if !reused_final {
                            last_agent_message = completion_message.clone();
                        }
                        // Completion hooks retain their authority after the gate.
                        // Explicit goal intents retain their separate acceptance owner.
                        let mut finalizer_ran = false;
                        let mutating_finalizer_aborted = if matches!(
                            turn_context.config.after_agent_policy,
                            AfterAgentPolicy::MutatingFinalizer
                        ) && turn_context
                            .config
                            .notify
                            .as_ref()
                            .is_some_and(|command| !command.is_empty())
                        {
                            // An uncertain check that left the Git-visible tree
                            // (outside Git, the bounded workspace tree)
                            // unchanged did not change the finalized state.
                            if finalized_mutation_revision.is_some_and(|revision| {
                                revision != settled_state.mutation_revision
                            }) {
                                emit_status_affecting_turn_error(
                                    sess.as_ref(), turn_context.as_ref(),
                                    "The workspace changed after the mutating finalizer ran. Completion requires finalization of the repaired state; the finalizer was not replayed because it has no repeat-safety contract.",
                                ).await;
                                return Ok(after_agent_abort_result(
                                    last_agent_message,
                                    surfaced_result,
                                    defer_pending_input,
                                ));
                            }
                            if finalized_mutation_revision.is_none() {
                                finalizer_ran = true;
                                let after_agent_outcome = run_legacy_after_agent_hook(
                                    &sess,
                                    &turn_context,
                                    &sampling_request_input,
                                    completion_message.clone(),
                                )
                                .await;
                                // Finalizers can partially mutate even when they fail.
                                // Retire the shared pre-hook baseline before another
                                // command can reuse it as its pre-execution snapshot.
                                let mut tracker = turn_diff_tracker.lock().await;
                                tracker.record_unknown_mutation();
                                finalized_mutation_revision =
                                    Some(tracker.current_mutation_revision());
                                drop(tracker);
                                if sess.hooks().has_legacy_after_agent_hooks() {
                                    sess.invalidate_tool_history_sources(None, None).await;
                                }
                                after_agent_outcome.aborted
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if mutating_finalizer_aborted {
                            return Ok(after_agent_abort_result(
                                last_agent_message,
                                surfaced_result,
                                defer_pending_input,
                            ));
                        }
                        if finalizer_ran {
                            // Finalization invalidates the candidate's validation boundary.
                            // Run the unsafe hook once, then let the existing validation
                            // workflow verify the resulting state or report its limitation.
                            if admit_regular_follow_up(
                                sess.as_ref(),
                                turn_context.as_ref(),
                                logical_generation_budget,
                                &mut generation_budget_error_reported,
                            )
                            .await
                            {
                                sess.record_conversation_items(&turn_context, &[ResponseItem::Message {
                                    id: None,
                                    role: "developer".to_string(),
                                    content: vec![ContentItem::InputText {
                                        text: "The mutating finalizer has run exactly once. Report the final workspace and any verification gaps without further tools. Do not replay the finalizer or start another validation attempt.".to_string(),
                                    }],
                                    phase: None,
                                    internal_chat_message_metadata_passthrough: None,
                                }]).await?;
                                pending_generation_request = Some(GenerationRequestDisposition {
                                    purpose: Some(TurnTimingGenerationPurpose::TerminalCompletionReasoning),
                                    relevant_state_fingerprint: turn_execution.baselines_with_tool_exposure_revision(
                                        turn_diff_tracker.lock().await.current_mutation_revision(),
                                        settled_state.tool_exposure_revision,
                                    ).relevant_state_fingerprint(),
                                    failure_fingerprint: None,
                                    terminal_completion_only: false,
                                }.require_terminal_completion());
                                pending_continuation_cause = Some(ContinuationCause::StopHook);
                                output_state.invalidate_for_repair();
                                continue 'sampling_loop;
                            }
                            return Ok(after_agent_abort_result(
                                last_agent_message,
                                surfaced_result,
                                defer_pending_input,
                            ));
                        }
                        let completion_stop_report = run_completion_stop_hook(
                            &sess,
                            &turn_context,
                            stop_hook_active,
                            completion_message.clone(),
                            || async {
                                let (
                                    changed_existing,
                                    uncertain_contents,
                                ) = {
                                    let tracker = turn_diff_tracker.lock().await;
                                    (
                                        tracker.changed_existing_contents(),
                                        tracker.uncertain_content_paths(),
                                    )
                                };
                                // One scan budget includes queueing and the conventional fallback.
                                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
                                let analysis_cancellation = cancellation_token.clone();
                                let unavailable = changed_existing
                                    .iter()
                                    .map(|(path, ..)| (path.clone(), "analysis_worker_unavailable"))
                                    .collect();
                                let mut changed_tests = tokio::task::spawn_blocking(move || {
                                    changed_existing_tests(changed_existing, &analysis_cancellation, deadline)
                                })
                                .await
                                .unwrap_or_else(|_| ExistingTestChanges {
                                    changed: Vec::new(),
                                    incomplete: unavailable,
                                });
                                changed_tests.incomplete.sort();
                                changed_tests.incomplete.dedup();
                                let mut assessment = turn_execution.completion_assessment(settled_state.mutation_revision);
                                if let Some(advisory) = changed_tests_advisory(&changed_tests.changed) {
                                    assessment.advisories.push(advisory);
                                }
                                if let Some(advisory) = incomplete_test_evidence_advisory(&changed_tests.incomplete) {
                                    assessment.advisories.push(advisory);
                                }
                                if let Some(advisory) = uncertain_content_advisory(&uncertain_contents) {
                                    assessment.advisories.push(advisory);
                                }
                                if finalized_mutation_revision.is_some_and(|revision| {
                                    revision != settled_state.mutation_revision
                                }) {
                                    assessment.verification_gaps.push("A mutating finalizer ran after the last settled validation state. That validation does not cover the final workspace; the hook was not replayed because it has no repeat-safety contract.".to_string());
                                }
                                assessment
                            },
                            &turn_diff_tracker,
                            &cancellation_token,
                        )
                        .await?;
                        completion_assessment = Some(completion_stop_report.assessment.clone());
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
                                completion_message.clone(),
                            );
                            if seen_stop_repairs.contains(&repair) {
                                emit_status_affecting_turn_error(
                                    sess.as_ref(), turn_context.as_ref(),
                                    "Stop hook repeated the same blocking feedback without changed state or evidence after a repair attempt.",
                                ).await;
                                return Ok(after_agent_abort_result(
                                    last_agent_message,
                                    surfaced_result,
                                    defer_pending_input,
                                ));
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
                                "Stop hook blocked completion; no actionable repair could be admitted.",
                            )
                            .await;
                            return Ok(after_agent_abort_result(
                                last_agent_message,
                                surfaced_result,
                                defer_pending_input,
                            ));
                        }
                        if completion_stop_report.should_stop {
                            if mutating_finalizer_aborted {
                                return Ok(after_agent_abort_result(
                                    last_agent_message,
                                    surfaced_result,
                                    defer_pending_input,
                                ));
                            }
                            emit_hook_stop_reason(
                                &sess,
                                &turn_context,
                                "Stop",
                                completion_stop_report.stop_reason.as_deref(),
                            )
                            .await;
                            break 'sampling_loop;
                        }
                        let legacy_hook_can_write = matches!(
                            turn_context.config.after_agent_policy,
                            AfterAgentPolicy::Legacy
                        ) && sess.hooks().has_legacy_after_agent_hooks();
                        let after_agent_aborted = if matches!(
                            turn_context.config.after_agent_policy,
                            AfterAgentPolicy::Legacy
                        ) {
                            let outcome = run_legacy_after_agent_hook(
                                &sess,
                                &turn_context,
                                &sampling_request_input,
                                completion_message.clone(),
                            )
                            .await;
                            if sess.hooks().has_legacy_after_agent_hooks() {
                                sess.invalidate_tool_history_sources(None, None).await;
                            }
                            outcome.aborted
                        } else {
                            false
                        };
                        if mutating_finalizer_aborted || after_agent_aborted {
                            return Ok(after_agent_abort_result(
                                last_agent_message,
                                surfaced_result,
                                defer_pending_input,
                            ));
                        }
                        // If hooks ran a command, re-observe before publishing an
                        // otherwise accepted answer. Neither hooks nor validation
                        // are replayed, and pending steering still wins below.
                        let mut validation_stale_after_hooks = false;
                        if (legacy_hook_can_write || completion_stop_report.mutation_receipt.is_some())
                            && ordinary_final_reconciliation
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
                        let completion_mutation_revision =
                            turn_diff_tracker.lock().await.current_mutation_revision();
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
                                "Work stopped incomplete: retained native validation no longer matches the inputs after completion hooks. The hooks and validation were not replayed.",
                            ).await;
                            break 'sampling_loop;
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
                            && !matches!(turn_context.session_source, SessionSource::Internal(_))
                            && !generation_budget_error_reported
                        {
                            emit_status_affecting_turn_error(
                                sess.as_ref(),
                                turn_context.as_ref(),
                                "Completion hooks changed the answer's task state. A current final answer is unavailable; effectful hooks were not replayed.",
                            ).await;
                            return Ok(after_agent_abort_result(None, None, defer_pending_input));
                        }
                        // A native picker dismissal has the same publish-time
                        // steering race as a carried delivery. The original input
                        // still owns its eligibility through the history append.
                        if reused_final || has_validation_receipts
                            || turn_execution.plan_snapshot().is_some_and(|plan| {
                                kd4_runtime && !authored_receipt_sealed()
                                    && !plan.validation_receipts.is_empty()
                            })
                            || candidate.as_ref().is_some_and(|result| {
                                result.adapter == "artifact_handoff"
                            })
                        {
                            reconciled_final_epoch = Some(step_context.user_intent_epoch);
                        }
                        surfaced_result = candidate;
                        if reused_final {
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
                        None,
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

enum RequestPolicySource {
    Live(Arc<str>),
    Prepared(Arc<BaseInstructions>),
}

impl RequestPolicySource {
    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Live(left), Self::Live(right)) => Arc::ptr_eq(left, right),
            (Self::Prepared(left), Self::Prepared(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }

    fn text(&self) -> &str {
        match self {
            Self::Live(text) => text,
            Self::Prepared(base) => &base.text,
        }
    }
}

struct ComposedRequestPolicy {
    source: RequestPolicySource,
    allow_no_prose: bool,
    instructions: Arc<BaseInstructions>,
}

#[derive(Default)]
struct RequestPolicyCache(Mutex<Option<ComposedRequestPolicy>>);

fn no_prose_authorized(turn: &TurnContext) -> bool {
    turn.final_output_json_schema.is_none()
        && turn.extension_data.get::<NoProseAuthorization>().is_some()
}

/// Refresh the default policy for normal sampling and compaction alike. Explicit
/// overrides and authored catalog policies retain their replacement semantics.
pub(crate) async fn validation_mode_base_instructions(turn: &TurnContext) -> Arc<BaseInstructions> {
    let source = if turn.model_info.uses_default_base_instructions {
        match tokio::task::spawn_blocking(codex_protocol::models::default_base_instructions_shared)
            .await
        {
            Ok(text) => RequestPolicySource::Live(text),
            Err(error) => {
                tracing::warn!(%error, "retaining prepared default instructions after reload worker failure");
                RequestPolicySource::Prepared(Arc::clone(&turn.base_instructions))
            }
        }
    } else {
        RequestPolicySource::Prepared(Arc::clone(&turn.base_instructions))
    };
    let allow_no_prose = no_prose_authorized(turn);
    let cache = turn.extension_data.get_or_init(RequestPolicyCache::default);
    let mut entry = cache.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = entry.as_ref()
        && entry.allow_no_prose == allow_no_prose
        && entry.source.matches(&source)
    {
        return Arc::clone(&entry.instructions);
    }

    // Each request uses the policy it just observed. The single-entry cache
    // only avoids combining unchanged text and overlays again; it does not
    // participate in observing the file or deciding current turn authority.
    const DIRECTIVE: &str =
        "Full .5 is the only validation policy. Compile checks and other task-authorized operations are allowed. Tests, full test suites, and test creation are forbidden in every language. Non-compilation checks are prohibited except for workflows explicitly permitted by the active validation policy; consult applicable project guidance for local workflows. Builds, formatting, editing, and benchmarks remain allowed unless they execute a prohibited workload. Preserve permissions and built-in safeguards. The base instructions define authorization and restrictions.";
    const VALIDATION_PREFIX: &str = "\n\n<validation_mode>\n";
    const VALIDATION_SUFFIX: &str = "\nFollow the base instructions for validation authorization, retry, evidence, and completion rules.\nThere is no validation attempt cap. When compilation is authorized, repair recompiles require changed relevant inputs. Explicit user restrictions still apply. Consume already-running work through its owner without launching duplicates.\n</validation_mode>";
    const ANSWER_DELIVERY: &str = "\n\n<answer_delivery>\nThe original turn/start request explicitly permits completion without prose. After completing all required work, you may declare that disposition with an exactly empty completed final_answer message, not an absent final item, commentary, or an interrupted response. This permission does not waive completion hooks or a truthful blocker. Later accepted input revokes this permission.\n</answer_delivery>";
    let answer_delivery = if allow_no_prose { ANSWER_DELIVERY } else { "" };
    let mut text = String::with_capacity(
        source.text().len()
            + VALIDATION_PREFIX.len()
            + DIRECTIVE.len()
            + VALIDATION_SUFFIX.len()
            + answer_delivery.len(),
    );
    text.push_str(source.text());
    text.push_str(VALIDATION_PREFIX);
    text.push_str(DIRECTIVE);
    text.push_str(VALIDATION_SUFFIX);
    text.push_str(answer_delivery);
    let instructions = Arc::new(BaseInstructions { text });
    *entry = Some(ComposedRequestPolicy {
        source,
        allow_no_prose,
        instructions: Arc::clone(&instructions),
    });
    instructions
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

fn after_agent_abort_result(
    last_agent_message: Option<String>,
    _surfaced_result: Option<SurfacedToolResult>,
    defer_pending_input: bool,
) -> TurnTaskResult {
    TurnTaskResult {
        stop_cause: None,
        last_agent_message,
        accepted_final_message: None,
        // Rejected output remains in tool/history evidence, not accepted output.
        surfaced_result: None,
        reconciled_final_epoch: None,
        completion_assessment: None,
        required_tool_terminal: None,
        defer_pending_input,
    }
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

async fn join_recommendations_and_mcp<A, B>(
    recommendations: impl Future<Output = A> + Send,
    mcp_tools: impl Future<Output = B> + Send,
) -> (A, B) {
    tokio::join!(recommendations, mcp_tools)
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
                    && schema.validate_text(Some(message)).is_err()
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

/// Test files by common convention: a test directory or a test-named file.
/// This only selects paths for the advisory below; it discovers no tests.
fn conventional_test_path(path: &str) -> bool {
    const TEST_DIRECTORIES: [&str; 5] = ["test", "tests", "__tests__", "spec", "specs"];
    const TEST_SUFFIXES: [&str; 6] = [
        "_test.py",
        "_tests.py",
        "_test.go",
        "_test.rs",
        "_tests.rs",
        "_spec.rb",
    ];
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    let mut components = normalized.split('/').collect::<Vec<_>>();
    let Some(name) = components.pop() else {
        return false;
    };
    components
        .iter()
        .any(|component| TEST_DIRECTORIES.contains(component) || component.ends_with(".tests"))
        || name.starts_with("test_")
        || matches!(name, "tests.rs" | "conftest.py")
        || TEST_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
        || name.contains(".test.")
        || name.contains(".spec.")
}

/// Display paths of existing files whose existing tests this turn edited or
/// removed: test items in Rust and Python outlines, including inline
/// `#[cfg(test)]` modules, or conventional test files. Adding a test changes
/// no existing assertion and is not reported.
#[derive(Default)]
struct ExistingTestChanges {
    changed: Vec<String>,
    incomplete: Vec<(String, &'static str)>,
}

fn changed_existing_tests(
    files: Vec<(String, String, Option<String>)>,
    cancellation: &CancellationToken,
    deadline: std::time::Instant,
) -> ExistingTestChanges {
    let check = || {
        if cancellation.is_cancelled() {
            Err("analysis_cancelled")
        } else if std::time::Instant::now() >= deadline {
            Err("shared_analysis_budget_exhausted")
        } else {
            Ok(())
        }
    };
    let analyze_file = |path: &str, before: &str, after: Option<&str>| {
        check()?;
        let conventional = conventional_test_path(path);
        check()?;
        // The outline API observes the deadline inside the parser; check turn
        // cancellation again before using its result or starting the fallback.
        let outline =
            crate::tools::handlers::existing_tests_changed(path, before, after, conventional, deadline);
        check()?;
        match outline {
            Ok(changed) => Ok((changed, None)),
            Err(gap) => {
                // A failed/unsupported outline is not evidence of unchanged
                // tests. Keep the conventional-file fallback and expose its
                // uncertainty separately, without blaming an unproven edit.
                let changed = conventional && rewrites_original_lines(before, after, check)?;
                let incomplete =
                    (conventional || path.ends_with(".rs") || path.ends_with(".py"))
                        .then(|| gap.label());
                Ok((changed, incomplete))
            }
        }
    };

    let mut result = ExistingTestChanges::default();
    let mut files = files.into_iter();
    while let Some((path, before, after)) = files.next() {
        match analyze_file(&path, &before, after.as_deref()) {
            Ok((changed, incomplete)) => {
                if changed {
                    result.changed.push(path.clone());
                }
                if let Some(gap) = incomplete {
                    result.incomplete.push((path, gap));
                }
            }
            Err(cutoff) => {
                // These paths were not fully analyzed, not proved unchanged.
                result.incomplete.push((path, cutoff));
                result
                    .incomplete
                    .extend(files.map(|(path, ..)| (path, cutoff)));
                break;
            }
        }
    }
    result
}

fn rewrites_original_lines(
    mut before: &str,
    after: Option<&str>,
    check: impl Fn() -> Result<(), &'static str>,
) -> Result<bool, &'static str> {
    // Match similar's line tokens (LF, CRLF and lone CR, retaining the
    // terminator), but walk lazily so we can stop between comparisons.
    fn next_line<'a>(remaining: &mut &'a str) -> Option<&'a str> {
        if remaining.is_empty() {
            return None;
        }
        let end = remaining.find(['\r', '\n']).map_or(remaining.len(), |index| {
            if remaining.as_bytes()[index..].starts_with(b"\r\n") {
                index + 2
            } else {
                index + 1
            }
        });
        let (line, rest) = remaining.split_at(end);
        *remaining = rest;
        Some(line)
    }

    check()?;
    let Some(mut remaining) = after else {
        return Ok(true);
    };
    // Each original line must survive in order, including repeat occurrences.
    while let Some(line) = next_line(&mut before) {
        check()?;
        loop {
            let candidate = next_line(&mut remaining);
            check()?;
            match candidate {
                Some(candidate) if candidate == line => break,
                Some(_) => check()?,
                None => return Ok(true),
            }
        }
        check()?;
    }
    Ok(false)
}

/// An edited or removed existing test can change what the suite asserts, and
/// a final answer need not mention it, so completion names those files.
fn changed_tests_advisory(paths: &[String]) -> Option<String> {
    (!paths.is_empty()).then(|| {
        format!(
            "This turn modified or deleted existing test files; review any changed expectations or execution policy: {}.",
            serde_json::to_string(paths).expect("path inventory is JSON serializable")
        )
    })
}

fn incomplete_test_evidence_advisory(paths: &[(String, &'static str)]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let mut by_reason = std::collections::BTreeMap::<_, Vec<&str>>::new();
    for (path, reason) in paths {
        by_reason.entry(*reason).or_default().push(path.as_str());
    }
    Some(format!(
        "Existing-test evidence could not be fully assessed; paths by analysis gap: {}. Do not treat this as proof that tests were unchanged or attribute uncertain edits to this turn.",
        serde_json::to_string(&by_reason).expect("path inventory is JSON serializable")
    ))
}

/// Attribution uncertainty applies to all content, not just existing tests.
fn uncertain_content_advisory(paths: &[String]) -> Option<String> {
    let paths = paths.iter().fold(std::collections::BTreeMap::new(), |mut unique, path| {
        let key = if cfg!(windows) {
            path.replace('\\', "/").to_ascii_lowercase()
        } else {
            path.clone()
        };
        unique.entry(key).or_insert_with(|| path.clone());
        unique
    }).into_values().collect::<Vec<_>>();
    (!paths.is_empty()).then(|| format!(
        "File-content before/after attribution is uncertain: {}. Do not attribute uncertain edits to this turn or treat this as proof that these files were unchanged.",
        serde_json::to_string(&paths).expect("path inventory is JSON serializable")
    ))
}

enum ContextNoticeUpdate<'a> {
    Upsert(&'a str),
    /// Record nothing if no matching notice was previously delivered.
    Supersede(&'a str),
}

async fn record_context_notice_if_changed(
    sess: &Session,
    turn: &TurnContext,
    marker: &str,
    update: ContextNoticeUpdate<'_>,
) -> CodexResult<bool> {
    if matches!(turn.session_source, SessionSource::SubAgent(_))
        && matches!(
            marker,
            "tool_search_sources" | "mcp_catalog_availability" | "mcp_catalog_notice"
        )
    {
        return Ok(false);
    }
    let history = sess.clone_history().await;
    let Some(item) = context_notice_item_if_changed(history.raw_items(), marker, update) else {
        return Ok(false);
    };
    // The notice is owned; don't pin the canonical history during the append.
    drop(history);
    sess.record_conversation_items(turn, &[item]).await?;
    Ok(true)
}

/// Build the same notice for pure planning without recording an unaccepted plan in history.
fn context_notice_item_if_changed(
    history: &[ResponseItem],
    marker: &str,
    update: ContextNoticeUpdate<'_>,
) -> Option<ResponseItem> {
    let opening = format!("<{marker}>");
    let previous = history
        .iter()
        .rev()
        .find_map(|item| match item {
            ResponseItem::Message { role, content, .. } if role == "developer" => {
                content.iter().find_map(|content| match content {
                    ContentItem::InputText { text } if text.starts_with(&opening) => Some(text),
                    _ => None,
                })
            }
            _ => None,
        });
    let text = match update {
        ContextNoticeUpdate::Upsert(text) if previous.is_some() || !text.is_empty() => text,
        ContextNoticeUpdate::Supersede(text) if previous.is_some() => text,
        _ => return None,
    };
    let rendered = format!("{opening}\n{text}\n</{marker}>");
    if previous.is_some_and(|previous| {
        previous == &rendered
            || (marker == "mcp_catalog_availability"
                && crate::context::mcp_catalog_notice::same_mcp_catalog_availability(
                    previous, &rendered,
                ))
    }) {
        return None;
    }
    Some(ResponseItem::Message {
        id: None,
        role: "developer".to_string(),
        content: vec![ContentItem::InputText { text: rendered }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    })
}

/// Rough text capacity illustration, not a measured token or timing model.
const SCOPE_ESTIMATE_BYTES_PER_TOKEN: i64 = 4;

/// Spawned agents always need their host-enforced budget, regardless of wording.
fn spawned_agent_context_budget_notice(turn: &TurnContext, events: u32) -> String {
    let mut notice = String::from(
        "Before committing to an exhaustive review or full-read request, use the known file count, byte volume, and tool throughput to assess whether the requested coverage is feasible. Estimated total volume is a batching or splitting signal, not evidence that the current counted context budget is exhausted.",
    );
    if let Some(limit) = turn
        .model_info
        .auto_compact_token_limit()
        .or_else(|| turn.model_context_window())
        .filter(|limit| *limit > 0)
    {
        // Illustrate a reserve for instructions, history, and output. This is
        // not current headroom or a prediction of the number of compactions.
        let inline_bytes = limit.saturating_mul(3) / 4 * SCOPE_ESTIMATE_BYTES_PER_TOKEN;
        let megabytes = inline_bytes as f64 / 1_000_000.0;
        notice.push_str(&format!(
            " Rough inline capacity illustration, not a timing estimate: at about {SCOPE_ESTIMATE_BYTES_PER_TOKEN} bytes per token, ~{megabytes:.1} MB uses three quarters of this model's compaction/context limit. Actual headroom depends on existing context and how tool output is projected."
        ));
    } else {
        notice.push_str(
            " The model context limit is unknown; no inline capacity estimate is available.",
        );
    }
    notice.push_str(
        " Context pressure may be relieved by retiring exactly recoverable consumed output or by model summarization that can lose detail. Not every relief route summarizes; duration is unknown without measurements for the active route.",
    );
    notice.push_str(&format!(
        " Authoritative counted events this turn: {events}/{MAX_SUBAGENT_CONTEXT_PRESSURE_EVENTS}; remaining: {}. Routine exact retirement is uncounted regardless of its checkpoint trigger; only compaction/summarization or fallback retirement beyond kept generations counts. Required next action: {}.",
        MAX_SUBAGENT_CONTEXT_PRESSURE_EVENTS.saturating_sub(events),
        if events >= MAX_SUBAGENT_CONTEXT_PRESSURE_EVENTS { "tool-free partial handback to the parent" } else { "continue the assigned scope within the remaining allowance" },
    ));
    notice.push_str(&format!(
        " As a spawned agent, cover exactly the files or ranges your assignment names and never silently substitute a sample. Your context budget is {MAX_SUBAGENT_CONTEXT_PRESSURE_EVENTS} counted context-pressure events per turn: when the assigned scope needs more, stop at the budget and report what you read with the unread files or byte ranges listed, so the parent can split the remaining work. Report unfinished coverage in the final answer."
    ));
    notice
}

async fn record_sampling_notices(
    sess: &Session,
    turn: &TurnContext,
    mcp_unavailable: bool,
    forced_terminal: Option<ForcedTerminalReason>,
    context_pressure_events: u32,
) -> CodexResult<()> {
    // Root scope comes from the actual request and configured instructions, not
    // keyword matches in quotations, prohibitions, reports or rejected input.
    if matches!(
        turn.session_source,
        SessionSource::SubAgent(codex_protocol::protocol::SubAgentSource::ThreadSpawn { .. })
    ) {
        record_context_notice_if_changed(
            sess,
            turn,
            "exhaustive_scope_feasibility",
            ContextNoticeUpdate::Upsert(&spawned_agent_context_budget_notice(
                turn,
                context_pressure_events,
            )),
        )
        .await?;
    }
    if mcp_unavailable {
        record_context_notice_if_changed(
            sess,
            turn,
            "mcp_catalog_notice",
            ContextNoticeUpdate::Upsert("The MCP tool catalog was temporarily unavailable when this notice was recorded. This does not mean no MCP tools are configured and is not evidence of availability on later requests. Continue independent local work; if needed, retry discovery on a subsequent step or report the unavailable capability."),
        ).await?;
    }
    if let Some(reason) = forced_terminal {
        let directive = match reason {
            ForcedTerminalReason::GenerationBudget => {
                LOGICAL_GENERATION_BUDGET_FORCED_TERMINAL_DIRECTIVE
            }
            ForcedTerminalReason::SubagentContextBudget => {
                SUBAGENT_CONTEXT_BUDGET_FORCED_TERMINAL_DIRECTIVE
            }
        };
        record_context_notice_if_changed(
            sess,
            turn,
            "forced_terminal_notice",
            ContextNoticeUpdate::Upsert(&format!("Applies only to the final synthesis in turn {}. Later user input may resume work.\n{directive}", turn.sub_id)),
        ).await?;
    }
    Ok(())
}

pub(crate) async fn emit_status_affecting_turn_error(
    sess: &Session,
    turn_context: &TurnContext,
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
        turn_context
            .turn_timing_state
            .record_no_progress_directive();
        if let Some(guard) = guard {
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

struct CompletionStopHookReport {
    assessment: codex_protocol::protocol::TurnCompletionAssessment,
    mutation_receipt: Option<crate::tools::parallel::WorkspaceHookMutationReceipt>,
    should_block: bool,
    continuation_prompt: Option<ResponseItem>,
    continuation_feedback: Vec<String>,
    should_stop: bool,
    stop_reason: Option<String>,
}

fn completion_verification_warning(
    assessment: &codex_protocol::protocol::TurnCompletionAssessment,
) -> Option<String> {
    // Final prose is not an evidence owner: quoted historical failures and
    // wording changes cannot create or discharge a mechanical verification gap.
    assessment.verification_warning()
}

async fn run_completion_stop_hook<
    F: Future<Output = codex_protocol::protocol::TurnCompletionAssessment>,
>(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    stop_hook_active: bool,
    last_agent_message: Option<String>,
    make_assessment: impl FnOnce() -> F,
    tracker: &SharedTurnDiffTracker,
    cancellation: &CancellationToken,
) -> CodexResult<CompletionStopHookReport> {
    // Completion is a separate, cold phase. Construct and poll its analysis
    // here rather than reserving those temporaries while HTTP is being polled.
    // The blocking worker retains the turn token if this waiter is dropped.
    let mut assessment = tokio::select! {
        biased;
        () = cancellation.cancelled() => return Err(CodexErr::TurnAborted),
        assessment = Box::pin(async { make_assessment().await }) => assessment,
    };
    if cancellation.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    let mut mutation_receipt = None;
    let event = match &turn_context.session_source {
        SessionSource::SubAgent(codex_protocol::protocol::SubAgentSource::ThreadSpawn {
            ..
        }) => Some(codex_hooks::HookEventName::SubagentStop),
        SessionSource::SubAgent(_) => None,
        _ => Some(codex_hooks::HookEventName::Stop),
    };
    // Use the same hook registry and dispatch evidence for the workspace lease
    // decision, the preview and execution.
    let hooks = sess.hooks();
    let dispatched_mcp_servers = turn_context.dispatched_mcp_servers();
    let stop = if event.is_some_and(|event| {
        hooks.has_terminal_handler_for(event, &dispatched_mcp_servers)
    }) {
        let revision = tracker.lock().await.current_mutation_revision();
        let hook_session = Arc::clone(sess);
        let hook_turn = Arc::clone(turn_context);
        let result = crate::tools::parallel::run_workspace_hook_with_receipt(
            Arc::clone(sess),
            Arc::clone(turn_context),
            Arc::clone(tracker),
            cancellation.clone(),
            async move {
                run_turn_stop_hooks(
                    &hook_session,
                    &hook_turn,
                    &hooks,
                    &dispatched_mcp_servers,
                    stop_hook_active,
                    last_agent_message,
                )
                .await
            },
        )
        .await;
        if tracker.lock().await.current_mutation_revision() != revision {
            // Arbitrary commands can leave descendants behind. An immediate
            // filesystem reread cannot certify their final effects are over.
            assessment.verification_gaps.push("A Stop/SubagentStop hook may have changed workspace state. Its workspace effects and descendant lifetime are unbounded; any earlier validation does not verify the final source. The hook was not replayed.".to_string());
        }
        match result {
            Ok((observed, receipt)) => {
                mutation_receipt = receipt;
                observed.stop
            }
            Err(error) => codex_hooks::StopOutcome {
                should_block: true,
                block_reason: Some(error.to_string()),
                ..Default::default()
            },
        }
    } else {
        codex_hooks::StopOutcome::default()
    };
    if let Some(message) = completion_verification_warning(&assessment) {
        // A truthful limitation is allowed, but must not silently look like
        // verified task completion. Do not auto-loop on a genuine blocker.
        sess.send_event(turn_context, EventMsg::Warning(WarningEvent { message }))
            .await;
    }
    if !assessment.advisories.is_empty() {
        sess.send_event(
            turn_context,
            EventMsg::Warning(WarningEvent {
                message: format!("Completion advisory: {}", assessment.advisories.join(" ")),
            }),
        )
        .await;
    }
    let continuation_prompt = stop
        .should_block
        .then(|| build_hook_prompt_message(&stop.continuation_fragments))
        .flatten();
    if stop.should_block && continuation_prompt.is_none() {
        let reason = stop
            .block_reason
            .as_deref()
            .filter(|reason| !reason.trim().is_empty())
            .map(|reason| format!(": {reason}"))
            .unwrap_or_default();
        sess.send_event(
            turn_context,
            EventMsg::Warning(WarningEvent {
                message: format!(
                    "Stop hook blocked completion without actionable feedback{reason}."
                ),
            }),
        )
        .await;
    }
    Ok(CompletionStopHookReport {
        assessment,
        mutation_receipt,
        should_block: stop.should_block,
        continuation_prompt,
        continuation_feedback: stop
            .continuation_fragments
            .iter()
            .map(|fragment| fragment.text.clone())
            .collect(),
        should_stop: stop.should_stop,
        stop_reason: stop.stop_reason,
    })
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
    for selection in turn_context.environments.to_selections() {
        if !roots.iter().any(|(id, _)| id == &selection.environment_id) {
            roots.push((
                selection.environment_id,
                PathBuf::from(selection.cwd.inferred_native_path_string()),
            ));
        }
    }
    roots
}

struct RecordedInputOutcome {
    should_stop: bool,
    accepted_context_input: bool,
    instructions_changed: bool,
    renews_generation_budget: bool,
}

/// Extraction and recorder registration share the expected active-task lock.
#[expect(
    clippy::await_holding_invalid_type,
    reason = "input transfer and recorder enrollment must be atomic with terminal claim"
)]
async fn drain_and_record_pending_inputs(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    initial_mailbox_only: bool,
    initial_input: &[TurnInput],
) -> CodexResult<RecordedInputOutcome> {
    let completion = {
        let mut active = sess.active_turn.lock().await;
        let active = active
            .as_mut()
            .filter(|active| {
                active
                    .task
                    .as_ref()
                    .is_some_and(|task| task.turn_context.sub_id == turn_context.sub_id)
            })
            .ok_or(CodexErr::TurnAborted)?;
        let state = Arc::clone(&active.turn_state);
        let task = active.task.as_mut().ok_or(CodexErr::TurnAborted)?;
        let input = if initial_mailbox_only {
            sess.input_queue
                .take_initial_mailbox_for_state(Some(&state), initial_input, true)
                .await
        } else {
            sess.input_queue
                .take_pending_for_state(Some(&state), true)
                .await
        };
        if input.is_empty() {
            return Ok(RecordedInputOutcome {
                should_stop: false,
                accepted_context_input: false,
                instructions_changed: false,
                renews_generation_budget: false,
            });
        }
        let owner = Arc::clone(sess);
        let turn = Arc::clone(turn_context);
        let batch = input;
        let cancellation = task.auxiliary_cancellation_token.child_token();
        let (sent, completion) = tokio::sync::oneshot::channel();
        task.auxiliary_tasks.spawn(async move {
            let result =
                inspect_and_record_owned_input(&owner, &turn, batch, &cancellation, Some(state))
                    .await;
            let _ = sent.send(result);
        });
        completion
    };
    let recorded = completion
        .await
        .map_err(|error| CodexErr::Fatal(format!("pending input recorder failed: {error}")))??;
    Ok(recorded)
}

/// The per-turn owner keeps the uncommitted suffix available to its finalizer.
async fn inspect_and_record_owned_input(
    owner: &Arc<Session>,
    turn: &Arc<TurnContext>,
    input: Vec<TurnInput>,
    cancellation: &CancellationToken,
    state: Option<Arc<tokio::sync::Mutex<crate::state::TurnState>>>,
) -> CodexResult<RecordedInputOutcome> {
    let inspected = inspect_inputs(owner, turn, &input)
        .or_cancel(cancellation)
        .await
        .map_err(|_| CodexErr::TurnAborted)??;
    if cancellation.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    if let Some(state) = &state {
        state.lock().await.input_in_flight = inspected.items.iter().cloned().collect();
    }
    for (index, item) in inspected.items.iter().enumerate() {
        if cancellation.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }
        // Accepted appends keep their existing ordered commit owner. Never
        // restore a committed prefix when only its sampling waiter is dropped.
        if let Err(error) = record_pending_input(owner, turn, item.clone(), Vec::new(), true).await {
            if state.is_none() {
                owner
                    .input_queue
                    .restore_transferred_startup_input(inspected.items[index..].to_vec())
                    .await;
            }
            return Err(CodexErr::from(error));
        }
        if let Some(state) = &state {
            state.lock().await.input_in_flight.pop_front();
        }
    }
    Ok(inspected.outcome)
}


fn resets_turn_execution(input: &TurnInput) -> bool {
    match input {
        TurnInput::UserInput { content, .. } => !content.is_empty(),
        TurnInput::ResponseItem(_)
        | TurnInput::InterAgentCommunication(_)
        | TurnInput::AdditionalContext { .. } => true,
        TurnInput::InternalResponseItem(_) => false,
    }
}

/// New instructions renew the turn's generation budget: user input, steering,
/// and mail from the agent's own owner. Reports from children or peers only
/// add context; if they renewed it, a coordinator receiving a stream of child
/// results would never reach the forced synthesis.
fn renews_generation_budget(input: &TurnInput) -> bool {
    match input {
        TurnInput::InterAgentCommunication(mail) => mail
            .recipient
            .as_str()
            .strip_prefix(mail.author.as_str())
            .is_some_and(|descendant| descendant.starts_with('/')),
        input => resets_turn_execution(input),
    }
}

struct InspectedInputs {
    items: Vec<TurnInput>,
    outcome: RecordedInputOutcome,
}

async fn record_inspected_inputs(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    input: &[TurnInput],
) -> CodexResult<()> {
    for item in input {
        record_pending_input(sess, turn_context, item.clone(), Vec::new(), false).await?;
        if let Some(state) = sess
            .input_queue
            .turn_state_for_sub_id(&sess.active_turn, &turn_context.sub_id)
            .await
        {
            let mut state = state.lock().await;
            if state.input_in_flight.front() == Some(item) {
                state.input_in_flight.pop_front();
            }
        }
    }
    Ok(())
}

async fn inspect_inputs(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    input: &[TurnInput],
) -> CodexResult<InspectedInputs> {
    let mut items = Vec::new();
    let mut blocked_input = false;
    let mut accepted_context_input = false;
    let mut renews_budget = false;
    for (index, input_item) in input.iter().enumerate() {
        // Admission pairs each supplied snapshot with the following prompt.
        // Inspect them as one submission: a rejected prompt cannot leave its
        // automatic (even empty/unchanged) context carrier as accepted work.
        if matches!(input_item, TurnInput::AdditionalContext { .. })
            && matches!(input.get(index + 1), Some(TurnInput::UserInput { .. }))
        {
            continue;
        }
        let hook_outcome = inspect_pending_input(sess, turn_context, input_item).await;
        if hook_outcome.should_stop {
            if let TurnInput::UserInput { identity, .. } = input_item
                && let Some(receipt) = identity.accepted_receipt()
            {
                // Rejection is a durable disposition, not runnable recovery.
                sess.complete_accepted_input_receipt(receipt).await?;
            }
            blocked_input = true;
            emit_hook_stop_reason(
                sess,
                turn_context,
                "UserPromptSubmit",
                hook_outcome.stop_reason.as_deref(),
            )
            .await;
        } else {
            if matches!(input_item, TurnInput::UserInput { .. })
                && let Some(context @ TurnInput::AdditionalContext { .. }) = index.checked_sub(1).and_then(|index| input.get(index))
            {
                items.push(context.clone());
            }
            let effective_input = match input_item {
                TurnInput::AdditionalContext { values, .. } => !sess.state.lock().await.additional_context.is_current(values),
                _ => resets_turn_execution(input_item),
            };
            if effective_input {
                accepted_context_input = true;
            }
            renews_budget |= effective_input && renews_generation_budget(input_item);
            if let TurnInput::UserInput { content, .. } = input_item {
                // Prompt telemetry can carry the full text, so emit it only after the
                // UserPromptSubmit inspection accepts it (upstream #8c7affbe).
                turn_context.session_telemetry.user_prompt(content);
            }
            items.push(input_item.clone());
        }
        items.extend(
            prepare_additional_context_items(sess, turn_context, hook_outcome.additional_contexts)
                .await
                .into_iter()
                .map(TurnInput::InternalResponseItem),
        );
    }
    Ok(InspectedInputs {
        items,
        outcome: RecordedInputOutcome {
            should_stop: blocked_input && !accepted_context_input,
            accepted_context_input,
            // Owner/ancestor instructions and user/context steering reset
            // passive evidence; reports still invalidate completion and caches.
            instructions_changed: renews_budget,
            renews_generation_budget: renews_budget,
        },
    })
}

struct PendingTurnPlan {
    planning_generation: u64,
    step_context: Arc<StepContext>,
    prepared_context_update: Option<PreparedContextUpdate>,
    first_router: Arc<ToolRouter>,
    injection_items: Vec<ResponseItem>,
    explicitly_enabled_connectors: HashSet<String>,
    projected_prompt_pressure: ProjectedPromptPressure,
    pending_body_floor_tokens: i64,
    pending_body_growth_tokens: i64,
    pending_soft_limit_waiver: bool,
    mcp_dependency_effect: Option<PlannedMcpDependencyEffect>,
    warnings: Vec<String>,
    skill_plan: PlannedSkillInjections,
    tracking: TrackEventsContext,
    mentioned_apps: Vec<(String, Option<String>)>,
    mentioned_plugins: Vec<PluginCapabilitySummary>,
}

fn take_stabilized_context_update(
    prepared_context_update: &mut Option<PreparedContextUpdate>,
) -> CodexResult<PreparedContextUpdate> {
    prepared_context_update.take().ok_or_else(|| {
        CodexErr::Fatal(
            "a stabilized pending-turn plan did not carry its context candidate".to_string(),
        )
    })
}

enum PendingTurnPlanBuild {
    Stale,
    Ready(Box<PendingTurnPlan>),
}

#[derive(Default)]
struct SamplingAttemptProgress {
    accepted_output: bool,
    retry_source: Option<codex_model_client::client_common::ResponseAttemptIdentity>,
}

impl SamplingAttemptProgress {
    fn requires_authoritative_retry_input(&self) -> bool {
        self.accepted_output
    }
}

fn contains_task_term(task: &str, term: &str) -> bool {
    if term.is_empty() {
        return false;
    }

    task.match_indices(term).any(|(start, matched)| {
        let end = start + matched.len();
        let starts_at_boundary = task[..start]
            .chars()
            .next_back()
            .is_none_or(|character| !character.is_alphanumeric());
        let ends_at_boundary = task[end..]
            .chars()
            .next()
            .is_none_or(|character| !character.is_alphanumeric());
        starts_at_boundary && ends_at_boundary
    })
}

fn task_relevant_recommended_plugins(
    user_input: &[ContentItem],
    candidates: Vec<DiscoverableTool>,
) -> Vec<DiscoverableTool> {
    let task = user_input
        .iter()
        .filter_map(|item| match item {
            ContentItem::InputText { text } => Some(text.as_str()),
            ContentItem::InputImage { .. }
            | ContentItem::OutputText { .. }
            | ContentItem::Refusal { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();
    if task.is_empty() {
        return Vec::new();
    }

    // Only named candidates belong in stable context. Broad discovery belongs
    // to tool_search; incidental words in coding tasks must not pin the catalog.
    candidates
        .into_iter()
        .filter(|candidate| {
            contains_task_term(&task, &candidate.name().to_lowercase())
                || contains_task_term(&task, &candidate.id().to_lowercase())
        })
        .collect()
}

async fn build_recommended_plugin_items(
    sess: &Session,
    turn_context: &TurnContext,
    plugins_config: &PluginsConfigInput,
    loaded_plugins: &PluginLoadOutcome,
    user_input: &[ContentItem],
) -> Vec<ResponseItem> {
    if !tool_suggest_enabled(turn_context) {
        return Vec::new();
    }

    let auth = sess.services.auth_manager.auth().await;
    let Some(candidates) = sess
        .services
        .plugins_manager
        .cached_recommended_plugin_candidates_for_config(RecommendedPluginCandidatesInput {
            plugins_config,
            loaded_plugins,
            auth: auth.as_ref(),
            disabled_tools: &turn_context.config.tool_suggest.disabled_tools,
            app_server_client_name: turn_context.app_server_client_name.as_deref(),
        })
    else {
        return Vec::new();
    };
    let candidates = task_relevant_recommended_plugins(user_input, candidates);
    RecommendedPluginsInstructions::from_plugins(candidates)
        .map(ContextualUserFragment::into)
        .into_iter()
        .collect()
}

fn time_planning_step<T, F: Future<Output = T>>(
    step: &'static str,
    make_work: impl FnOnce() -> F,
) -> impl Future<Output = T> {
    // Keep each child's construction temporaries out of the orchestration
    // future too, not just its adapters/join state. No task is spawned.
    async move {
        struct Timer {
            step: &'static str,
            started: std::time::Instant,
        }
        impl Drop for Timer {
            fn drop(&mut self) {
                tracing::info!(
                    planning_step = self.step,
                    elapsed_ms = self.started.elapsed().as_millis() as u64,
                    "turn planning step finished"
                );
            }
        }
        let _timer = Timer {
            step,
            started: std::time::Instant::now(),
        };
        Box::pin(make_work()).await
    }
    .instrument(trace_span!("time_planning_step"))
}

async fn build_pure_pending_turn_plan(
    sess: &Arc<Session>,
    step_context: Arc<StepContext>,
    input: &[TurnInput],
    planning_generation: u64,
    cancellation_token: &CancellationToken,
) -> CodexResult<PendingTurnPlanBuild> {
    let turn_context = step_context.turn.as_ref();
    let user_input = input
        .iter()
        .filter_map(|item| match item {
            TurnInput::UserInput { content, .. } => Some(content.as_slice()),
            TurnInput::ResponseItem(_)
            | TurnInput::AdditionalContext { .. }
            | TurnInput::InternalResponseItem(_)
            | TurnInput::InterAgentCommunication(_) => None,
        })
        .flatten()
        .cloned()
        .collect::<Vec<_>>();
    let tracking = build_track_events_context(
        turn_context.model_info.slug.clone(),
        sess.thread_id.to_string(),
        turn_context.sub_id.clone(),
        turn_context.originator.clone(),
    );

    // Read-only DAG roots P and E are independent. Extension contributors poll
    // concurrently internally and collect by registration index.
    let plugins_config_input = turn_context.config.plugins_config_input();
    let (loaded_plugins, extension_injection_items) = tokio::join!(
        time_planning_step("plugins", || sess
            .services
            .plugins_manager
            .plugins_for_config(&plugins_config_input)),
        time_planning_step("extension_input", || build_extension_turn_input_items(
            sess,
            step_context.as_ref(),
            &user_input,
            cancellation_token
        ))
    );
    let extension_injection_items = extension_injection_items?;
    if let Some(unresolved) = turn_context.extension_data
        .get::<codex_core_skills::injection::UnresolvedSkillSelections>()
    {
        return Err(CodexErr::Fatal(unresolved.0.join("; ")));
    }
    // DAG edge P -> plugin mentions. Connector inventory C waits for P because
    // plugin mentions can make inventory necessary even when apps are disabled.
    let mentioned_plugins =
        collect_explicit_plugin_mentions(&user_input, loaded_plugins.capability_summaries());
    let recommended_plugin_input = user_input
        .iter()
        .filter_map(|item| match item {
            UserInput::Text { text, .. } => Some(ContentItem::InputText { text: text.clone() }),
            _ => None,
        })
        .collect::<Vec<_>>();
    let connector_snapshot = step_context.mcp.config().connector_snapshot.clone();
    let (recommended_plugin_items, mcp_tools) = join_recommendations_and_mcp(
        time_planning_step("recommendations", || {
            build_recommended_plugin_items(
                sess,
                turn_context,
                &plugins_config_input,
                &loaded_plugins,
                &recommended_plugin_input,
            )
        }),
        time_planning_step("mcp_catalog", || async {
            if turn_context.apps_enabled() || !mentioned_plugins.is_empty() {
                if !mentioned_plugins.is_empty() {
                    let mentioned_server_names = step_context
                        .mcp
                        .config()
                        .mcp_server_catalog
                        .plugin_attributions_by_server_name()
                        .into_iter()
                        .filter_map(|(name, attribution)| {
                            mentioned_plugins
                                .iter()
                                .any(|plugin| plugin.config_name == attribution.plugin_id())
                                .then_some(name)
                        })
                        .collect::<Vec<_>>();
                    step_context
                        .mcp
                        .manager()
                        .wait_for_startup_for_servers(&mentioned_server_names)
                        .or_cancel(cancellation_token)
                        .await?;
                }
                step_context.mcp_tools().or_cancel(cancellation_token).await
            } else {
                Ok(&[][..])
            }
        }),
    )
    .await;
    let mcp_tools = mcp_tools?;
    let available_connectors = if turn_context.apps_enabled() {
        let connectors = codex_connectors::merge::merge_plugin_connectors_with_accessible(
            connector_snapshot
                .connector_ids()
                .iter()
                .map(|connector_id| connector_id.0.clone()),
            connectors::accessible_connectors_from_mcp_tools(mcp_tools),
        );
        connectors::with_app_enabled_state(connectors, &turn_context.config)
    } else {
        Vec::new()
    };

    // C -> SK: connector names disambiguate plaintext skill mentions.
    let skills_outcome = turn_context.turn_skills.snapshot.outcome();
    let connector_slug_counts = build_connector_slug_counts(&available_connectors);
    let skill_name_counts_lower =
        build_skill_name_counts(&skills_outcome.skills, &skills_outcome.disabled_paths).1;
    let injected_host_skill_prompts = turn_context
        .extension_data
        .get::<InjectedHostSkillPrompts>();
    let mentioned_skills = injected_host_skill_prompts
        .as_ref()
        .map(|prompts| Ok(prompts.selected.clone()))
        .unwrap_or_else(|| {
            collect_explicit_skill_mentions(
                &user_input,
                &skills_outcome.skills,
                &skills_outcome.disabled_paths,
                &connector_slug_counts,
            )
        }).map_err(|unresolved| CodexErr::Fatal(unresolved.join("; ")))?;
    let dependency_skills = injected_host_skill_prompts
        .as_ref()
        .map(|prompts| prompts.admitted_skills())
        .unwrap_or_else(|| mentioned_skills.clone());
    // Once SK is resolved, inventory-effect planning and pure skill materialization
    // are independent and remain side-effect free.
    let (planned_mcp, skill_plan) = tokio::join!(
        time_planning_step("mcp_dependencies", || plan_mcp_dependencies(
            sess,
            turn_context,
            &dependency_skills,
            &step_context.mcp.config().mcp_server_catalog,
        )),
        time_planning_step("skill_injections", || plan_skill_injections_with_resolved(
            &mentioned_skills,
            Some(skills_outcome),
            injected_host_skill_prompts.as_deref()
        ))
    );
    let skill_connector_ids = if available_connectors.is_empty() {
        HashSet::new()
    } else {
        let skill_connector_items = skill_plan
            .injections
            .items
            .iter()
            .map(|skill| {
                ContextualUserFragment::into(RenderedContextFragment::new(skill.role(), skill.render()))
            })
            .collect::<Vec<_>>();
        collect_explicit_app_ids_from_skill_items(
            &skill_connector_items,
            &available_connectors,
            &skill_name_counts_lower,
        )
    };
    let plugin_items = build_plugin_injections(
        &mentioned_plugins,
        mcp_tools,
        &available_connectors,
        &step_context.mcp.config().mcp_server_catalog,
        &connector_snapshot,
        &loaded_plugins,
        skills_outcome,
    );
    let mut explicitly_enabled_connectors = collect_explicit_app_ids(&user_input);
    explicitly_enabled_connectors.extend(skill_connector_ids);
    let connector_names_by_id = available_connectors
        .iter()
        .map(|connector| (connector.id.as_str(), connector.name.as_str()))
        .collect::<HashMap<_, _>>();
    let mentioned_apps = explicitly_enabled_connectors
        .iter()
        .map(|connector_id| {
            (
                connector_id.clone(),
                connector_names_by_id
                    .get(connector_id.as_str())
                    .map(|name| (*name).to_string()),
            )
        })
        .collect::<Vec<_>>();
    let mut mentioned_apps = mentioned_apps;
    mentioned_apps.sort_by(|left, right| left.0.cmp(&right.0));

    let mut injection_items =
        build_bounded_skill_context_items(skill_plan.injections.items.iter().filter(|skill| {
            injected_host_skill_prompts
                .as_ref()
                .is_none_or(|prompts| !prompts.contains_path(&skill.path))
        }));
    injection_items.extend(recommended_plugin_items);
    injection_items.extend(plugin_items);
    injection_items.extend(extension_injection_items);
    let history = sess.clone_history().await;
    let dependency_notice = if planned_mcp.model_notices.is_empty() {
        String::new()
    } else {
        format!(
            "Current selected-skill dependency availability; replaces earlier notices in this section.\n{}",
            codex_utils_string::xml_text(&planned_mcp.model_notices.join("\n")),
        )
    };
    let mut dependency_notice_item = context_notice_item_if_changed(
        history.raw_items(),
        "skill_dependency_availability",
        ContextNoticeUpdate::Upsert(&dependency_notice),
    );
    if dependency_notice_item.is_some() && dependency_notice.is_empty() {
        dependency_notice_item = context_notice_item_if_changed(
            history.raw_items(),
            "skill_dependency_availability",
            ContextNoticeUpdate::Upsert("Earlier selected-skill disabled-dependency notices no longer apply to the current selection. This does not enable any server."),
        );
    }
    if let Some(notice) = dependency_notice_item {
        injection_items.push(notice);
    }
    for item in &mut injection_items {
        mark_trusted_stable_context_item(item);
    }
    if !injection_items.is_empty() {
        injection_items =
            filter_unchanged_stable_context_items(history.raw_items(), injection_items);
    }

    // Final DAG leaves build the router and immutable context candidate concurrently,
    // then validate the generation before accepting either.
    let (first_router, prepared_context_update) = tokio::join!(
        time_planning_step("tool_router", || built_tools_for_pending_turn(
            sess.as_ref(),
            &step_context,
            &skill_plan.invocations,
            planning_generation,
            cancellation_token,
        )),
        time_planning_step("context_update", || sess
            .prepare_context_update(step_context.as_ref())),
    );
    let first_router = first_router?;
    if sess.services.planning_generation() != planning_generation {
        return Ok(PendingTurnPlanBuild::Stale);
    }
    let mut warnings = planned_mcp.warnings;
    warnings.extend(first_router.planning_warnings().iter().cloned());
    warnings.extend(skill_plan.injections.warnings.iter().cloned());
    let initial_context = !sess.has_reference_context_item().await;
    let mut pending_token_estimate = estimate_pending_tokens(
        input,
        &injection_items,
        prepared_context_update.context_items(),
        first_router.as_ref(),
        initial_context,
    );
    let context_tokens = estimate_pending_additional_context_tokens(sess, input).await;
    pending_token_estimate.total_tokens = pending_token_estimate.total_tokens.saturating_add(
        turn_context.final_output_json_schema.as_ref()
            .map_or(0, |schema| schema.request_schema().tokens()),
    );
    pending_token_estimate.total_tokens = pending_token_estimate
        .total_tokens
        .saturating_add(context_tokens);
    pending_token_estimate.body_growth_tokens = pending_token_estimate
        .body_growth_tokens
        .saturating_add(context_tokens);
    let projected_prompt_pressure = time_planning_step("prompt_pressure", || {
        projected_prompt_pressure(sess, turn_context, pending_token_estimate)
    })
    .await;
    Ok(PendingTurnPlanBuild::Ready(Box::new(PendingTurnPlan {
        planning_generation,
        step_context,
        prepared_context_update: Some(prepared_context_update),
        first_router,
        projected_prompt_pressure,
        pending_body_floor_tokens: pending_token_estimate.input_tokens,
        pending_body_growth_tokens: pending_token_estimate.body_growth_tokens,
        pending_soft_limit_waiver: false,
        injection_items,
        explicitly_enabled_connectors,
        mcp_dependency_effect: planned_mcp.effect,
        warnings,
        skill_plan,
        tracking,
        mentioned_apps,
        mentioned_plugins,
    })))
}

#[allow(clippy::too_many_arguments)]
fn stabilize_pending_turn_plan<'a>(
    sess: &'a Arc<Session>,
    turn_context: &'a Arc<TurnContext>,
    input: &'a [TurnInput],
    client_session: &'a mut ModelClientSession,
    planning_iterations: &'a mut usize,
    completed_mcp_effect: &'a mut Option<(String, Option<HashSet<String>>)>,
    completed_model_transition: &'a mut Option<(PreviousTurnSettings, PreviousTurnSettings)>,
    cancellation_token: &'a CancellationToken,
) -> impl std::future::Future<Output = CodexResult<PendingTurnPlan>> + 'a {
    Box::pin(async move {
        let mut check_previous_model_compaction = true;
        let mut incoming_precompaction_completed = false;
        let mut last_retry_reason = "retry budget was exhausted before this planning invocation";
        loop {
            if cancellation_token.is_cancelled() {
                return Err(CodexErr::TurnAborted);
            }
            // Charge every attempt before maintenance or snapshot work, including
            // retries caused by compaction and stale generations.
            advance_pending_turn_plan_iteration(planning_iterations, last_retry_reason)
                .map_err(|message| planning_failure_with_timing(turn_context, message))?;

            // Model-transition compaction is independent of pending input. Context-pressure
            // compaction waits for the absolute next-prompt projection built below.
            let history_compaction = time_planning_step("history_compaction", || {
                run_history_pre_sampling_compact(
                    sess,
                    turn_context,
                    client_session,
                    check_previous_model_compaction,
                    completed_model_transition,
                    cancellation_token,
                )
            })
            .await?;
            check_previous_model_compaction = false;
            if history_compaction.is_some() {
                last_retry_reason = "history compaction invalidated the plan";
                client_session.invalidate_incremental_history("compaction");
                turn_context
                    .turn_timing_state
                    .record_planning_invalidation();
                continue;
            }

            if let Some((effect_id, Some(expected_inventory_keys))) = completed_mcp_effect
                && !inventory_contains_expected(sess, expected_inventory_keys).await
            {
                return Err(planning_failure_with_timing(
                    turn_context,
                    format!(
                        "completed inventory effect `{effect_id}` is missing its expected model-visible state"
                    ),
                ));
            }

            let planning_generation = sess.services.planning_generation();
            if cancellation_token.is_cancelled() {
                return Err(CodexErr::TurnAborted);
            }
            // Capturing a step can publish an MCP manager. Let that resource-owning
            // operation finish; the pure build below checks cancellation again.
            let step_context = time_planning_step("step_context", || {
                sess.capture_step_context(Arc::clone(turn_context))
            })
            .await?;
            // A capture that published a runtime already made this plan stale;
            // do not build a router only to discover that below.
            if sess.services.planning_generation() != planning_generation {
                last_retry_reason = "capturing the step published a new planning generation";
                continue;
            }
            let plan_build = Box::pin(build_pure_pending_turn_plan(
                sess,
                step_context,
                input,
                planning_generation,
                cancellation_token,
            ))
            .or_cancel(cancellation_token)
            .await??;
            let mut plan = match plan_build {
                PendingTurnPlanBuild::Stale => {
                    last_retry_reason = "planning generation changed while building the plan";
                    continue;
                }
                PendingTurnPlanBuild::Ready(plan) => *plan,
            };
            turn_context
                .turn_timing_state
                .record_planning_fixed_point_iteration();

            // Compaction is maintenance of the pre-existing history, not persistence
            // of this pending turn. Any compaction invalidates this pure plan and loops
            // through a fresh snapshot before effects are applied.
            let maintenance = time_planning_step("pending_input_compaction", || {
                run_pending_input_pre_sampling_compact(
                    sess,
                    turn_context,
                    client_session,
                    Arc::clone(&plan.step_context),
                    &plan.skill_plan.invocations,
                    plan.projected_prompt_pressure,
                    plan.pending_body_floor_tokens,
                    plan.pending_body_growth_tokens,
                    !incoming_precompaction_completed,
                    cancellation_token,
                )
            })
            .await?;
            if maintenance == PendingInputMaintenance::Replan {
                last_retry_reason = "pending-input compaction invalidated the plan";
                incoming_precompaction_completed = true;
                client_session.invalidate_incremental_history("compaction");
                turn_context
                    .turn_timing_state
                    .record_planning_invalidation();
                continue;
            }

            plan.pending_soft_limit_waiver = maintenance == PendingInputMaintenance::DeferSoftLimit;

            if let Some(effect) = plan.mcp_dependency_effect.as_ref()
                && !mcp_dependency_effect_is_completed(completed_mcp_effect.as_ref(), &effect.id)
            {
                let outcome = time_planning_step("mcp_effect", || {
                    apply_mcp_dependency_effect(sess, turn_context, cancellation_token, effect)
                })
                .await
                .map_err(|err| {
                    if cancellation_token.is_cancelled() {
                        CodexErr::TurnAborted
                    } else {
                        planning_failure_with_timing(
                            turn_context,
                            format!("effect `{}` failed: {err}", effect.id),
                        )
                    }
                })?;
                let expected_inventory_keys = match outcome {
                    McpDependencyEffectOutcome::Skipped => None,
                    McpDependencyEffectOutcome::InventoryChanged {
                        expected_inventory_keys,
                    } => Some(expected_inventory_keys),
                };
                let inventory_changed = expected_inventory_keys.is_some();
                *completed_mcp_effect = Some((effect.id.clone(), expected_inventory_keys));
                turn_context
                    .turn_timing_state
                    .record_planning_semantic_effect();
                if inventory_changed {
                    last_retry_reason = "MCP dependency installation changed the inventory";
                    // Rebuild the plan, not the provider's accepted history. The rebuilt
                    // request still has to prove the same wire properties and inherited
                    // input prefix before it can use previous_response_id.
                    turn_context
                        .turn_timing_state
                        .record_planning_invalidation();
                    require_newer_planning_generation(
                        &effect.id,
                        plan.planning_generation,
                        sess.services.planning_generation(),
                    )
                    .map_err(|message| planning_failure_with_timing(turn_context, message))?;
                    continue;
                }
            }

            if sess.services.planning_generation() != plan.planning_generation {
                last_retry_reason = "planning generation changed before committing the plan";
                turn_context
                    .turn_timing_state
                    .record_planning_invalidation();
                continue;
            }
            tracing::debug!(
                turn_id = %turn_context.sub_id,
                thread_id = %sess.thread_id,
                maintenance_event = "plan_ready",
                planning_generation = plan.planning_generation,
                completed_model_transition = completed_model_transition.is_some(),
                "pending-turn maintenance observation"
            );
            return Ok(plan);
        }
    })
}

const MAX_PENDING_TURN_PLAN_ITERATIONS: usize = 8;

fn advance_pending_turn_plan_iteration(
    iterations: &mut usize,
    last_retry_reason: &str,
) -> Result<(), String> {
    *iterations = iterations.saturating_add(1);
    if *iterations > MAX_PENDING_TURN_PLAN_ITERATIONS {
        return Err(format!(
            "pending-turn planning did not stabilize after {MAX_PENDING_TURN_PLAN_ITERATIONS} iterations; last retry: {last_retry_reason}"
        ));
    }
    Ok(())
}

fn mcp_dependency_effect_is_completed(
    completed_effect: Option<&(String, Option<HashSet<String>>)>,
    effect_id: &str,
) -> bool {
    completed_effect.is_some_and(|(completed_id, _)| completed_id == effect_id)
}

fn require_newer_planning_generation(
    effect_id: &str,
    before_generation: u64,
    after_generation: u64,
) -> Result<(), String> {
    if after_generation <= before_generation {
        return Err(format!(
            "inventory effect `{effect_id}` completed at planning generation {before_generation}, but the next observable generation {after_generation} did not advance"
        ));
    }
    Ok(())
}

async fn commit_pending_turn_plan_effects(
    sess: &Session,
    turn_context: &TurnContext,
    plan: &PendingTurnPlan,
) {
    for message in &plan.warnings {
        sess.send_event(
            turn_context,
            EventMsg::Warning(WarningEvent {
                message: message.clone(),
            }),
        )
        .await;
        turn_context
            .turn_timing_state
            .record_planning_semantic_effect();
    }

    if !plan.skill_plan.invocations.is_empty() || !plan.skill_plan.metrics.is_empty() {
        apply_skill_injection_observability(
            &plan.skill_plan,
            Some(&turn_context.session_telemetry),
            &sess.services.analytics_events_client,
            plan.tracking.clone(),
        );
        turn_context
            .turn_timing_state
            .record_planning_semantic_effect();
    }

    if !plan.mentioned_apps.is_empty() {
        let invocations = plan
            .mentioned_apps
            .iter()
            .map(|(connector_id, app_name)| AppInvocation {
                connector_id: Some(connector_id.clone()),
                app_name: app_name.clone(),
                invocation_type: Some(InvocationType::Explicit),
            })
            .collect();
        sess.services
            .analytics_events_client
            .track_app_mentioned(plan.tracking.clone(), invocations);
        turn_context
            .turn_timing_state
            .record_planning_semantic_effect();
    }

    if !plan.mentioned_plugins.is_empty() {
        // Observational enrichment must not delay sampling or retain an
        // unbounded number of plugin inventories under blocking-pool pressure.
        static ENRICHMENT_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
        let Ok(permit) = ENRICHMENT_SLOTS.try_acquire() else {
            warn!("plugin mention telemetry enrichment capacity exhausted");
            return;
        };
        let plugins_manager = Arc::clone(&sess.services.plugins_manager);
        let mentioned_plugins = plan.mentioned_plugins.clone();
        let analytics = sess.services.analytics_events_client.clone();
        let tracking = plan.tracking.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            for plugin in mentioned_plugins.iter().filter_map(|summary| {
                plugins_manager.telemetry_metadata_for_capability_summary(summary)
            }) {
                analytics.track_plugin_used(tracking.clone(), plugin);
            }
        });
        turn_context
            .turn_timing_state
            .record_planning_semantic_effect();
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PendingTokenEstimate {
    total_tokens: i64,
    /// Incoming items are not part of the committed history a compactor can reduce.
    input_tokens: i64,
    body_growth_tokens: i64,
    has_real_user_boundary: bool,
}

async fn estimate_pending_additional_context_tokens(sess: &Session, input: &[TurnInput]) -> i64 {
    let maps = input
        .iter()
        .filter_map(|item| match item {
            TurnInput::AdditionalContext { values, .. } => Some(values),
            _ => None,
        })
        .collect::<Vec<_>>();
    if maps.is_empty() {
        return 0;
    }
    let mut preview = {
        let state = sess.state.lock().await;
        if maps
            .iter()
            .all(|values| state.additional_context.is_current(values))
        {
            return 0;
        }
        state.additional_context.clone()
    };
    maps.into_iter()
        .flat_map(|values| preview.merge(values.clone()))
        .map(ResponseItem::from)
        .map(|item| crate::context_manager::estimate_item_token_count(&item))
        .fold(0i64, i64::saturating_add)
}

fn estimate_pending_tokens(
    input: &[TurnInput],
    injection_items: &[ResponseItem],
    context_update_items: &[ResponseItem],
    router: &ToolRouter,
    initial_context: bool,
) -> PendingTokenEstimate {
    use crate::context_manager::estimate_item_token_count;
    let is_real_user_boundary = |item: &ResponseItem| {
        matches!(item, ResponseItem::Message { role, .. } if role == "user")
            && crate::context_manager::is_user_turn_boundary(item)
    };
    let mut has_real_user_boundary = false;
    let input_tokens = input.iter().fold(0i64, |tokens, item| {
        let item_tokens = match item {
            TurnInput::UserInput { content, .. } => {
                // Estimate local images without doing filesystem/image processing during
                // admission. Inline images retain their metadata for the shared estimator.
                let content: Vec<UserInput> = content
                    .iter()
                    .map(|item| match item {
                        UserInput::LocalImage { detail, .. } => UserInput::Image {
                            image_url: "data:image/png;base64,".to_string(),
                            detail: *detail,
                        },
                        item => item.clone(),
                    })
                    .collect();
                let item =
                    ResponseItem::from(codex_protocol::models::ResponseInputItem::from(content));
                has_real_user_boundary |= matches!(
                    &item, ResponseItem::Message { content, .. } if !content.is_empty()
                ) && is_real_user_boundary(&item);
                estimate_item_token_count(&item)
            }
            TurnInput::ResponseItem(item) => {
                has_real_user_boundary |= is_real_user_boundary(item);
                estimate_item_token_count(item)
            }
            TurnInput::InternalResponseItem(item) => estimate_item_token_count(item),
            // The source owner estimates the actual ordered delta, not the
            // supplied map (which can be unchanged and deliver nothing).
            TurnInput::AdditionalContext { .. } => 0,
            TurnInput::InterAgentCommunication(communication) => {
                estimate_item_token_count(&communication.to_model_input_item())
            }
        };
        tokens.saturating_add(item_tokens)
    });
    let mut injection_tokens = 0i64;
    let mut body_injection_tokens = 0i64;
    for item in injection_items {
        let tokens = estimate_item_token_count(item);
        injection_tokens = injection_tokens.saturating_add(tokens);
        let stable = matches!(item, ResponseItem::Message { role, content, .. }
            if role == "user" && !content.is_empty()
            && content.iter().all(is_startup_contextual_user_fragment));
        if !stable {
            body_injection_tokens = body_injection_tokens.saturating_add(tokens);
        }
    }
    let context_update_tokens = context_update_items.iter().fold(0i64, |tokens, item| {
        tokens.saturating_add(estimate_item_token_count(item))
    });
    let tool_tokens = i64::try_from(
        router
            .model_visible_schemas()
            .serialized()
            .len()
            .div_ceil(4),
    )
    .unwrap_or(i64::MAX);
    PendingTokenEstimate {
        input_tokens,
        total_tokens: input_tokens
            .saturating_add(injection_tokens)
            .saturating_add(context_update_tokens)
            .saturating_add(tool_tokens),
        body_growth_tokens: input_tokens
            .saturating_add(body_injection_tokens)
            .saturating_add(if initial_context {
                0
            } else {
                context_update_tokens
            }),
        has_real_user_boundary,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ProjectedPromptPressure {
    total_tokens: i64,
    auto_compact_scope_tokens: i64,
}

async fn projected_prompt_pressure(
    sess: &Session,
    turn_context: &TurnContext,
    pending_token_estimate: PendingTokenEstimate,
) -> ProjectedPromptPressure {
    let body_after_prefix = matches!(
        turn_context.config.model_auto_compact_token_limit_scope,
        AutoCompactTokenLimitScope::BodyAfterPrefix
    );
    let (active_context_tokens, committed_history_tokens, auto_compact_window) =
        sess.projected_prompt_state(
            turn_context,
            pending_token_estimate.has_real_user_boundary,
            body_after_prefix,
        )
        .await;
    let committed_history_tokens = committed_history_tokens.unwrap_or(active_context_tokens);
    let calibrated_local_prompt = sess
        .calibrated_prompt_tokens(
            turn_context,
            committed_history_tokens.saturating_add(pending_token_estimate.total_tokens),
        )
        .await;
    // Calibration changes only the local estimate, never the measured-usage
    // floor or the configured compaction/context-window limits.
    let total_tokens = projected_prompt_tokens_from_estimates(
        active_context_tokens,
        calibrated_local_prompt,
        0,
        pending_token_estimate.body_growth_tokens,
    );
    let auto_compact_scope_tokens = match turn_context.config.model_auto_compact_token_limit_scope {
        AutoCompactTokenLimitScope::Total => total_tokens,
        AutoCompactTokenLimitScope::BodyAfterPrefix => {
            let baseline = auto_compact_window
                .and_then(|window| window.prefill_input_tokens)
                .unwrap_or(active_context_tokens);
            active_context_tokens
                .saturating_sub(baseline)
                .saturating_add(pending_token_estimate.body_growth_tokens)
        }
    };
    ProjectedPromptPressure {
        total_tokens,
        auto_compact_scope_tokens,
    }
}

fn projected_prompt_tokens_from_estimates(
    active_context_tokens: i64,
    committed_history_tokens: i64,
    pending_token_estimate: i64,
    pending_body_growth_tokens: i64,
) -> i64 {
    let locally_estimated_prompt = committed_history_tokens.saturating_add(pending_token_estimate);
    let server_usage_with_pending_body =
        active_context_tokens.saturating_add(pending_body_growth_tokens);
    locally_estimated_prompt.max(server_usage_with_pending_body)
}

/// Recorded final-answer requests used at most ~1.5K output and reasoning tokens.
const FINAL_ANSWER_TOKEN_RESERVE: i64 = 8_192;

/// Defer once for terminal synthesis or a qualified warm prefix while the
/// next request has physical headroom. Continued pressure compacts on the
/// next check, and a provider overflow still compacts and retries.
/// `active_context_tokens` is server usage plus the unsent tail, not the
/// local whole-prompt estimate.
fn can_defer_compaction_once(
    eligible: bool,
    active_context_tokens: i64,
    context_window: Option<i64>,
) -> bool {
    eligible
        && context_window.is_some_and(|window| {
            active_context_tokens.saturating_add(FINAL_ANSWER_TOKEN_RESERVE) <= window
        })
}

fn build_bounded_skill_context_items<'a>(
    skill_fragments: impl IntoIterator<Item = &'a codex_core_skills::injection::SkillInjection>,
) -> Vec<ResponseItem> {
    let fragments = skill_fragments.into_iter().collect::<Vec<_>>();
    let notices = fragments.iter().map(|skill| {
        let mut notice = (*skill).clone();
        // An undelivered replacement cannot retire successfully delivered rules.
        notice.source_id = None;
        notice.contents = "INCOMPLETE MODEL DELIVERY: instructions were loaded by the host but not delivered. Before using this selected skill, use read_file with the exact path above to read the complete instructions. Do not infer permission from an excerpt.".to_string();
        notice.render()
    }).collect::<Vec<_>>();
    let mut budget = ModelContextBudget::default();
    // Reserve every exact recovery identity before admitting instruction bodies.
    // Recovery notices are never cut, even for an unusually large selection.
    if !budget.try_take_bytes(notices.iter().map(String::len).sum()) {
        budget = ModelContextBudget::new(0);
    }
    fragments
        .into_iter()
        .zip(notices)
        .map(|(fragment, notice)| {
            let full = fragment.render();
            let complete = full.len() <= notice.len()
                || budget.try_take_bytes(full.len() - notice.len());
            let text =
                if complete {
                    full
                } else {
                    notice
                };
            let mut item: ResponseItem = ContextualUserFragment::into(
                RenderedContextFragment::new(fragment.role(), text),
            );
            if complete
                && let Some(revision) = fragment.revision_identity()
                && let ResponseItem::Message { id, .. } = &mut item
            {
                *id = Some(revision.message_id());
            }
            item
        })
        .collect()
}

#[tracing::instrument(
    level = "trace",
    skip_all,
    fields(user_input_count = user_input.len())
)]
async fn build_extension_turn_input_items(
    sess: &Arc<Session>,
    step_context: &StepContext,
    user_input: &[UserInput],
    cancellation_token: &CancellationToken,
) -> CodexResult<Vec<ResponseItem>> {
    let turn_context = step_context.turn.as_ref();
    let contributors = sess.services.extensions.turn_input_contributors().to_vec();
    if contributors.is_empty() {
        return Ok(Vec::new());
    }

    let primary_environment_id = step_context
        .environments
        .primary()
        .map(|environment| environment.environment_id.as_str());
    let environments = step_context
        .environments
        .turn_environments
        .iter()
        .map(|environment| TurnInputEnvironment {
            environment_id: environment.environment_id.clone(),
            cwd: environment.cwd().clone(),
            is_primary: primary_environment_id == Some(environment.environment_id.as_str()),
        })
        .collect::<Vec<_>>();

    let turn_id = turn_context.sub_id.to_string();
    let user_input = user_input.to_vec();
    let bound_selected_capability_roots = step_context.selected_capability_roots.clone();
    let ready_selected_capability_roots = step_context
        .selected_capability_roots
        .iter()
        .map(|root| root.selected_root().clone())
        .collect();
    let file_system_sandboxes = step_context
        .environments
        .turn_environments
        .iter()
        .map(|environment| codex_extension_api::EnvironmentFileSystemSandbox {
            environment_id: environment.environment_id.clone(),
            sandbox: turn_context
                .file_system_sandbox_context(/*additional_permissions*/ None, environment.cwd()),
        })
        .collect();

    let deadline = tokio::time::Instant::now() + EXTENSION_CONTEXT_CONTRIBUTOR_TIMEOUT;
    let input = TurnInputContext {
        contribution_deadline: deadline.into_std(),
        turn_id,
        user_input,
        environments,
        bound_selected_capability_roots,
        ready_selected_capability_roots,
        file_system_sandboxes,
        selected_capability_roots_complete: sess.services.selected_capability_roots.iter().all(
            |selected| step_context.selected_capability_roots.iter().any(
                |ready| ready.selected_root() == selected,
            ),
        ),
    };

    // Contributors are independent read-only DAG leaves. FuturesOrdered polls
    // them concurrently while preserving registration order in the result.
    let mut pending = FuturesOrdered::new();
    let session_extension_data = &sess.services.session_extension_data;
    let thread_extension_data = &sess.services.thread_extension_data;
    let turn_extension_data = turn_context.extension_data.as_ref();
    for (contributor_index, contributor) in contributors.into_iter().enumerate() {
        let input = &input;
        pending.push_back(async move {
            let contribution = contributor
                .contribute(
                    input,
                    session_extension_data,
                    thread_extension_data,
                    turn_extension_data,
                )
                .or_cancel(cancellation_token);
            match tokio::time::timeout_at(deadline, contribution).await {
                Ok(result) => result,
                Err(_) => {
                    warn!(
                        contributor_index,
                        scope = "turn_input",
                        timeout = ?EXTENSION_CONTEXT_CONTRIBUTOR_TIMEOUT,
                        "extension turn-input contributor timed out; omitting its fragments"
                    );
                    Ok(Vec::new())
                }
            }
        });
    }
    let mut fragments = Vec::new();
    while let Some(contributed_fragments) = pending.next().await {
        let contributed_fragments = contributed_fragments?;
        fragments.extend(
            contributed_fragments
                .into_iter()
                .map(|fragment| (fragment.role(), fragment.render())),
        );
    }
    let mut budget = ModelContextBudget::default();
    let mut items = Vec::new();
    let total = fragments.iter().map(|(_, text)| text.len()).sum::<usize>();
    let notice = if total > budget.remaining_bytes() {
        let recovery = sess
            .retain_context_source(
                "selected_extension_instructions",
                serde_json::json!(
                    fragments
                        .iter()
                        .map(|(role, text)| serde_json::json!({"role":role,"text":text}))
                        .collect::<Vec<_>>()
                ),
            )
            .await?;
        let text = format!(
            "Selected extension instructions: INCOMPLETE MODEL DELIVERY. Whole fragments follow where admitted; others (including producer recovery notices) remain in this exact directory. Recover /items before using selected capabilities. Loading is not delivery; recovered entries retain their recorded authority. {recovery}"
        );
        budget.try_take(&text);
        Some(ContextualUserFragment::into(RenderedContextFragment::new(
            "developer",
            text,
        )))
    } else {
        None
    };
    for (role, text) in fragments {
        if budget.try_take(&text) {
            items.push(ContextualUserFragment::into(RenderedContextFragment::new(
                role, text,
            )));
        }
    }
    items.extend(notice);
    if let Some(selected) = turn_context
        .extension_data
        .get::<InjectedHostSkillPrompts>()
    {
        let mut selected = (*selected).clone();
        selected.retain_admitted_items(&items);
        if selected.selection_incomplete() {
            items.push(ContextualUserFragment::into(RenderedContextFragment::new(
                "developer",
                "Selected skill resolution is incomplete. No selected skill instructions from this attempt were admitted. Do not substitute a host-only match for an unresolved or ambiguous merged selection; discover and read the intended source before following it.".to_string(),
            )));
        }
        for item in &mut items {
            let ResponseItem::Message { id, role, content, .. } = item else {
                continue;
            };
            let [ContentItem::InputText { text }] = content.as_slice() else {
                continue;
            };
            if let Some(revision) = selected.host_instruction_revision(role, text) {
                *id = Some(revision.message_id());
            }
        }
        turn_context.extension_data.insert(selected);
    }
    Ok(items)
}

#[tracing::instrument(
    level = "trace",
    skip_all,
    fields(input_count = input.len())
)]
async fn track_turn_resolved_config_analytics(
    sess: &Session,
    turn_context: &TurnContext,
    input: &[TurnInput],
) {
    let (thread_config, is_first_turn) = {
        let mut state = sess.state.lock().await;
        (
            state.session_configuration.thread_config_snapshot(),
            state.take_next_turn_is_first(),
        )
    };
    sess.services
        .analytics_events_client
        .track_turn_resolved_config(TurnResolvedConfigFact {
            turn_id: turn_context.sub_id.clone(),
            thread_id: sess.thread_id.to_string(),
            num_input_images: input
                .iter()
                .filter_map(|item| match item {
                    TurnInput::UserInput { content, .. } => Some(content.as_slice()),
                    TurnInput::ResponseItem(_)
                    | TurnInput::AdditionalContext { .. }
                    | TurnInput::InternalResponseItem(_)
                    | TurnInput::InterAgentCommunication(_) => None,
                })
                .flatten()
                .filter(|item| {
                    matches!(item, UserInput::Image { .. } | UserInput::LocalImage { .. })
                })
                .count(),
            submission_type: Some(turn_submission_type(input)),
            ephemeral: thread_config.ephemeral,
            session_source: thread_config.session_source,
            model: turn_context.model_info.slug.clone(),
            model_provider: turn_context.config.model_provider_id.clone(),
            permission_profile: turn_context.permission_profile(),
            permission_profile_cwd: turn_context.cwd().to_path_buf(),
            reasoning_effort: turn_context.reasoning_effort.clone(),
            reasoning_summary: Some(turn_context.reasoning_summary),
            service_tier: turn_context
                .config
                .service_tier
                .as_deref()
                .and_then(ServiceTier::from_request_value),
            approval_policy: turn_context.approval_policy.value(),
            sandbox_network_access: turn_context.network_sandbox_policy().is_enabled(),
            collaboration_mode: turn_context.collaboration_mode.mode,
            personality: turn_context.personality,
            workspace_kind: turn_context.turn_metadata_state.workspace_kind(),
            is_first_turn,
        });
}

fn turn_submission_type(input: &[TurnInput]) -> TurnSubmissionType {
    if input.is_empty() {
        TurnSubmissionType::Queued
    } else {
        TurnSubmissionType::Default
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PreSamplingCompactionReason {
    PreviousModel,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PendingInputMaintenance {
    None,
    Replan,
    DeferSoftLimit,
}

#[instrument(level = "trace", skip_all)]
async fn run_history_pre_sampling_compact(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    client_session: &mut ModelClientSession,
    check_previous_model: bool,
    completed_model_transition: &mut Option<(PreviousTurnSettings, PreviousTurnSettings)>,
    cancellation_token: &CancellationToken,
) -> CodexResult<Option<PreSamplingCompactionReason>> {
    if check_previous_model
        && maybe_run_previous_model_inline_compact(
            sess,
            turn_context,
            client_session,
            completed_model_transition,
            cancellation_token,
        )
        .await?
    {
        return Ok(Some(PreSamplingCompactionReason::PreviousModel));
    }
    if check_previous_model && turn_context.config.completed_tool_history_projection {
        retire_consumed_tool_outputs_for_model_switch(sess, turn_context, cancellation_token).await;
    }
    Ok(None)
}

#[instrument(level = "trace", skip_all)]
#[allow(clippy::too_many_arguments)]
async fn run_pending_input_pre_sampling_compact(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    client_session: &mut ModelClientSession,
    step_context: Arc<StepContext>,
    selected_skill_invocations: &[SkillInvocation],
    projected_prompt_pressure: ProjectedPromptPressure,
    pending_body_floor_tokens: i64,
    pending_body_growth_tokens: i64,
    allow_pending_input_compaction: bool,
    cancellation_token: &CancellationToken,
) -> CodexResult<PendingInputMaintenance> {
    // Compare one absolute projection of the next prompt against the limits. Adding the pure
    // plan's full tool schema estimate to the previous server usage double-counts the stable tool
    // prefix and causes premature compaction churn.
    let token_status = super::context_window::projected_context_window_token_status(
        sess.as_ref(),
        turn_context.as_ref(),
        projected_prompt_pressure.total_tokens,
        projected_prompt_pressure.auto_compact_scope_tokens,
    )
    .await;
    if !token_status.token_limit_reached {
        return Ok(PendingInputMaintenance::None);
    }
    // Previous-model maintenance already ran. A restored remote checkpoint with
    // little new history is a poor candidate for another summary. Count the entire
    // new tail (even retained items); do not assume tool results are disposable.
    // Changes in current instructions, tools and limits still contribute to the
    // projected and immutable prepared-request checks, not the old checkpoint.
    if !token_status.full_context_window_limit_reached
        && can_defer_compaction_once(
            true,
            projected_prompt_pressure.total_tokens,
            token_status.full_context_window_limit,
        )
        && let Some(tail_tokens) = remote_checkpoint_tail_below_reserve(sess, pending_body_growth_tokens).await
    {
        tracing::debug!(
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "pending_low_yield_compaction_deferred",
            projected_tokens = projected_prompt_pressure.total_tokens,
            tail_tokens,
            "pending-turn maintenance observation"
        );
        return Ok(PendingInputMaintenance::DeferSoftLimit);
    }
    // This total floor contains only incoming items. For BodyAfterPrefix,
    // retirement may reduce active history below the existing prefill baseline
    // without resetting that baseline. Preserve that possible credit rather
    // than claiming the raw input is an unconditional scoped floor.
    let pending_scope_floor_tokens = match turn_context.config.model_auto_compact_token_limit_scope {
        AutoCompactTokenLimitScope::Total => pending_body_floor_tokens,
        AutoCompactTokenLimitScope::BodyAfterPrefix => pending_body_floor_tokens
            .saturating_sub(
                token_status
                    .auto_compact_window_prefill_tokens
                    .unwrap_or(token_status.active_context_tokens)
                    .max(0),
            )
            .max(0),
    };
    if token_status
        .auto_compact_scope_limit
        .is_some_and(|limit| pending_scope_floor_tokens >= limit)
        || token_status
            .full_context_window_limit
            .is_some_and(|limit| pending_body_floor_tokens >= limit)
    {
        tracing::debug!(
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "incoming_floor_refused",
            incoming_tokens = pending_body_floor_tokens,
            scoped_floor_tokens = pending_scope_floor_tokens,
            scope = ?turn_context.config.model_auto_compact_token_limit_scope,
            soft_limit = ?token_status.auto_compact_scope_limit,
            full_limit = ?token_status.full_context_window_limit,
            "pending-turn maintenance observation"
        );
        return Err(planning_failure_with_timing(
            turn_context,
            "the incoming input alone exceeds its configured token limit; compacting prior history cannot make it fit. Reduce the input or start a new task",
        ));
    }
    if !allow_pending_input_compaction {
        return Err(planning_failure_with_timing(
            turn_context,
            "the prompt still exceeds its configured token limit after compaction; stopping before another model request. Reduce attached context or start a new task",
        ));
    }

    // Pending input and the planned prefix are not in history yet. With no prior
    // items, neither compactor can free space for this projected request.
    if token_status.full_context_window_limit_reached
        && sess.state.lock().await.history.raw_items().is_empty()
    {
        return Err(planning_failure_with_timing(
            turn_context,
            "the projected prompt exceeds the model context window and there is no prior history to compact. Reduce the input or attached context",
        ));
    }

    // Reuse the step context the pending-turn plan was built from. Capturing another one
    // would re-run AGENTS.md discovery and MCP runtime resolution for the same step, and any
    // compaction invalidates this plan and restarts the loop with a fresh capture anyway.
    tracing::debug!(
        turn_id = %turn_context.sub_id,
        thread_id = %sess.thread_id,
        maintenance_event = "pending_pressure_relief_started",
        incoming_tokens = pending_body_floor_tokens,
        scoped_floor_tokens = pending_scope_floor_tokens,
        projected_tokens = projected_prompt_pressure.total_tokens,
        projected_scoped_tokens = projected_prompt_pressure.auto_compact_scope_tokens,
        "pending-turn maintenance observation"
    );
    run_auto_compact(
        sess,
        step_context,
        /*fallback_step_context*/ None,
        selected_skill_invocations,
        client_session,
        /*prefetched_world_state*/ None,
        CompactionReason::ContextLimit,
        CompactionPhase::PreTurn,
        // This trigger is the local projection of the next prompt, not a
        // provider rejection, so free retirement of consumed results is tried
        // first against that same projection.
        ConsumedOutputRetirement::Eligible {
            projected_pressure: Some(projected_prompt_pressure),
        },
        cancellation_token,
    )
    .await?;
    Ok(PendingInputMaintenance::Replan)
}

async fn remote_checkpoint_tail_below_reserve(sess: &Session, pending_tokens: i64) -> Option<i64> {
    if pending_tokens >= FINAL_ANSWER_TOKEN_RESERVE {
        return None;
    }
    let history = sess.state.lock().await.history.clone();
    let mut tokens = pending_tokens;
    for item in history.raw_items().iter().rev() {
        if matches!(item, ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }) {
            return Some(tokens);
        }
        if crate::compact::is_compaction_summary_item(item) {
            return None;
        }
        tokens = tokens.saturating_add(crate::context_manager::estimate_item_token_count(item));
        if tokens >= FINAL_ANSWER_TOKEN_RESERVE {
            return None;
        }
    }
    None
}

/// Returns true only when both turns declare compaction compatibility hashes and they differ.
/// A missing hash does not provide enough information to trigger compaction.
fn comp_hash_changed(previous: Option<&str>, current: Option<&str>) -> bool {
    previous
        .zip(current)
        .is_some_and(|(previous, current)| previous != current)
}

/// Captures the current model's request-scoped state for retrying previous-model compaction.
///
/// Returns `None` when the active authentication does not use the Codex backend, the provider is
/// not OpenAI, or the previous and current model are the same.
async fn capture_current_model_fallback_step_context(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    previous_model: &str,
) -> Option<Arc<StepContext>> {
    let uses_codex_backend = turn_context
        .auth_manager
        .as_deref()
        .is_some_and(codex_login::AuthManager::current_auth_uses_codex_backend);
    if !uses_codex_backend
        || !turn_context.provider.info().is_openai()
        || previous_model == turn_context.model_info.slug
    {
        return None;
    }
    sess.capture_step_context(Arc::clone(turn_context))
        .await
        .ok()
}

/// Runs pre-sampling compaction against the previous model when its compaction compatibility
/// hash changed or when switching to a smaller context-window model.
///
/// Returns `Err(_)` only when compaction was attempted and failed.
async fn maybe_run_previous_model_inline_compact(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    client_session: &mut ModelClientSession,
    completed_model_transition: &mut Option<(PreviousTurnSettings, PreviousTurnSettings)>,
    cancellation_token: &CancellationToken,
) -> CodexResult<bool> {
    let Some(previous_turn_settings) = sess.previous_turn_settings().await else {
        return Ok(false);
    };
    let transition = (
        previous_turn_settings.clone(),
        PreviousTurnSettings {
            model: turn_context.model_info.slug.clone(),
            comp_hash: turn_context.model_info.comp_hash.clone(),
        },
    );
    // The publication owner retries stale plans without publishing new previous
    // turn settings. Remember only successful maintenance for this exact model /
    // hash transition across both inner and outer planning retries.
    if completed_model_transition.as_ref() == Some(&transition) {
        tracing::debug!(
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "model_transition_reused",
            planning_generation = sess.services.planning_generation(),
            "pending-turn maintenance observation"
        );
        return Ok(false);
    }
    let should_compact_for_comp_hash_change = comp_hash_changed(
        previous_turn_settings.comp_hash.as_deref(),
        turn_context.model_info.comp_hash.as_deref(),
    );
    let previous_model = previous_turn_settings.model;
    if !should_compact_for_comp_hash_change && previous_model == turn_context.model_info.slug {
        return Ok(false);
    }
    let previous_model_turn_context = Arc::new(
        turn_context
            .with_model(previous_model.clone(), &sess.services.models_manager)
            .await,
    );

    if should_compact_for_comp_hash_change {
        let step_context = sess
            .capture_step_context(Arc::clone(&previous_model_turn_context))
            .await?;
        let fallback_step_context = capture_current_model_fallback_step_context(
            sess,
            turn_context,
            previous_model.as_str(),
        )
        .await;
        let diagnostic_started = tracing::enabled!(tracing::Level::DEBUG)
            .then(std::time::Instant::now);
        tracing::debug!(
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "model_transition_started",
            reason = "comp_hash_changed",
            "pending-turn maintenance observation"
        );
        run_auto_compact(
            sess,
            step_context,
            fallback_step_context,
            /*selected_skill_invocations*/ &[],
            client_session,
            /*prefetched_world_state*/ None,
            CompactionReason::CompHashChanged,
            CompactionPhase::PreTurn,
            // Compaction here re-establishes compatibility with a changed
            // prompt, not window headroom; retiring outputs cannot do that.
            ConsumedOutputRetirement::Unavailable,
            cancellation_token,
        )
        .await?;
        *completed_model_transition = Some(transition);
        tracing::debug!(
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "model_transition_completed",
            reason = "comp_hash_changed",
            elapsed_us = diagnostic_started.map(|started| started.elapsed().as_micros() as u64),
            "pending-turn maintenance observation"
        );
        return Ok(true);
    }

    let Some(old_context_window) = previous_model_turn_context.model_context_window() else {
        return Ok(false);
    };
    let Some(new_context_window) = turn_context.model_context_window() else {
        return Ok(false);
    };
    let active_context_tokens = sess.get_total_token_usage().await;
    let previous_model_limit_reached = match turn_context
        .config
        .model_auto_compact_token_limit_scope
    {
        AutoCompactTokenLimitScope::Total => {
            let new_auto_compact_limit = turn_context
                .model_info
                .auto_compact_token_limit()
                .unwrap_or(i64::MAX);
            active_context_tokens > new_auto_compact_limit
                || active_context_tokens >= new_context_window
        }
        AutoCompactTokenLimitScope::BodyAfterPrefix => active_context_tokens >= new_context_window,
    };
    let should_run = previous_model_limit_reached
        && previous_model_turn_context.model_info.slug != turn_context.model_info.slug
        && old_context_window > new_context_window;
    if should_run {
        let step_context = sess
            .capture_step_context(Arc::clone(&previous_model_turn_context))
            .await?;
        let fallback_step_context = capture_current_model_fallback_step_context(
            sess,
            turn_context,
            previous_model.as_str(),
        )
        .await;
        let diagnostic_started = tracing::enabled!(tracing::Level::DEBUG)
            .then(std::time::Instant::now);
        tracing::debug!(
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "model_transition_started",
            reason = "model_downshift",
            "pending-turn maintenance observation"
        );
        run_auto_compact(
            sess,
            step_context,
            fallback_step_context,
            /*selected_skill_invocations*/ &[],
            client_session,
            /*prefetched_world_state*/ None,
            CompactionReason::ModelDownshift,
            CompactionPhase::PreTurn,
            // The smaller model needs a summary sized for its own window, which
            // retiring consumed results to pins does not establish.
            ConsumedOutputRetirement::Unavailable,
            cancellation_token,
        )
        .await?;
        *completed_model_transition = Some(transition);
        tracing::debug!(
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "model_transition_completed",
            reason = "model_downshift",
            elapsed_us = diagnostic_started.map(|started| started.elapsed().as_micros() as u64),
            "pending-turn maintenance observation"
        );
        return Ok(true);
    }
    Ok(false)
}

/// Outputs first consumed by the newest generations stay inline as the active
/// working set when consumed results are retired under context pressure.
const CONTEXT_PRESSURE_KEPT_GENERATIONS: usize = 3;
/// After the summary request failed, keep only the newest generation inline.
const FAILED_COMPACTION_KEPT_GENERATIONS: usize = 1;
/// Routine soft-limit retirement must reclaim at least this share of the band
/// between the automatic-compaction limit and its two-thirds target (a
/// twenty-fourth of the limit). In recorded sessions every smaller relief was
/// back at the limit within sixteen requests, usually two, each re-read up to
/// the whole history uncached, and the summary followed regardless.
const ROUTINE_SOFT_RETIREMENT_MIN_RECLAIM_DIVISOR: i64 = 8;

// Demand substantial absolute and relative savings before rewriting an old prefix.
// In particular, switching back may still find the old model's prefix warm.
const MODEL_SWITCH_MIN_CONTEXT_TOKENS: i64 = 65_536;
const MODEL_SWITCH_MIN_SAVED_TOKENS: i64 = 16_384;
const MODEL_SWITCH_MIN_SAVED_DIVISOR: i64 = 5;

/// After required model-transition compaction has had its chance, shorten a
/// large switch request without a summary or borrowed provider response state.
/// Keep the same working set, eligibility, and exact pins as routine retirement.
async fn retire_consumed_tool_outputs_for_model_switch(
    sess: &Session,
    turn_context: &TurnContext,
    cancellation_token: &CancellationToken,
) {
    if cancellation_token.is_cancelled()
        || !turn_context.provider.info().is_openai()
        || sess
            .previous_turn_settings()
            .await
            .is_none_or(|previous| previous.model == turn_context.model_info.slug)
    {
        return;
    }
    let history = sess.clone_history().await;
    let modalities = &turn_context.model_info.input_modalities;
    let instructions = turn_context.base_instructions.as_ref();
    let Some(before) = history.estimate_token_count(modalities, instructions) else {
        return;
    };
    if before < MODEL_SWITCH_MIN_CONTEXT_TOKENS {
        return;
    }
    let (call_ids, _, decisions) = history.pressure_retirement_decision(
        CONTEXT_PRESSURE_KEPT_GENERATIONS,
        /*target_tokens*/ u64::MAX,
    );
    if call_ids.is_empty() {
        return;
    }
    let mut observation = RetirementAttemptObservation::new(
        sess,
        turn_context,
        "model_switch",
        /*projected*/ false,
        CONTEXT_PRESSURE_KEPT_GENERATIONS,
    );
    observation.output_decisions = decisions;
    observation.selected_outputs = call_ids.len();
    observation.supporting_state = serde_json::json!({ "estimated_context_before": before });
    let checkpoint = crate::tool_history::pressure_retirement_checkpoint(
        &call_ids,
        crate::tool_history::PressureRetirementTrigger::ModelSwitch,
        observation.checkpoint_evidence(),
    );
    let mut projected = history;
    projected.record_items(
        std::iter::once(&checkpoint),
        turn_context.model_info.truncation_policy.into(),
    );
    let Some(after) = projected.estimate_token_count(modalities, instructions) else {
        observation.outcome = "estimate_unavailable";
        return;
    };
    let saved = before.saturating_sub(after);
    observation.estimate_available = true;
    observation.estimated_saved_tokens = saved;
    if saved < MODEL_SWITCH_MIN_SAVED_TOKENS
        || saved.saturating_mul(MODEL_SWITCH_MIN_SAVED_DIVISOR) < before
    {
        observation.outcome = "insufficient_reclaim";
        return;
    }
    let calibrated_saved = sess
        .calibrated_prompt_tokens(turn_context, before)
        .await
        .saturating_sub(sess.calibrated_prompt_tokens(turn_context, after).await);
    if cancellation_token.is_cancelled() {
        return;
    }
    if let Err(error) = sess
        .record_conversation_items(turn_context, &[checkpoint])
        .await
    {
        warn!(%error, "model-switch retirement was not recorded; leaving history unchanged");
        observation.outcome = "publication_failed";
        return;
    }
    sess.state.lock().await.proactive_retirement_rent_by_call.clear();
    sess.discount_retired_context_tokens(calibrated_saved).await;
    sess.send_token_count_event(turn_context).await;
    observation.published = true;
    observation.outcome = "retired";
}

/// Steady-state ceiling for proactive retirement, as a fraction of the
/// automatic-compaction limit.
///
/// `retire_consumed_tool_outputs_for_context_pressure` already retires down to
/// `limit * 2 / 3` once the limit is reached, so reusing that same fraction
/// here changes only *when* retirement runs, never which outputs qualify.
const PROACTIVE_RETIREMENT_TARGET_NUMERATOR: i64 = 2;
const PROACTIVE_RETIREMENT_TARGET_DENOMINATOR: i64 = 3;

/// Price of a cached input token as a fraction of an uncached one. OpenAI's
/// published API pricing bills cached input for the GPT-5 family at a tenth of
/// the uncached rate; the harness has no pricing for the model in use.
///
/// A model with a higher ratio would justify retiring somewhat earlier than
/// this assumes; the automatic-compaction limit still retires regardless.
const CACHED_INPUT_COST_NUMERATOR: u128 = 1;
const CACHED_INPUT_COST_DENOMINATOR: u128 = 10;

/// Retires consumed tool results above the steady-state ceiling once
/// re-sending them has cost more than the cache miss retiring them causes,
/// instead of waiting for the automatic-compaction limit.
///
/// This is the same exact, recoverable retirement the compaction path already
/// performs: `read_tool_output` still returns the original bytes for every
/// retired output, and no output is retired here that the limit-triggered
/// path would have kept. Only the trigger point differs.
///
/// Retirement replaces the oldest consumed outputs with pins, so the next
/// prompt diverges from every earlier one near the start of history. Recorded
/// sessions show the provider then reuses only the fixed prompt prefix: the
/// whole remaining history is re-read uncached, which costs `(1 - c)` per
/// token more than reading it from cache, where `c` is the cached price ratio.
/// Keeping the outputs instead costs `c` per retirable token on every request
/// that re-sends them. Each check charges the request that just completed for
/// what it re-sent, and retirement runs once those charges pay for the re-read:
/// the break-even rule for a rent-or-buy decision. With steady growth it
/// retires batches of about `sqrt(2 * (1 - c) * rewritten * growth / c)`
/// tokens, so a session that would otherwise rewrite its whole history for a
/// small saving every few requests leaves retirement to the limit instead.
///
/// Returns true when retirement ran, so the caller can refresh the token
/// status it based later decisions on.
async fn retire_consumed_tool_outputs_before_limit(
    sess: &Session,
    turn_context: &TurnContext,
    delivered: Option<&[ResponseItem]>,
) -> bool {
    let mut observation = RetirementAttemptObservation::new(
        sess,
        turn_context,
        "proactive",
        false,
        CONTEXT_PRESSURE_KEPT_GENERATIONS,
    );
    let status = super::context_window::context_window_token_status(sess, turn_context).await;
    observation.observe_status(&status, status.active_context_tokens);
    // Only the soft automatic-compaction scope defines a steady state. Without
    // it there is no limit to stay below, and the limit-triggered path remains
    // the only owner of retirement.
    let Some(limit) = status.auto_compact_scope_limit.filter(|limit| *limit > 0) else {
        observation.outcome = "no_limit";
        return false;
    };
    let target = limit.saturating_mul(PROACTIVE_RETIREMENT_TARGET_NUMERATOR)
        / PROACTIVE_RETIREMENT_TARGET_DENOMINATOR;
    let excess =
        u64::try_from(status.auto_compact_scope_tokens.saturating_sub(target)).unwrap_or(0);
    let (call_ids, saved, history) = {
        let mut state = sess.state.lock().await;
        let (call_ids, saved, decisions) = if excess == 0 {
            (Vec::new(), 0, serde_json::Value::Null)
        } else {
            state
                .history
                .pressure_retirement_decision(CONTEXT_PRESSURE_KEPT_GENERATIONS, excess)
        };
        observation.output_decisions = decisions;
        if call_ids.is_empty() || saved == 0 {
            // No request is re-sending retirable outputs, so no charge accrues.
            state.proactive_retirement_rent_by_call.clear();
            observation.outcome = if excess == 0 {
                "below_target"
            } else {
                "no_eligible_outputs"
            };
            return false;
        }
        (call_ids, saved, state.history.clone())
    };
    let Some(delivered) = delivered else {
        observation.outcome = "logical_prompt_unavailable";
        return false;
    };
    let charged = history
        .tool_history_state_ref()
        .pressure_retirement_rent(&call_ids, history.raw_items(), delivered);
    let charged_this_request = charged.values().copied().fold(0_u64, u64::saturating_add);
    let carried = {
        let mut state = sess.state.lock().await;
        let rent = &mut state.proactive_retirement_rent_by_call;
        let selected: HashSet<&str> = call_ids.iter().map(String::as_str).collect();
        // A changed selection cannot spend rent accrued by outputs it keeps.
        rent.retain(|id, _| selected.contains(id.as_str()));
        for (id, amount) in charged {
            let existing = rent.entry(id.to_owned()).or_default();
            *existing = existing.saturating_add(amount);
        }
        rent.values().copied().fold(0_u64, u64::saturating_add)
    };
    observation.selected_outputs = call_ids.len();
    observation.estimate_available = true;
    observation.estimated_saved_tokens = i64::try_from(saved).unwrap_or(i64::MAX);
    // Instructions and tool schemas stay cached across the rewrite; the clone
    // shares item storage, so estimating outside the lock copies nothing.
    let Some(history_tokens) = history.estimate_prepared_token_count_with_base_instructions(
        &turn_context.model_info.input_modalities,
        &BaseInstructions {
            text: String::new(),
        },
    ) else {
        observation.outcome = "estimate_unavailable";
        return false;
    };
    let rewritten = u64::try_from(history_tokens)
        .unwrap_or(0)
        .saturating_sub(saved);
    observation.supporting_state = serde_json::json!({
        "target_tokens":target, "excess_tokens":excess,
        "carried_tokens":carried, "rewritten_tokens":rewritten,
        "charged_this_request_tokens":charged_this_request,
        "cached_cost_numerator":CACHED_INPUT_COST_NUMERATOR,
        "cached_cost_denominator":CACHED_INPUT_COST_DENOMINATOR,
    });
    let rent_covers_rewrite = |rent: u64, suffix: u64| {
        u128::from(rent) * CACHED_INPUT_COST_NUMERATOR
            >= u128::from(suffix) * (CACHED_INPUT_COST_DENOMINATOR - CACHED_INPUT_COST_NUMERATOR)
    };
    if !rent_covers_rewrite(carried, rewritten) {
        trace!(
            carried_tokens = carried,
            estimated_saved_tokens = saved,
            rewritten_tokens = rewritten,
            "deferring proactive context retirement until re-sending the outputs costs more than the cache miss"
        );
        observation.outcome = "not_cost_effective";
        return false;
    }
    // Only try a later cut once the default batch is ready to publish.
    // Compare the pin projections: evicted arguments and reasoning retirement
    // can move the first divergent item earlier than the first replaced result.
    let (ids, estimate, decisions) = history.pressure_retirement_later_cut(
        CONTEXT_PRESSURE_KEPT_GENERATIONS, excess, &call_ids[0], call_ids.len(),
    );
    let (call_ids, saved) = if estimate >= excess && ids.len() <= call_ids.len() {
        let project = |ids: &[String]| {
            let mut projected = history.clone();
            let checkpoint = crate::tool_history::pressure_retirement_checkpoint(
                ids,
                crate::tool_history::PressureRetirementTrigger::Proactive,
                serde_json::Value::Null,
            );
            projected.record_items(
                std::iter::once(&checkpoint),
                turn_context.model_info.truncation_policy.into(),
            );
            projected
        };
        let modalities = &turn_context.model_info.input_modalities;
        let (baseline_prefix, baseline_tokens, baseline_suffix) =
            history.retirement_sampling_rewrite(&project(&call_ids), modalities);
        let (later_prefix, later_tokens, later_suffix) =
            history.retirement_sampling_rewrite(&project(&ids), modalities);
        // A later cut cannot spend rent paid by the output it leaves inline.
        let later_carried = {
            let state = sess.state.lock().await;
            ids.iter()
                .filter_map(|id| state.proactive_retirement_rent_by_call.get(id))
                .copied()
                .fold(0_u64, u64::saturating_add)
        };
        if later_prefix > baseline_prefix
            && later_tokens <= baseline_tokens
            && later_suffix < baseline_suffix
            && rent_covers_rewrite(later_carried, later_suffix)
        {
            observation.output_decisions = decisions;
            observation.selected_outputs = ids.len();
            let saved = saved.min(estimate);
            observation.estimated_saved_tokens = i64::try_from(saved).unwrap_or(i64::MAX);
            observation.supporting_state["later_cut"] = serde_json::json!({
                "baseline_shared_prefix_items":baseline_prefix,
                "shared_prefix_items":later_prefix,
                "baseline_prompt_tokens_estimate":baseline_tokens,
                "prompt_tokens_estimate":later_tokens,
                "carried_tokens":later_carried,
                "rewritten_tokens_estimate":later_suffix,
            });
            (ids, saved)
        } else {
            (call_ids, saved)
        }
    } else {
        (call_ids, saved)
    };
    drop(history);
    let checkpoint = crate::tool_history::pressure_retirement_checkpoint(
        &call_ids,
        crate::tool_history::PressureRetirementTrigger::Proactive,
        observation.checkpoint_evidence(),
    );
    if let Err(error) = sess
        .record_conversation_items(turn_context, &[checkpoint])
        .await
    {
        // The limit-triggered path still owns this history later.
        warn!(%error, "proactive context retirement was not recorded; leaving history unchanged");
        observation.outcome = "publication_failed";
        return false;
    }
    sess.state.lock().await.proactive_retirement_rent_by_call.clear();
    observation.published = true;
    let saved_tokens = i64::try_from(saved).unwrap_or(i64::MAX);
    sess.discount_retired_context_tokens(saved_tokens).await;
    sess.send_token_count_event(turn_context).await;
    info!(
        retired_outputs = call_ids.len(),
        estimated_saved_tokens = saved_tokens,
        carried_tokens = carried,
        rewritten_tokens = rewritten,
        auto_compact_scope_tokens = status.auto_compact_scope_tokens,
        target,
        "retired consumed tool outputs before reaching the compaction limit"
    );
    observation.outcome = "retired";
    true
}

/// Whether a compaction may first retire consumed tool results to their
/// recovery pins, which costs no model request.
#[derive(Clone, Copy, Debug)]
enum ConsumedOutputRetirement {
    /// Retirement cannot establish that the next prompt fits. After a provider
    /// overflow the local estimate already failed, so only a real summary can
    /// be trusted to shrink the prompt.
    Unavailable,
    /// The caller triggered on a local estimate, so retirement is evaluated
    /// against that same estimate. `projected_pressure` carries the next
    /// prompt's absolute projection when the trigger used one; `None` means the
    /// caller triggered on live usage.
    Eligible {
        projected_pressure: Option<ProjectedPromptPressure>,
    },
}

/// How `run_auto_compact` brought the context back under its limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContextPressureRelief {
    /// Retired consumed results to exact recovery pins at the usual kept
    /// generations: the operation proactive retirement performs before the
    /// limit, which a spawned agent's compaction budget does not count.
    RoutineRetirement,
    /// Retired past the kept generations after a summary failed. This spends
    /// the worker's context budget but does not apply a summary or replacement.
    FallbackRetirement,
    /// Summarized or replaced history.
    Compaction,
}

impl ContextPressureRelief {
    fn counts_as_context_pressure_event(self) -> bool {
        self != Self::RoutineRetirement
    }
}

/// Content-free observations attached to existing turn timing; no new queues or policy.
/// Drop also records cancellation without calling an abandoned attempt a success.
struct RetirementAttemptObservation<'a> {
    timing: &'a codex_turn_timing::turn_timing::TurnTimingState,
    event_id: String,
    output_decisions: serde_json::Value,
    supporting_state: serde_json::Value,
    published: bool,
    thread_id: &'a codex_protocol::ThreadId,
    turn_id: &'a str,
    started: std::time::Instant,
    trigger: &'static str,
    outcome: &'static str,
    projected: bool,
    kept_generations: usize,
    limits_observed: bool,
    pressure_tokens: i64,
    scope_tokens: i64,
    scope_limit: Option<i64>,
    full_limit: Option<i64>,
    selected_outputs: usize,
    estimate_available: bool,
    estimated_saved_tokens: i64,
}

impl<'a> RetirementAttemptObservation<'a> {
    fn new(
        sess: &'a Session,
        turn: &'a TurnContext,
        trigger: &'static str,
        projected: bool,
        kept_generations: usize,
    ) -> Self {
        Self {
            timing: &turn.turn_timing_state,
            event_id: format!("retirement:{}:{}", turn.sub_id, uuid::Uuid::new_v4()),
            output_decisions: serde_json::Value::Null,
            supporting_state: serde_json::Value::Null,
            published: false,
            thread_id: &sess.thread_id,
            turn_id: &turn.sub_id,
            started: std::time::Instant::now(),
            trigger,
            outcome: "cancelled_or_abandoned",
            projected,
            kept_generations,
            limits_observed: false,
            pressure_tokens: 0,
            scope_tokens: 0,
            scope_limit: None,
            full_limit: None,
            selected_outputs: 0,
            estimate_available: false,
            estimated_saved_tokens: 0,
        }
    }

    fn observe_status(
        &mut self,
        status: &super::context_window::ContextWindowTokenStatus,
        pressure: i64,
    ) {
        self.limits_observed = true;
        self.pressure_tokens = pressure;
        self.scope_tokens = status.auto_compact_scope_tokens;
        self.scope_limit = status.auto_compact_scope_limit;
        self.full_limit = status.full_context_window_limit;
    }

    fn checkpoint_evidence(&self) -> serde_json::Value {
        let outputs = self.output_decisions["rows"].as_array().into_iter().flatten()
            .filter(|row| row["reason"] == "selected").collect::<Vec<_>>();
        serde_json::json!({
            "version":1, "event_id":self.event_id,
            "trigger":self.trigger, "kept_generations":self.kept_generations,
            "pressure_tokens":self.limits_observed.then_some(self.pressure_tokens),
            "scope_tokens":self.limits_observed.then_some(self.scope_tokens),
            "scope_limit":self.scope_limit, "full_limit":self.full_limit,
            "supporting_state":self.supporting_state,
            "selected_outputs_complete":outputs.len() == self.selected_outputs,
            "outputs":outputs,
            "semantic_necessity":"unknown; retirement is recoverability, not task completion",
        })
    }
}

impl Drop for RetirementAttemptObservation<'_> {
    fn drop(&mut self) {
        self.timing.record_context_retirement(&self.event_id, self.started, serde_json::json!({
            "thread_id":self.thread_id, "turn_id":self.turn_id,
            "trigger":self.trigger, "outcome":self.outcome, "published":self.published,
            "projected":self.projected, "kept_generations":self.kept_generations,
            "limits_observed":self.limits_observed, "pressure_tokens":self.pressure_tokens,
            "scope_tokens":self.scope_tokens, "scope_limit":self.scope_limit,
            "full_limit":self.full_limit, "selected_outputs":self.selected_outputs,
            "estimated_saved_tokens":self.estimate_available.then_some(self.estimated_saved_tokens),
            "outputs":self.output_decisions,
            "supporting_state":self.supporting_state,
        }));
        tracing::debug!(
            event.name = "codex.context_retirement.attempt_finished",
            retirement_event_id = self.event_id.as_str(),
            thread_id = %self.thread_id,
            turn_id = self.turn_id,
            trigger = self.trigger,
            outcome = self.outcome,
            projected = self.projected,
            kept_generations = self.kept_generations,
            limits_observed = self.limits_observed,
            pressure_tokens = self.pressure_tokens,
            scope_tokens = self.scope_tokens,
            scope_limit_known = self.scope_limit.is_some(),
            scope_limit = self.scope_limit.unwrap_or(0),
            full_limit_known = self.full_limit.is_some(),
            full_limit = self.full_limit.unwrap_or(0),
            selected_outputs = self.selected_outputs,
            estimate_available = self.estimate_available,
            estimated_saved_tokens = self.estimated_saved_tokens,
            elapsed_us = u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX),
            "context retirement attempt settled; token savings are estimates, not latency savings"
        );
    }
}

/// Retires consumed tool results to their recovery pins; read_tool_output
/// still recovers their exact bytes. Returns true when that alone brings the
/// context under both its automatic-compaction and physical window limits,
/// so the LLM summary is unnecessary. An insufficient candidate, including
/// routine soft relief below `ROUTINE_SOFT_RETIREMENT_MIN_RECLAIM_DIVISOR`'s
/// floor, is left for summarization; if new history arrives during
/// publication, valid pins remain and compaction follows.
///
/// `projected_pressure` is the next prompt's absolute projection when the
/// caller triggered on it instead of on live usage. Retirement must clear the
/// same pressure its caller measured: a pre-turn caller that triggered on the
/// projected prompt would otherwise discount only live usage, report that the
/// prompt fits, and send an overflowing request whose retry is a hard planning
/// failure.
async fn retire_consumed_tool_outputs_for_context_pressure(
    sess: &Session,
    turn_context: &TurnContext,
    kept_generations: usize,
    projected_pressure: Option<ProjectedPromptPressure>,
) -> bool {
    let mut observation = RetirementAttemptObservation::new(
        sess,
        turn_context,
        "context_limit",
        projected_pressure.is_some(),
        kept_generations,
    );
    let status = match projected_pressure {
        Some(pressure) => {
            super::context_window::projected_context_window_token_status(
                sess,
                turn_context,
                pressure.total_tokens,
                pressure.auto_compact_scope_tokens,
            )
            .await
        }
        None => super::context_window::context_window_token_status(sess, turn_context).await,
    };
    let pressure_tokens = projected_pressure.map_or(status.active_context_tokens, |pressure| {
        pressure.total_tokens
    });
    observation.observe_status(&status, pressure_tokens);
    let Some(limit) = status.auto_compact_scope_limit.filter(|limit| *limit > 0) else {
        observation.outcome = "no_limit";
        return false;
    };
    // Aim well below the soft limit, but also select enough to put the same
    // live or projected total strictly below the physical window.
    let target = limit.saturating_mul(2) / 3;
    let soft_reclaim = u64::try_from(status.auto_compact_scope_tokens.saturating_sub(target))
        .unwrap_or(0);
    let hard_reclaim = status
        .full_context_window_limit
        .filter(|full| pressure_tokens >= *full)
        .map_or(0, |full| pressure_tokens.abs_diff(full).saturating_add(1));
    let excess = soft_reclaim.max(hard_reclaim);
    if excess == 0 {
        observation.outcome = "below_target";
        return false;
    }
    // Pins rewrite the prompt behind the provider's cached prefix, so the next
    // request re-reads the remaining history uncached. Routine soft relief
    // that only dips under the limit returns to it within a few requests and
    // repeats that rewrite until the summary runs anyway. Physical-window
    // relief and recovery after a failed summary keep any fitting reclaim.
    let minimum_reclaim = if hard_reclaim == 0 && kept_generations == CONTEXT_PRESSURE_KEPT_GENERATIONS {
        limit.saturating_sub(target) / ROUTINE_SOFT_RETIREMENT_MIN_RECLAIM_DIVISOR
    } else {
        0
    };
    let candidate = sess.clone_history().await;
    let (mut call_ids, _, decisions) = candidate.pressure_retirement_decision(kept_generations, excess);
    observation.output_decisions = decisions;
    observation.selected_outputs = call_ids.len();
    if call_ids.is_empty() {
        observation.outcome = "no_eligible_outputs";
        return false;
    }
    observation.supporting_state = serde_json::json!({"target_tokens":target, "excess_tokens":excess});
    let checkpoint_for = |ids: &[String], obs: &RetirementAttemptObservation<'_>| {
        crate::tool_history::pressure_retirement_checkpoint(
            ids,
            crate::tool_history::PressureRetirementTrigger::ContextLimit,
            obs.checkpoint_evidence(),
        )
    };
    let mut checkpoint = checkpoint_for(&call_ids, &observation);
    let modalities = &turn_context.model_info.input_modalities;
    let instructions = turn_context.base_instructions.as_ref();
    let Some(before) = candidate.estimate_token_count(modalities, instructions) else {
        observation.outcome = "estimate_unavailable";
        return false;
    };
    let prepare = |checkpoint: &ResponseItem| {
        let mut rewritten = candidate.clone();
        rewritten.record_items(
            std::iter::once(checkpoint),
            turn_context.model_info.truncation_policy.into(),
        );
        let tokens = rewritten.estimate_token_count(modalities, instructions)?;
        Some((rewritten, tokens))
    };
    let Some((baseline_rewrite, after)) = prepare(&checkpoint) else {
        observation.outcome = "estimate_unavailable";
        return false;
    };
    // Score the actual pin-and-checkpoint projection with the existing
    // calibrated estimator and both of the triggering pressure limits.
    let calibrated_before = sess.calibrated_prompt_tokens(turn_context, before).await;
    let mut saved = calibrated_before
        .saturating_sub(sess.calibrated_prompt_tokens(turn_context, after).await);
    observation.estimate_available = true;
    observation.estimated_saved_tokens = saved;
    let fits = |saved: i64| {
        saved > 0 && saved >= minimum_reclaim
            && status.auto_compact_scope_tokens.saturating_sub(saved) < limit
            && status.full_context_window_limit
                .is_none_or(|full| pressure_tokens.saturating_sub(saved) < full)
    };
    if !fits(saved) {
        // Published checkpoints keep their existing evidence; only a refused
        // attempt records the floor it was measured against.
        if minimum_reclaim > 0 {
            observation.supporting_state["minimum_reclaim_tokens"] = minimum_reclaim.into();
        }
        observation.outcome = "insufficient_reclaim";
        return false;
    }
    // Try one later cut only for live routine soft relief. Both limit scopes
    // use the same absolute reclaim; body scope additionally needs an established
    // prefill. Hard relief, projected admission and failure recovery keep the
    // original selection.
    let scope_has_baseline = match turn_context.config.model_auto_compact_token_limit_scope {
        AutoCompactTokenLimitScope::Total => true,
        AutoCompactTokenLimitScope::BodyAfterPrefix => {
            status.auto_compact_window_prefill_tokens.is_some()
        }
    };
    if projected_pressure.is_none()
        && hard_reclaim == 0
        && kept_generations == CONTEXT_PRESSURE_KEPT_GENERATIONS
        && scope_has_baseline
    {
        let (ids, estimate, decisions) = candidate.pressure_retirement_later_cut(
            kept_generations, excess, &call_ids[0], call_ids.len(),
        );
        if !ids.is_empty() && ids.len() <= call_ids.len() && estimate >= excess {
            let baseline_decisions = std::mem::replace(&mut observation.output_decisions, decisions);
            observation.selected_outputs = ids.len();
            let trial = checkpoint_for(&ids, &observation);
            let mut preferred = false;
            if let Some((rewritten, after_trial)) = prepare(&trial) {
                let trial_saved = calibrated_before.saturating_sub(
                    sess.calibrated_prompt_tokens(turn_context, after_trial).await,
                );
                // A later item boundary alone says nothing about the cost of
                // the remaining suffix. Keep the target headroom (or the
                // baseline's reclaim if already below target) as well.
                if fits(trial_saved) && trial_saved >= saved.min(soft_reclaim as i64) {
                    let (baseline_prefix, _, baseline_suffix) =
                        candidate.retirement_sampling_rewrite(&baseline_rewrite, modalities);
                    let (trial_prefix, _, trial_suffix) =
                        candidate.retirement_sampling_rewrite(&rewritten, modalities);
                    if trial_prefix > baseline_prefix && trial_suffix < baseline_suffix {
                        observation.supporting_state["later_cut"] = serde_json::json!({
                            "baseline_shared_prefix_items": baseline_prefix,
                            "shared_prefix_items": trial_prefix,
                            "baseline_rewritten_tokens_estimate": baseline_suffix,
                            "rewritten_tokens_estimate": trial_suffix,
                        });
                        call_ids = ids;
                        saved = trial_saved;
                        observation.estimated_saved_tokens = saved;
                        checkpoint = checkpoint_for(&call_ids, &observation);
                        preferred = true;
                    }
                }
            }
            if !preferred {
                observation.output_decisions = baseline_decisions;
                observation.selected_outputs = call_ids.len();
            }
        }
    }
    // The chosen checkpoint is owned; release the original snapshot before appending it.
    drop(candidate);
    if let Err(error) = sess
        .record_conversation_items(turn_context, &[checkpoint])
        .await
    {
        warn!(%error, "context-pressure retirement was not recorded; compacting instead");
        observation.outcome = "publication_failed";
        return false;
    }
    // The rewrite starts a new prefix, so proactive carrying restarts too.
    observation.published = true;
    sess.state.lock().await.proactive_retirement_rent_by_call.clear();
    sess.discount_retired_context_tokens(saved).await;
    sess.send_token_count_event(turn_context).await;
    // Publication can admit new history while persistence is awaited. Do not
    // spend the caller's one relief opportunity on an overflowing committed
    // projection. The existing compactor can use these exact pins as-is.
    let Some(committed) = sess
        .clone_history()
        .await
        .estimate_token_count(&turn_context.model_info.input_modalities, turn_context.base_instructions.as_ref())
    else {
        observation.outcome = "committed_estimate_unavailable";
        return false;
    };
    let committed_saved = sess
        .calibrated_prompt_tokens(turn_context, before)
        .await
        .saturating_sub(sess.calibrated_prompt_tokens(turn_context, committed).await);
    if status
        .auto_compact_scope_tokens
        .saturating_sub(committed_saved)
        >= limit
        || status
            .full_context_window_limit
            .is_some_and(|full| pressure_tokens.saturating_sub(committed_saved) >= full)
    {
        observation.outcome = "committed_pressure_exceeded";
        return false;
    }
    info!(
        retired_outputs = call_ids.len(),
        estimated_saved_tokens = saved,
        "retired consumed tool outputs instead of compacting"
    );
    observation.outcome = "retired";
    true
}

/// Describes a compaction failure the turn recovers from. The overflow error's
/// own text tells the user to start a new thread, which is wrong while local
/// compaction or exact retirement continues the turn.
fn recovered_compaction_failure(error: &CodexErr) -> String {
    match error {
        CodexErr::ContextWindowExceeded => {
            "the compaction input exceeds the model's context window".to_string()
        }
        error => error.to_string().trim_end_matches('.').to_string(),
    }
}

/// A failed local-only summary gets the exact retirement a failed remote
/// summary already gets: only the newest generation stays inline, and the
/// turn continues only when that alone clears the pressure its caller measured.
async fn retire_after_failed_local_compaction(
    sess: &Session,
    turn_context: &TurnContext,
    retire_consumed_outputs: ConsumedOutputRetirement,
    local_error: CodexErr,
) -> CodexResult<ContextPressureRelief> {
    let ConsumedOutputRetirement::Eligible { projected_pressure } = retire_consumed_outputs else {
        return Err(local_error);
    };
    if matches!(local_error, CodexErr::Interrupted | CodexErr::TurnAborted)
        || crate::responses_retry::is_retry_wait_budget_exhausted(&local_error)
        || !retire_consumed_tool_outputs_for_context_pressure(
            sess,
            turn_context,
            FAILED_COMPACTION_KEPT_GENERATIONS,
            projected_pressure,
        )
        .await
    {
        return Err(local_error);
    }
    sess.send_event(
        turn_context,
        EventMsg::Warning(WarningEvent {
            message: format!(
                "Local compaction failed: {}. Retired consumed tool results to recovery pins instead; the turn continues.",
                recovered_compaction_failure(&local_error)
            ),
        }),
    )
    .await;
    Ok(ContextPressureRelief::FallbackRetirement)
}

#[instrument(
    level = "trace",
    skip_all,
    fields(reason = ?reason, phase = ?phase)
)]
#[allow(clippy::too_many_arguments)]
fn run_auto_compact<'a>(
    sess: &'a Arc<Session>,
    step_context: Arc<StepContext>,
    fallback_step_context: Option<Arc<StepContext>>,
    selected_skill_invocations: &'a [SkillInvocation],
    client_session: &'a mut ModelClientSession,
    prefetched_world_state: Option<Arc<WorldState>>,
    reason: CompactionReason,
    phase: CompactionPhase,
    retire_consumed_outputs: ConsumedOutputRetirement,
    cancellation_token: &'a CancellationToken,
) -> BoxFuture<'a, CodexResult<ContextPressureRelief>> {
    // Bound the compaction future at the shared dispatch boundary. Otherwise
    // each pre-sampling/planning frame embeds every compaction implementation.
    Box::pin(async move {
        let turn_context = &step_context.turn;
        let budget_turn_context = Arc::clone(turn_context);
        // Each caller reports a returned failure once, at its terminal boundary.
        // Emit no Error event here: a remote failure may still be recovered
        // below, and inner paths report only some failures inline.
        // Consumed results already have exact recovery pins. Retiring them
        // costs no model request; summarize only when that cannot bring the
        // window under its limit.
        if let ConsumedOutputRetirement::Eligible { projected_pressure } = retire_consumed_outputs
            && retire_consumed_tool_outputs_for_context_pressure(
                sess,
                turn_context,
                CONTEXT_PRESSURE_KEPT_GENERATIONS,
                projected_pressure,
            )
            .await
        {
            return Ok(ContextPressureRelief::RoutineRetirement);
        }
        tracing::debug!(
            event.name = "codex.context_retirement.compaction_fallback",
            thread_id = %sess.thread_id,
            turn_id = %turn_context.sub_id,
            reason = ?reason,
            phase = ?phase,
            retirement_eligible = matches!(retire_consumed_outputs, ConsumedOutputRetirement::Eligible { .. }),
            "retirement did not clear pressure or was unavailable; invoking compaction"
        );
        // Automatic compaction restores initial context. Reuse a snapshot already
        // captured by the caller, or capture one before dispatching compaction.
        let world_state = match prefetched_world_state {
            Some(world_state) => world_state,
            None => Arc::new(sess.build_world_state_for_step(step_context.as_ref()).await),
        };
        let initial_context_injection = InitialContextInjection::AtStart(world_state);
        let remote_compaction = should_use_remote_compact_task(
            turn_context.provider.info(),
            turn_context.config.compact_prompt.as_deref(),
        );
        let mut compact_locally = !remote_compaction;
        let mut recovery_wait = ResponsesRecoveryWait::default();
        if remote_compaction {
            emit_compact_metric(
                &sess.services.session_telemetry,
                "remote_v2",
                /*manual*/ false,
            );
            let remote_result = run_inline_remote_auto_compact_task_v2(
                Arc::clone(sess),
                Arc::clone(&step_context),
                fallback_step_context.clone(),
                selected_skill_invocations,
                client_session,
                initial_context_injection.clone(),
                reason,
                phase,
                /*emit_error_event*/ false,
                &mut recovery_wait,
                cancellation_token,
            )
            .await;
            if let Err(remote_error) = remote_result {
                if matches!(remote_error, CodexErr::TurnAborted)
                    || crate::responses_retry::is_retry_wait_budget_exhausted(&remote_error)
                {
                    return Err(remote_error);
                }
                // A failed summary must not end a long turn: exact retirement
                // or a streamed local summary can still continue it.
                if let ConsumedOutputRetirement::Eligible { projected_pressure } =
                    retire_consumed_outputs
                    && retire_consumed_tool_outputs_for_context_pressure(
                        sess,
                        turn_context,
                        FAILED_COMPACTION_KEPT_GENERATIONS,
                        projected_pressure,
                    )
                    .await
                {
                    sess.send_event(
                        turn_context,
                        EventMsg::Warning(WarningEvent {
                            message: format!(
                                "Remote compaction failed: {}. Retired consumed tool results to recovery pins instead; the turn continues.",
                                recovered_compaction_failure(&remote_error)
                            ),
                        }),
                    )
                    .await;
                    return Ok(ContextPressureRelief::FallbackRetirement);
                }
                if !crate::compact_model_fallback::should_retry_with_local_compaction(&remote_error)
                {
                    return Err(remote_error);
                }
                crate::responses_retry::wait_for_response_retry_after(
                    &remote_error,
                    sess.as_ref(),
                    turn_context.as_ref(),
                    &mut recovery_wait,
                    cancellation_token,
                )
                .await?;
                sess.send_event(
                    turn_context,
                    EventMsg::Warning(WarningEvent {
                        message: format!(
                            "Remote compaction failed: {}. Compacting locally instead.",
                            recovered_compaction_failure(&remote_error)
                        ),
                    }),
                )
                .await;
                compact_locally = true;
            }
        }
        if compact_locally {
            emit_compact_metric(
                &sess.services.session_telemetry,
                "local",
                /*manual*/ false,
            );
            let previous_model = turn_context.model_info.slug.as_str();
            let initial_attempt = run_inline_auto_compact_task(
                Arc::clone(sess),
                Arc::clone(turn_context),
                InlineAutoCompactReuse {
                    // Reuse the turn transport, matching the remote-compaction path above.
                    client_session,
                    selected_skill_invocations,
                    prefetched_workspace_identity: None,
                },
                initial_context_injection.clone(),
                reason,
                phase,
                /*emit_error_event*/ false,
                /*run_pre_compact_hook*/ !remote_compaction,
                &mut recovery_wait,
                cancellation_token,
            )
            .await;

            match initial_attempt {
                Ok(()) => {}
                Err(previous_error) => {
                    let Some(fallback_step_context) = fallback_step_context else {
                        // A remote failure already tried this retirement above.
                        if remote_compaction {
                            return Err(previous_error);
                        }
                        return retire_after_failed_local_compaction(
                            sess,
                            turn_context,
                            retire_consumed_outputs,
                            previous_error,
                        )
                        .await;
                    };
                    if !should_retry_with_current_model(&previous_error) {
                        return Err(previous_error);
                    }
                    crate::responses_retry::wait_for_response_retry_after(
                        &previous_error,
                        sess.as_ref(),
                        turn_context.as_ref(),
                        &mut recovery_wait,
                        cancellation_token,
                    )
                    .await?;

                    let fallback_turn_context = &fallback_step_context.turn;
                    let fallback_result = run_inline_auto_compact_task(
                        Arc::clone(sess),
                        Arc::clone(fallback_turn_context),
                        InlineAutoCompactReuse {
                            client_session,
                            selected_skill_invocations,
                            prefetched_workspace_identity: None,
                        },
                        initial_context_injection,
                        reason,
                        phase,
                        /*emit_error_event*/ false,
                        /*run_pre_compact_hook*/ false,
                        &mut recovery_wait,
                        cancellation_token,
                    )
                    .await;
                    record_model_fallback(
                        &sess.services.session_telemetry,
                        previous_model,
                        fallback_turn_context.model_info.slug.as_str(),
                        reason,
                        CompactionImplementation::Responses,
                        fallback_result.as_ref().err(),
                    );
                    if let Err(fallback_error) = &fallback_result {
                        sess.send_event(
                            fallback_turn_context,
                            EventMsg::Warning(WarningEvent {
                                message: format!(
                                    "Compaction failed with the previous model: {previous_error}; retry with the current model also failed: {fallback_error}"
                                ),
                            }),
                        )
                        .await;
                    }
                    fallback_result?;
                }
            }
        }
        if matches!(reason, CompactionReason::ContextLimit) {
            let token_status = super::context_window::context_window_token_status(
                sess,
                budget_turn_context.as_ref(),
            )
            .await;
            if token_status.token_limit_reached {
                return Err(CodexErr::Fatal(
                    "Compaction did not bring the context below its configured token limit. Stopped automatic continuation to prevent repeated compaction and usage drain; reduce context or start a new task.".to_string(),
                ));
            }
        }
        Ok(ContextPressureRelief::Compaction)
    })
}

pub(super) fn collect_explicit_app_ids_from_skill_items(
    skill_items: &[ResponseItem],
    connectors: &[connectors::AppInfo],
    skill_name_counts_lower: &HashMap<String, usize>,
) -> HashSet<String> {
    if skill_items.is_empty() || connectors.is_empty() {
        return HashSet::new();
    }

    let skill_messages = skill_items
        .iter()
        .filter_map(|item| match item {
            ResponseItem::Message { content, .. } => Some(content),
            _ => None,
        })
        .flatten()
        .filter_map(|content_item| match content_item {
            ContentItem::InputText { text } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<String>>();
    if skill_messages.is_empty() {
        return HashSet::new();
    }

    let mentions = collect_tool_mentions_from_messages(&skill_messages);
    let mention_names_lower = mentions
        .plain_names
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect::<HashSet<String>>();
    let mut connector_ids = mentions
        .paths
        .iter()
        .filter(|path| tool_kind_for_path(path) == ToolMentionKind::App)
        .filter_map(|path| app_id_from_path(path).map(str::to_string))
        .collect::<HashSet<String>>();

    let connector_slug_counts = build_connector_slug_counts(connectors);
    for connector in connectors {
        let slug = codex_connectors::metadata::connector_mention_slug(connector);
        let connector_count = connector_slug_counts.get(&slug).copied().unwrap_or(0);
        let skill_count = skill_name_counts_lower.get(&slug).copied().unwrap_or(0);
        if connector_count == 1 && skill_count == 0 && mention_names_lower.contains(&slug) {
            connector_ids.insert(connector.id.clone());
        }
    }

    connector_ids
}

#[allow(clippy::too_many_arguments)]
fn run_sampling_request<'a>(
    sess: Arc<Session>,
    mut step_context: Arc<StepContext>,
    turn_store: Arc<codex_extension_api::ExtensionData>,
    turn_diff_tracker: SharedTurnDiffTracker,
    client_session: &'a mut ModelClientSession,
    responses_metadata: &'a CodexResponsesMetadata,
    world_state: &'a mut Arc<WorldState>,
    prepare_input: impl std::future::Future<Output = CodexResult<PreparedPromptInput>> + 'a,
    selected_skill_invocations: &'a [SkillInvocation],
    prebuilt_router: &'a mut Option<Arc<ToolRouter>>,
    base_instructions: &'a BaseInstructions,
    preparation_timing_guard: &'a mut Option<TurnTimingGuard>,
    generation_request: GenerationRequestDisposition,
    soft_limit_waiver: bool,
    generation_id: ModelGenerationId,
    request_signals: SamplingRequestSignalCollector,
    pending_continuation_cause: &'a mut Option<ContinuationCause>,
    cancellation_token: CancellationToken,
) -> impl std::future::Future<Output = CodexResult<(SamplingRequestResult, Arc<[ResponseItem]>)>> + 'a
{
    Box::pin(async move {
        let turn_context = Arc::clone(&step_context.turn);
        let terminal_completion_only = generation_request.terminal_completion_only;
        let router_preparation_guard = turn_context
            .turn_timing_state
            .begin_local_phase(TurnLocalPhase::RouterBuild);
        let cached_router = prebuilt_router.take();
        let mut router = match cached_router {
            Some(router) if terminal_completion_only => {
                // Preserve the last schema surface for the terminal answer.
                // Dispatch still rejects any invalid model-emitted tool call.
                turn_context.turn_timing_state.record_tool_router_reuse();
                router
            }
            Some(router)
                if finalized_router_matches_current_exposure(
                    sess.as_ref(),
                    step_context.as_ref(),
                    router.as_ref(),
                )
                .await =>
            {
                turn_context.turn_timing_state.record_tool_router_reuse();
                router
            }
            Some(_) => {
                turn_context.turn_timing_state.record_tool_router_rebuild();
                built_tools(
                    sess.as_ref(),
                    &step_context,
                    selected_skill_invocations,
                    &cancellation_token,
                )
                .await?
            }
            None => {
                built_tools(
                    sess.as_ref(),
                    &step_context,
                    selected_skill_invocations,
                    &cancellation_token,
                )
                .await?
            }
        };
        step_context
            .set_tool_router(Arc::clone(&router))
            .map_err(|_| {
                CodexErr::Stream(
                    "sampling step tool router was already finalized".to_string(),
                    None,
                )
            })?;
        // Retain the finalized router for the next sampling boundary in this turn.
        // Its exposure identity is revalidated above, so genuine surface changes
        // still rebuild while ordinary tool continuations reuse the same registry.
        *prebuilt_router = Some(Arc::clone(&router));
        drop(router_preparation_guard);
        record_context_notice_if_changed(
            sess.as_ref(),
            turn_context.as_ref(),
            "tool_search_sources",
            ContextNoticeUpdate::Upsert(router.tool_search_sources()),
        )
        .await?;
        let prepared_input = prepare_input.await?;
        let scaffold_guard = turn_context
            .turn_timing_state
            .begin_local_phase(TurnLocalPhase::RequestTransformation);
        let mut request_scaffold = sess
            .request_scaffold_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .resolve(
                &prepared_input,
                sess.as_ref(),
                &router,
                step_context.as_ref(),
                base_instructions,
                terminal_completion_only,
            );
        let pending_tool_manifest = Arc::new(Mutex::new({
            let previous_manifest_hash = sess
                .queued_tool_manifest_hash
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let manifest = router.tool_manifest_for_rollout(
                turn_context.as_ref(),
                previous_manifest_hash.as_deref(),
            );
            Some(manifest)
        }));

        drop(scaffold_guard);
        let worker_preparation_guard = turn_context
            .turn_timing_state
            .begin_local_phase(TurnLocalPhase::Preparation);
        let mut tool_runtime = ToolCallRuntime::new(
            Arc::clone(&sess),
            Arc::clone(&step_context),
            Arc::clone(&turn_diff_tracker),
        )
        .with_sampling_request_signals(request_signals.clone())
        .with_terminal_completion_only(terminal_completion_only);
        let mut _code_mode_worker = (!terminal_completion_only).then(|| {
            sess.services.code_mode_service.start_turn_worker(
                &sess,
                Arc::clone(&step_context),
                Arc::clone(&turn_diff_tracker),
                request_signals.clone(),
            )
        });
        drop(worker_preparation_guard);
        client_session.refresh_transport_after_cooldown();
        let max_retries = turn_context.provider.info().stream_max_retries();
        let mut recovery_wait = ResponsesRecoveryWait::default();
        let mut retry_state = ResponsesStreamRetryState::new(max_retries, &mut recovery_wait);
        let recovery_episode_id = format!("{}:{}", generation_id.turn_id, generation_id.ordinal);
        let mut outer_attempt_ordinal = 0_u64;
        let mut outer_retry_reason = "initial";
        let mut accepted_attempt_input = prepared_input.shared_items();
        // Set once a tool-free terminal request still produced a tool call.
        let mut provider_enforced_tool_ban = false;
        let prompt_construction_guard = turn_context
            .turn_timing_state
            .begin_local_phase(TurnLocalPhase::PromptConstruction);
        let mut prompt = build_projected_prompt_from_scaffold(
            &prepared_input,
            step_context.as_ref(),
            &request_scaffold,
        );
        enforce_terminal_prompt_contract(
            &mut prompt,
            terminal_completion_only,
            provider_enforced_tool_ban,
        );
        prompt.soft_limit_waiver = soft_limit_waiver;
        drop(prompt_construction_guard);
        turn_context
            .turn_timing_state
            .begin_model_generation_with_failure_metadata(
                pending_continuation_cause,
                &turn_context.session_source,
                generation_request.purpose,
                TurnTimingGenerationDisposition::DecisionBearing,
                Some(generation_request.relevant_state_fingerprint.clone()),
                generation_request.failure_fingerprint.clone(),
            );
        loop {
            // During a logout or account switch a dispatched request carries no
            // credentials and is rejected; wait for the login instead.
            retry_state.check_retry_budget(&cancellation_token)?;
            if turn_context.provider.missing_required_credentials()
                && wait_for_account_change(
                    AccountChangeWait::MissingCredentials,
                    &mut retry_state,
                    sess.as_ref(),
                    turn_context.as_ref(),
                    &cancellation_token,
                )
                .await?
            {
                continue;
            }
            retry_state.begin_attempt(&turn_context, ResponsesStreamRequest::Sampling);
            let mut attempt_progress = SamplingAttemptProgress::default();
            let dispatch_before = turn_context.turn_timing_state.latest_model_dispatch_identity();
            let request_owner = turn_context.turn_timing_state.begin_model_request_owner();
            // The streaming/tool state machine is large in debug builds. Keep its
            // storage off the enclosing turn future without changing poll ownership.
            let attempt_result = Box::pin(try_run_sampling_request(
                tool_runtime.clone(),
                Arc::clone(&sess),
                Arc::clone(&turn_context),
                Arc::clone(&turn_store),
                client_session,
                responses_metadata,
                Arc::clone(&turn_diff_tracker),
                &prompt,
                &generation_id,
                preparation_timing_guard,
                Arc::clone(&pending_tool_manifest),
                step_context.user_intent_epoch,
                cancellation_token.child_token(),
                &mut attempt_progress,
            ))
            .instrument(trace_span!("try_run_sampling_request",
                turn_id = %turn_context.sub_id,
                recovery_episode_id = %recovery_episode_id,
                outer_attempt_ordinal,
                outer_retry_reason,
                model = %turn_context.model_info.slug))
            .await;
            drop(request_owner);
            retry_state.set_failed_sampling_source(attempt_progress.retry_source.take());
            let dispatch_after = turn_context.turn_timing_state.latest_model_dispatch_identity();
            let mcp_auth_scope_changed =
                matches!(&attempt_result, Err(CodexErr::McpAuthScopeChanged));
            let proven_not_sent = matches!(&attempt_result,
                Err(CodexErr::ConnectionFailed(_) | CodexErr::PreDispatchRetryExhausted(_) | CodexErr::McpAuthScopeChanged) |
                Err(CodexErr::WebsocketRejected {
                    reason: codex_protocol::error::WebsocketRecoveryReason::ConnectionClosedBeforeDispatch,
                    ..
                }));
            if !proven_not_sent && dispatch_after.is_some() && dispatch_after != dispatch_before {
                prompt.soft_limit_waiver = false;
            }
            // Rejections can carry quota headers before a stream is returned.
            // Bind those updates to the account used by this physical dispatch too.
            sess.bind_rate_limit_account(&turn_context, client_session.dispatched_account().cloned())
                .await;
            let err = match attempt_result {
                Ok(output) => {
                    return Ok((output, accepted_attempt_input));
                }
                Err(err) if turn_context.post_tool_stop_reason.get().is_some() => {
                    return Err(err);
                }
                Err(CodexErr::ContextWindowExceeded) => {
                    sess.set_total_tokens_full(&turn_context).await;
                    return Err(CodexErr::ContextWindowExceeded);
                }
                Err(CodexErr::Fatal(message))
                    if terminal_completion_only
                        && !provider_enforced_tool_ban
                        && message.contains(crate::tools::parallel::TERMINAL_ONLY_TOOL_CALL_REFUSAL) =>
                {
                    // The call was refused before it was recorded or run. Repeat
                    // the terminal request once with the provider enforcing the
                    // ban. The socket may still be draining the refused response.
                    provider_enforced_tool_ban = true;
                    client_session.replace_websocket_for_recovery();
                    None
                }
                Err(CodexErr::UsageLimitReached(e)) => {
                    let rate_limits = e.rate_limits.clone();
                    if let Some(rate_limits) = rate_limits {
                        sess.update_rate_limits(&turn_context, *rate_limits).await;
                    }
                    // An account switch or limit reset makes the same request
                    // succeed; it does not spend the stream retry budget.
                    if !wait_for_account_change(
                        AccountChangeWait::UsageLimit(&e, client_session.dispatched_account()),
                        &mut retry_state,
                        sess.as_ref(),
                        turn_context.as_ref(),
                        &cancellation_token,
                    )
                    .await?
                    {
                        return Err(CodexErr::UsageLimitReached(e));
                    }
                    None
                }
                Err(err) => Some(err),
            };

            if let Some(err) = err {
                if !err.is_retryable() {
                    return Err(err);
                }

                let retry_result = handle_retryable_response_stream_error(
                    &mut retry_state,
                    max_retries,
                    err,
                    client_session,
                    &sess,
                    &turn_context,
                    ResponsesStreamRequest::Sampling,
                    &cancellation_token,
                )
                .await;
                retry_result?;
            }
            turn_context.turn_timing_state.record_sampling_retry();
            outer_attempt_ordinal = outer_attempt_ordinal.saturating_add(1);
            outer_retry_reason = "response_stream_or_account_recovery";
            if !attempt_progress.requires_authoritative_retry_input() {
                // Nothing was accepted, so the next dispatch replays the same logical
                // request rather than continuing the turn.
                client_session.note_logical_request_replay();
            }
            if attempt_progress.requires_authoritative_retry_input() || mcp_auth_scope_changed {
                // Accepted output or a pre-dispatch auth transition invalidates the
                // request snapshot, not this recovery episode's retry budget.
                let authoring_epoch = step_context.user_intent_epoch;
                step_context = sess
                    .capture_step_context(Arc::clone(&turn_context))
                    .or_cancel(&cancellation_token)
                    .await??;
                Arc::make_mut(&mut step_context).user_intent_epoch = authoring_epoch;
                if mcp_auth_scope_changed
                    || (!terminal_completion_only
                        && !finalized_router_matches_current_exposure(
                            sess.as_ref(),
                            step_context.as_ref(),
                            router.as_ref(),
                        )
                        .await)
                {
                    // Catalog revisions can coincide across auth scopes. Never
                    // reuse the old advertised tools, even for a terminal answer.
                    router = built_tools(
                        sess.as_ref(),
                        &step_context,
                        selected_skill_invocations,
                        &cancellation_token,
                    )
                    .await?;
                }
                step_context
                    .set_tool_router(Arc::clone(&router))
                    .map_err(|_| {
                        CodexErr::Fatal("recovery step router was already finalized".to_string())
                    })?;
                *prebuilt_router = Some(Arc::clone(&router));
                record_context_notice_if_changed(
                    sess.as_ref(),
                    turn_context.as_ref(),
                    "tool_search_sources",
                    ContextNoticeUpdate::Upsert(router.tool_search_sources()),
                )
                .await?;
                // This rebuilt attempt already captured fresh world state. Stage its delta
                // before taking history so the prompt and the retry's tools share it.
                *world_state = sess
                    .record_step_world_state_if_changed(world_state, step_context.as_ref())
                    .await?;
                let retry_input = prepare_sampling_prompt_for_client(
                    sess.clone_history().await,
                    turn_context.as_ref(),
                    sess.services.git_workspace.as_ref(),
                )
                .await;
                request_scaffold = sess
                    .request_scaffold_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .resolve(
                        &retry_input,
                        sess.as_ref(),
                        &router,
                        step_context.as_ref(),
                        base_instructions,
                        terminal_completion_only,
                    );
                *pending_tool_manifest
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = {
                    let previous = sess
                        .queued_tool_manifest_hash
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    Some(
                        router
                            .tool_manifest_for_rollout(turn_context.as_ref(), previous.as_deref()),
                    )
                };
                accepted_attempt_input = retry_input.shared_items();
                let soft_limit_waiver = prompt.soft_limit_waiver;
                prompt = build_projected_prompt_from_scaffold(
                    &retry_input,
                    step_context.as_ref(),
                    &request_scaffold,
                );
                prompt.soft_limit_waiver = soft_limit_waiver;
            } else {
                // Reuse the prompt and advertised capabilities, but refresh the
                // physical attempt's output-context budget.
                step_context = Arc::new(step_context.for_retry_attempt());
            }
            enforce_terminal_prompt_contract(
                &mut prompt,
                terminal_completion_only,
                provider_enforced_tool_ban,
            );
            tool_runtime = ToolCallRuntime::new(
                Arc::clone(&sess),
                Arc::clone(&step_context),
                Arc::clone(&turn_diff_tracker),
            )
            .with_sampling_request_signals(request_signals.clone())
            .with_terminal_completion_only(terminal_completion_only);
            _code_mode_worker = (!terminal_completion_only).then(|| {
                sess.services.code_mode_service.start_turn_worker(
                    &sess,
                    Arc::clone(&step_context),
                    Arc::clone(&turn_diff_tracker),
                    request_signals.clone(),
                )
            });
        }
    })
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

#[derive(Debug)]
struct UnsettledSamplingRequestResult {
    needs_follow_up: bool,
    generation_cache_warm: bool,
    last_agent_message: Option<String>,
    assistant_output: Option<FinalizedAssistantOutput>,
    tool_result_continuation: bool,
    server_end_turn_false: bool,
}

impl UnsettledSamplingRequestResult {
    fn steered(tool_result_continuation: bool) -> Self {
        Self {
            needs_follow_up: true,
            generation_cache_warm: false,
            last_agent_message: None,
            assistant_output: None,
            tool_result_continuation,
            server_end_turn_false: false,
        }
    }
}


/// Shared preview token budget for one background completion batch. The
/// contextual envelope separately limits bytes after escaping.
const BACKGROUND_COMPLETION_OUTPUT_TOKENS: usize = 700;
const BACKGROUND_COMPLETION_LIMIT: usize = 4;
type BackgroundCommandCompletion = (u32, crate::tools::context::ExecCommandToolOutput);

/// Render the results of ordinary empty polls. A short batch uses one
/// fragment; oversized batches keep each terminal receipt intact rather than
/// letting the envelope splice together fields from different commands.
fn background_completion_receipts(
    receipts: &[BackgroundCommandCompletion],
) -> Vec<ResponseItem> {
    use crate::context::AdditionalContextUserFragment;
    use crate::context::ContextualUserFragment;

    fn encode(entries: &[serde_json::Value]) -> String {
        serde_json::json!({
            "background_completion": entries,
            "note": "Commands started earlier with a short yield exited before this result was returned. Each entry is the terminal result an empty poll returned, so no poll is needed to learn it; a later poll of a drained session returns only its completion status and output reference. When output_drained is false, poll that session_id only for the remainder. Recover omitted output with read_tool_output and raw_output_artifact_id; do not rerun the command.",
        })
        .to_string()
    }

    fn fragment(value: String) -> ResponseItem {
        ContextualUserFragment::into(AdditionalContextUserFragment::new(
            "background_completion".to_string(),
            value,
        ))
    }

    if receipts.is_empty() {
        return Vec::new();
    }
    let per_receipt_tokens = (BACKGROUND_COMPLETION_OUTPUT_TOKENS / receipts.len()).max(120);
    let entries = receipts
        .iter()
        .map(|(session_id, output)| {
            let artifact_id = output
                .raw_output_artifact
                .as_ref()
                .and_then(|artifact| artifact.model_projection().0.map(|id| id.to_string()));
            serde_json::json!({
                "session_id": session_id,
                "command": output.hook_command.as_deref().map(|command| {
                    command.chars().take(160).collect::<String>()
                }),
                "exit_code": output.exit_code,
                "process_exited": output.process_exited,
                "output_drained": output.process_id.is_none(),
                "error": output.error,
                "output": output.truncated_output(per_receipt_tokens),
                "raw_output_artifact_id": artifact_id,
            })
        })
        .collect::<Vec<_>>();
    let batch = encode(&entries);
    if !AdditionalContextUserFragment::value_requires_recovery(&batch) {
        return vec![fragment(batch)];
    }

    entries
        .into_iter()
        .zip(receipts)
        .map(|(mut entry, (_, output))| {
            let mut value = encode(std::slice::from_ref(&entry));
            if AdditionalContextUserFragment::value_requires_recovery(&value) {
                // Command, error and output are display text; never truncate
                // the handle, completion state or artifact identity.
                for key in ["command", "error"] {
                    if let Some(text) = entry[key].as_str()
                        && let Some((end, _)) = text.char_indices().nth(64)
                    {
                        entry[key] = format!("{}…", &text[..end]).into();
                    }
                }
                entry["output"] = output.truncated_output(64).into();
                value = encode(std::slice::from_ref(&entry));
                if AdditionalContextUserFragment::value_requires_recovery(&value) {
                    entry["output"] = "Output preview omitted.".into();
                    value = encode(std::slice::from_ref(&entry));
                }
            }
            fragment(value)
        })
        .collect()
}

/// A sampling boundary can follow a response with no tool relay, or a
/// validation can become ready after the relay's final sweep. Commit these
/// receipts before history capture, without waiting for running commands.
async fn collect_ready_validation_before_history(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    process_ids: Vec<u32>,
) -> std::io::Result<Vec<BackgroundCommandCompletion>> {
    if process_ids.is_empty() {
        return Ok(Vec::new());
    }
    let stop_collection = CancellationToken::new();
    let _stop_collection_on_drop = stop_collection.clone().drop_guard();
    let commit_owner = sess.retain_tool_dispatch_commit();
    let sess = Arc::clone(sess);
    let turn_context = Arc::clone(turn_context);
    let terminal_tasks = sess.terminal_tasks.clone();
    terminal_tasks
        .spawn(async move {
            let _commit_owner = commit_owner;
            let mut receipts = Vec::with_capacity(BACKGROUND_COMPLETION_LIMIT);
            tokio::select! {
                biased;
                _ = stop_collection.cancelled() => {}
                () = sess.services.unified_exec_manager.collect_exited_background_results(
                    turn_context.model_info.truncation_policy.into(),
                    BACKGROUND_COMPLETION_OUTPUT_TOKENS,
                    BACKGROUND_COMPLETION_LIMIT,
                    Some(&process_ids),
                    &mut receipts,
                ) => {}
            }
            if !receipts.is_empty() {
                let items = background_completion_receipts(&receipts);
                sess.record_conversation_items(&turn_context, &items).await?;
            }
            Ok(receipts)
        })
        .await
        .map_err(std::io::Error::other)?
}

#[instrument(level = "trace", skip_all)]
async fn drain_in_flight_with_buffer(
    completed: &mut VecDeque<InFlightToolResult>,
    in_flight: &mut FuturesOrdered<BoxFuture<'static, InFlightToolResult>>,
    sess: Arc<Session>,
    turn_context: Arc<TurnContext>,
) -> CodexResult<(Option<RequiredToolTerminal>, Vec<BackgroundCommandCompletion>)> {
    let mut first_error = None;
    let mut first_required_terminal = None;
    let mut background_completions = Vec::new();
    let mut active_without_pending_passes = 0_u8;
    loop {
        let pending_tool_count = completed.len().saturating_add(in_flight.len());
        let reason = reconcile_turn_progress(
            &turn_context.turn_timing_state,
            pending_tool_count,
            &mut active_without_pending_passes,
        );
        turn_context.turn_timing_state.record_next_sample_block_reason(reason);
        trace!(?reason, pending_tool_count, "tool relay reconciliation");
        let completion = if let Some(completion) = completed.pop_front() {
            completion
        } else {
            let Some(completion) = turn_context.turn_timing_state.observe_wait(
                "sampling", "tool-relay:ordered-results",
                codex_protocol::timing::TurnTimingBlockingCategory::DependencyWait,
                in_flight.next(),
            ).await else {
                break;
            };
            completion
        };
        let expected_execution_id = completion.timing.execution_id().clone();
        let stale_relay_error = (completion.execution_id != expected_execution_id).then(|| {
            CodexErr::Fatal(format!(
                "stale tool relay completion for {}: expected {}, received {}",
                completion.call_id, expected_execution_id.0, completion.execution_id.0,
            ))
        });
        if let Some(err) = stale_relay_error.as_ref() {
            error!("{err}");
            completion.timing.abandon_relay();
        } else {
            completion.timing.mark_relay_delivery(&completion.execution_id);
            turn_context
                .turn_timing_state
                .update_tool_dispatch_lifecycle(
                    &completion.call_id,
                    &completion.execution_id,
                    completion.timing.snapshot(tokio::time::Instant::now()),
                );
        }
        let (response_input, required_terminal, completion_error, failure_detail, pending_continuation_ack) =
            match stale_relay_error {
                Some(err) => {
                    let response_input = ToolCallRuntime::failure_response_for_message(
                        &completion.call,
                        err.to_string(),
                    );
                    (response_input, None, Some(err), None, None)
                }
                None => match completion.result {
                    Ok(completion) => (
                        completion.response,
                        completion.required_terminal,
                        None,
                        completion.failure_detail,
                        completion.pending_continuation_ack,
                    ),
                    Err(err) => {
                        error!("in-flight tool future failed during drain: {err}");
                        let response_input = ToolCallRuntime::failure_response_for_message(
                            &completion.call,
                            err.to_string(),
                        );
                        (response_input, None, Some(err), None, None)
                    }
                },
            };
        let mut response_items = vec![response_input.into()];
        response_items.extend(failure_detail);
        // Event-driven completion delivery: after the generation's final result,
        // attach terminal results of yielded commands that already exited so
        // the next request carries them without a model-issued poll.
        let collect_background = completed.is_empty()
            && in_flight.is_empty()
            && first_error.is_none()
            && first_required_terminal.is_none()
            && completion_error.is_none()
            && required_terminal.is_none();
        let call_id = completion.call_id;
        let commit = async {
            if !collect_background {
                sess.record_tool_completion_ordered(
                    &turn_context, &call_id, &response_items, pending_continuation_ack,
                )
                .await?;
                return Ok(Vec::new());
            }

            // Hand the final response and its background batch to an ordered
            // commit owner before any poll can acknowledge output. If the turn
            // worker is aborted, stop polling but commit the collected prefix
            // under the same turn and call, before terminal history is flushed.
            let stop_collection = CancellationToken::new();
            let _stop_collection_on_drop = stop_collection.clone().drop_guard();
            let commit_owner = sess.retain_tool_dispatch_commit();
            let sess = Arc::clone(&sess);
            let turn_context = Arc::clone(&turn_context);
            let terminal_tasks = sess.terminal_tasks.clone();
            terminal_tasks
                .spawn(async move {
                    let _commit_owner = commit_owner;
                    let mut receipts = Vec::with_capacity(BACKGROUND_COMPLETION_LIMIT);
                    tokio::select! {
                        biased;
                        _ = stop_collection.cancelled() => {}
                        () = sess.services.unified_exec_manager.collect_exited_background_results(
                            turn_context.model_info.truncation_policy.into(),
                            BACKGROUND_COMPLETION_OUTPUT_TOKENS,
                            BACKGROUND_COMPLETION_LIMIT,
                            None,
                            &mut receipts,
                        ) => {}
                    }
                    response_items.extend(background_completion_receipts(&receipts));
                    sess.record_tool_completion_ordered(
                        &turn_context, &call_id, &response_items, pending_continuation_ack,
                    )
                    .await?;
                    Ok::<_, std::io::Error>(receipts)
                })
                .await
                .map_err(std::io::Error::other)?
        };
        tokio::pin!(commit);
        let commit_result = loop {
            tokio::select! {
                biased;
                result = &mut commit => break result,
                Some(result) = in_flight.next(), if !in_flight.is_empty() => {
                    // Keep admitted work progressing, but never deliver a
                    // successor before this durable ordered commit finishes.
                    completed.push_back(result);
                }
            }
        };
        match commit_result {
            Ok(receipts) => background_completions.extend(receipts),
            Err(err) => {
                let interrupt_terminal = sess
                    .active_turn
                    .lock()
                    .await
                    .as_ref()
                    .and_then(|active| active.terminal.clone())
                    .filter(|terminal| terminal.interrupt_pending())
                    .map(|terminal| {
                        let generation = terminal.wake_generation_id();
                        (terminal, generation)
                    });
                if let Some((terminal, generation)) = interrupt_terminal {
                    let _ = terminal.mark_interrupt_persistence_failed(&generation);
                    return Err(CodexErr::Fatal(format!(
                        "failed to append interrupted tool output in order: {err}"
                    )));
                }
                return Err(CodexErr::Fatal(format!(
                    "failed to durably append tool output in order: {err}"
                )));
            }
        }
        record_reconciliation(
            &turn_context.turn_timing_state,
            completed.len().saturating_add(in_flight.len()),
            &mut active_without_pending_passes,
            if completion_error.is_some() {
                "relay error delivery"
            } else {
                "relay delivery"
            },
        );
        if first_error.is_none() {
            first_error = completion_error;
        }
        if first_required_terminal.is_none() {
            first_required_terminal = required_terminal;
        }
    }
    first_error.map_or(Ok((first_required_terminal, background_completions)), Err)
}

pub(crate) fn reconcile_turn_progress(
    turn_timing_state: &TurnTimingState,
    pending_tool_count: usize,
    active_without_pending_passes: &mut u8,
) -> NextSampleBlockReason {
    let context = turn_timing_state.lifecycle_context();
    if pending_tool_count == 0 && context.active_tool_count > 0 {
        *active_without_pending_passes = active_without_pending_passes.saturating_add(1);
        trace!(
            active_without_pending_passes = *active_without_pending_passes,
            active_tool_count = context.active_tool_count,
            "active tool lifecycle is awaiting a later reconciliation pass"
        );
    } else {
        *active_without_pending_passes = 0;
    }

    if context.active_tool_count > 0 {
        NextSampleBlockReason::WaitingForTool
    } else if context.relay_queue_depth > 0 {
        NextSampleBlockReason::WaitingForDelivery
    } else if context.parallel_gate_waiter_count > 0 || context.sampling_gate_waiter_count > 0 {
        NextSampleBlockReason::WaitingForGate
    } else if context.process_output_waiter_count > 0 {
        NextSampleBlockReason::WaitingForProcessCleanup
    } else if pending_tool_count > 0 {
        NextSampleBlockReason::WaitingForTool
    } else {
        NextSampleBlockReason::ReadyToSample
    }
}

fn hold_sampling_readiness_for_ordered_prefix(
    reason: NextSampleBlockReason,
) -> NextSampleBlockReason {
    if reason == NextSampleBlockReason::ReadyToSample {
        // The provider request is not dispatchable until its sampling boundary (and, when
        // present, the matching tool manifest) has joined the ordered rollout. Keep the timing
        // state blocked until that append and context binding both succeed.
        NextSampleBlockReason::WaitingForDelivery
    } else {
        reason
    }
}

// Completion, relay enqueue and tool admission must not wait for diagnostic
// archive I/O. Keep their live reconciliation and reservation at the caller.
pub(crate) fn reconcile_turn_progress_event(
    turn_timing_state: &TurnTimingState,
    pending_tool_count: usize,
    event: &'static str,
) -> NextSampleBlockReason {
    let mut active_without_pending_passes = 0;
    record_reconciliation(
        turn_timing_state,
        pending_tool_count,
        &mut active_without_pending_passes,
        event,
    )
}

pub(crate) async fn reconcile_turn_progress_event_async(
    turn_timing_state: &TurnTimingState,
    pending_tool_count: usize,
    event: &'static str,
) {
    let mut active_without_pending_passes = 0;
    record_reconciliation_async(
        turn_timing_state,
        pending_tool_count,
        &mut active_without_pending_passes,
        event,
    )
    .await;
}

fn record_reconciliation(
    turn_timing_state: &TurnTimingState,
    pending_tool_count: usize,
    active_without_pending_passes: &mut u8,
    event: &'static str,
) -> NextSampleBlockReason {
    let reason = reconcile_turn_progress(
        turn_timing_state,
        pending_tool_count,
        active_without_pending_passes,
    );
    turn_timing_state.record_next_sample_block_reason(reason);
    trace_reconciliation(reason, pending_tool_count, event);
    reason
}

async fn record_reconciliation_async(
    turn_timing_state: &TurnTimingState,
    pending_tool_count: usize,
    active_without_pending_passes: &mut u8,
    event: &'static str,
) {
    let reason = reconcile_turn_progress(
        turn_timing_state,
        pending_tool_count,
        active_without_pending_passes,
    );
    turn_timing_state.record_next_sample_block_reason_async(reason).await;
    trace_reconciliation(reason, pending_tool_count, event);
}

async fn record_sampling_timer_reconciliation(
    turn_timing_state: &TurnTimingState,
    wait: ToolLifecycleTimerWait,
    active_without_pending_passes: &mut u8,
    event: &'static str,
) {
    let reason = turn_timing_state
        .record_sampling_timer_wait_and_block_reason(wait, || {
            reconcile_turn_progress(turn_timing_state, 0, active_without_pending_passes)
        })
        .await;
    trace_reconciliation(reason, 0, event);
}

fn trace_reconciliation(reason: NextSampleBlockReason, pending_tool_count: usize, event: &'static str) {
    trace!(?reason, pending_tool_count, event, "turn progress reconciled");
}

struct SamplingGateWaiterGuard {
    turn_timing_state: Arc<TurnTimingState>,
}

impl SamplingGateWaiterGuard {
    fn new(turn_timing_state: Arc<TurnTimingState>) -> Self {
        turn_timing_state.adjust_sampling_gate_waiters(1);
        Self { turn_timing_state }
    }
}

impl Drop for SamplingGateWaiterGuard {
    fn drop(&mut self) {
        self.turn_timing_state.adjust_sampling_gate_waiters(-1);
    }
}

fn start_eager_tool_future(future: InFlightToolCall) -> BoxFuture<'static, InFlightToolResult> {
    // Dropping a raw Tokio JoinHandle detaches its task. Keeping the abort-on-drop
    // wrapper inside the ordered future makes collection teardown abort eager work.
    let call_id = future.call_id.clone();
    let call = future.call.clone();
    let execution_id = future.execution_id.clone();
    let timing = Arc::clone(&future.timing);
    let handle = AbortOnDropHandle::new(tokio::spawn(future.into_future()));
    Box::pin(async move {
        match handle.await {
            Ok(result) => result,
            Err(err) => {
                timing.mark_relay_enqueue();
                InFlightToolResult {
                    call,
                    call_id,
                    execution_id,
                    timing,
                    result: Err(CodexErr::Fatal(format!("eager tool task failed: {err}"))),
                }
            }
        }
    })
}

fn tool_argument_diff_target(item: &ResponseItem) -> Option<(String, ToolName)> {
    match item {
        ResponseItem::CustomToolCall {
            call_id,
            name,
            namespace,
            ..
        }
        | ResponseItem::FunctionCall {
            call_id,
            name,
            namespace,
            ..
        } => Some((
            call_id.clone(),
            ToolName::new(namespace.clone(), name.as_str()),
        )),
        _ => None,
    }
}

fn assign_missing_streamed_response_item_id(
    item: &mut ResponseItem,
    active_item: Option<&TurnItem>,
) {
    if item.id().is_some_and(|id| !id.is_empty()) {
        return;
    }

    let active_item_id = active_item
        .map(|item| ResponseItemId::from_server(item.id()))
        .filter(|item_id| !item_id.is_empty());
    item.set_id(active_item_id);
    Session::assign_missing_response_item_id(item);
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

/// Token estimates for the largest transport representation of a prepared prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PromptTokenEstimates {
    /// The content-based local estimate, with no provider calibration.
    pub(crate) local_tokens: i64,
    /// The local estimate with an observed prompt prefix calibrated to its
    /// provider measurement; content past that prefix keeps its local cost.
    pub(crate) calibrated_tokens: i64,
}

/// Estimates immutable prepared inputs, including every eligible transport fallback.
/// No session lock is held while estimating content or preparing Lite images.
pub(crate) async fn prompt_token_estimates(
    sess: &Session,
    turn: &TurnContext,
    prompt: &Prompt,
) -> PromptTokenEstimates {
    let lite = turn.model_info.use_responses_lite;
    let inputs = prompt.get_formatted_admission_inputs(lite);
    let mut bases = Vec::new();
    for (index, input) in inputs.iter().enumerate() {
        if inputs[..index]
            .iter()
            .any(|previous| Arc::ptr_eq(previous, input))
        {
            continue;
        }
        bases.push(prompt.calibration_basis_for_provider(Arc::clone(input), 0, turn.provider.info().is_openai()));
    }
    let local_tokens = bases
        .iter()
        .map(|basis| basis.local_tokens)
        .max()
        .unwrap_or(0);
    let calibrated_tokens = {
        let state = sess.state.lock().await;
        bases
            .iter()
            .map(|basis| {
                state.prompt_token_calibration.estimate_prompt(
                    &turn.config.model_provider_id,
                    &turn.model_info.slug,
                    basis,
                )
            })
            .max()
            .unwrap_or(0)
    };
    PromptTokenEstimates {
        local_tokens,
        calibrated_tokens,
    }
}

/// A prompt that sampling admission refused before dispatch, so the provider
/// never measured it. The projection uses local estimates: relief rewrites the
/// observed prefix, after which admission has no calibration for the prompt.
#[derive(Clone, Copy, Debug)]
struct AdmissionRefusedProjection {
    pressure: ProjectedPromptPressure,
    requires_compaction: bool,
}

const MAX_STAGED_READ_OFFERS: usize = 64;
const MAX_PROMPT_OFFER_TRIALS: usize = 8;

#[derive(Default)]
pub(crate) struct ProviderReadOffers(Mutex<Vec<(Arc<ProviderReadOffer>, bool)>>);

impl ProviderReadOffers {
    pub(crate) fn stage(&self, offer: ProviderReadOffer) -> bool {
        let mut entries = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if entries.len() >= MAX_STAGED_READ_OFFERS {
            return false;
        }
        entries.push((Arc::new(offer), false));
        true
    }

    fn has_entries(&self) -> bool {
        !self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty()
    }

    fn applies_to(&self, canonical_history: &[ResponseItem]) -> bool {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().any(|(entry, _)| {
            unique_read_output(canonical_history, &entry.call_id)
                .is_some_and(|(_, text)| text == entry.full)
        })
    }

    fn snapshot(&self) -> Vec<(Arc<ProviderReadOffer>, bool)> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// Attribute inline bytes from the selected formatted logical request, not
    /// from its canonical source or the physical WebSocket replay suffix.
    /// An offer must not mark the original output consumed. A request-local
    /// alias is lossless and preserves the canonical consumption contract.
    fn observe_completion<'a>(
        &self,
        input: &'a [ResponseItem],
        formatted_input: Option<&[ResponseItem]>,
        timing: &TurnTimingState,
    ) -> std::borrow::Cow<'a, [ResponseItem]> {
        let mut entries = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut offered_indices = HashSet::new();
        entries.retain_mut(|(entry, pinned)| {
            let Some((index, text)) = unique_read_output(input, &entry.call_id) else {
                return true;
            };
            if text == entry.offer {
                offered_indices.insert(index);
                if !*pinned {
                    record_provider_read(timing, entry, Some(&[]), "provider_recovery_offer_no_inline_ranges");
                    *pinned = true;
                }
                return true;
            }
            if text == entry.full {
                // The first accepted offer has its own zero-inline receipt.
                // Observing the canonical result later does not replace it.
                if !*pinned {
                    match formatted_input.and_then(|input| unique_read_output(input, &entry.call_id)) {
                        Some((_, formatted)) if formatted == entry.full => record_provider_read(
                            timing, entry, None, "exact_immutable_delivered_snapshot_ranges",
                        ),
                        Some((_, formatted)) => {
                            let ranges = formatted_read_inline_ranges(&entry.full, formatted);
                            record_provider_read(
                                timing, entry, Some(&ranges), "selected_provider_read_literal_ranges",
                            );
                        }
                        None => record_provider_read(
                            timing, entry, Some(&[]), "selected_provider_read_representation_unavailable",
                        ),
                    }
                }
                return false;
            }
            true
        });
        if offered_indices.is_empty() {
            std::borrow::Cow::Borrowed(input)
        } else {
            std::borrow::Cow::Owned(input.iter().enumerate()
                .filter(|(index, _)| !offered_indices.contains(index))
                .map(|(_, item)| item.clone())
                .collect())
        }
    }
}

struct FinishReadOfferMeasurements {
    offers: Arc<ProviderReadOffers>,
    timing: Arc<TurnTimingState>,
}

impl Drop for FinishReadOfferMeasurements {
    fn drop(&mut self) {
        let mut entries = self.offers.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for (entry, pinned) in entries.drain(..) {
            if !pinned {
                record_provider_read(&self.timing, &entry, Some(&[]), "no_completed_provider_delivery_observed");
            }
        }
    }
}

fn record_provider_read(
    timing: &TurnTimingState,
    entry: &ProviderReadOffer,
    inline_ranges: Option<&[(u64, u64)]>,
    basis: &str,
) {
    let mut receipt = entry.receipt.clone();
    if let Some(ranges) = inline_ranges {
        receipt["ranges"] = serde_json::json!(ranges);
        receipt["basis"] = serde_json::json!(basis);
    }
    timing.record_native_operation(
        &entry.execution_id, &entry.call_id, "read", Some(receipt), entry.history.clone(),
    );
}

/// Formatter sharing preserves row order. It either keeps the literal row
/// text, replaces it with range-tagged parts (literal or alias), or emits a
/// whole-result alias without rows. Count only verified literal bytes.
fn formatted_read_inline_ranges(full: &str, formatted: &str) -> Vec<(u64, u64)> {
    use serde_json::Value;

    let (Ok(full), Ok(formatted)) = (
        serde_json::from_str::<Value>(full),
        serde_json::from_str::<Value>(formatted),
    ) else {
        return Vec::new();
    };
    let (Some(full), Some(formatted)) = (full["results"].as_array(), formatted["results"].as_array())
    else {
        return Vec::new();
    };
    if full.len() != formatted.len() {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    for (source, projected) in full.iter().zip(formatted) {
        let (Some(source_start), Some(source_end), Some(source_text)) = (
            source["canonical_range"]["start"].as_u64(),
            source["canonical_range"]["end"].as_u64(),
            source["text"].as_str(),
        ) else {
            continue;
        };
        if source_end.checked_sub(source_start) != Some(source_text.len() as u64)
            || projected["canonical_range"] != source["canonical_range"]
        {
            continue;
        }
        let mut count_literal = |item: &Value| {
            let (Some(start), Some(end), Some(text)) = (
                item["canonical_range"]["start"].as_u64(),
                item["canonical_range"]["end"].as_u64(),
                item["text"].as_str(),
            ) else {
                return;
            };
            if source_start <= start && start < end && end <= source_end
                && source_text.get((start - source_start) as usize..(end - source_start) as usize)
                    == Some(text)
            {
                ranges.push((start, end));
            }
        };
        if let Some(parts) = projected["included_content"].as_array() {
            parts.iter().for_each(count_literal);
        } else {
            count_literal(projected);
        }
    }
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut() && start <= last.1 {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

fn unique_read_output<'a>(input: &'a [ResponseItem], id: &str) -> Option<(usize, &'a str)> {
    use codex_protocol::models::FunctionCallOutputBody;
    let mut found = None;
    for (index, item) in input.iter().enumerate() {
        if let ResponseItem::FunctionCallOutput { call_id, output, .. } = item
            && call_id == id
        {
            if found.is_some() {
                return None;
            }
            let FunctionCallOutputBody::Text(text) = &output.body else {
                return None;
            };
            found = Some((index, text.as_str()));
        }
    }
    found
}

fn project_provider_read_outputs(prompt: &Prompt, replacements: &[(&str, &str, &str)]) -> Prompt {
    use codex_protocol::models::FunctionCallOutputBody;
    let inputs = [
        &prompt.input, &prompt.stable_context_fallback_input,
        &prompt.tool_history_fallback_input, &prompt.stable_context_tool_history_fallback_input,
    ];
    let mut projected: [Arc<[ResponseItem]>; 4] = inputs.map(Arc::clone);
    for (i, input) in inputs.iter().enumerate() {
        if let Some(j) = inputs[..i].iter().position(|prior| Arc::ptr_eq(prior, input)) {
            projected[i] = Arc::clone(&projected[j]);
            continue;
        }
        for &(call_id, original, replacement) in replacements {
            if let Some((index, text)) = unique_read_output(input, call_id)
                && text == original
                && let ResponseItem::FunctionCallOutput { output, .. } =
                    &mut Arc::make_mut(&mut projected[i])[index]
            {
                output.body = FunctionCallOutputBody::Text(replacement.to_owned());
            }
        }
    }
    let mut result = prompt.clone();
    [
        result.input, result.stable_context_fallback_input, result.tool_history_fallback_input,
        result.stable_context_tool_history_fallback_input,
    ] = projected;
    result.digests.history = None;
    result
}

fn project_provider_read_offers(prompt: &Prompt, offers: &[&ProviderReadOffer]) -> Prompt {
    let replacements = offers.iter().map(|entry| {
        (entry.call_id.as_str(), entry.full.as_str(), entry.offer.as_str())
    }).collect::<Vec<_>>();
    project_provider_read_outputs(prompt, &replacements)
}

async fn choose_provider_read_prompt(
    sess: &Session,
    turn: &TurnContext,
    prompt: &Prompt,
) -> (Option<Prompt>, Option<PreparedPromptAdmission>) {
    // No recovery call can run under tool_choice=none, including for offers
    // accepted on earlier requests. Re-admit the unprojected prompt instead.
    if prompt.tool_calls_disabled {
        return (None, None);
    }
    let Some(offers) = turn.extension_data.get::<ProviderReadOffers>() else {
        return (None, None);
    };
    let offers = offers.snapshot();
    let (mut selected, mut candidates) = (Vec::new(), Vec::new());
    for (entry, pinned) in &offers {
        if !unique_read_output(&prompt.input, &entry.call_id)
            .is_some_and(|(_, text)| text == entry.full)
        {
            continue;
        }
        if *pinned {
            selected.push(entry.as_ref());
        } else {
            candidates.push(entry.as_ref());
        }
    }
    if selected.is_empty() && candidates.is_empty() {
        return (None, None);
    }
    let baseline = (!selected.is_empty()).then(|| project_provider_read_offers(prompt, &selected));
    if candidates.is_empty() {
        return (baseline, None);
    }
    let baseline_admission = prepared_prompt_admission(sess, turn, baseline.as_ref().unwrap_or(prompt)).await;
    if baseline_admission.fits {
        return (baseline, Some(baseline_admission));
    }
    // Preserve as much inline coverage as possible without speculating about
    // final token costs. Try the largest available savings first, then admit
    // only an actually fitting prepared representation.
    candidates.sort_by_key(|entry| std::cmp::Reverse(entry.full.len() - entry.offer.len()));
    let eligible_count = candidates.len();
    for (index, entry) in candidates.into_iter().take(MAX_PROMPT_OFFER_TRIALS).enumerate() {
        selected.push(entry);
        let trial = project_provider_read_offers(prompt, &selected);
        let admission = prepared_prompt_admission(sess, turn, &trial).await;
        if admission.fits {
            return (Some(trial), Some(admission));
        }
        if index + 1 == eligible_count && tracing::enabled!(tracing::Level::TRACE) {
            // This trial includes every verified offer. Fixed sibling results,
            // failure details and notices remain part of the measured input.
            let mandatory_effective_bytes = trial
                .get_formatted_admission_inputs(turn.model_info.use_responses_lite)
                .iter()
                .filter_map(|input| serde_json::to_vec(input).ok())
                .map(|bytes| bytes.len())
                .max();
            if let Some(mandatory_effective_bytes) = mandatory_effective_bytes {
                trace!(
                    reason = "mandatory_envelope_does_not_fit",
                    mandatory_effective_bytes,
                    mandatory_total_tokens = admission.calibrated.total_tokens,
                    mandatory_scope_tokens = admission.calibrated.auto_compact_scope_tokens,
                    eligible_count,
                    "prepared provider read delivery cannot avoid context pressure"
                );
            }
        }
    }
    // Do not send a degraded representation that cannot avoid pressure.
    // The ordinary refusal/retirement/compaction path owns this case.
    (baseline, Some(baseline_admission))
}

/// Admit immutable prepared inputs, including every eligible transport fallback.
async fn admit_prepared_prompt(
    sess: &Session,
    turn: &TurnContext,
    prompt: &Prompt,
    computed_admission: Option<PreparedPromptAdmission>,
    terminal_read_projection: bool,
) -> CodexResult<()> {
    if !turn.model_info
        .input_modalities
        .contains(&codex_protocol::openai_models::InputModality::Image)
    {
        let image_count = crate::image_preparation::image_input_count(&prompt.input);
        if image_count != 0 {
            return Err(CodexErr::Fatal(format!(
                "Model {} cannot receive the {image_count} required image attachment(s). Select an image-capable model before continuing.",
                turn.model_info.slug,
            )));
        }
    }
    let admission = match computed_admission {
        Some(admission) => admission,
        None => prepared_prompt_admission(sess, turn, prompt).await,
    };
    if !admission.fits {
        // The turn relieves this projection instead of treating the refusal as
        // a provider overflow.
        let requires_compaction = terminal_read_projection || (prompt.tool_calls_disabled
            && turn.extension_data.get::<ProviderReadOffers>().is_some_and(|offers| {
                [
                    &prompt.input,
                    &prompt.stable_context_fallback_input,
                    &prompt.tool_history_fallback_input,
                    &prompt.stable_context_tool_history_fallback_input,
                ]
                .into_iter()
                .any(|input| offers.applies_to(input))
            }));
        turn.extension_data.insert(AdmissionRefusedProjection {
            pressure: admission.local,
            requires_compaction,
        });
        return Err(CodexErr::ContextWindowExceeded);
    }
    Ok(())
}

struct PreparedPromptAdmission {
    fits: bool,
    local: ProjectedPromptPressure,
    calibrated: ProjectedPromptPressure,
}

async fn prepared_prompt_admission(
    sess: &Session,
    turn: &TurnContext,
    prompt: &Prompt,
) -> PreparedPromptAdmission {
    let PromptTokenEstimates {
        local_tokens,
        calibrated_tokens: total,
    } = prompt_token_estimates(sess, turn, prompt).await;
    let (scope, local_scope) = match turn.config.model_auto_compact_token_limit_scope {
        AutoCompactTokenLimitScope::Total => (total, local_tokens),
        // The window's first server-observed request input is its prefix. Until one is
        // observed, the admitted request establishes it: an estimated baseline covers
        // history only, so subtracting it from this full prepared request would charge
        // tool schemas, notices and pending input as body growth. Pre-sampling planning
        // checks pending input against that estimate, and the total-window ceiling below
        // still applies.
        AutoCompactTokenLimitScope::BodyAfterPrefix => {
            let server_prefill = sess
                .state
                .lock()
                .await
                .auto_compact_window_server_observed_prefill();
            (
                server_prefill.map_or(0, |prefill| total.saturating_sub(prefill)),
                server_prefill.map_or(0, |prefill| local_tokens.saturating_sub(prefill)),
            )
        }
    };
    let (full_context_window_limit_reached, token_limit_reached) =
        super::context_window::prepared_context_window_limits_reached(turn, total, scope);
    // A selected one-request waiver preserves normal tool capability. Recheck
    // the reserve against the immutable prepared prompt, never just the prior receipt.
    let soft_limit_waived = prompt.soft_limit_waiver
        && can_defer_compaction_once(true, total.max(local_tokens), turn.model_context_window());
    PreparedPromptAdmission {
        fits: !(full_context_window_limit_reached
            || (token_limit_reached && !prompt.tool_calls_disabled && !soft_limit_waived)),
        local: ProjectedPromptPressure { total_tokens: local_tokens, auto_compact_scope_tokens: local_scope },
        calibrated: ProjectedPromptPressure { total_tokens: total, auto_compact_scope_tokens: scope },
    }
}

#[allow(clippy::too_many_arguments)]
fn try_run_sampling_request<'a>(
    tool_runtime: ToolCallRuntime,
    sess: Arc<Session>,
    turn_context: Arc<TurnContext>,
    turn_store: Arc<codex_extension_api::ExtensionData>,
    client_session: &'a mut ModelClientSession,
    responses_metadata: &'a CodexResponsesMetadata,
    turn_diff_tracker: SharedTurnDiffTracker,
    prompt: &'a Prompt,
    generation_id: &'a ModelGenerationId,
    preparation_timing_guard: &'a mut Option<TurnTimingGuard>,
    pending_tool_manifest: Arc<Mutex<Option<codex_protocol::protocol::ToolManifestItem>>>,
    authoring_epoch: u64,
    cancellation_token: CancellationToken,
    attempt_progress: &'a mut SamplingAttemptProgress,
) -> impl std::future::Future<Output = CodexResult<SamplingRequestResult>> + 'a {
    Box::pin(async move {
        let mut active_without_pending_passes = 0_u8;
        let next_sample_reason =
            hold_sampling_readiness_for_ordered_prefix(reconcile_turn_progress(
                &turn_context.turn_timing_state,
                0,
                &mut active_without_pending_passes,
            ));
        turn_context
            .turn_timing_state
            .record_next_sample_block_reason_async(next_sample_reason).await;
        trace!(?next_sample_reason, "sampling admission reconciliation");
        if !sess.has_reference_context_item().await {
            client_session.invalidate_provider_history_inheritance(
                "realized context baseline is unknown before sampling",
            );
        }
        let terminal = {
            let active_turn = sess.active_turn.lock().await;
            active_turn
                .as_ref()
                .and_then(|active| active.terminal.as_ref())
                .filter(|terminal| terminal.turn_id() == turn_context.sub_id)
                .cloned()
                .ok_or(CodexErr::TurnAborted)?
        };
        let admission = terminal.sampling_admission();
        if matches!(admission, SamplingAdmission::Closed) {
            return Err(CodexErr::TurnAborted);
        }
        if let SamplingAdmission::Fenced(expected_generation) = admission {
            turn_context
                .turn_timing_state
                .record_next_sample_block_reason_async(NextSampleBlockReason::WaitingForGate).await;
            let wait_started_at_ms = turn_context.turn_timing_state.monotonic_offset_ms();
            let _sampling_waiter =
                SamplingGateWaiterGuard::new(Arc::clone(&turn_context.turn_timing_state));
            let wake = turn_context.turn_timing_state.observe_wait(
                "sampling", "sampling:interrupt-resolution",
                codex_protocol::timing::TurnTimingBlockingCategory::DependencyWait,
                terminal.wait_for_interrupt_resolution(&expected_generation),
            ).await;
            let wait_finished_at_ms = turn_context.turn_timing_state.monotonic_offset_ms();
            record_sampling_timer_reconciliation(
                &turn_context.turn_timing_state,
                ToolLifecycleTimerWait {
                    wait_kind: "sampling_interrupt_resolution".to_string(),
                    requested_timeout_ms: None,
                    effective_timeout_ms: Some(
                        wait_finished_at_ms.saturating_sub(wait_started_at_ms),
                    ),
                    deadline_at_ms: None,
                    wake_reason: if wake != TerminalWakeResult::Stale {
                        ToolLifecycleWakeReason::Completed
                    } else {
                        ToolLifecycleWakeReason::Retry
                    },
                    sequence: 0,
                },
                &mut active_without_pending_passes,
                "sampling interrupt resolution",
            )
            .await;
            if wake == TerminalWakeResult::PersistenceFailed {
                return Err(CodexErr::Fatal(
                    "interrupted request_user_input output was not durably persisted".to_string(),
                ));
            }
            return Err(CodexErr::TurnAborted);
        }
        let (read_prompt, computed_admission, terminal_read_projection) = if prompt.tool_calls_disabled {
            let projection = tokio::select! {
                biased;
                () = cancellation_token.cancelled() => return Err(CodexErr::TurnAborted),
                result = terminal_read_delivery::project(&sess, &turn_context, prompt) => result,
            };
            match projection {
                Ok(Some(mut projected)) => {
                    let mut admission = prepared_prompt_admission(&sess, &turn_context, &projected).await;
                    if !admission.fits {
                        // Preserve the normal cached schema prefix when it fits. On
                        // this recovery-only fallback the catalog is inert: make
                        // room for the required data, then admit the actual prompt.
                        projected.tools = Arc::new(crate::client_common::ToolSchemaArtifact::default());
                        projected.digests.tools = None;
                        admission = prepared_prompt_admission(&sess, &turn_context, &projected).await;
                    }
                    (Some(projected), Some(admission), true)
                }
                Ok(None) => (None, None, false),
                Err(terminal_read_delivery::RecoveryUnavailable) => {
                    let admission = prepared_prompt_admission(&sess, &turn_context, prompt).await;
                    turn_context.extension_data.insert(AdmissionRefusedProjection {
                        pressure: admission.local,
                        requires_compaction: true,
                    });
                    return Err(CodexErr::ContextWindowExceeded);
                }
            }
        } else {
            let (projected, admission) = choose_provider_read_prompt(&sess, &turn_context, prompt).await;
            (projected, admission, false)
        };
        let prompt = read_prompt.as_ref().unwrap_or(prompt);
        admit_prepared_prompt(
            &sess, &turn_context, prompt, computed_admission, terminal_read_projection,
        ).await?;
        let request_effort = sess.request_reasoning_effort(&turn_context).await;
        let service_tier = service_tier_for_sampling(&sess, &turn_context).await;
        feedback_tags!(
            model = turn_context.model_info.slug.clone(),
            approval_policy = turn_context.approval_policy.value(),
            sandbox_policy = &turn_context.sandbox_policy(),
            effort = request_effort,
            auth_mode = sess.services.auth_manager.auth_mode(),
            features = sess.features.enabled_features(),
        );
        let sampling_timing_guard = turn_context.turn_timing_state.begin_sampling();
        client_session.set_turn_timing(Arc::clone(&turn_context.turn_timing_state));
        client_session.set_startup_timing(Arc::clone(&sess.startup_timing));
        if let Some(startup_prewarm) = sess.take_session_startup_prewarm().await {
            let claim_started_at = std::time::Instant::now();
            let startup_wait = turn_context
                .turn_timing_state
                .begin_startup_prewarm_wait_outside_preparation(preparation_timing_guard);
            let resolution = startup_prewarm
                .resolve(
                    &turn_context.session_telemetry,
                    &sess.startup_timing,
                    &cancellation_token,
                )
                .await;
            drop(startup_wait);
            let (timing_status, claim_status) = match resolution {
                SessionStartupPrewarmResolution::Cancelled => return Err(CodexErr::TurnAborted),
                SessionStartupPrewarmResolution::Ready(prewarmed_session) => {
                    turn_context
                        .turn_timing_state
                        .record_ready_startup_prewarm();
                    let claim = client_session
                        .claim_startup_prewarm(
                            *prewarmed_session,
                            prompt,
                            &turn_context.model_info,
                            request_effort.clone(),
                            turn_context.reasoning_summary,
                            service_tier.clone(),
                            responses_metadata,
                        )
                        .await?;
                    match claim {
                        StartupPrewarmClaim::ResponseChain => {
                            ("prewarm_winner", "ready_compatible_reuse")
                        }
                        StartupPrewarmClaim::TransportOnly => {
                            ("prewarm_transport_winner", "ready_transport_reuse")
                        }
                        StartupPrewarmClaim::Rejected => {
                            ("stale_incompatible", "stale_incompatible")
                        }
                    }
                }
                SessionStartupPrewarmResolution::Unavailable {
                    status: "disabled", ..
                } => ("disabled", "disabled"),
                SessionStartupPrewarmResolution::Unavailable { .. } => {
                    ("ordinary_dispatch_winner", "ordinary_dispatch_winner")
                }
            };
            sess.startup_timing.record_prewarm_status(timing_status);
            turn_context.session_telemetry.record_startup_phase(
                "startup_prewarm_claim",
                claim_started_at.elapsed(),
                Some(claim_status),
            );
        }
        let model_request_timing_guard = turn_context.turn_timing_state.begin_model_request_wait();
        drop(preparation_timing_guard.take());
        let boundary_session = Arc::clone(&sess);
        let boundary_turn_context = Arc::clone(&turn_context);
        let boundary_request_effort = request_effort.clone();
        let boundary_cancellation_token = cancellation_token.clone();
        let boundary_turn_id = turn_context.sub_id.clone();
        let boundary_turn_timing = Arc::clone(&turn_context.turn_timing_state);
        let (mut boundary_runtime_identity, boundary_harness_build) =
            turn_context.runtime_identity().await;
        if let Some(manifest) = pending_tool_manifest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            boundary_runtime_identity.insert("tool_manifest_v1".to_string(), manifest.hash.clone());
        }
        let bound_context_attempts = Arc::new(Mutex::new(HashSet::new()));
        let boundary_bound_context_attempts = Arc::clone(&bound_context_attempts);
        let boundary_tool_runtime = tool_runtime.clone();
        let boundary_pending_tool_manifest = Arc::clone(&pending_tool_manifest);
        let boundary_workspace_freshness_notices = prompt
            .input
            .iter()
            .flat_map(|item| match item {
                ResponseItem::Message { role, content, .. } if role == "developer" => content
                    .iter()
                    .filter_map(|item| match item {
                        ContentItem::InputText { text }
                            if text.starts_with("<workspace_evidence_invalidation>\n") =>
                        {
                            Some(text.clone())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect::<Vec<_>>();
        let attempt_prepared: AttemptPreparedCallback = Arc::new(move |identity| {
            let tool_runtime = boundary_tool_runtime.clone();
            let sess = Arc::clone(&boundary_session);
            // Retain the request's own coordinator after detach or successor install.
            let terminal = Arc::clone(&terminal);
            let turn_context = Arc::clone(&boundary_turn_context);
            let request_effort = boundary_request_effort.clone();
            let cancellation_token = boundary_cancellation_token.clone();
            let turn_id = boundary_turn_id.clone();
            let turn_timing_state = Arc::clone(&boundary_turn_timing);
            let runtime_identity = boundary_runtime_identity.clone();
            let harness_build = boundary_harness_build.clone();
            let bound_context_attempts = Arc::clone(&boundary_bound_context_attempts);
            let pending_tool_manifest = Arc::clone(&boundary_pending_tool_manifest);
            let workspace_freshness_notices = boundary_workspace_freshness_notices.clone();
            Box::pin(async move {
                turn_timing_state
                    .record_next_sample_block_reason_async(NextSampleBlockReason::WaitingForGate).await;
                let wait_started_at_ms = turn_timing_state.monotonic_offset_ms();
                let mut active_without_pending_passes = 0;
                let sampling_waiter =
                    SamplingGateWaiterGuard::new(Arc::clone(&turn_timing_state));
                let admission = match turn_timing_state.observe_wait(
                    "sampling", "resource:sampling-admission",
                    codex_protocol::timing::TurnTimingBlockingCategory::ResourceContention,
                    terminal.acquire_sampling_admission(),
                ).await {
                    SamplingAdmission::Allowed(admission) => admission,
                    SamplingAdmission::Closed => return Err(CodexErr::TurnAborted),
                    SamplingAdmission::Fenced(expected_generation) => {
                        let wake = turn_timing_state.observe_wait(
                            "sampling", "sampling:interrupt-resolution",
                            codex_protocol::timing::TurnTimingBlockingCategory::DependencyWait,
                            terminal.wait_for_interrupt_resolution(&expected_generation),
                        ).await;
                        let wait_finished_at_ms = turn_timing_state.monotonic_offset_ms();
                        record_sampling_timer_reconciliation(
                            &turn_timing_state,
                            ToolLifecycleTimerWait {
                                wait_kind: "sampling_gate_acquisition_and_resolution".to_string(),
                                requested_timeout_ms: None,
                                effective_timeout_ms: Some(
                                    wait_finished_at_ms.saturating_sub(wait_started_at_ms),
                                ),
                                deadline_at_ms: None,
                                wake_reason: if wake != TerminalWakeResult::Stale {
                                    ToolLifecycleWakeReason::Completed
                                } else {
                                    ToolLifecycleWakeReason::Retry
                                },
                                sequence: 0,
                            },
                            &mut active_without_pending_passes,
                            "sampling gate fenced",
                        )
                        .await;
                        return if wake == TerminalWakeResult::PersistenceFailed {
                            Err(CodexErr::Fatal(
                                "interrupted request_user_input output was not durably persisted"
                                    .to_string(),
                            ))
                        } else {
                            Err(CodexErr::TurnAborted)
                        };
                    }
                };
                drop(sampling_waiter);
                let wait_finished_at_ms = turn_timing_state.monotonic_offset_ms();
                record_sampling_timer_reconciliation(
                    &turn_timing_state,
                    ToolLifecycleTimerWait {
                        wait_kind: "sampling_gate_acquisition".to_string(),
                        requested_timeout_ms: None,
                        effective_timeout_ms: Some(
                            wait_finished_at_ms.saturating_sub(wait_started_at_ms),
                        ),
                        deadline_at_ms: None,
                        wake_reason: ToolLifecycleWakeReason::Completed,
                        sequence: 0,
                    },
                    &mut active_without_pending_passes,
                    "sampling gate acquired",
                )
                .await;
                let manifest = pending_tool_manifest
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                // Checkpointing, ordered persistence, and the rollout flush run on
                // the critical path before every provider dispatch. Attribute them to
                // the persistence phase rather than leaving them inside transport
                // readiness, where they were indistinguishable from connection setup.
                let persistence_guard =
                    turn_timing_state.begin_local_phase(TurnLocalPhase::Persistence);
                let mut timing_checkpoint = turn_timing_state.sampling_checkpoint();
                timing_checkpoint.runtime_identity = runtime_identity;
                timing_checkpoint.harness_build = harness_build;
                let (bound_context, unresolved_context) = sess
                    .bind_context_baseline_candidate(
                        &identity.sampling_request_id,
                        &identity.physical_attempt_id,
                    )
                    .await;
                // Notices accumulate in the prompt, so persisting every text at every
                // boundary grows the rollout quadratically. Persist each text once
                // per rollout; later boundaries keep its position as a digest reference.
                let notice_digests = workspace_freshness_notices
                    .iter()
                    .map(|notice| {
                        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(notice.as_bytes()))
                    })
                    .collect::<Vec<_>>();
                let workspace_freshness_notices = {
                    let persisted = sess
                        .persisted_freshness_notice_digests
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    workspace_freshness_notices
                        .into_iter()
                        .zip(&notice_digests)
                        .map(|(notice, digest)| {
                            if persisted.contains(digest) {
                                format!(
                                    "<workspace_evidence_invalidation_ref sha256=\"{digest}\"/>"
                                )
                            } else {
                                notice
                            }
                        })
                        .collect::<Vec<_>>()
                };
                persist_sampling_prefix_before_dispatch(
                    sess.as_ref(),
                    manifest,
                    SamplingBoundaryItem {
                        sampling_request_id: identity.sampling_request_id.clone(),
                        physical_attempt_id: identity.physical_attempt_id.clone(),
                        workspace_freshness_notices,
                        turn_id: Some(turn_id),
                        unresolved_context,
                        timing_checkpoint: Some(timing_checkpoint),
                    },
                )
                .await?;
                // Preserve the accepted sampling prefix before another provider
                // attempt, without joining tools still running in yielded cells.
                // Their all-commits barrier belongs to terminalization; requiring
                // quiescence here can starve sampling while background tools poll.
                sess.flush_rollout().await?;
                sess.persisted_freshness_notice_digests
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend(notice_digests);
                drop(persistence_guard);
                if turn_context.session_source.is_non_root_agent() {
                    // Recheck each physical attempt after transport preparation,
                    // sampling admission and persistence waits, not before the gate.
                    let environments = sess.services.turn_environments.snapshot_now().await;
                    let environment = crate::tools::handlers::wait_for_tool_environment(
                        &environments,
                        None,
                        &cancellation_token,
                    )
                    .await
                    .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?
                    .ok_or_else(|| {
                        CodexErr::InvalidRequest(
                            "worker generation requires its selected workspace".into(),
                        )
                    })?;
                    crate::client::validate_request_effort_for_model(
                        &turn_context.model_info,
                        request_effort.as_ref(),
                    )
                    .map_err(CodexErr::InvalidRequest)?;
                    crate::tools::handlers::backend_capabilities::effective_snapshot(
                        &environment,
                        environment.cwd(),
                        turn_context.file_system_sandbox_context(None, environment.cwd()),
                        crate::tools::handlers::backend_capabilities::turn_configuration(&turn_context)
                            .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?,
                        codex_exec_server::CapabilityQuery::default(),
                        true,
                        &cancellation_token,
                    )
                    .await
                    .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?;
                }
                // Request auth was resolved before this callback. A retained
                // router/catalog must belong to that same still-current scope.
                // Later transitions are fenced by the request's dispatch epoch.
                if !tool_runtime.mcp_auth_scope_is_current() {
                    return Err(CodexErr::McpAuthScopeChanged);
                }
                if bound_context {
                    bound_context_attempts
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert((
                            identity.sampling_request_id.clone(),
                            identity.physical_attempt_id.clone(),
                        ));
                }
                turn_timing_state
                    .record_next_sample_block_reason_async(NextSampleBlockReason::ReadyToSample).await;
                // Preparation can await persistence and environment readiness
                // while terminalization independently claims this turn.
                if cancellation_token.is_cancelled()
                    || !matches!(terminal.sampling_admission(), SamplingAdmission::Allowed(()))
                {
                    return Err(CodexErr::TurnAborted);
                }
                Ok(Some(admission))
            })
        });
        // In-memory history already contains the accepted ordered mutations.
        // Surface writer failures here; terminalization owns the durability barrier.
        sess.check_tool_history_persistence()?;
        let steering = sess.input_queue.wait_for_user_intent_change(authoring_epoch);
        tokio::pin!(steering);
        let mut was_steered = false;
        let stream_open = {
            let request = Box::pin(client_session.stream_with_attempt_prepared(
                prompt,
                &turn_context.model_info,
                &turn_context.session_telemetry,
                request_effort.clone(),
                turn_context.reasoning_summary,
                service_tier,
                responses_metadata,
                Some(attempt_prepared),
            ))
            .instrument(trace_span!("stream_request"))
            .or_cancel(&cancellation_token);
            tokio::pin!(request);
            tokio::select! {
                biased;
                _ = &mut steering => {
                    was_steered = true;
                    None
                }
                result = &mut request => Some(result?),
            }
        };
        let mut stream = match stream_open {
            Some(Ok(stream)) => Some(stream),
            Some(Err(err)) => {
                attempt_progress.retry_source = client_session.take_stream_retry_source();
                return Err(err);
            }
            None => None,
        };
        let mut stream_retry_source = client_session.take_stream_retry_source();
        let mut stream_failure_source = None;
        drop(model_request_timing_guard);
        let attempt_identity = stream
            .as_ref()
            .and_then(|stream| stream.attempt_identity().cloned());
        sess.bind_rate_limit_account(&turn_context, client_session.dispatched_account().cloned())
            .await;
        let mut in_flight: FuturesOrdered<BoxFuture<'static, InFlightToolResult>> =
            FuturesOrdered::new();
        let mut completed_in_flight = VecDeque::new();
        let response_item_recorder = OrderedResponseItemRecorder::default();
        let mut earlier_tool_calls_eligible = true;
        let mut needs_follow_up = false;
        let mut tool_result_continuation = false;
        let mut server_end_turn_false = false;
        let mut last_agent_message: Option<String> = None;
        let mut assistant_output = None;
        let mut final_message_candidate = None;
        let mut active_item: Option<TurnItem> = None;
        let mut active_tool_argument_diff_consumer: Option<(
            String,
            Box<dyn ToolArgumentDiffConsumer>,
        )> = None;
        let mut context_baseline_committed = false;
        let mut should_emit_turn_diff = false;
        let mut should_emit_token_count = false;
        let mut completed_sampling_usage = None;
        let mut latest_models_etag = None;
        let mut last_safety_buffering = None;
        let reasoning_effort = request_effort
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| "default".to_string());
        let plan_mode = turn_context.collaboration_mode.mode == ModeKind::Plan;
        let mut assistant_message_stream_parsers = AssistantMessageStreamParsers::new(plan_mode);
        let mut plan_mode_state = plan_mode.then(|| PlanModeStreamState::new(&sess, &turn_context));
        // S1: only a contributor that may rewrite assistant text forces buffering. Contributors
        // that just annotate non-text fields keep true streaming, and buffered items still replay
        // their finalized text as a delta before completion.
        let defer_streamed_turn_items_for_contributors = sess
            .services
            .extensions
            .turn_item_contributors()
            .iter()
            .any(|contributor| contributor.mutates_assistant_text());
        let mut active_item_is_streaming_to_client = false;
        let waiting_tool_cancellation_token = cancellation_token.child_token();
        let receiving_span = trace_span!("receiving_stream");
        let mut model_stream_processing_handoff: Option<TurnTimingGuard> = None;
        let outcome: CodexResult<UnsettledSamplingRequestResult> = loop {
            let Some(stream) = stream.as_mut() else {
                break Ok(UnsettledSamplingRequestResult::steered(
                    tool_result_continuation,
                ));
            };
            let handle_responses = trace_span!(
                parent: &receiving_span,
                "handle_responses",
                otel.name = field::Empty,
                tool_name = field::Empty,
                from = field::Empty,
                codex.request.reasoning_effort = %reasoning_effort,
                gen_ai.usage.input_tokens = field::Empty,
                gen_ai.usage.cache_read.input_tokens = field::Empty,
                gen_ai.usage.output_tokens = field::Empty,
                codex.usage.reasoning_output_tokens = field::Empty,
                codex.usage.total_tokens = field::Empty,
            );

            let model_stream_wait_timing_guard =
                turn_context.turn_timing_state.begin_model_stream_wait();
            // Close the previous event's processing only after this wait opens. A gap
            // between the two guards records an orchestration interval for every
            // streamed event, which fills the exact activity timeline within minutes.
            drop(model_stream_processing_handoff.take());
            let stream_event = tokio::select! {
                biased;
                _ = &mut steering => {
                    was_steered = true;
                    break Ok(UnsettledSamplingRequestResult::steered(
                        tool_result_continuation,
                    ));
                }
                Some(completion) = in_flight.next(), if !in_flight.is_empty() => {
                    drop(model_stream_wait_timing_guard);
                    // Poll eager work while the provider is still streaming, but
                    // defer model-visible delivery until the response has closed.
                    // FuturesOrdered makes this buffer provider-call ordered.
                    completed_in_flight.push_back(completion);
                    continue;
                }
                event = stream
                    .next()
                    .instrument(trace_span!(parent: &handle_responses, "receiving"))
                    .or_cancel(&cancellation_token) => event,
            };
            let event = match stream_event {
                Ok(event) => event,
                Err(codex_async_utils::CancelErr::Cancelled) => break Err(CodexErr::TurnAborted),
            };

            let event = match event {
                Some(Ok(event)) => event,
                Some(Err(err)) => {
                    drop(model_stream_wait_timing_guard);
                    if let Some(token_usage) = err.terminal_usage() {
                        turn_context
                            .turn_timing_state
                            .record_generation_token_usage(token_usage.as_ref());
                        if let Err(accounting_error) = sess
                            .record_failed_attempt_usage(&turn_context, token_usage.as_ref(), attempt_identity.as_ref())
                            .await
                        {
                            break Err(accounting_error);
                        }
                    }
                    stream_failure_source = stream_retry_source.take();
                    break Err(err.into_response_error());
                }
                None => {
                    break Err(CodexErr::Stream(
                        "stream closed before response.completed".into(),
                        None,
                    ));
                }
            };

            // Open processing before closing the wait, for the same reason.
            model_stream_processing_handoff = turn_context
                .turn_timing_state
                .begin_model_stream_processing(&event);
            drop(model_stream_wait_timing_guard);
            sess.services
                .session_telemetry
                .record_responses(&handle_responses, &event);
            record_turn_ttft_metric(&turn_context, &event);

            if !context_baseline_committed && let Some(identity) = attempt_identity.as_ref() {
                let context_baseline_was_bound = bound_context_attempts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
                    .any(|(sampling_request_id, physical_attempt_id)| {
                        sampling_request_id == &identity.sampling_request_id
                            && physical_attempt_id == &identity.physical_attempt_id
                    });
                if !context_baseline_was_bound {
                    // Unchanged world state does not stage a context candidate. Avoid taking the
                    // session-state lock on the first response event when there is nothing to commit.
                    context_baseline_committed = true;
                } else {
                    match sess
                        .commit_context_baseline_candidate(
                            &identity.sampling_request_id,
                            &identity.physical_attempt_id,
                        )
                        .await
                    {
                        Ok(true) => context_baseline_committed = true,
                        Ok(false) => {
                            sess.mark_context_baseline_unknown().await;
                            client_session.invalidate_provider_history_inheritance(
                                "prepared context did not match the provider-accepted attempt",
                            );
                            break Err(CodexErr::Fatal(
                                "provider accepted a sampling attempt without a matching prepared context"
                                    .to_string(),
                            ));
                        }
                        Err(err) => {
                            sess.mark_context_baseline_unknown().await;
                            client_session.invalidate_provider_history_inheritance(
                                "authoritative context persistence failed after provider acceptance",
                            );
                            break Err(CodexErr::Fatal(format!(
                                "provider accepted sampling attempt but authoritative context persistence failed: {err}"
                            )));
                        }
                    }
                }
            }

            match event {
                ResponseEvent::Created => {}
                ResponseEvent::OutputItemDone(mut item) => {
                    attempt_progress.accepted_output = true;
                    assign_missing_streamed_response_item_id(&mut item, active_item.as_ref());
                    if let Some((_, mut consumer)) = active_tool_argument_diff_consumer.take()
                        && let Ok(Some(event)) = consumer.finish()
                    {
                        sess.send_event(&turn_context, event).await;
                    }
                    let previously_active_item = active_item.take();
                    let previously_streamed_item = if active_item_is_streaming_to_client {
                        previously_active_item
                    } else {
                        None
                    };
                    active_item_is_streaming_to_client = false;
                    if let Some(previous) = previously_streamed_item.as_ref()
                        && matches!(previous, TurnItem::AgentMessage(_))
                    {
                        let item_id = previous.id();
                        flush_assistant_text_segments_for_item(
                            &sess,
                            &turn_context,
                            plan_mode_state.as_mut(),
                            &mut assistant_message_stream_parsers,
                            &item_id,
                        )
                        .await;
                    }
                    if let Some(state) = plan_mode_state.as_mut() {
                        match handle_assistant_item_done_in_plan_mode(
                            &sess,
                            &turn_context,
                            turn_store.as_ref(),
                            &item,
                            state,
                            previously_streamed_item.as_ref(),
                            &mut last_agent_message,
                            &mut assistant_output,
                            &mut final_message_candidate,
                        )
                        .await
                        {
                            Ok(true) => continue,
                            Ok(false) => {}
                            Err(err) => break Err(CodexErr::Io(err)),
                        }
                    }

                    let mut ctx = HandleOutputCtx {
                        sess: sess.clone(),
                        turn_context: turn_context.clone(),
                        turn_store: Arc::clone(&turn_store),
                        tool_runtime: tool_runtime.clone(),
                        cancellation_token: cancellation_token.child_token(),
                        waiting_tool_cancellation_token: waiting_tool_cancellation_token.clone(),
                        response_item_recorder: response_item_recorder.clone(),
                    };

                    let output_result = match Box::pin(handle_output_item_done(
                        &mut ctx,
                        item,
                        previously_streamed_item,
                        &mut earlier_tool_calls_eligible,
                    ))
                    .instrument(handle_responses)
                    .await
                    {
                        Ok(output_result) => output_result,
                        Err(err) => break Err(err),
                    };
                    if let Some(tool_future) = output_result.tool_future {
                        // Poll every accepted call while the response is streaming. The
                        // runtime still owns repository gates, approvals and cancellation;
                        // FuturesOrdered preserves provider order when relaying results.
                        if output_result.eager_read_eligible {
                            in_flight.push_back(start_eager_tool_future(tool_future));
                        } else {
                            in_flight.push_back(tool_future.into_future().boxed());
                        }
                    }
                    if let Some(agent_message) = output_result.last_agent_message {
                        last_agent_message = Some(agent_message);
                    }
                    if let Some(output) = output_result.assistant_output {
                        if let Some(candidate) = final_message_candidate_from_output(output.clone())
                        {
                            update_final_message_candidate(&mut final_message_candidate, candidate);
                        }
                        assistant_output = Some(output);
                    }
                    needs_follow_up |= output_result.needs_follow_up;
                    tool_result_continuation |= output_result.needs_follow_up;
                }
                ResponseEvent::OutputItemAdded(mut item) => {
                    assign_missing_streamed_response_item_id(&mut item, /*active_item*/ None);
                    if !matches!(turn_context.session_source, SessionSource::SubAgent(_))
                        && crate::unified_exec::speculative_shell::announces_shell_work(&item)
                    {
                        sess.services.unified_exec_manager.prime_speculative_shell();
                    }
                    if let Some((call_id, tool_name)) = tool_argument_diff_target(&item) {
                        active_tool_argument_diff_consumer = tool_runtime
                            .create_diff_consumer(&tool_name)
                            .map(|consumer| (call_id, consumer));
                    }
                    if let Some(turn_item) = handle_non_tool_response_item(
                        sess.as_ref(),
                        TurnItemContributorPolicy::Skip,
                        &item,
                        plan_mode,
                    )
                    .await
                    {
                        let mut turn_item = turn_item;
                        let stream_item_to_client = !defer_streamed_turn_items_for_contributors
                            && crate::stream_events_utils::deferred_final_output(
                                &turn_context, &turn_item,
                            ).is_none();
                        let mut seeded_parsed: Option<ParsedAssistantTextDelta> = None;
                        let mut seeded_item_id: Option<String> = None;
                        if stream_item_to_client
                            && matches!(turn_item, TurnItem::AgentMessage(_))
                            && let Some(raw_text) = raw_assistant_output_text_from_item(&item)
                        {
                            let item_id = turn_item.id();
                            let mut seeded = assistant_message_stream_parsers
                                .seed_item_text(&item_id, &raw_text);
                            if let TurnItem::AgentMessage(agent_message) = &mut turn_item {
                                agent_message.content =
                                    vec![codex_protocol::items::AgentMessageContent::Text {
                                        text: if plan_mode {
                                            String::new()
                                        } else {
                                            std::mem::take(&mut seeded.visible_text)
                                        },
                                    }];
                            }
                            seeded_parsed = plan_mode.then_some(seeded);
                            seeded_item_id = Some(item_id);
                        }
                        if stream_item_to_client {
                            if let Some(state) = plan_mode_state.as_mut()
                                && matches!(turn_item, TurnItem::AgentMessage(_))
                            {
                                let item_id = turn_item.id();
                                state
                                    .pending_agent_message_items
                                    .insert(item_id, turn_item.clone());
                            } else {
                                sess.emit_turn_item_started(&turn_context, &turn_item).await;
                            }
                            if let (Some(state), Some(item_id), Some(parsed)) = (
                                plan_mode_state.as_mut(),
                                seeded_item_id.as_deref(),
                                seeded_parsed,
                            ) {
                                let _ = emit_streamed_assistant_text_delta(
                                    &sess,
                                    &turn_context,
                                    Some(state),
                                    item_id,
                                    parsed,
                                )
                                .await;
                            }
                        }
                        active_item = Some(turn_item);
                        active_item_is_streaming_to_client = stream_item_to_client;
                    }
                }
                ResponseEvent::ServerModel(server_model) => {
                    if !turn_context
                        .server_model_warning_emitted
                        .load(Ordering::Relaxed)
                        && sess
                            .maybe_warn_on_server_model_mismatch(&turn_context, server_model)
                            .await
                    {
                        turn_context
                            .server_model_warning_emitted
                            .store(true, Ordering::Relaxed);
                    }
                }
                ResponseEvent::ModelVerifications(verifications) => {
                    if !turn_context
                        .model_verification_emitted
                        .swap(true, Ordering::Relaxed)
                    {
                        sess.emit_model_verification(&turn_context, verifications)
                            .await;
                    }
                }
                ResponseEvent::TurnModerationMetadata(metadata) => {
                    sess.emit_turn_moderation_metadata(&turn_context, metadata)
                        .await;
                }
                ResponseEvent::SafetyBuffering(buffering) => {
                    let update = SafetyBufferingEvent {
                        model: turn_context.model_info.slug.clone(),
                        use_cases: buffering.use_cases,
                        reasons: buffering.reasons,
                        show_buffering_ui: buffering.show_buffering_ui,
                        faster_model: buffering.faster_model,
                    };
                    // Scope suppression to this response, not across retries or turns.
                    if last_safety_buffering.as_ref() != Some(&update) {
                        last_safety_buffering = Some(update.clone());
                        sess.send_event(&turn_context, EventMsg::SafetyBuffering(update))
                            .await;
                    }
                }
                ResponseEvent::ServerReasoningIncluded(_) => {}
                ResponseEvent::RateLimits(snapshot) => {
                    // Publish each keyed family before another update selects a different bucket.
                    sess.update_rate_limits(&turn_context, snapshot).await;
                }
                ResponseEvent::ModelsEtag(etag) => {
                    latest_models_etag = Some(etag);
                }
                ResponseEvent::Completed {
                    response_id,
                    token_usage,
                    end_turn,
                    ..
                } => {
                    if let Some(identity) = attempt_identity.as_ref() {
                        turn_context.extension_data.insert(identity.clone());
                        turn_context
                            .turn_timing_state
                            .record_model_response_id(&identity.physical_attempt_id, &response_id);
                    }
                    if let Some(input) = client_session.effective_consumption_input() {
                        let offers = turn_context.extension_data.get::<ProviderReadOffers>();
                        let consumed = offers.as_ref().map_or(std::borrow::Cow::Borrowed(input), |offers| {
                            offers.observe_completion(
                                input,
                                client_session.effective_history().map(Arc::as_ref),
                                &turn_context.turn_timing_state,
                            )
                        });
                        sess.mark_tool_history_consumed(
                            &turn_context,
                            &consumed,
                            client_session.effective_history().map_or(input, Arc::as_ref),
                            generation_id.clone(),
                        )
                        .await;
                    }
                    turn_context
                        .turn_timing_state
                        .record_generation_token_usage(token_usage.as_ref());
                    let remaining_deltas = flush_assistant_text_segments_all(
                        &sess,
                        &turn_context,
                        plan_mode_state.as_mut(),
                        &mut assistant_message_stream_parsers,
                    )
                    .await;
                    if let Some(active) = active_item.as_mut() {
                        for delta in remaining_deltas {
                            if delta.item_id == active.id() {
                                apply_partial_agent_message_delta(active, &delta);
                            }
                        }
                    }
                    // Missing usage must describe the committed response prefix.
                    // Tools still execute concurrently; auxiliary delivery is joined below.
                    if token_usage.is_none()
                        && let Err(error) = response_item_recorder.flush_required().await
                    {
                        cancellation_token.cancel();
                        break Err(error);
                    }
                    // Train using the prepared content recipe; timing diagnostics
                    // continue to reject ambiguous attempts and missing metadata.
                    let effective_history = client_session
                        .effective_history()
                        .unwrap_or(&prompt.input)
                        .clone();
                    turn_context
                        .extension_data
                        .insert(prompt.calibration_basis_for_provider(effective_history, 0, turn_context.provider.info().is_openai()));
                    let budget_result = sess
                        .record_token_usage_info(&turn_context, token_usage.as_ref())
                        .await;
                    should_emit_token_count = true;
                    completed_sampling_usage = token_usage;
                    should_emit_turn_diff = true;
                    if let Err(err) = budget_result {
                        break Err(err);
                    }
                    if let Some(false) = end_turn {
                        needs_follow_up = true;
                        server_end_turn_false = true;
                    }
                    let generation_cache_warm = completed_sampling_usage
                        .as_ref()
                        .and_then(|usage| {
                            Some((usage.known_cached_input()?, usage.known_non_cached_input()?))
                        })
                        .is_some_and(|(cached, uncached)| cached > 0 && cached >= uncached);
                    break Ok(UnsettledSamplingRequestResult {
                        needs_follow_up,
                        generation_cache_warm,
                        last_agent_message,
                        assistant_output,
                        tool_result_continuation,
                        server_end_turn_false,
                    });
                }
                ResponseEvent::OutputTextDelta(delta) => {
                    // In review child threads, suppress assistant text deltas; the
                    // UI will show a selection popup from the final ReviewOutput.
                    if let Some(active) = active_item.as_mut() {
                        if !active_item_is_streaming_to_client {
                            continue;
                        }
                        if let TurnItem::AgentMessage(message) = active {
                            let item_id = message.id.as_str();
                            let parsed =
                                assistant_message_stream_parsers.parse_delta(item_id, &delta);
                            if let Some(event) = emit_streamed_assistant_text_delta(
                                &sess,
                                &turn_context,
                                plan_mode_state.as_mut(),
                                item_id,
                                parsed,
                            )
                            .await
                            {
                                apply_partial_agent_message_delta(active, &event);
                            }
                        } else {
                            let event = AgentMessageContentDeltaEvent {
                                thread_id: sess.thread_id.to_string(),
                                turn_id: turn_context.sub_id.clone(),
                                item_id: active.id(),
                                delta,
                            };
                            sess.send_event(
                                &turn_context,
                                EventMsg::AgentMessageContentDelta(event),
                            )
                            .await;
                        }
                    } else {
                        error_or_panic("OutputTextDelta without active item".to_string());
                    }
                }
                ResponseEvent::ToolCallInputDelta {
                    item_id: _,
                    call_id,
                    delta,
                } => {
                    let Some((active_call_id, consumer)) =
                        active_tool_argument_diff_consumer.as_mut()
                    else {
                        continue;
                    };
                    let call_id = match call_id {
                        Some(call_id) if call_id.as_str() != active_call_id.as_str() => continue,
                        Some(call_id) => call_id,
                        None => active_call_id.clone(),
                    };
                    if let Some(event) =
                        consumer.consume_diff(turn_context.as_ref(), call_id, &delta)
                    {
                        sess.send_event(&turn_context, event).await;
                    }
                }
                ResponseEvent::ReasoningSummaryDelta {
                    delta,
                    summary_index,
                } => {
                    if let Some(active) = active_item.as_mut() {
                        if !active_item_is_streaming_to_client {
                            continue;
                        }
                        if let TurnItem::Reasoning(reasoning) = active {
                            append_partial_reasoning_text(
                                &mut reasoning.summary_text,
                                summary_index,
                                &delta,
                            );
                        }
                        let event = ReasoningContentDeltaEvent {
                            thread_id: sess.thread_id.to_string(),
                            turn_id: turn_context.sub_id.clone(),
                            item_id: active.id(),
                            delta,
                            summary_index,
                        };
                        sess.send_event(&turn_context, EventMsg::ReasoningContentDelta(event))
                            .await;
                    } else {
                        error_or_panic("ReasoningSummaryDelta without active item".to_string());
                    }
                }
                ResponseEvent::ReasoningSummaryPartAdded { summary_index } => {
                    if let Some(active) = active_item.as_ref() {
                        if !active_item_is_streaming_to_client {
                            continue;
                        }
                        let event =
                            EventMsg::AgentReasoningSectionBreak(AgentReasoningSectionBreakEvent {
                                item_id: active.id(),
                                summary_index,
                            });
                        sess.send_event(&turn_context, event).await;
                    } else {
                        error_or_panic("ReasoningSummaryPartAdded without active item".to_string());
                    }
                }
                ResponseEvent::ReasoningSummaryDone { .. } => {}
                ResponseEvent::ReasoningContentDelta {
                    delta,
                    content_index,
                } => {
                    if let Some(active) = active_item.as_mut() {
                        if !active_item_is_streaming_to_client {
                            continue;
                        }
                        if let TurnItem::Reasoning(reasoning) = active {
                            append_partial_reasoning_text(
                                &mut reasoning.raw_content,
                                content_index,
                                &delta,
                            );
                        }
                        let event = ReasoningRawContentDeltaEvent {
                            thread_id: sess.thread_id.to_string(),
                            turn_id: turn_context.sub_id.clone(),
                            item_id: active.id(),
                            delta,
                            content_index,
                        };
                        sess.send_event(&turn_context, EventMsg::ReasoningRawContentDelta(event))
                            .await;
                    } else {
                        error_or_panic("ReasoningRawContentDelta without active item".to_string());
                    }
                }
            }
        };
        // Dropping the stream cancels its mapper. Retire a socket that may still
        // own that response, but keep completed ancestry on a pre-dispatch steer.
        drop(stream);
        if outcome.is_err() || was_steered {
            waiting_tool_cancellation_token.cancel();
        }
        if was_steered {
            let request_may_have_been_sent = client_session.interrupt_response_for_steering();
            final_message_candidate = None;
            if request_may_have_been_sent && !context_baseline_committed {
                sess.mark_context_baseline_unknown().await;
            }
        }
        drop(model_stream_processing_handoff);
        drop(sampling_timing_guard);

        let remaining_deltas = flush_assistant_text_segments_all(
            &sess,
            &turn_context,
            plan_mode_state.as_mut(),
            &mut assistant_message_stream_parsers,
        )
        .await;
        if let Some(active) = active_item.as_mut() {
            for delta in remaining_deltas {
                if delta.item_id == active.id() {
                    apply_partial_agent_message_delta(active, &delta);
                }
            }
        }
        // Close only items that were actually streamed. These partial snapshots close
        // the item stream; the unchanged turn result still reports failure or interruption.
        if let Some(state) = plan_mode_state.as_mut() {
            complete_partial_plan_items(state).await;
        }
        if active_item_is_streaming_to_client
            && let Some(mut item) = active_item.take()
            && (plan_mode_state.is_none() || !matches!(item, TurnItem::AgentMessage(_)))
        {
            if let TurnItem::AgentMessage(message) = &mut item {
                message.phase = None;
                message.interruption = Some(if was_steered {
                    "Stream interrupted by new user input before provider item finalization".to_string()
                } else {
                    format!("Provider did not finalize this streamed prefix: {}",
                        outcome.as_ref().err().map(ToString::to_string)
                            .unwrap_or_else(|| "response ended without output_item.done".to_string()))
                });
            }
            sess.emit_turn_item_completed(&turn_context, item).await;
        }
        // Join ordered response recording before publishing tool outputs. Execution
        // already overlaps the stream and does not wait for this response-wide flush.
        if let Err(error) = response_item_recorder.flush().await {
            // Execution may already have started, but outputs must not be relayed
            // without their recorded call prefix. Cancel remaining owned work.
            cancellation_token.cancel();
            return Err(error);
        }

        let tool_blocking_timing_guard = if in_flight.is_empty() && completed_in_flight.is_empty() {
            None
        } else {
            Some(turn_context.turn_timing_state.begin_tool_blocking())
        };
        let required_tool_terminal = drain_in_flight_with_buffer(
            &mut completed_in_flight,
            &mut in_flight,
            sess.clone(),
            turn_context.clone(),
        )
        .await;
        drop(tool_blocking_timing_guard);
        let (required_tool_terminal, background_completions) = required_tool_terminal?;

        let terminal = {
            let active_turn = sess.active_turn.lock().await;
            active_turn
                .as_ref()
                .and_then(|active| active.terminal.clone())
        };
        if let Some(terminal) = terminal
            && terminal.interrupt_pending()
        {
            let generation = terminal.wake_generation_id();
            if let Err(err) = sess.flush_rollout().await {
                let _ = terminal.mark_interrupt_persistence_failed(&generation);
                return Err(CodexErr::Fatal(format!(
                    "failed to durably flush interrupted request_user_input output: {err}"
                )));
            }
            if terminal.mark_interrupt_output_durable(&generation) == TerminalWakeResult::Stale {
                return Err(CodexErr::TurnAborted);
            }
            return Err(CodexErr::TurnAborted);
        }

        // A tool result guarantees another request in this turn. A later assistant
        // item in the same response must not defer already queued mailbox input.
        if tool_result_continuation && required_tool_terminal.is_none() {
            sess.input_queue
                .accept_mailbox_delivery_for_current_turn(&sess.active_turn, &turn_context.sub_id)
                .await;
        }

        if should_emit_token_count {
            // A tool call such as request_user_input can intentionally pause the turn. Emit token
            // counts only after pending tools resolve so clients do not see progress events while the
            // turn is waiting on the user. This also needs to happen before returning cancellation so
            // token usage already recorded from the completed response is still persisted.
            sess.send_token_count_with_attempt(
                &turn_context,
                attempt_identity.as_ref().zip(completed_sampling_usage.as_ref()),
            )
            .await;
        }

        if cancellation_token.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }

        let settled_state = {
            let tracker = turn_diff_tracker.lock().await;
            SamplingRequestSettledState {
                mutation_revision: tracker.current_mutation_revision(),
                attributed_mutation_revision: tracker.attributed_mutation_revision(),
                command_mutation_intent_revision: tracker.command_mutation_intent_revision(),
                tool_exposure_revision: turn_context.deferred_tool_activation_revision(),
            }
        };
        let outcome = outcome.map(|result| SamplingRequestResult {
            needs_follow_up: result.needs_follow_up,
            generation_cache_warm: result.generation_cache_warm,
            last_agent_message: result.last_agent_message,
            assistant_output: result.assistant_output,
            final_message_candidate: final_message_candidate.map(|mut candidate| {
                candidate.completion_attempt_id =
                    format!("{}:{}", generation_id.turn_id, generation_id.ordinal);
                turn_context.turn_timing_state.record_final_candidate(
                    &candidate.completion_attempt_id, &candidate.item_id);
                candidate
            }),
            settled_state,
            tool_result_continuation: result.tool_result_continuation,
            server_end_turn_false: result.server_end_turn_false,
            required_tool_terminal,
            background_completions,
        });

        if should_emit_turn_diff {
            let (unified_diff, invalidation_warning) = {
                let mut tracker = turn_diff_tracker.lock().await;
                (
                    tracker.take_unified_diff_if_changed(),
                    tracker.take_invalidation_warning(),
                )
            };
            if let Some(message) = invalidation_warning {
                sess.send_event(
                    &turn_context,
                    EventMsg::Warning(codex_protocol::protocol::WarningEvent {
                        message: message.to_string(),
                    }),
                )
                .await;
            }
            if let Some(unified_diff) = unified_diff {
                let msg = EventMsg::TurnDiff(TurnDiffEvent { unified_diff });
                sess.clone().send_event(&turn_context, msg).await;
            }
        }

        if let Some(etag) = latest_models_etag {
            let models_manager = Arc::clone(&sess.services.models_manager);
            let http_client_factory = turn_context.config.http_client_factory();
            models_manager.hint_etag(etag, http_client_factory);
        }

        // A later local failure returned above must not inherit this stream's source.
        attempt_progress.retry_source = stream_failure_source;
        outcome
    })
}

pub(crate) fn get_last_assistant_message_from_turn(responses: &[ResponseItem]) -> Option<String> {
    for item in responses.iter().rev() {
        if let Some(message) = last_assistant_message_from_item(item, /*plan_mode*/ false) {
            return Some(message);
        }
    }
    None
}



