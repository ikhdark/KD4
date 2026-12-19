//! Stabilize pending-turn plans and report failures before persistence or model dispatch.

use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;

use codex_analytics::TrackEventsContext;
use codex_analytics::build_track_events_context;
use codex_async_utils::OrCancelExt;
use codex_core_skills::injection::InjectedHostSkillPrompts;
use codex_core_skills::injection::PlannedSkillInjections;
use codex_core_skills::injection::plan_skill_injections_with_resolved;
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

use crate::apply_skill_injection_observability;
use crate::client::ModelClientSession;
use crate::collect_explicit_skill_mentions;
use crate::mcp_skill_dependencies::McpDependencyEffectOutcome;
use crate::mcp_skill_dependencies::PlannedMcpDependencyEffect;
use crate::mcp_skill_dependencies::apply_mcp_dependency_effect;
use crate::mcp_skill_dependencies::inventory_contains_expected;
use crate::mcp_skill_dependencies::plan_mcp_dependencies;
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

use super::ContextNoticeUpdate;
use super::context_maintenance::PendingInputMaintenance;
use super::context_maintenance::ProjectedPromptPressure;
use super::context_maintenance::run_history_pre_sampling_compact;
use super::context_maintenance::run_pending_input_pre_sampling_compact;
use super::context_notice_item_if_changed;
use crate::tasks::TurnTaskResult;
use super::input::record_inspected_inputs;
use super::planning_failure_with_timing;
use super::tool_surface::built_tools_for_pending_turn;

mod context_items;
mod prompt_pressure;

use context_items::build_bounded_skill_context_items;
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
    mcp_dependency_effect: Option<PlannedMcpDependencyEffect>,
    warnings: Vec<String>,
    pub(super) skill_plan: PlannedSkillInjections,
    tracking: TrackEventsContext,
    mentioned_plugins: Vec<PluginCapabilitySummary>,
}

pub(super) fn take_stabilized_context_update(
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

pub(super) fn time_planning_step<T, F: Future<Output = T>>(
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
    if let Some(unresolved) = turn_context.extension_data
        .get::<codex_core_skills::injection::UnresolvedSkillSelections>()
    {
        return Err(CodexErr::Fatal(unresolved.0.join("; ")));
    }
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
    let skills_outcome = turn_context.turn_skills.snapshot.outcome();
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
                &Default::default(),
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
            &dependency_skills,
            &step_context.mcp.config().mcp_server_catalog,
        )),
        time_planning_step("skill_injections", || plan_skill_injections_with_resolved(
            &mentioned_skills,
            Some(skills_outcome),
            injected_host_skill_prompts.as_deref()
        ))
    );
    let plugin_items = build_plugin_injections(
        &mentioned_plugins,
        mcp_tools,
        &step_context.mcp.config().mcp_server_catalog,
        &loaded_plugins,
        skills_outcome,
    );
    let mut injection_items =
        build_bounded_skill_context_items(skill_plan.legacy_delivery_items());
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
        mcp_dependency_effect: planned_mcp.effect,
        warnings,
        skill_plan,
        tracking,
        mentioned_plugins,
    })))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn stabilize_pending_turn_plan<'a>(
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

pub(super) async fn finish_pending_turn_planning_failure(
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
    tracing::error!(target: "codex_core::session::turn", "Pending-turn planning failed before persistence or model send: {err}");
    // Planning never drained the queue, so input that is still pending would
    // re-enter this task and repeat the same failure without bound.
    Ok(TurnTaskResult {
        defer_pending_input: true,
        ..TurnTaskResult::default()
    })
}
