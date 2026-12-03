use std::sync::Arc;

use super::EXTENSION_CONTEXT_CONTRIBUTOR_TIMEOUT;
use super::session::Session;
use super::step_context::StepContext;
use crate::connectors;
use crate::context::world_state::AgentsMdState;
use crate::context::world_state::AppsInstructionsState;
use crate::context::world_state::EnvironmentTimeState;
use crate::context::world_state::EnvironmentsState;
use crate::context::world_state::PluginsInstructionsState;
use crate::context::world_state::SubagentsState;
use crate::context::world_state::WorldState;
use crate::context::world_state::WorldStateSnapshot;
use codex_extension_api::WorldStateContributionInput;
use futures::StreamExt;
use futures::stream::FuturesOrdered;

impl Session {
    #[tracing::instrument(name = "world_state.build", level = "info", skip_all)]
    pub(crate) async fn build_world_state_for_step(
        &self,
        step_context: &StepContext,
    ) -> WorldState {
        self.build_world_state_for_step_with_mode(step_context, false)
            .await
    }

    pub(crate) async fn estimate_world_state_for_step(
        &self,
        step_context: &StepContext,
    ) -> WorldState {
        self.build_world_state_for_step_with_mode(step_context, true)
            .await
    }

    async fn build_world_state_for_step_with_mode(
        &self,
        step_context: &StepContext,
        estimate: bool,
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
        if let Some(section) =
            crate::tools::handlers::evidence_memory::ledger_context(step_context).await
        {
            let id = section.id();
            let previous = previous_world_state.as_ref();
            let rendering = previous.and_then(|state| state.rendered_extension(id));
            if section.is_unavailable() {
                if let Some(snapshot) = previous.and_then(|state| state.section(id)) {
                    world_state.add_preserved_extension_section(
                        id,
                        snapshot.clone(),
                        rendering.cloned(),
                    );
                }
            } else {
                world_state.add_extension_section_with_previous(section, rendering);
            }
        } else if let Some(rendering) = previous_world_state.as_ref().and_then(|previous| {
            previous.rendered_extension(
                crate::tools::handlers::evidence_memory::VERIFICATION_LEDGER_SECTION_ID,
            )
        }) {
            // Confirmed absence withdraws the old queue; an unavailable capture above
            // continues to preserve it instead.
            world_state.add_removed_extension_section(
                crate::tools::handlers::evidence_memory::VERIFICATION_LEDGER_SECTION_ID,
                rendering,
            );
        }
        world_state.add_section(
            agents_md_state(
                step_context.loaded_agents_md.as_deref(),
                step_context.agents_md_stable_context.as_ref(),
                step_context.agents_md_freshness,
            )
            .with_unavailable_fallback(|| {
                previous_world_state
                    .as_ref()
                    .and_then(|previous| previous.section("agents_md"))
                    .cloned()
                    .or(recovered_agents)
            }),
        );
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
        if turn_context.model_info.include_apps_usage_instructions || tracked("apps_instructions") {
            let apps_available =
                if turn_context.apps_enabled() {
                    if step_context.mcp_tool_snapshot().await.temporarily_unavailable {
                        // A timed-out capture advertises no tools by construction; it
                        // is no evidence that Apps disappeared, so keep the delivered state.
                        apps_availability_for_unavailable_capture(previous_world_state.as_ref())
                    } else {
                        let tools = step_context.mcp_tools().await;
                        connectors::with_app_enabled_state(
                            connectors::accessible_connectors_from_mcp_tools(tools),
                            &turn_context.config,
                        )
                        .into_iter()
                        .any(|connector| connector.is_accessible && connector.is_enabled)
                    }
                } else {
                    false
                };
            world_state.add_section(AppsInstructionsState::new(apps_available));
        }
        if turn_context.model_info.include_plugin_usage_instructions
            || tracked("plugins_instructions")
        {
            world_state.add_section(PluginsInstructionsState::new(
                step_context.mcp.plugins_available(),
            ));
        }
        let environments = step_context.environments.to_selections();
        let ready_selected_capability_roots = step_context
            .selected_capability_roots
            .iter()
            .map(|root| root.selected_root().clone())
            .collect::<Vec<_>>();
        let file_system_sandboxes = step_context
            .environments
            .turn_environments
            .iter()
            .map(|environment| codex_extension_api::EnvironmentFileSystemSandbox {
                environment_id: environment.environment_id.clone(),
                sandbox: turn_context
                    .file_system_sandbox_context(/*additional_permissions*/ None, environment.cwd()),
            })
            .collect::<Vec<_>>();
        // World-state contributors are independent. Poll them concurrently while preserving
        // registration order, and do not let an optional contributor block the model request.
        let deadline = tokio::time::Instant::now() + EXTENSION_CONTEXT_CONTRIBUTOR_TIMEOUT;
        let mut pending = FuturesOrdered::new();
        for (contributor_index, contributor) in self
            .services
            .extensions
            .context_contributors()
            .iter()
            .enumerate()
        {
            let owned_section_ids = contributor.world_state_section_ids();
            let input = WorldStateContributionInput {
                contribution_deadline: deadline.into_std(),
                thread_id: self.thread_id(),
                turn_id: turn_context.sub_id.as_str(),
                environments: &environments,
                ready_selected_capability_roots: &ready_selected_capability_roots,
                bound_selected_capability_roots: &step_context.selected_capability_roots,
                selected_capability_roots_complete: step_context.selected_capability_roots.len()
                    == self.services.selected_capability_roots.len(),
                file_system_sandboxes: &file_system_sandboxes,
                session_store: &self.services.session_extension_data,
                thread_store: &self.services.thread_extension_data,
                turn_store: turn_context.extension_data.as_ref(),
            };
            let contribution = if estimate {
                contributor.estimate_world_state(input)
            } else {
                contributor.contribute_world_state(input)
            };
            pending.push_back(async move {
                (
                    contributor_index,
                    owned_section_ids,
                    tokio::time::timeout_at(deadline, contribution).await,
                )
            });
        }
        while let Some((contributor_index, owned_section_ids, result)) = pending.next().await {
            match result {
                Ok(sections) => {
                    for id in owned_section_ids {
                        if !sections.iter().any(|section| section.id() == *id)
                            && let Some(rendering) = previous_world_state
                                .as_ref()
                                .and_then(|previous| previous.rendered_extension(id))
                        {
                            world_state.add_removed_extension_section(id, rendering);
                        }
                    }
                    for section in sections {
                        if section.is_unavailable() {
                            if let Some(snapshot) = previous_world_state
                                .as_ref()
                                .and_then(|previous| previous.section(section.id()))
                            {
                                let rendering = previous_world_state
                                    .as_ref()
                                    .and_then(|previous| previous.rendered_extension(section.id()))
                                    .cloned();
                                world_state.add_preserved_extension_section(
                                    section.id(),
                                    snapshot.clone(),
                                    rendering,
                                );
                            }
                            continue;
                        }
                        let previous_rendering = previous_world_state
                            .as_ref()
                            .and_then(|previous| previous.rendered_extension(section.id()));
                        world_state.add_extension_section_with_previous(section, previous_rendering);
                    }
                }
                Err(_) => {
                    tracing::warn!(
                        contributor_index,
                        scope = "world_state",
                        timeout = ?EXTENSION_CONTEXT_CONTRIBUTOR_TIMEOUT,
                        "extension context contributor timed out; preserving its last accepted sections"
                    );
                    for id in owned_section_ids {
                        if let Some(snapshot) = previous_world_state
                            .as_ref()
                            .and_then(|previous| previous.section(id))
                        {
                            let rendering = previous_world_state
                                .as_ref()
                                .and_then(|previous| previous.rendered_extension(id))
                                .cloned();
                            world_state.add_preserved_extension_section(
                                id,
                                snapshot.clone(),
                                rendering,
                            );
                        }
                    }
                }
            }
        }
        world_state
    }
}

