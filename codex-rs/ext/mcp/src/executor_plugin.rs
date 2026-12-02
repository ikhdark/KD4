use codex_connectors_extension::LoadExecutorPluginConnectorsError;
use codex_connectors_extension::load_executor_plugin_connectors;
use codex_core_plugins::ExecutorPluginProvider;
use codex_core_plugins::ExecutorPluginProviderError;
use codex_exec_server::Environment;
use codex_exec_server::EnvironmentManager;
use codex_exec_server::ResolvedSelectedCapabilityRoot;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::McpServerContribution;
use codex_extension_api::McpServerContributionContext;
use codex_extension_api::McpServerContributor;
use codex_protocol::capabilities::CapabilityRootLocation;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_runtime_config::Config;
use futures::StreamExt;
use futures::future::Either;
use futures::lock::Mutex as AsyncMutex;
use futures::stream;
use futures::stream::FuturesUnordered;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Duration;
use std::time::Instant;

use self::provider::load_executor_plugin_mcp_servers;

mod provider;

/// Frozen MCP and connector declarations for one selected package.
///
/// Each server config retains the stable logical environment ID. Reconnection may replace the
/// concrete environment instance without changing that authority.
#[derive(Clone)]
struct SelectedPluginMetadata {
    plugin_id: String,
    plugin_display_name: String,
    servers: Vec<(String, codex_config::McpServerConfig)>,
    connector_ids: Vec<String>,
}

const MAX_CONCURRENT_PLUGIN_ROOTS: usize = 4;
// Retry only on a later projection. Use a longer delay for errors that likely need an edit.
const IO_RETRY_DELAY: Duration = Duration::from_secs(5);
const VALIDATION_RETRY_DELAY: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(crate) struct SelectedExecutorPluginMcpState {
    cache: Mutex<Vec<CachedSelectedRoot>>,
}

struct CachedSelectedRoot {
    root: SelectedCapabilityRoot,
    // The binding identity is the captured environment instance, not its logical ID. Do not
    // keep a retired connection alive merely because metadata for it was cached.
    binding: Option<Weak<Environment>>,
    load: Arc<AsyncMutex<SelectedRootLoad>>,
}

impl SelectedExecutorPluginMcpState {
    fn root_load(
        &self,
        selected_root: &SelectedCapabilityRoot,
        binding: Option<&ResolvedSelectedCapabilityRoot>,
    ) -> Arc<AsyncMutex<SelectedRootLoad>> {
        let binding = binding.map(|binding| Arc::downgrade(binding.environment()));
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.retain(|entry| {
            entry
                .binding
                .as_ref()
                .is_none_or(|binding| binding.strong_count() != 0)
        });
        if let Some(entry) = cache.iter().find(|entry| {
            entry.root == *selected_root
                && match (&entry.binding, &binding) {
                    (Some(cached), Some(current)) => Weak::ptr_eq(cached, current),
                    (None, None) => true,
                    _ => false,
                }
        }) {
            return Arc::clone(&entry.load);
        }
        let load = Arc::new(AsyncMutex::new(SelectedRootLoad::default()));
        cache.push(CachedSelectedRoot {
            root: selected_root.clone(),
            binding,
            load: Arc::clone(&load),
        });
        load
    }
}

#[derive(Default)]
struct SelectedRootLoad {
    metadata: Option<SelectedPluginMetadata>,
    servers: ComponentLoad,
    connectors: ComponentLoad,
    resolution_retry_at: Option<Instant>,
}

#[derive(Default)]
enum ComponentLoad {
    #[default]
    Pending,
    RetryAt(Instant),
    Loaded,
}

impl ComponentLoad {
    fn should_load(&self, now: Instant) -> bool {
        match self {
            Self::Pending => true,
            Self::RetryAt(retry_at) => now >= *retry_at,
            Self::Loaded => false,
        }
    }

    fn retry_after(delay: Duration) -> Self {
        Self::RetryAt(Instant::now() + delay)
    }
}

pub(crate) struct SelectedExecutorPluginMcpContributor {
    plugin_provider: ExecutorPluginProvider,
}

