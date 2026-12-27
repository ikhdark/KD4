use super::ConfiguredMarketplacePlugin;
use super::PluginsConfigInput;
use super::PluginsManager;
use crate::app_mcp_routing::projected_mcp_server_names;
use crate::is_openai_curated_marketplace_name;
use crate::loader::discover_plugin_apps_from_manifest;
use crate::loader::discover_plugin_mcp_servers_from_manifest;
use crate::loader::load_plugin_hooks;
use crate::loader::materialize_marketplace_plugin_source;
use crate::loader::plugin_hooks_unreadable;
use crate::manifest::PLUGIN_MANIFEST_UNUSABLE;
use crate::manifest::PLUGIN_ROOT_MISSING;
use crate::manifest::load_plugin_manifest_at_path;
use crate::marketplace::MarketplaceError;
use crate::marketplace::MarketplacePluginSource;
use crate::marketplace::find_marketplace_plugin;
use crate::marketplace::plugin_interface_with_marketplace_category;
use crate::marketplace_policy::MarketplacePolicy;
use crate::marketplace_policy::configured_plugins_from_stack;
use crate::startup_sync::curated_plugins_repo_path;
use crate::startup_sync::lock_curated_plugins_catalog;
use codex_hooks::plugin_hook_declarations;
use codex_plugin::PluginId;
use codex_plugin::PluginIdError;
use codex_plugin::app_connector_ids_from_declarations;
use codex_protocol::protocol::Product;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::path::Path;
use codex_plugin::AppConnectorId;
use codex_plugin::PluginCapabilitySummary;
use codex_plugin::prompt_safe_plugin_description;
use codex_protocol::protocol::HookEventName;
use codex_utils_absolute_path::AbsolutePathBuf;
use crate::manifest::PluginManifestInterface;
use crate::marketplace::MarketplacePluginPolicy;

impl PluginsManager {
    fn restriction_product_matches(&self, products: Option<&[Product]>) -> bool {
        match products {
            None => true,
            Some([]) => false,
            Some(products) => self
                .restriction_product
                .is_some_and(|product| product.matches_product_restriction(products)),
        }
    }

