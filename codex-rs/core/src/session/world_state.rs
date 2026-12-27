//! Owns which world-state sections a sampling step reports.

use std::sync::Arc;

use super::session::Session;
use super::step_context::StepContext;
use crate::context::world_state::AgentsMdState;
use crate::context::world_state::AppsInstructionsState;
use crate::context::world_state::EnvironmentTimeState;
use crate::context::world_state::EnvironmentsState;
use crate::context::world_state::PluginsInstructionsState;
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
        tracing::trace!(
            selected_capability_root_count = step_context.selected_capability_roots.len(),
            "building step world state"
        );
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
        let previous_world_state = {
            let state = self.state.lock().await;
            state
                .pending_context_baseline_ref()
                .map(|candidate| candidate.world_state_snapshot.clone())
                .or_else(|| state.history.world_state_baseline())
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
        if turn_context.model_info.include_plugin_usage_instructions
            || tracked("plugins_instructions")
        {
            world_state.add_section(PluginsInstructionsState::new(
                turn_context.model_info.include_plugin_usage_instructions
                    && step_context.mcp.plugins_available(),
            ));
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
    use codex_conversation::context::environment_context::FileSystemContext;

    let primary = snapshot.primary();
    let relative_cwd = primary.is_some_and(|env| {
        env.native_cwd() == &turn_context.config.cwd && turn_context.config.isolated_exec_inputs()
    });
    let local_environment = if let Some(environment) = primary {
        let filesystem = turn_context.model_filesystem_context.get_or_init(|| {
            Arc::from(
                FileSystemContext::from_permission_profile(
                    &turn_context.permission_profile,
                    turn_context.effective_workspace_roots(),
                )
                .without_session_visualizations(&turn_context.config.codex_home)
                .render_with_cwd(relative_cwd.then_some(environment.native_cwd().as_path())),
            )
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
    let state = EnvironmentsState::new(local_environment);
    if relative_cwd {
        state.with_relative_cwd()
    } else {
        state
    }
}