impl SelectedExecutorPluginMcpContributor {
    pub(crate) fn new(environment_manager: Arc<EnvironmentManager>) -> Self {
        Self {
            plugin_provider: ExecutorPluginProvider::new(Arc::clone(&environment_manager)),
        }
    }

    /// Returns metadata for one stable selected root and binding.
    /// Cache successful components independently and retain valid siblings when another component
    /// fails. Environment availability only controls projection, not metadata validity.
    async fn metadata_for_root(
        &self,
        state: &SelectedExecutorPluginMcpState,
        selected_root: &SelectedCapabilityRoot,
        binding: Option<&ResolvedSelectedCapabilityRoot>,
    ) -> Option<SelectedPluginMetadata> {
        let load = state.root_load(selected_root, binding);
        // Only this exact root and binding wait for its active attempt. Cancellation releases
        // the guard, so another projection can resume any components that did not finish.
        let mut cached = load.lock().await;
        let now = Instant::now();
        let load_servers = cached.servers.should_load(now);
        let load_connectors = cached.connectors.should_load(now);
        if !(load_servers || load_connectors)
            || cached.resolution_retry_at.is_some_and(|retry_at| now < retry_at)
        {
            return cached.metadata.clone();
        }

        let resolved = match binding {
            Some(binding) => self.plugin_provider.resolve_captured(binding).await,
            None => self.plugin_provider.resolve_bound(selected_root).await,
        };
        let plugin = match resolved {
            Ok(plugin) => {
                cached.resolution_retry_at = None;
                plugin
            }
            Err(err) => {
                let delay = match &err {
                    ExecutorPluginProviderError::UnavailableEnvironment { .. }
                    | ExecutorPluginProviderError::InspectRoot { .. }
                    | ExecutorPluginProviderError::InspectManifest { .. }
                    | ExecutorPluginProviderError::ReadManifest { .. } => IO_RETRY_DELAY,
                    ExecutorPluginProviderError::RootNotDirectory { .. }
                    | ExecutorPluginProviderError::InvalidManifestPath { .. }
                    | ExecutorPluginProviderError::ParseManifest { .. }
                    | ExecutorPluginProviderError::ConstructDescriptor { .. } => {
                        VALIDATION_RETRY_DELAY
                    }
                };
                cached.resolution_retry_at = Some(Instant::now() + delay);
                tracing::warn!(
                    selected_root = selected_root.id,
                    error = %err,
                    "failed to resolve selected executor plugin"
                );
                return cached.metadata.clone();
            }
        };
        let Some(plugin) = plugin else {
            cached.metadata = None;
            cached.servers = ComponentLoad::Loaded;
            cached.connectors = ComponentLoad::Loaded;
            return None;
        };

        {
            let SelectedRootLoad {
                metadata,
                servers,
                connectors,
                ..
            } = &mut *cached;
            let metadata = metadata.get_or_insert_with(|| SelectedPluginMetadata {
                plugin_id: plugin.plugin().selected_root_id().to_string(),
                plugin_display_name: plugin.plugin().manifest().display_name().to_string(),
                servers: Vec::new(),
                connector_ids: Vec::new(),
            });
            let SelectedPluginMetadata {
                servers: server_configs,
                connector_ids,
                ..
            } = metadata;

            // Each branch records its outcome as soon as it completes. Dropping the projection
            // while the other branch is pending does not lose that progress.
            let mut pending = FuturesUnordered::new();
            if load_servers {
                pending.push(Either::Left(async {
                    *servers = match load_executor_plugin_mcp_servers(&plugin).await {
                        Ok(parsed) => {
                            *server_configs = parsed.servers.into_iter().collect();
                            if parsed.errors.is_empty() {
                                ComponentLoad::Loaded
                            } else {
                                ComponentLoad::retry_after(VALIDATION_RETRY_DELAY)
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                selected_root = selected_root.id,
                                error = %err,
                                "failed to load selected executor plugin MCP servers"
                            );
                            let delay = if err.is_validation_error() {
                                VALIDATION_RETRY_DELAY
                            } else {
                                IO_RETRY_DELAY
                            };
                            ComponentLoad::retry_after(delay)
                        }
                    };
                }));
            }
            if load_connectors {
                pending.push(Either::Right(async {
                    *connectors = match load_executor_plugin_connectors(&plugin).await {
                        Ok(declarations) => {
                            *connector_ids = declarations
                                .into_iter()
                                .map(|declaration| declaration.connector_id.0)
                                .collect();
                            ComponentLoad::Loaded
                        }
                        Err(err) => {
                            tracing::warn!(
                                selected_root = selected_root.id,
                                error = %err,
                                "failed to load selected executor plugin connectors"
                            );
                            let delay = match err {
                                LoadExecutorPluginConnectorsError::ReadConfig { .. } => {
                                    IO_RETRY_DELAY
                                }
                                LoadExecutorPluginConnectorsError::ParseConfig { .. } => {
                                    VALIDATION_RETRY_DELAY
                                }
                            };
                            ComponentLoad::retry_after(delay)
                        }
                    };
                }));
            }
            while pending.next().await.is_some() {}
        }
        cached.metadata.clone()
    }
}

