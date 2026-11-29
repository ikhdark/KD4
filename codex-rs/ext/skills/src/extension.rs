use std::sync::Arc;
use std::time::Duration;
use futures::StreamExt;

use codex_core_skills::HostSkillsSnapshot;
use codex_core_skills::injection::InjectedHostSkillPrompts;
use codex_exec_server::LOCAL_ENVIRONMENT_ID;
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
use codex_extension_api::ToolCall;
use codex_extension_api::ToolContributor;
use codex_extension_api::ToolExecutor;
use codex_extension_api::TurnInputContext;
use codex_extension_api::TurnInputContributor;
use codex_extension_api::WorldStateContributionInput;
use codex_extension_api::WorldStateSectionContribution;
use codex_mcp::McpResourceClient;
use codex_protocol::ThreadId;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;

use crate::SkillsExtensionConfig;
use crate::catalog::SkillCatalog;
use crate::catalog::SkillCatalogEntry;
use crate::catalog::SkillReadResult;
use crate::catalog::SkillSourceKind;
use crate::fragments::SkillInstructions;
use crate::provider::HostSkillProvider;
use crate::provider::SkillListQuery;
use crate::provider::SkillReadRequest;
use crate::render::MAX_SELECTED_PROMPT_BYTES;
use crate::render::MAX_SELECTED_PROMPT_READ_BYTES;
use crate::render::available_skills_fragment;
use crate::render::main_prompt_fragment;
use crate::render::selected_prompt_budgets;
use crate::selection::collect_explicit_skill_mentions;
use crate::sources::SkillProviders;
use crate::state::EmittedTurnWarnings;
use crate::state::ExecutorSkillsStepState;
use crate::state::SkillsThreadState;
use crate::tools::skill_tools;
use crate::world_state::SKILLS_WORLD_STATE_ID;
use crate::world_state::SKILLS_DISCOVERY_WORLD_STATE_ID;
use crate::world_state::executor_skills_world_state_sections;

// Reserve time for world-state projection, but leave most of the turn-input
// window available to selection after its earlier host and orchestrator discovery.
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
            let orchestrator_skills_available = !input
                .environments
                .iter()
                .any(|environment| environment.environment_id == LOCAL_ENVIRONMENT_ID);
            input.thread_store.insert(SkillsThreadState::new(
                (self.config_from_host)(input.config),
                orchestrator_skills_available,
            ));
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
            let orchestrator_skills_available = true;
            thread_store.insert(SkillsThreadState::new(
                next_config,
                orchestrator_skills_available,
            ));
        }
    }
}

