mod turn_input;

use std::sync::Arc;
use std::time::Duration;

use codex_core_skills::HostSkillsSnapshot;
use codex_extension_api::ConfigContributor;
use codex_extension_api::ContextContributor;
use codex_extension_api::ContextualUserFragment;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionEventSink;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::PromptFragment;
use codex_extension_api::ThreadLifecycleContributor;
use codex_extension_api::ThreadStartInput;
use codex_extension_api::WorldStateContributionInput;
use codex_extension_api::WorldStateSectionContribution;
use codex_protocol::ThreadId;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;

use crate::SkillsExtensionConfig;
use crate::catalog::SharedSkillCatalog;
use crate::catalog::SkillCatalogEntry;
use crate::catalog::SkillReadResult;
use crate::catalog::SkillSourceKind;
use crate::provider::HostSkillProvider;
use crate::provider::SkillListQuery;
use crate::provider::SkillReadRequest;
use crate::render::MAX_SELECTED_PROMPT_READ_BYTES;
use crate::render::available_skills_fragment;
use crate::sources::SkillProviders;
use crate::state::EmittedTurnWarnings;
use crate::state::ExecutorSkillPlanningReads;
use crate::state::SkillsThreadState;
use crate::world_state::SKILLS_WORLD_STATE_ID;
use crate::world_state::SKILLS_DISCOVERY_WORLD_STATE_ID;
use crate::world_state::SKILLS_PARTIAL_WORLD_STATE_ID;
use crate::world_state::executor_skills_world_state_sections;

// Reserve time for projection and selected reads after bounded discovery.
const WORLD_STATE_CATALOG_SETTLEMENT_MARGIN: Duration = Duration::from_secs(1);
const TURN_INPUT_CATALOG_SETTLEMENT_MARGIN: Duration = Duration::from_millis(100);

fn executor_catalog_settlement_deadline(
    contribution_deadline: std::time::Instant,
    margin: Duration,
) -> tokio::time::Instant {
    tokio::time::Instant::from_std(
        contribution_deadline
            .checked_sub(margin)
            .unwrap_or(contribution_deadline),
    )
}

struct SkillsExtension<C> {
    providers: SkillProviders,
    event_sink: Arc<dyn ExtensionEventSink>,
    config_from_host: Arc<dyn Fn(&C) -> SkillsExtensionConfig + Send + Sync>,
}

impl<C> ThreadLifecycleContributor<C> for SkillsExtension<C>
where
    C: Send + Sync + 'static,
{
    fn on_thread_start<'a>(&'a self, input: ThreadStartInput<'a, C>) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            input
                .thread_store
                .insert(SkillsThreadState::new((self.config_from_host)(input.config)));
        })
    }
}

impl<C> ConfigContributor<C> for SkillsExtension<C>
where
    C: Send + Sync + 'static,
{
    fn on_config_changed(
        &self,
        _session_store: &ExtensionData,
        thread_store: &ExtensionData,
        _previous_config: &C,
        new_config: &C,
    ) {
        let next_config = (self.config_from_host)(new_config);
        if let Some(state) = thread_store.get::<SkillsThreadState>() {
            state.set_config(next_config);
        } else {
            thread_store.insert(SkillsThreadState::new(next_config));
        }
    }
}

