//! Owns which world-state sections a sampling step reports.

use std::sync::Arc;

use super::session::Session;
use super::step_context::StepContext;
use crate::context::world_state::AgentsMdState;
use crate::context::world_state::AppsInstructionsState;
use crate::context::world_state::EnvironmentTimeState;
use crate::context::world_state::EnvironmentsState;
use crate::context::world_state::PersistentModeState;
use crate::context::world_state::PersistentTurnBudgetState;
use crate::context::world_state::PluginsInstructionsState;
use crate::context::world_state::WorldStateSection;
use crate::context::world_state::SubagentsState;
use crate::context::world_state::WorldState;
use codex_conversation::context::world_state::EnvironmentState;

impl Session {
    #[tracing::instrument(name = "world_state.build", level = "info", skip_all)]
    pub(crate) async fn build_world_state_for_step(
        &self,
        step_context: &StepContext,
    ) -> WorldState {

        let turn_context = step_context.turn.as_ref();
        let environment_subagents = if turn_context.config.include_environment_context {
            self.services
                .agent_control
                .format_environment_context_subagents(self.thread_id)
                .await
        } else {
            String::new()
        };

        // Capture uses the same local baseline as rendering. A staged context
        // is already in history even when no provider attempt has accepted it.
        let (previous_world_state, recover_persistent, recover_budget) = {
            let state = self.state.lock().await;
            let previous = state.pending_context_baseline_ref()
                .map(|candidate| candidate.world_state_snapshot.clone())
                .or_else(|| state.history.world_state_baseline());
            // A fork or interrupted append may retain the messages without their snapshot.
            // Only inspect retained context for retractions when the baseline is missing.
            let history = state.history.raw_items();
            let recover_mode = previous.is_none()
                && PersistentModeState(String::new()).needs_full_history_retraction(history);
            let recover_budget = previous.is_none()
                && PersistentTurnBudgetState::default().needs_full_history_retraction(history);
            (previous, recover_mode, recover_budget)
        };
        let recovered_agents =
            if step_context.agents_md_freshness != crate::agents_md::AgentsMdFreshness::Refreshed {
                self.services.agents_md_manager.recovered_snapshot().await
            } else {
                None
            };
        let mut world_state = WorldState::default();
        world_state.add_section(
            agents_md_state(
                step_context.loaded_agents_md.as_deref(),
                step_context.agents_md_stable_context.as_ref(),
                step_context.agents_md_freshness,
            )
            .with_unread_sources_notice(step_context.agents_md_unread_sources_notice.clone())
            .with_unavailable_fallback(|| {
                previous_world_state
                    .as_ref()
                    .and_then(|previous| previous.section("agents_md"))
                    .cloned()
                    .or(recovered_agents)
            }),
        );
        let nested = &step_context.nested_agents_md;
        if nested.needs_section(previous_world_state.as_ref().and_then(|state| state.section("nested_agents_md"))) {
            world_state.add_section(nested.model.as_ref().clone());
        }
        if turn_context.config.include_environment_context {
            world_state.add_section(environment_state(turn_context, &step_context.environments));
            if !environment_subagents.is_empty()
                || previous_world_state
                    .as_ref()
                    .is_some_and(|state| state.section("subagents").is_some())
            {
                world_state.add_section(SubagentsState::new(environment_subagents));
            }
            world_state.add_section(EnvironmentTimeState::new(
                turn_context.current_date.clone(),
                turn_context.timezone.clone(),
            ));
        }
        // A model whose catalog entry says it needs no usage guidance gets
        // none. Guidance an earlier request already delivered stays tracked, so
        // a later loss of the capability is still reported; an untracked
        // section says nothing, which never claims the capability is gone.
        let tracked = |id: &str| {
            previous_world_state
                .as_ref()
                .is_some_and(|state| state.section(id).is_some())
        };
        // Send a removal only on threads that previously received Apps guidance.
        if tracked("apps_instructions") {
            world_state.add_section(AppsInstructionsState);
        }
        if step_context.needs_plugin_router() {
            // Before router finalization, leave this section untracked rather
            // than inferring either availability or removal from a catalog.
            if let Some(router) = step_context.tool_router() {
                let available = crate::mcp::visible_plugin_servers(step_context, router).await.next().is_some();
                world_state.add_section(PluginsInstructionsState::new(available));
            }
        } else if turn_context.model_info.include_plugin_usage_instructions || tracked("plugins_instructions") {
            world_state.add_section(PluginsInstructionsState::new(false));
        }
        if turn_context.persistent() {
            world_state.add_section(turn_context.persistent_guidance());
        } else if recover_persistent || tracked(PersistentModeState::ID) {
            world_state.add_section(PersistentModeState(String::new()));
        }
        if let Some(budget) = turn_context.persistent_turn_budget()
            && let Some(deadline) = turn_context.persistent_deadline(budget).await
        {
            world_state.add_section(PersistentTurnBudgetState::new(
                &turn_context.sub_id, budget, &deadline,
            ));
        } else if !turn_context.session_source.is_non_root_agent()
            && (recover_budget || tracked(PersistentTurnBudgetState::ID))
        {
            world_state.add_section(PersistentTurnBudgetState::default());
        }
        world_state
    }
}

pub(crate) fn agents_md_state(
    loaded: Option<&crate::agents_md::LoadedAgentsMd>,
    stable_context: Option<&crate::agents_md::RepositoryStableContextBundle>,
    freshness: crate::agents_md::AgentsMdFreshness,
) -> AgentsMdState {
    let instructions = loaded.map(|loaded| {
        let rendered = stable_context
            .map(|bundle| bundle.rendered.to_string())
            .unwrap_or_else(|| loaded.text());
        loaded.contextual_user_fragment_with_text(rendered)
    });
    let source_snapshot = stable_context.and_then(|bundle| bundle.source_snapshot.clone());
    AgentsMdState::from_snapshot(instructions, source_snapshot, freshness)
}

fn environment_state(
    turn_context: &crate::session::turn_context::TurnContext,
    snapshot: &crate::environment_selection::TurnEnvironmentSnapshot,
) -> EnvironmentsState {
    let local_environment = if let Some(environment) = snapshot.primary() {
        let filesystem = turn_context.model_filesystem_context.get_or_init(|| {
            Arc::from(codex_conversation::context::environment_context::render_filesystem(
                turn_context.effective_workspace_roots(),
                &turn_context.config.codex_home,
            ))
        });
        EnvironmentState::Available {
            cwd: environment.native_cwd().clone(),
            os: std::env::consts::OS.to_owned(),
            shell: environment.shell.name().to_string(),
            // Match the launch policy before per-command overrides. Never
            // expose a host value filtered out of the child environment.
            cargo_target_dir: crate::exec_env::create_env(
                &turn_context.config.permissions.shell_environment_policy,
                None,
            )
            .into_iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("CARGO_TARGET_DIR"))
            .map(|(_, value)| value),
            filesystem: Arc::clone(filesystem),
        }
    } else {
        match snapshot.starting() {
            Some(starting) if starting.has_failed() => {
                EnvironmentState::Failed(starting.cwd.clone())
            }
            Some(starting) => EnvironmentState::Starting(starting.cwd.clone()),
            None => EnvironmentState::Unavailable,
        }
    };
    EnvironmentsState::new(local_environment)
}