impl<C> ContextContributor for SkillsExtension<C>
where
    C: Send + Sync + 'static,
{
    fn world_state_section_ids(&self) -> &'static [&'static str] {
        &[SKILLS_WORLD_STATE_ID, SKILLS_DISCOVERY_WORLD_STATE_ID]
    }

    fn estimate_thread_context<'a>(
        &'a self,
        session_store: &'a ExtensionData,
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
                .list_skills(
                    SkillListQuery {
                        continuation: None,
                        turn_id: thread_store.level_id().to_string(),
                        bound_executor_roots: Vec::new(),
                        executor_roots: Vec::new(),
                        executor_file_system_sandboxes: Vec::new(),
                        host_snapshot: None,
                        include_host_skills: false,
                        include_bundled_skills: config.bundled_skills_enabled,
                        include_orchestrator_skills: thread_state.orchestrator_skills_enabled(),
                        mcp_resources: session_store.get::<McpResourceClient>(),
                    },
                    &thread_state,
                    true,
                )
                .await;
            thread_skill_catalog_fragments(&catalog)
        })
    }

    fn contribute_thread_context<'a>(
        &'a self,
        session_store: &'a ExtensionData,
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
                .list_skills(
                    SkillListQuery {
                        continuation: None,
                        turn_id: thread_store.level_id().to_string(),
                        bound_executor_roots: Vec::new(),
                        executor_roots: Vec::new(),
                        executor_file_system_sandboxes: Vec::new(),
                        host_snapshot: None,
                        include_host_skills: false,
                        include_bundled_skills: config.bundled_skills_enabled,
                        include_orchestrator_skills: thread_state.orchestrator_skills_enabled(),
                        mcp_resources: session_store.get::<McpResourceClient>(),
                    },
                    &thread_state,
                    false,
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
                    &SkillCatalog::default(),
                    false,
                );
            }
            let catalog = thread_state
                .estimate_executor_catalog_snapshot(
                    &self.providers,
                    SkillListQuery {
                        continuation: None,
                        turn_id: input.turn_id.to_string(),
                        bound_executor_roots: input.bound_selected_capability_roots.to_vec(),
                        executor_roots: input.ready_selected_capability_roots.to_vec(),
                        executor_file_system_sandboxes: input.file_system_sandboxes.to_vec(),
                        host_snapshot: None,
                        include_host_skills: false,
                        include_bundled_skills: config.bundled_skills_enabled,
                        include_orchestrator_skills: false,
                        mcp_resources: input.session_store.get::<McpResourceClient>(),
                    },
                    settlement_deadline,
                )
                .await;
            executor_skills_world_state_sections(
                &catalog,
                config.include_instructions,
            )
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
            let catalog = thread_state
                .executor_catalog_snapshot(
                    &self.providers,
                    SkillListQuery {
                        continuation: None,
                        turn_id: input.turn_id.to_string(),
                        bound_executor_roots: input.bound_selected_capability_roots.to_vec(),
                        executor_roots: input.ready_selected_capability_roots.to_vec(),
                        executor_file_system_sandboxes: input.file_system_sandboxes.to_vec(),
                        host_snapshot: None,
                        include_host_skills: false,
                        include_bundled_skills: config.bundled_skills_enabled,
                        include_orchestrator_skills: false,
                        mcp_resources: input.session_store.get::<McpResourceClient>(),
                    },
                    settlement_deadline,
                )
                .await
                .catalog;
            let catalog = Arc::new(catalog);
            input
                .turn_store
                .insert(ExecutorSkillsStepState(catalog.clone()));
            executor_skills_world_state_sections(
                &catalog,
                config.include_instructions,
            )
        })
    }
}

impl<C> ToolContributor for SkillsExtension<C>
where
    C: Send + Sync + 'static,
{
    fn tools(
        &self,
        session_store: &ExtensionData,
        thread_store: &ExtensionData,
    ) -> Vec<Arc<dyn ToolExecutor<ToolCall>>> {
        let Some(thread_state) = thread_store.get::<SkillsThreadState>() else {
            return Vec::new();
        };
        if !self.providers.has_orchestrator_provider()
            || !thread_state.orchestrator_skills_enabled()
        {
            return Vec::new();
        }

        skill_tools(
            self.providers.clone(),
            session_store.get::<McpResourceClient>(),
            thread_state,
        )
    }
}

fn thread_skill_catalog_fragments(catalog: &SkillCatalog) -> Vec<PromptFragment> {
    if let Some(fragment) = available_skills_fragment(catalog) {
        return vec![PromptFragment::developer_capability(fragment.render())];
    }
    if !catalog.warnings.is_empty() {
        // A provider failure can leave no renderable entries or continuation.
        // Do not revoke a previously admitted catalog as if discovery succeeded.
        return vec![PromptFragment::unavailable()];
    }
    Vec::new()
}