impl McpServerContributor<Config> for SelectedExecutorPluginMcpContributor {
    fn id(&self) -> &'static str {
        "selected_executor_plugin_mcp"
    }

    fn contribute<'a>(
        &'a self,
        context: McpServerContributionContext<'a, Config>,
    ) -> ExtensionFuture<'a, Vec<McpServerContribution>> {
        Box::pin(async move {
            let Some(thread_init) = context.thread_init() else {
                return Vec::new();
            };
            let Some(thread_store) = context.thread_store() else {
                return Vec::new();
            };
            let Some(selected_roots) = thread_init.get::<Vec<SelectedCapabilityRoot>>() else {
                return Vec::new();
            };
            let state = thread_store.get_or_init(SelectedExecutorPluginMcpState::default);
            let bound_roots = context.bound_roots();
            // Keep stream items owned so the enclosing contributor future is Send.
            let eligible_roots = (0..selected_roots.len()).filter_map(|selection_order| {
                let selected_root = &selected_roots[selection_order];
                let CapabilityRootLocation::Environment { environment_id, .. } =
                    &selected_root.location;
                if context
                    .available_environment_ids()
                    .is_some_and(|available| !available.contains(environment_id))
                {
                    return None;
                }
                let binding_index = bound_roots
                    .iter()
                    .position(|root| root.selected_root() == selected_root);
                if !bound_roots.is_empty() && binding_index.is_none() {
                    return None;
                }
                Some((selection_order, binding_index))
            });
            let mut plugins = stream::iter(eligible_roots)
                .map(|(selection_order, binding_index)| {
                    let state = &state;
                    let root = &selected_roots[selection_order];
                    let binding = binding_index.map(|index| &bound_roots[index]);
                    async move {
                        self.metadata_for_root(state, root, binding)
                            .await
                            .map(|plugin| (selection_order, plugin))
                    }
                })
                .buffer_unordered(MAX_CONCURRENT_PLUGIN_ROOTS)
                .filter_map(std::future::ready)
                .collect::<Vec<_>>()
                .await;
            plugins.sort_unstable_by_key(|(selection_order, _)| *selection_order);
            let mut contributions = Vec::new();
            for (selection_order, plugin) in plugins {
                let mut servers = plugin.servers.into_iter().collect::<HashMap<_, _>>();
                context
                    .config()
                    .apply_plugin_mcp_server_requirements(&plugin.plugin_id, &mut servers);
                let mut servers = servers.into_iter().collect::<Vec<_>>();
                servers.sort_unstable_by(|left, right| left.0.cmp(&right.0));
                contributions.extend(servers.into_iter().map(|(name, config)| {
                    McpServerContribution::SelectedPlugin {
                        name,
                        plugin_id: plugin.plugin_id.clone(),
                        plugin_display_name: plugin.plugin_display_name.clone(),
                        selection_order,
                        config: Box::new(config),
                    }
                }));
                // Keep the package visible even when it contributes only skills.
                contributions.push(McpServerContribution::SelectedPluginPackage {
                    plugin_id: plugin.plugin_id,
                    plugin_display_name: plugin.plugin_display_name,
                    connector_ids: plugin.connector_ids,
                });
            }

            contributions
        })
    }
}
