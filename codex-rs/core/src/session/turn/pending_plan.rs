use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;

use codex_analytics::AppInvocation;
use codex_analytics::InvocationType;
use codex_analytics::TrackEventsContext;
use codex_analytics::build_track_events_context;
use codex_async_utils::OrCancelExt;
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
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use codex_protocol::user_input::UserInput;
use codex_tools::DiscoverableTool;
use futures::StreamExt;
use futures::stream::FuturesOrdered;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::trace_span;
use tracing::warn;

use crate::apply_skill_injection_observability;
use crate::client::ModelClientSession;
use crate::collect_explicit_skill_mentions;
use crate::connectors;
use crate::context::ContextualUserFragment;
use crate::context::RecommendedPluginsInstructions;
use crate::context::is_startup_contextual_user_fragment;
use crate::injection::ToolMentionKind;
use crate::injection::app_id_from_path;
use crate::injection::tool_kind_for_path;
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
use crate::session::EXTENSION_CONTEXT_CONTRIBUTOR_TIMEOUT;
use crate::session::PreparedContextUpdate;
use crate::session::PreviousTurnSettings;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::stable_context::filter_unchanged_stable_context_items;
use crate::stable_context::mark_trusted_stable_context_item;
use crate::tools::ToolRouter;
use crate::tools::spec_plan::tool_suggest_enabled;

use super::ContextNoticeUpdate;
use super::context_maintenance::PendingInputMaintenance;
use super::context_maintenance::ProjectedPromptPressure;
use super::context_maintenance::run_history_pre_sampling_compact;
use super::context_maintenance::run_pending_input_pre_sampling_compact;
use super::context_notice_item_if_changed;
use super::tool_surface::built_tools_for_pending_turn;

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
    pub(super) explicitly_enabled_connectors: HashSet<String>,
    projected_prompt_pressure: ProjectedPromptPressure,
    pending_body_floor_tokens: i64,
    pending_body_growth_tokens: i64,
    pub(super) pending_soft_limit_waiver: bool,
    mcp_dependency_effect: Option<PlannedMcpDependencyEffect>,
    warnings: Vec<String>,
    pub(super) skill_plan: PlannedSkillInjections,
    tracking: TrackEventsContext,
    mentioned_apps: Vec<(String, Option<String>)>,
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
    pending_token_estimate.total_tokens = pending_token_estimate.total_tokens.saturating_add(
        turn_context.final_output_json_schema.as_ref()
            .map_or(0, |schema| schema.request_schema().tokens()),
    );
    pending_token_estimate.total_tokens = pending_token_estimate
        .total_tokens
        .saturating_add(context_tokens);
    pending_token_estimate.input_tokens = pending_token_estimate
        .input_tokens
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

fn build_bounded_skill_context_items<'a>(
    skill_fragments: impl IntoIterator<Item = &'a codex_core_skills::injection::SkillInjection>,
) -> Vec<ResponseItem> {
    let fragments = skill_fragments.into_iter().map(|skill| {
        // An undelivered replacement does not carry revision authority.
        let notice = codex_core_skills::injection::SkillInjection {
            source_id: None,
            name: skill.name.clone(),
            path: skill.path.clone(),
            scope: skill.scope,
            contents: "INCOMPLETE MODEL DELIVERY: instructions were loaded by the host but not delivered. Before using this selected skill, use read_file with the exact path above to read the complete instructions. Do not infer permission from an excerpt.".to_owned(),
        }.render();
        // The raw body length is a lower bound on full rendered length.
        let short = (skill.contents.len() <= notice.len()).then(|| skill.render());
        (skill, notice, short)
    }).collect::<Vec<_>>();
    let mut budget = ModelContextBudget::default();
    // Reserve the least expensive intact representation for every skill first.
    // Even when these do not fit, exact recovery identities must not be cut.
    let reserved = fragments.iter().fold(0usize, |sum, (_, notice, short)| {
        sum.saturating_add(short.as_ref().map_or(notice.len(), |full| full.len().min(notice.len())))
    });
    if !budget.try_take_bytes(reserved) {
        budget = ModelContextBudget::new(0);
    }
    fragments
        .into_iter()
        .map(|(fragment, notice, short)| {
            let (complete, text) = if fragment.contents.len() > notice.len().saturating_add(budget.remaining_bytes()) {
                (false, notice)
            } else {
                let full = short.unwrap_or_else(|| fragment.render());
                if budget.try_take_bytes(full.len().saturating_sub(notice.len())) {
                    (true, full)
                } else {
                    (false, notice)
                }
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

#[tracing::instrument(target = "codex_core::session::turn", 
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
                    warn!(target: "codex_core::session::turn",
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

fn collect_explicit_app_ids_from_skill_items(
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