impl<C> TurnInputContributor for SkillsExtension<C>
where
    C: Send + Sync + 'static,
{
    fn contribute<'a>(
        &'a self,
        input: &'a TurnInputContext,
        session_store: &'a ExtensionData,
        thread_store: &'a ExtensionData,
        turn_store: &'a ExtensionData,
    ) -> ExtensionFuture<'a, Vec<Box<dyn ContextualUserFragment + Send>>> {
        let thread_state = thread_store.get::<SkillsThreadState>();
        if thread_state.is_some() {
            // Claim ownership synchronously, even if the shared deadline expires before
            // this future is first polled. Every replan starts without stale bodies/errors.
            turn_store.insert(InjectedHostSkillPrompts::pending_selection());
            let _ = turn_store.remove::<codex_core_skills::injection::UnresolvedSkillSelections>();
        }
        Box::pin(async move {
            let Some(thread_state) = thread_state else {
                return Vec::new();
            };

            let config = thread_state.config();
            let host_snapshot = turn_store.get::<HostSkillsSnapshot>();
            let query = SkillListQuery {
                continuation: None,
                turn_id: input.turn_id.clone(),
                bound_executor_roots: Vec::new(),
                executor_roots: Vec::new(),
                executor_file_system_sandboxes: Vec::new(),
                host_snapshot: host_snapshot.clone(),
                include_host_skills: true,
                include_bundled_skills: config.bundled_skills_enabled,
                include_orchestrator_skills: thread_state.orchestrator_skills_enabled(),
                mcp_resources: session_store.get::<McpResourceClient>(),
            };
            let mut catalog = self.list_skills(query, &thread_state, false).await;
            if !input.ready_selected_capability_roots.is_empty() {
                let snapshot = thread_state
                    .executor_catalog_snapshot(
                        &self.providers,
                        SkillListQuery {
                            continuation: None,
                            turn_id: input.turn_id.clone(),
                            bound_executor_roots: input.bound_selected_capability_roots.to_vec(),
                            executor_roots: input.ready_selected_capability_roots.clone(),
                            executor_file_system_sandboxes: input.file_system_sandboxes.clone(),
                            host_snapshot: None,
                            include_host_skills: false,
                            include_bundled_skills: config.bundled_skills_enabled,
                            include_orchestrator_skills: false,
                            mcp_resources: session_store.get::<McpResourceClient>(),
                        },
                        executor_catalog_settlement_deadline(
                            input.contribution_deadline,
                            TURN_INPUT_CATALOG_SETTLEMENT_MARGIN,
                        ),
                    )
                    .await;
                if !snapshot.all_roots_settled {
                    // A missing root can hide a match or ambiguity. As on a host timeout,
                    // leave selection pending and do not substitute a partial or host-only match.
                    tracing::warn!(
                        "executor skill discovery did not settle before turn-input selection"
                    );
                    return Vec::new();
                }
                catalog.extend(snapshot.catalog);
            }
            if let Some(executor_skills) = turn_store.get::<ExecutorSkillsStepState>() {
                catalog.extend_ref(&executor_skills.0);
            }
            for warning in &catalog.warnings {
                self.emit_turn_warning(thread_store, turn_store, &input.turn_id, warning.clone());
            }

            let selected_entries = match collect_explicit_skill_mentions(&input.user_input, &catalog) {
                Ok(selected) => {
                    let _ = turn_store.remove::<codex_core_skills::injection::UnresolvedSkillSelections>();
                    selected
                }
                Err(unresolved) => {
                    turn_store.insert(codex_core_skills::injection::UnresolvedSkillSelections(unresolved));
                    return Vec::new();
                }
            };
            let mut fragments: Vec<Box<dyn ContextualUserFragment + Send>> = Vec::new();
            if config.include_instructions {
                // Selection has already copied its entries, so the catalog can be narrowed in place.
                // Core owns the host catalog's model-aware budget and recovery locators.
                // Re-emitting it here would bypass that budget with duplicate descriptions.
                catalog.entries.retain(|entry| {
                    entry.authority.kind != SkillSourceKind::Host
                        && entry.authority.kind != SkillSourceKind::Executor
                        && entry.authority.kind != SkillSourceKind::Orchestrator
                });
                // Orchestrator discovery and its recovery route belong to thread context.
                catalog.continuation = None;
                if let Some(fragment) = available_skills_fragment(&catalog) {
                    fragments.push(Box::new(fragment));
                }
            }

            let mut injected_host_skill_prompts = InjectedHostSkillPrompts::default();
            // Publish the authoritative merged selection even when it is empty:
            // core must not resolve ambiguous names from its host-only catalog.
            let unavailable = SkillInstructions {
                name: "Unavailable selected instructions".to_string(),
                path: String::new(),
                contents: "Some selected skills could not be included within the instruction budget. Their instructions have not been loaded into context. Use skills.list and skills.read for orchestrator skills, or the listed filesystem resources for host and environment skills, before following them.".to_string(),
                source_scope: None,
            };
            let mut omitted_instructions = false;
            let mut remaining_prompt_bytes = MAX_SELECTED_PROMPT_BYTES;
            // At most four provider reads are polled together. No detached tasks:
            // dropping this contribution cancels the entire pending read set.
            // Ordered admission preserves instruction priority and error identity.
            let mut selected_reads = Vec::with_capacity(selected_entries.len());
            let mut complete_costs = Vec::with_capacity(selected_entries.len());
            let mut reads = futures::stream::iter(0..selected_entries.len())
                .map(|index: usize| {
                    let entry = &selected_entries[index];
                    let snapshot = host_snapshot.clone();
                    let state = &thread_state;
                    async move {
                        (
                            entry,
                            self.read_main_prompt(
                                entry,
                                snapshot,
                                &input.file_system_sandboxes,
                                session_store,
                                state,
                            )
                            .await,
                        )
                    }
                })
                .buffered(4);
            while let Some((entry, read)) = reads.next().await {
                let contents = match &read {
                    Ok(read) => std::borrow::Cow::Borrowed(read.contents.as_str()),
                    Err(message) => std::borrow::Cow::Owned(format!("Instructions were not loaded. {message}")),
                };
                complete_costs.push(SkillInstructions::rendered_len_parts(
                    &entry.name, entry.main_prompt.as_str(), &[contents.as_ref()], entry.source_scope,
                ));
                selected_reads.push(read);
            }
            if complete_costs.iter().copied().try_fold(0usize, usize::checked_add)
                .is_none_or(|total| total > MAX_SELECTED_PROMPT_BYTES)
            {
                remaining_prompt_bytes -= unavailable.rendered_len();
            }
            let budgets = selected_prompt_budgets(&complete_costs, remaining_prompt_bytes);
            for ((entry, read), budget) in selected_entries.iter().zip(selected_reads).zip(budgets) {
                let host_metadata = host_snapshot.as_ref().and_then(|snapshot| {
                    (entry.authority.kind == SkillSourceKind::Host)
                        .then(|| {
                            snapshot
                                .outcome()
                                .skills
                                .iter()
                                .find(|skill| {
                                    skill.path_to_skills_md.to_string_lossy().replace('\\', "/")
                                        == entry.main_prompt.as_str().replace('\\', "/")
                                })
                                .cloned()
                        })
                        .flatten()
                });
                if let Some(skill) = &host_metadata {
                    injected_host_skill_prompts.record_resolution(
                        skill.clone(),
                        Err(
                            "Selected skill was not admitted within the instruction budget"
                                .to_string(),
                        ),
                    );
                }
                // This extension owns the selected load, including its failure
                // and budget outcome. Legacy injection must not bypass it.
                if entry.authority.kind == SkillSourceKind::Host {
                    injected_host_skill_prompts.suppress_path(entry.main_prompt.as_str());
                }
                match read {
                    Ok(read_result) => {
                        let Some((fragment, truncated)) =
                            main_prompt_fragment(read_result.contents.as_str(), entry, budget)
                        else {
                            self.emit_turn_warning(
                                thread_store,
                                turn_store,
                                &input.turn_id,
                                format!("Skill `{}` could not fit its complete recovery identity in the selected-instruction budget.", entry.name),
                            );
                            omitted_instructions = true;
                            continue;
                        };
                        if truncated {
                            self.emit_turn_warning(
                                thread_store,
                                turn_store,
                                &input.turn_id,
                                format!(
                                    "Skill `{}` exceeded the main prompt context limit and was truncated.",
                                    entry.name
                                ),
                            );
                        }
                        if let Some(skill) = host_metadata {
                            injected_host_skill_prompts.record_host_instruction_fragment(
                                skill,
                                fragment.role(),
                                fragment.render(),
                                fragment.contents.clone(),
                                !truncated,
                            );
                        } else {
                            injected_host_skill_prompts.record_instruction_fragment(
                                fragment.role(),
                                fragment.render(),
                                fragment.contents.clone(),
                            );
                        }
                        fragments.push(Box::new(fragment));
                        if entry.authority.kind == SkillSourceKind::Host {
                            injected_host_skill_prompts.insert_path(entry.main_prompt.as_str());
                        }
                    }
                    Err(message) => {
                        if let Some(skill) = host_metadata {
                            injected_host_skill_prompts
                                .record_resolution(skill, Err(message.clone()));
                        }
                        self.emit_turn_warning(
                            thread_store,
                            turn_store,
                            &input.turn_id,
                            format!("Failed to load skill `{}`: {message}", entry.name),
                        );
                        let failure = SkillInstructions {
                            name: entry.name.clone(),
                            path: entry.main_prompt.as_str().to_string(),
                            contents: format!("Instructions were not loaded. {message}"),
                            source_scope: entry.source_scope,
                        };
                        if failure.rendered_len() <= budget {
                            fragments.push(Box::new(failure));
                        } else {
                            omitted_instructions = true;
                        }
                    }
                }
            }

            if omitted_instructions {
                fragments.push(Box::new(unavailable));
            }
            if let Some(host_snapshot) = &host_snapshot {
                for entry in selected_entries
                    .iter()
                    .filter(|entry| entry.authority.kind != SkillSourceKind::Host)
                {
                    for host_skill in host_snapshot
                        .outcome()
                        .skills
                        .iter()
                        .filter(|host_skill| host_skill.name == entry.name)
                    {
                        injected_host_skill_prompts
                            .suppress_path(host_skill.path_to_skills_md.to_string_lossy());
                    }
                }
            }

            turn_store.insert(injected_host_skill_prompts);

            fragments
        })
    }
}