impl<C> ContextContributor for SkillsExtension<C>
where
    C: Send + Sync + 'static,
{
    fn world_state_section_ids(&self) -> &'static [&'static str] {
        &[SKILLS_WORLD_STATE_ID, SKILLS_DISCOVERY_WORLD_STATE_ID, SKILLS_PARTIAL_WORLD_STATE_ID]
    }

    fn estimate_thread_context<'a>(
        &'a self,
        _session_store: &'a ExtensionData,
        thread_store: &'a ExtensionData,
    ) -> ExtensionFuture<'a, Vec<PromptFragment>> {
        Box::pin(async move {
            let Some(thread_state) = thread_store.get::<SkillsThreadState>() else {
                return Vec::new();
            };
            let config = thread_state.config();
            if !config.include_instructions {
                return Vec::new();
            }
            let catalog = self
                .providers
                .list_for_turn(
                    SkillListQuery {
                        continuation: None,
                        turn_id: thread_store.level_id().to_string(),
                        bound_executor_roots: Vec::new(),
                        executor_roots: Vec::new(),
                        local_file_system_sandbox: None,
                        host_snapshot: None,
                        include_host_skills: false,
                        include_bundled_skills: config.bundled_skills_enabled,
                    },
                    None,
                )
                .await;
            thread_skill_catalog_fragments(&catalog)
        })
    }

    fn contribute_thread_context<'a>(
        &'a self,
        _session_store: &'a ExtensionData,
        thread_store: &'a ExtensionData,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<PromptFragment>> + Send + 'a>> {
        Box::pin(async move {
            let Some(thread_state) = thread_store.get::<SkillsThreadState>() else {
                return Vec::new();
            };
            let config = thread_state.config();
            if !config.include_instructions {
                return Vec::new();
            }
            let catalog = self
                .providers
                .list_for_turn(
                    SkillListQuery {
                        continuation: None,
                        turn_id: thread_store.level_id().to_string(),
                        bound_executor_roots: Vec::new(),
                        executor_roots: Vec::new(),
                        local_file_system_sandbox: None,
                        host_snapshot: None,
                        include_host_skills: false,
                        include_bundled_skills: config.bundled_skills_enabled,
                    },
                    None,
                )
                .await;
            for warning in &catalog.warnings {
                self.emit_warning(thread_store, thread_store.level_id(), warning.clone());
            }
            thread_skill_catalog_fragments(&catalog)
        })
    }

    fn estimate_world_state<'a>(
        &'a self,
        input: WorldStateContributionInput<'a>,
    ) -> ExtensionFuture<'a, Vec<WorldStateSectionContribution>> {
        let settlement_deadline = executor_catalog_settlement_deadline(
            input.contribution_deadline,
            WORLD_STATE_CATALOG_SETTLEMENT_MARGIN,
        );
        Box::pin(async move {
            let Some(thread_state) = input.thread_store.get::<SkillsThreadState>() else {
                return Vec::new();
            };
            let config = thread_state.config();
            if !config.include_instructions {
                return executor_skills_world_state_sections(
                    &SharedSkillCatalog::default(),
                    false,
                );
            }
            let mut catalog = thread_state
                .estimate_executor_catalog_snapshot(
                    &self.providers,
                    SkillListQuery {
                        continuation: None,
                        turn_id: input.turn_id.to_string(),
                        bound_executor_roots: input.bound_selected_capability_roots.to_vec(),
                        executor_roots: input.ready_selected_capability_roots.to_vec(),
                        local_file_system_sandbox: input
                            .local_environment
                            .and_then(current_local_sandbox)
                            .cloned(),
                        host_snapshot: None,
                        include_host_skills: false,
                        include_bundled_skills: config.bundled_skills_enabled,
                    },
                    settlement_deadline,
                )
                .await;
            catalog.discovery_incomplete |= !input.selected_capability_roots_complete;
            executor_skills_world_state_sections(&catalog, true)
        })
    }

    fn contribute_world_state<'a>(
        &'a self,
        input: WorldStateContributionInput<'a>,
    ) -> ExtensionFuture<'a, Vec<WorldStateSectionContribution>> {
        let settlement_deadline = executor_catalog_settlement_deadline(
            input.contribution_deadline,
            WORLD_STATE_CATALOG_SETTLEMENT_MARGIN,
        );
        Box::pin(async move {
            let Some(thread_state) = input.thread_store.get::<SkillsThreadState>() else {
                return Vec::new();
            };
            let config = thread_state.config();
            if !config.include_instructions {
                return executor_skills_world_state_sections(&SharedSkillCatalog::default(), false);
            }
            let mut catalog = thread_state
                .executor_catalog_snapshot(
                    &self.providers,
                    SkillListQuery {
                        continuation: None,
                        turn_id: input.turn_id.to_string(),
                        bound_executor_roots: input.bound_selected_capability_roots.to_vec(),
                        executor_roots: input.ready_selected_capability_roots.to_vec(),
                        local_file_system_sandbox: input
                            .local_environment
                            .and_then(current_local_sandbox)
                            .cloned(),
                        host_snapshot: None,
                        include_host_skills: false,
                        include_bundled_skills: config.bundled_skills_enabled,
                    },
                    settlement_deadline,
                )
                .await
                .catalog;
            catalog.discovery_incomplete |= !input.selected_capability_roots_complete;
            executor_skills_world_state_sections(&catalog, true)
        })
    }
}

