//! Stabilize pending-turn plans and report failures before persistence or model dispatch.

use std::future::Future;
use std::sync::Arc;
use std::path::PathBuf;

use codex_analytics::TrackEventsContext;
use codex_analytics::build_track_events_context;
use codex_async_utils::OrCancelExt;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use codex_protocol::user_input::UserInput;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::trace_span;
use tracing::warn;

use crate::client::ModelClientSession;
use crate::plugins::collect_explicit_plugin_mentions;
use crate::plugins::PluginCapabilitySummary;
use crate::plugins::build_plugin_injections;
use crate::session::PreparedContextUpdate;
use crate::session::PreviousTurnSettings;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::stable_context::filter_unchanged_stable_context_items;
use crate::stable_context::mark_trusted_stable_context_item;
use crate::tools::ToolRouter;

use super::context_maintenance::PendingInputMaintenance;
use super::context_maintenance::ProjectedPromptPressure;
use super::context_maintenance::run_history_pre_sampling_compact;
use super::context_maintenance::run_pending_input_pre_sampling_compact;
use crate::tasks::TurnTaskResult;
use crate::context::world_state::WorldState;
use crate::turn_timing::TurnLocalPhase;
use super::input::record_inspected_inputs;
use super::tool_surface::built_tools_for_pending_turn;
use super::LOG_TARGET;
use super::turn_diff::turn_diff_display_roots;

mod context_items;
mod prompt_pressure;

use context_items::build_extension_turn_input_items;
use context_items::build_recommended_plugin_items;
use prompt_pressure::estimate_pending_additional_context_tokens;
use prompt_pressure::estimate_pending_tokens;
use prompt_pressure::projected_prompt_pressure;

async fn join_recommendations_and_mcp<A, B>(
    recommendations: impl Future<Output = A> + Send,
    mcp_tools: impl Future<Output = B> + Send,
) -> (A, B) {
    tokio::join!(recommendations, mcp_tools)
}