    pub async fn read_plugin_for_config(
        &self,
        config: &PluginsConfigInput,
        request: &PluginReadRequest,
    ) -> Result<PluginReadOutcome, MarketplaceError> {
        let config_for_read = config.clone();
        let request_for_read = request.clone();
        let store = self.store.clone();
        let codex_home = self.codex_home.clone();
        let restriction_product = self.restriction_product;
        let read = tokio::task::spawn_blocking(move || {
            // Take the short publication lease before even resolving the path:
            // an alias into the checkout can be temporarily unresolvable during
            // a swap. Unrelated markets drop it after the initial source lookup.
            let catalog = lock_curated_plugins_catalog(&codex_home);
            let curated_root = curated_plugins_repo_path(&codex_home);
            let canonical_curated_root = std::fs::canonicalize(&curated_root).ok();
            let is_curated_path = |path: &Path| {
                path.starts_with(&curated_root)
                    || canonical_curated_root.as_ref().is_some_and(|root| {
                        std::fs::canonicalize(path).is_ok_and(|path| path.starts_with(root))
                    })
            };
            let lock_error = |message| MarketplaceError::InvalidMarketplaceFile {
                path: request_for_read.marketplace_path.to_path_buf(),
                message,
            };
            let curated_marketplace = is_curated_path(request_for_read.marketplace_path.as_path());
            if curated_marketplace && let Err(message) = &catalog {
                return Err(lock_error(message.clone()));
            }
            let plugin = find_marketplace_plugin(
                &request_for_read.marketplace_path,
                &request_for_read.plugin_name,
            )?;
            let reads_curated_checkout = curated_marketplace
                || matches!(&plugin.source, MarketplacePluginSource::Local { path }
                    if is_curated_path(path.as_path()));
            let curated_snapshot = if reads_curated_checkout {
                Some(catalog.map_err(lock_error)?)
            } else {
                drop(catalog);
                None
            };
            MarketplacePolicy::from_requirements(config_for_read.config_layer_stack.requirements())
                .validate_install(
                    &config_for_read.config_layer_stack,
                    &codex_home,
                    &request_for_read.marketplace_path,
                    plugin.plugin_id.marketplace_name(),
                )
                .map_err(|message| MarketplaceError::InvalidMarketplaceFile {
                    path: request_for_read.marketplace_path.to_path_buf(),
                    message,
                })?;
            let product_matches = match plugin.policy.products.as_deref() {
                None => true,
                Some([]) => false,
                Some(products) => restriction_product
                    .is_some_and(|product| product.matches_product_restriction(products)),
            };
            if !product_matches {
                return Err(MarketplaceError::PluginNotFound {
                    plugin_name: plugin.plugin_id.plugin_name().to_string(),
                    marketplace_name: plugin.plugin_id.marketplace_name().to_string(),
                });
            }
            let marketplace_name = plugin.plugin_id.marketplace_name().to_string();
            let plugin_key = plugin.plugin_id.as_key();
            let manifest_fallback = plugin
                .manifest_fallback
                .contents_if_has_metadata()
                .map(|_| plugin.manifest_fallback.clone());
            let configured_plugins =
                configured_plugins_from_stack(&config_for_read.config_layer_stack, &codex_home);
            let configured = configured_plugins.get(&plugin_key);
            let source_root = crate::marketplace::marketplace_root_dir(&request_for_read.marketplace_path)?;
            let source_identity = crate::installed_marketplaces::marketplace_source_identity(source_root.as_path())
                .map_err(MarketplaceError::InvalidPlugin)?;
            let installation = store.read_plugin(&plugin.plugin_id).ok().filter(|installation|
                is_openai_curated_marketplace_name(&marketplace_name)
                    || installation.matches_marketplace_source(&source_identity));
            let installed_version = configured.and_then(|_| installation.as_ref()?.root.as_ref()?
                .as_path().file_name()?.to_str().map(str::to_string));
            let installed = installed_version.is_some();
            let enabled = configured.is_some_and(|plugin| plugin.enabled);
            Ok::<_, MarketplaceError>((
                marketplace_name,
                ConfiguredMarketplacePlugin {
                    id: plugin_key,
                    name: plugin.plugin_id.plugin_name().to_string(),
                    local_version: plugin
                        .manifest
                        .as_ref()
                        .and_then(|manifest| manifest.version.clone()),
                    installed_version,
                    source: plugin.source,
                    policy: plugin.policy,
                    interface: plugin.interface,
                    keywords: plugin
                        .manifest
                        .as_ref()
                        .map(|manifest| manifest.keywords.clone())
                        .unwrap_or_default(),
                    manifest_fallback,
                    installed,
                    enabled,
                },
                curated_snapshot,
            ))
        });
        let (marketplace_name, configured_plugin, curated_snapshot) =
            read.await.map_err(|err| {
                MarketplaceError::InvalidPlugin(format!("failed to read plugin source: {err}"))
            })??;
        let plugin = self
            .read_plugin_detail_with_curated_snapshot(
                config,
                &marketplace_name,
                configured_plugin,
                curated_snapshot,
            )
            .await?;

        Ok(PluginReadOutcome {
            marketplace_name,
            marketplace_path: Some(request.marketplace_path.clone()),
            plugin,
        })
    }