impl<C> SkillsExtension<C> {
    #[tracing::instrument(level = "trace", skip_all)]
    async fn list_skills(
        &self,
        mut query: SkillListQuery,
        thread_state: &SkillsThreadState,
        estimate: bool,
    ) -> SkillCatalog {
        let include_orchestrator_skills = query.include_orchestrator_skills;
        let orchestrator_query = query.clone();
        let mcp_resources = orchestrator_query.mcp_resources.clone();
        query.include_orchestrator_skills = false;

        let mut catalog = self.providers.list_for_turn(query).await;
        if include_orchestrator_skills {
            let initialize = self
                .providers
                .list_orchestrator_for_turn(orchestrator_query);
            let orchestrator_catalog = if estimate {
                thread_state
                    .estimate_orchestrator_catalog_snapshot(mcp_resources.as_deref(), initialize)
                    .await
            } else {
                thread_state
                    .orchestrator_catalog_snapshot(mcp_resources.as_deref(), initialize)
                    .await
            };
            catalog.extend(orchestrator_catalog);
        }
        catalog
    }

    #[tracing::instrument(level = "trace", skip_all, fields(skill = %entry.name))]
    async fn read_main_prompt(
        &self,
        entry: &SkillCatalogEntry,
        host_snapshot: Option<Arc<HostSkillsSnapshot>>,
        file_system_sandboxes: &[codex_extension_api::EnvironmentFileSystemSandbox],
        session_store: &ExtensionData,
        thread_state: &SkillsThreadState,
    ) -> Result<Arc<SkillReadResult>, String> {
        thread_state
            .read_skill(
                &self.providers,
                SkillReadRequest {
                    authority: entry.authority.clone(),
                    package: entry.id.clone(),
                    resource: entry.main_prompt.clone(),
                    executor_file_system_sandboxes: if entry.authority.kind
                        == SkillSourceKind::Executor
                    {
                        file_system_sandboxes.to_vec()
                    } else {
                        Vec::new()
                    },
                    host_snapshot,
                    mcp_resources: session_store.get::<McpResourceClient>(),
                    // Only host and executor sources are read from a file system
                    // that can stop at the prompt cap; the orchestrator's cached
                    // read and its cursors need the complete resource.
                    max_text_bytes: matches!(
                        entry.authority.kind,
                        SkillSourceKind::Host | SkillSourceKind::Executor
                    )
                    .then_some(MAX_SELECTED_PROMPT_READ_BYTES),
                },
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
    registry.turn_input_contributor(extension.clone());
    registry.tool_contributor(extension);
}