pub(super) struct PendingTurnPlan {
    pub(super) planning_generation: u64,
    pub(super) step_context: Arc<StepContext>,
    pub(super) prepared_context_update: Option<PreparedContextUpdate>,
    pub(super) first_router: Arc<ToolRouter>,
    pub(super) injection_items: Vec<ResponseItem>,
    projected_prompt_pressure: ProjectedPromptPressure,
    pending_body_floor_tokens: i64,
    pending_body_growth_tokens: i64,
    pub(super) pending_soft_limit_waiver: bool,
    warnings: Vec<String>,
    tracking: TrackEventsContext,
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
                tracing::info!(target: "codex_core::session::turn",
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
    .instrument(trace_span!(target: "codex_core::session::turn", "time_planning_step"))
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
    // Start MCP inventory only when a mentioned plugin can consume it.
    let mentioned_plugins =
        collect_explicit_plugin_mentions(&user_input, loaded_plugins.capability_summaries());
    let recommended_plugin_input = user_input
        .iter()
        .filter_map(|item| match item {
            UserInput::Text { text, .. } => Some(ContentItem::InputText { text: text.clone() }),
            _ => None,
        })
        .collect::<Vec<_>>();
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
                step_context.mcp_tools().or_cancel(cancellation_token).await
            } else {
                Ok(&[][..])
            }
        }),
    )
    .await;
    let mcp_tools = mcp_tools?;
    let plugin_items = build_plugin_injections(
        &mentioned_plugins,
        mcp_tools,
        &step_context.mcp.config().mcp_server_catalog,
    );
    let mut injection_items = recommended_plugin_items;
    injection_items.extend(plugin_items);
    injection_items.extend(extension_injection_items);
    let history = sess.clone_history().await;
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
    let warnings = first_router.planning_warnings().to_vec();
    let initial_context = !sess.has_reference_context_item().await;
    let mut pending_token_estimate = estimate_pending_tokens(
        input,
        &injection_items,
        prepared_context_update.context_items(),
        first_router.as_ref(),
        initial_context,
    );
    let context_tokens = estimate_pending_additional_context_tokens(sess, input).await;
    let schema_tokens = turn_context.final_output_json_schema.as_ref()
        .map_or(0, |schema| schema.request_schema().tokens());
    pending_token_estimate.fixed_tokens = pending_token_estimate.fixed_tokens.saturating_add(schema_tokens);
    pending_token_estimate.pending_tokens = pending_token_estimate
        .pending_tokens
        .saturating_add(context_tokens);
    pending_token_estimate.input_tokens = pending_token_estimate
        .input_tokens
        .saturating_add(context_tokens);
    pending_token_estimate.body_growth_tokens = pending_token_estimate
        .body_growth_tokens
        .saturating_add(context_tokens);
    let projected_prompt_pressure = time_planning_step("prompt_pressure", || {
        projected_prompt_pressure(sess, turn_context, first_router.as_ref(), pending_token_estimate)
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
        warnings,
        tracking,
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

            // Capture guidance and the tool catalog on the same ready local
            // environment for roots and workers. Join startup; never start a
            // second environment or substitute another cwd on failure.
            let environments = sess.services.turn_environments.snapshot().await;
            if let Some(starting) = environments.starting() {
                // Failure is a settled startup observation, not a reason to
                // abort a turn that can still answer without local tools.
                let _ = time_planning_step("environment_readiness", || {
                    starting.wait_until_ready().or_cancel(cancellation_token)
                }).await?;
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
            if step_context
                .environments
                .starting()
                .is_some_and(|start| !start.has_failed())
            {
                last_retry_reason = "local environment changed during step capture";
                continue;
            }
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

            if sess.services.planning_generation() != plan.planning_generation {
                last_retry_reason = "planning generation changed before committing the plan";
                turn_context
                    .turn_timing_state
                    .record_planning_invalidation();
                continue;
            }
            tracing::debug!(target: "codex_core::session::turn",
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

pub(super) async fn commit_pending_turn_plan_effects(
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

    if !plan.mentioned_plugins.is_empty() {
        // Observational enrichment must not delay sampling or retain an
        // unbounded number of plugin inventories under blocking-pool pressure.
        static ENRICHMENT_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
        let Ok(permit) = ENRICHMENT_SLOTS.try_acquire() else {
            warn!(target: "codex_core::session::turn", "plugin mention telemetry enrichment capacity exhausted");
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

    sess.report_turn_codex_error(turn_context, &err).await;
    tracing::error!(target: "codex_core::session::turn", "Pending-turn planning failed before persistence or model send: {err}");
    // Planning never drained the queue, so input that is still pending would
    // re-enter this task and repeat the same failure without bound.
    Ok(TurnTaskResult {
        defer_pending_input: true,
        ..TurnTaskResult::default()
    })
}

fn planning_failure(message: impl Into<String>) -> CodexErr {
    CodexErr::Fatal(format!("pending-turn planning failure: {}", message.into()))
}

pub(super) fn planning_failure_with_timing(
    turn_context: &TurnContext,
    message: impl Into<String>,
) -> CodexErr {
    turn_context.turn_timing_state.record_planning_failure();
    planning_failure(message)
}

#[allow(clippy::large_enum_variant)]
pub(super) enum PendingPlanCommit {
    Committed {
        pending_turn_plan: PendingTurnPlan,
        world_state: Arc<WorldState>,
        display_roots: Vec<(String, PathBuf)>,
    },
    Finished(TurnTaskResult),
}

pub(super) async fn commit_pending_turn_plan(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    input: &[TurnInput],
    client_session: &mut ModelClientSession,
    cancellation_token: &CancellationToken,
) -> CodexResult<PendingPlanCommit> {
    let planning_timing_guard = turn_context
        .turn_timing_state
        .begin_local_phase(TurnLocalPhase::Planning);
    let mut planning_iterations = 0;
    let mut completed_model_transition = None;
    let pending_turn_plan_result = loop {
        let mut pending_turn_plan = match Box::pin(stabilize_pending_turn_plan(
            sess,
            turn_context,
            input,
            client_session,
            &mut planning_iterations,
            &mut completed_model_transition,
            cancellation_token,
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
                target: LOG_TARGET,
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
    let (pending_turn_plan, world_state, display_roots) = match pending_turn_plan_result {
        Ok(committed) => committed,
        Err(err) => {
            return finish_pending_turn_planning_failure(sess, turn_context, input, err)
                .await
                .map(PendingPlanCommit::Finished);
        }
    };
    Ok(PendingPlanCommit::Committed {
        pending_turn_plan,
        world_state,
        display_roots,
    })
}