    async fn read_plugin_detail_with_curated_snapshot(
        &self,
        config: &PluginsConfigInput,
        marketplace_name: &str,
        plugin: ConfiguredMarketplacePlugin,
        curated_snapshot: Option<File>,
    ) -> Result<PluginDetail, MarketplaceError> {
        if !self.restriction_product_matches(plugin.policy.products.as_deref()) {
            return Err(MarketplaceError::PluginNotFound {
                plugin_name: plugin.name,
                marketplace_name: marketplace_name.to_string(),
            });
        }

        let plugin_id =
            PluginId::new(plugin.name.clone(), marketplace_name.to_string()).map_err(|err| {
                match err {
                    PluginIdError::Invalid(message) => MarketplaceError::InvalidPlugin(message),
                }
            })?;
        let plugin_key = plugin_id.as_key();
        if plugin.source.is_install_materialized() && !plugin.installed {
            let description = remote_plugin_install_required_description(&plugin.source);
            return Ok(PluginDetail {
                id: plugin_key,
                name: plugin.name,
                local_version: None,
                description: Some(description),
                source: plugin.source,
                policy: plugin.policy,
                interface: plugin.interface,
                keywords: plugin.keywords,
                installed: plugin.installed,
                enabled: plugin.enabled,
                hooks: Vec::new(),
                apps: Vec::new(),
                app_category_by_id: HashMap::new(),
                mcp_server_names: Vec::new(),
                capability_warnings: Vec::new(),
                details_unavailable_reason: Some(
                    PluginDetailsUnavailableReason::InstallRequiredForRemoteSource,
                ),
            });
        }

        let store = self.store.clone();
        let codex_home = self.codex_home.clone();
        let source = plugin.source.clone();
        let installed = plugin.installed;
        let plugin_id_for_read = plugin_id.clone();
        let plugin_key_for_read = plugin_key.clone();
        let fallback = plugin.manifest_fallback.clone();
        let effective_config = config.config_layer_stack.effective_config();
        let marketplace_name = marketplace_name.to_string();
        let (source_path, manifest, _installation, _marketplace_lease, curated_snapshot) = tokio::task::spawn_blocking(move || {
            let marketplace_lease = if is_openai_curated_marketplace_name(&marketplace_name) {
                None
            } else {
                Some(crate::installed_marketplaces::lock_marketplace_publication_for_detail(
                    &codex_home, &marketplace_name,
                ).map_err(MarketplaceError::InvalidPlugin)?)
            };
            let expected_source = effective_config.get("marketplaces")
                .and_then(|marketplaces| marketplaces.get(&marketplace_name))
                .filter(|_| !is_openai_curated_marketplace_name(&marketplace_name))
                .map(|marketplace| {
                    crate::installed_marketplaces::resolve_configured_marketplace_root(
                        &marketplace_name, marketplace, &crate::installed_marketplaces::marketplace_install_root(&codex_home),
                    ).ok_or_else(|| MarketplaceError::InvalidPlugin("marketplace source/ref no longer matches configuration".to_string()))?;
                    crate::installed_marketplaces::configured_marketplace_source_identity(
                        &marketplace_name, marketplace,
                    ).map_err(MarketplaceError::InvalidPlugin)
                }).transpose()?;
            let installation = if source.is_install_materialized() && installed {
                let installation = store.read_plugin(&plugin_id_for_read)
                    .map_err(|err| MarketplaceError::InvalidPlugin(err.to_string()))?;
                if expected_source.as_ref().is_some_and(|expected|
                    !installation.matches_marketplace_source(expected))
                {
                    return Err(MarketplaceError::InvalidPlugin("installed plugin marketplace source changed; reload the listing".to_string()));
                }
                Some(installation)
            } else { None };
            let source_path = if let Some(installation) = installation.as_ref() {
                installation.root.clone().ok_or_else(|| MarketplaceError::InvalidPlugin(format!(
                    "installed plugin cache entry is missing for {plugin_key_for_read}"
                )))?
            } else {
                materialize_marketplace_plugin_source(&codex_home, &source)
                    .map_err(MarketplaceError::InvalidPlugin)?
                    .path
            };
            if !source_path.as_path().is_dir() {
                return Err(MarketplaceError::InvalidPlugin(
                    PLUGIN_ROOT_MISSING.to_string(),
                ));
            }
            let manifest =
                if let Some(manifest_path) = codex_plugin::find_plugin_manifest_path(source_path.as_path()) {
                    load_plugin_manifest_at_path(source_path.as_path(), &manifest_path)
                } else {
                    fallback
                        .as_ref()
                        .and_then(|fallback| fallback.parse_for_plugin_root(source_path.as_path()))
                }
                .ok_or_else(|| {
                    MarketplaceError::InvalidPlugin(PLUGIN_MANIFEST_UNUSABLE.to_string())
                })?;
            Ok::<_, MarketplaceError>((source_path, manifest, installation, marketplace_lease, curated_snapshot))
        })
        .await
        .map_err(|err| {
            MarketplaceError::InvalidPlugin(format!("failed to materialize plugin source: {err}"))
        })??;
        let description = manifest.description.clone();
        let marketplace_category = plugin
            .interface
            .as_ref()
            .and_then(|interface| interface.category.clone());
        let interface = plugin_interface_with_marketplace_category(
            manifest.interface.clone(),
            marketplace_category,
        );
        let plugin_data_root = self.store.plugin_data_root(&plugin_id);
        let manifest_paths = manifest.paths.clone();
        // The read task owns the leases, including when the caller is cancelled
        // while its blocking hook read is still running.
        let ((hook_result, app_declarations, mcp_servers), manifest) =
            tokio::spawn(async move {
                let source_path_for_hooks = source_path.clone();
                let plugin_id_for_hooks = plugin_id.clone();
                let manifest_paths_for_hooks = manifest_paths.clone();
                let hooks_task = tokio::task::spawn_blocking(move || {
                    load_plugin_hooks(
                        &source_path_for_hooks,
                        &plugin_id_for_hooks,
                        &plugin_data_root,
                        &manifest_paths_for_hooks,
                    )
                });
                let result = tokio::join!(
                    hooks_task,
                    discover_plugin_apps_from_manifest(source_path.as_path(), &manifest_paths),
                    discover_plugin_mcp_servers_from_manifest(
                        source_path.as_path(),
                        &manifest_paths,
                        /*plugin_policy*/ None,
                    ),
                );
                drop((curated_snapshot, _installation, _marketplace_lease));
                (result, manifest)
            })
            .await
            .map_err(|err| MarketplaceError::InvalidPlugin(format!("failed to read plugin detail: {err}")))?;
        let (hook_sources, mut capability_warnings) = hook_result
            .map_err(|err| MarketplaceError::InvalidPlugin(plugin_hooks_unreadable(err)))?;
        capability_warnings.extend(app_declarations.warnings);
        capability_warnings.extend(mcp_servers.warnings);
        let app_declarations = app_declarations.apps;
        let mcp_servers = mcp_servers.mcp_servers;
        let hooks = plugin_hook_declarations(&hook_sources)
            .into_iter()
            .map(|hook| PluginHookSummary {
                key: hook.key,
                event_name: hook.event_name,
            })
            .collect();
        let mcp_server_names = projected_mcp_server_names(&mcp_servers);
        let apps = app_connector_ids_from_declarations(&app_declarations);
        let mut seen_app_connector_ids = HashSet::new();
        let mut app_category_by_id = HashMap::new();
        for app in &app_declarations {
            if seen_app_connector_ids.insert(app.connector_id.0.as_str())
                && let Some(category) = &app.category
            {
                app_category_by_id.insert(app.connector_id.0.clone(), category.clone());
            }
        }

        Ok(PluginDetail {
            id: plugin.id,
            name: plugin.name,
            local_version: manifest.version.clone(),
            description,
            source: plugin.source,
            policy: plugin.policy,
            interface,
            keywords: manifest.keywords,
            installed: plugin.installed,
            enabled: plugin.enabled,
            hooks,
            apps,
            app_category_by_id,
            mcp_server_names,
            capability_warnings,
            details_unavailable_reason: None,
        })
    }
}