fn current_local_sandbox(
    local: &codex_extension_api::TurnInputEnvironment,
) -> Option<&codex_exec_server::FileSystemSandboxContext> {
    crate::provider::local_sandbox_for(Some(&local.file_system_sandbox), &local.environment_id)
}

fn thread_skill_catalog_fragments(catalog: &SharedSkillCatalog) -> Vec<PromptFragment> {
    if let Some(fragment) = available_skills_fragment(catalog) {
        return vec![PromptFragment::developer_capability(fragment.render())];
    }
    if !catalog.is_complete() {
        // A provider failure can leave no renderable entries or continuation.
        // Do not revoke a previously admitted catalog as if discovery succeeded.
        return vec![PromptFragment::unavailable()];
    }
    Vec::new()
}

impl<C> SkillsExtension<C> {
    #[tracing::instrument(level = "trace", skip_all, fields(skill = %entry.name))]
    async fn read_main_prompt(
        &self,
        entry: &SkillCatalogEntry,
        host_snapshot: Option<Arc<HostSkillsSnapshot>>,
        local_file_system_sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
        thread_state: &SkillsThreadState,
        planning_reads: &ExecutorSkillPlanningReads,
    ) -> Result<Arc<SkillReadResult>, String> {
        thread_state
            .read_main_skill(
                &self.providers,
                SkillReadRequest {
                    authority: entry.authority.clone(),
                    package: entry.id.clone(),
                    resource: entry.main_prompt.clone(),
                    local_file_system_sandbox: local_file_system_sandbox
                        .filter(|_| entry.authority.kind == SkillSourceKind::Executor)
                        .cloned(),
                    host_snapshot,
                    // Host and executor can stop reading at the prompt cap.
                    max_text_bytes: matches!(
                        entry.authority.kind,
                        SkillSourceKind::Host | SkillSourceKind::Executor
                    )
                    .then_some(MAX_SELECTED_PROMPT_READ_BYTES),
                },
                planning_reads,
            )
            .await
            .map_err(|err| err.model_message().to_string())
    }

    fn emit_turn_warning(
        &self,
        thread_store: &ExtensionData,
        turn_store: &ExtensionData,
        turn_id: &str,
        message: String,
    ) {
        if turn_store
            .get_or_init(EmittedTurnWarnings::default)
            .first_emission(&message)
        {
            self.emit_warning(thread_store, turn_id, message);
        }
    }

    fn emit_warning(&self, thread_store: &ExtensionData, turn_id: &str, message: String) {
        let event = Event {
            id: turn_id.to_string(),
            msg: EventMsg::Warning(WarningEvent { message }),
        };
        match ThreadId::from_string(thread_store.level_id()) {
            Ok(thread_id) => self.event_sink.emit_for_thread(thread_id, event),
            Err(_) => self.event_sink.emit(event),
        }
    }
}

pub fn install<C>(
    registry: &mut ExtensionRegistryBuilder<C>,
    config_from_host: impl Fn(&C) -> SkillsExtensionConfig + Send + Sync + 'static,
) where
    C: Send + Sync + 'static,
{
    install_with_providers(
        registry,
        SkillProviders::new().with_host_provider(Arc::new(HostSkillProvider::new())),
        config_from_host,
    );
}

pub fn install_with_providers<C>(
    registry: &mut ExtensionRegistryBuilder<C>,
    providers: SkillProviders,
    config_from_host: impl Fn(&C) -> SkillsExtensionConfig + Send + Sync + 'static,
) where
    C: Send + Sync + 'static,
{
    let extension = Arc::new(SkillsExtension {
        providers,
        event_sink: registry.event_sink(),
        config_from_host: Arc::new(config_from_host),
    });
    registry.thread_lifecycle_contributor(extension.clone());
    registry.config_contributor(extension.clone());
    registry.prompt_contributor(extension.clone());
    registry.turn_input_contributor(extension);
}