/// Apps availability for a step whose MCP capture timed out. The placeholder
/// catalog is empty, so reuse the delivered state rather than retracting
/// guidance; a session that never received the guidance stays unavailable.
fn apps_availability_for_unavailable_capture(previous: Option<&WorldStateSnapshot>) -> bool {
    previous
        .and_then(|state| state.section("apps_instructions"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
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
    environments: &crate::environment_selection::TurnEnvironmentSnapshot,
) -> EnvironmentsState {
    use codex_conversation::context::environment_context::FileSystemContext;
    let filesystem = turn_context.model_filesystem_context.get_or_init(|| {
        Arc::from(
            FileSystemContext::from_permission_profile(
                &turn_context.permission_profile,
                turn_context.effective_workspace_roots(),
            )
            .without_session_visualizations(&turn_context.config.codex_home)
            .render(),
        )
    });
    EnvironmentsState::from_rendered_filesystem(
        environment_states(environments),
        environments.to_selections().first().map(|selection| selection.environment_id.clone()),
        Some(Arc::clone(filesystem)),
    )
}

use codex_conversation::context::world_state::{EnvironmentState, EnvironmentStatus};
use std::collections::BTreeMap;
fn environment_states(snapshot: &crate::environment_selection::TurnEnvironmentSnapshot) -> BTreeMap<String, EnvironmentState> {
    let mut environments = snapshot
        .turn_environments
        .iter()
        .map(|environment| {
            (
                environment.environment_id.clone(),
                EnvironmentState {
                    owner_id: Some(environment.owner_id()),
                    cwd: environment.cwd().clone(),
                    os: environment.operating_system.clone(),
                    status: EnvironmentStatus::Available,
                    shell: environment
                        .shell
                        .as_ref()
                        .map(|shell| shell.name().to_string()),
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    for environment in &snapshot.starting {
        // Failed futures remain selected for dispatch. Preserve their identity:
        // dropping them can hide the surviving secondary's explicit ID behind
        // the legacy single-environment rendering, although it is not primary.
        environments
            .entry(environment.selection.environment_id.clone())
            .or_insert_with(|| EnvironmentState {
                owner_id: None,
                cwd: environment.selection.cwd.clone(),
                os: None,
                status: if environment.has_failed() {
                    EnvironmentStatus::Failed
                } else {
                    EnvironmentStatus::Starting
                },
                shell: None,
            });
    }
    environments
}