pub(crate) fn remote_plugin_install_required_description(
    source: &MarketplacePluginSource,
) -> String {
    let source_description = match source {
        MarketplacePluginSource::Git {
            url,
            path,
            ref_name,
            sha,
        } => {
            let mut parts = vec![url.clone()];
            if let Some(path) = path {
                parts.push(format!("path `{path}`"));
            }
            if let Some(ref_name) = ref_name {
                parts.push(format!("ref `{ref_name}`"));
            }
            if let Some(sha) = sha {
                parts.push(format!("sha `{sha}`"));
            }
            parts.join(", ")
        }
        MarketplacePluginSource::Local { path } => path.as_path().display().to_string(),
        MarketplacePluginSource::Npm {
            package,
            version,
            registry,
        } => {
            let mut parts = vec![package.clone()];
            if let Some(version) = version {
                parts.push(format!("version `{version}`"));
            }
            if let Some(registry) = registry {
                parts.push(format!("registry `{registry}`"));
            }
            parts.join(", ")
        }
    };

    const NPM_PLUGIN: &str = "npm plugin";
    const CROSS_REPO_PLUGIN: &str = "Cross-repo plugin";
    const INSTALLATION_REQUIRED: &str = "Full details require installation.";
    const SOURCE_LABEL: &str = "Source:";
    let source_kind = if matches!(source, MarketplacePluginSource::Npm { .. }) {
        NPM_PLUGIN
    } else {
        CROSS_REPO_PLUGIN
    };
    format!("{source_kind}. {INSTALLATION_REQUIRED} {SOURCE_LABEL} {source_description}.")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginReadRequest {
    pub plugin_name: String,
    pub marketplace_path: AbsolutePathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginReadOutcome {
    pub marketplace_name: String,
    pub marketplace_path: Option<AbsolutePathBuf>,
    pub plugin: PluginDetail,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginDetail {
    pub id: String,
    pub name: String,
    pub local_version: Option<String>,
    pub description: Option<String>,
    pub source: MarketplacePluginSource,
    pub policy: MarketplacePluginPolicy,
    pub interface: Option<PluginManifestInterface>,
    pub keywords: Vec<String>,
    pub installed: bool,
    pub enabled: bool,
    pub hooks: Vec<PluginHookSummary>,
    pub apps: Vec<AppConnectorId>,
    pub app_category_by_id: HashMap<String, String>,
    pub mcp_server_names: Vec<String>,
    /// Discovery failures local to a component; successfully discovered siblings are retained.
    pub capability_warnings: Vec<String>,
    pub details_unavailable_reason: Option<PluginDetailsUnavailableReason>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginHookSummary {
    pub key: String,
    pub event_name: HookEventName,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginDetailsUnavailableReason {
    InstallRequiredForRemoteSource,
}

impl From<PluginDetail> for PluginCapabilitySummary {
    fn from(value: PluginDetail) -> Self {
        Self {
            config_name: value.id,
            display_name: value.name,
            description: prompt_safe_plugin_description(value.description.as_deref()),
            mcp_server_names: value.mcp_server_names,
            app_connector_ids: value.apps,
        }
    }
}
