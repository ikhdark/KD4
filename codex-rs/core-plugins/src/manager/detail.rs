//! Owns reading what one plugin of a marketplace provides, installed or not.

use super::ConfiguredMarketplacePlugin;
use super::PluginsConfigInput;
use super::PluginsManager;
use super::own_thread::on_own_thread;
use crate::app_mcp_routing::projected_mcp_server_names;
use crate::is_openai_curated_marketplace_name;
use crate::loader::discover_plugin_apps_from_manifest;
use crate::loader::discover_plugin_mcp_servers_from_manifest;
use crate::loader::load_plugin_hooks;
use crate::loader::materialize_marketplace_plugin_source;
use crate::loader::plugin_hooks_unreadable;
use crate::loader::source_needs_marketplace_lease_during_materialization;
use crate::loader::unusable_parts;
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
use crate::store::PluginStore;
use codex_hooks::plugin_hook_declarations;
use codex_plugin::PluginId;
use codex_plugin::PluginIdError;
use codex_plugin::app_connector_ids_from_declarations;
use codex_protocol::protocol::Product;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;
use codex_plugin::AppConnectorId;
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
        match self.read_plugin_once(config, request).await {
            Err(MarketplaceError::SourceChanged { .. }) => self.read_plugin_once(config, request).await,
            result => result,
        }
    }

    async fn read_plugin_once(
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
        if !self.restriction_product_matches(configured_plugin.policy.products.as_deref()) {
            return Err(MarketplaceError::PluginNotFound {
                plugin_name: configured_plugin.name,
                marketplace_name,
            });
        }
        let needs_download = configured_plugin.source.is_install_materialized() && !configured_plugin.installed;
        let source = PluginDetailSource {
            store: self.store.clone(),
            codex_home: self.codex_home.clone(),
            config: config.clone(),
            marketplace_path: request.marketplace_path.clone(),
            marketplace_name: marketplace_name.clone(),
            curated_snapshot,
        };
        let plugin = if needs_download {
            self.downloaded_plugin_detail(source, configured_plugin).await
        } else {
            source.read(configured_plugin).await?
        };

        Ok(PluginReadOutcome {
            marketplace_name,
            marketplace_path: Some(request.marketplace_path.clone()),
            plugin,
        })
    }

    /// Downloads an uninstalled Git or npm plugin into a temporary folder and reads
    /// it there, so that its hooks and servers are visible before the installation.
    /// Nothing of it runs. Without a result the answer says why.
    async fn downloaded_plugin_detail(
        &self,
        source: PluginDetailSource,
        plugin: ConfiguredMarketplacePlugin,
    ) -> PluginDetail {
        if let Some(detail) = self.downloaded_details.get(&plugin) {
            return detail;
        }
        let downloads = Arc::clone(&self.downloaded_details);
        let requested = plugin.clone();
        // The download goes on after the wait below and serves the next request.
        let download = tokio::spawn(async move {
            let mut detail = source.read(requested.clone()).await?;
            if let Some(interface) = detail.interface.as_mut() {
                // These files were in the temporary folder, which is gone.
                interface.composer_icon = None;
                interface.logo = None;
                interface.logo_dark = None;
                interface.screenshots.clear();
            }
            downloads.insert(requested, detail.clone());
            Ok::<_, MarketplaceError>(detail)
        });
        let reason = match tokio::time::timeout(DOWNLOADED_DETAIL_WAIT, download).await {
            Ok(Ok(Ok(detail))) => return detail,
            Ok(Ok(Err(err))) => err.to_string(),
            Ok(Err(err)) => err.to_string(),
            Err(_) => DOWNLOAD_STILL_RUNNING.to_string(),
        };
        PluginDetail {
            id: plugin.id,
            local_version: None,
            description: Some(unread_plugin_description(&plugin.source, &reason)),
            name: plugin.name,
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
        }
    }
}

const DOWNLOADED_DETAIL_WAIT: Duration = Duration::from_secs(45);
const DOWNLOADED_DETAIL_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_DOWNLOADED_DETAILS: usize = 16;
const DOWNLOAD_STILL_RUNNING: &str = "the download is still running in the background";

/// What was read from downloads of uninstalled plugins, for a short time.
#[derive(Default)]
pub(super) struct DownloadedPluginDetails(Mutex<Vec<(Instant, ConfiguredMarketplacePlugin, PluginDetail)>>);

impl DownloadedPluginDetails {
    fn get(&self, plugin: &ConfiguredMarketplacePlugin) -> Option<PluginDetail> {
        let mut details = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        details.retain(|(at, _, _)| at.elapsed() < DOWNLOADED_DETAIL_TTL);
        details
            .iter()
            .find(|(_, read, _)| read == plugin)
            .map(|(_, _, detail)| detail.clone())
    }

    fn insert(&self, plugin: ConfiguredMarketplacePlugin, detail: PluginDetail) {
        let mut details = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        details.retain(|(_, read, _)| *read != plugin);
        if details.len() == MAX_DOWNLOADED_DETAILS {
            details.remove(0);
        }
        details.push((Instant::now(), plugin, detail));
    }
}

/// The places that one plugin detail is read from.
struct PluginDetailSource {
    store: PluginStore,
    codex_home: PathBuf,
    config: PluginsConfigInput,
    marketplace_path: AbsolutePathBuf,
    marketplace_name: String,
    curated_snapshot: Option<File>,
}

impl PluginDetailSource {
    async fn read(self, plugin: ConfiguredMarketplacePlugin) -> Result<PluginDetail, MarketplaceError> {
        let Self { store, codex_home, config, marketplace_path, marketplace_name, mut curated_snapshot } = self;
        let plugin_id =
            PluginId::new(plugin.name.clone(), marketplace_name.to_string()).map_err(|err| {
                match err {
                    PluginIdError::Invalid(message) => MarketplaceError::InvalidPlugin(message),
                }
            })?;
        let plugin_key = plugin_id.as_key();
        let plugin_data_root = store.plugin_data_root(&plugin_id);
        let source = plugin.source.clone();
        let installed = plugin.installed;
        let plugin_id_for_read = plugin_id.clone();
        let plugin_key_for_read = plugin_key.clone();
        let fallback = plugin.manifest_fallback.clone();
        let effective_config = config.config_layer_stack.effective_config();
        let (source_path, manifest, held) = on_own_thread("plugin-detail", move || {
            let mut download = None;
            let mut marketplace_lease = if is_openai_curated_marketplace_name(&marketplace_name) {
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
                    return Err(MarketplaceError::SourceChanged { path: marketplace_path.to_path_buf() });
                }
                Some(installation)
            } else { None };
            let source_path = if let Some(installation) = installation.as_ref() {
                installation.root.clone().ok_or_else(|| MarketplaceError::InvalidPlugin(format!(
                    "installed plugin cache entry is missing for {plugin_key_for_read}"
                )))?
            } else {
                if !source_needs_marketplace_lease_during_materialization(&source) {
                    // A download must not hold up an update of the marketplace.
                    drop((marketplace_lease.take(), curated_snapshot.take()));
                }
                let materialized = materialize_marketplace_plugin_source(&codex_home, &source)
                    .map_err(MarketplaceError::InvalidPlugin)?;
                let path = materialized.path.clone();
                download = Some(materialized);
                path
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
            // What the files below are read from must stay until that is done.
            let held = (installation, marketplace_lease, curated_snapshot, download);
            Ok::<_, MarketplaceError>((source_path, manifest, held))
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
        let manifest_paths = manifest.paths.clone();
        let plugin_folder = format!("{}\\", source_path.display());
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
                        codex_mcp::PluginFolders { root: source_path.as_path(), data: None },
                        &manifest_paths,
                        /*plugin_policy*/ None,
                    ),
                );
                drop(held);
                (result, manifest)
            })
            .await
            .map_err(|err| MarketplaceError::InvalidPlugin(format!("failed to read plugin detail: {err}")))?;
        let (hook_sources, mut capability_warnings) = hook_result
            .map_err(|err| MarketplaceError::InvalidPlugin(plugin_hooks_unreadable(err)))?;
        capability_warnings.extend(app_declarations.warnings);
        capability_warnings.extend(mcp_servers.warnings);
        capability_warnings.extend(manifest.paths.warnings.interface.iter().cloned());
        let app_declarations = app_declarations.apps;
        let mcp_servers = mcp_servers.mcp_servers;
        capability_warnings.extend(unusable_parts(
            &app_declarations,
            mcp_servers.is_empty() && hook_sources.is_empty(),
        ));
        // Files are named from the plugin's folder, which may be a temporary download.
        for warning in &mut capability_warnings {
            *warning = warning.replace(&plugin_folder, "");
        }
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
            description: description_with_problems(description, &capability_warnings),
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
        })
    }
}

/// Clients show the description of a plugin, so what is wrong with it stands there too.
fn description_with_problems(description: Option<String>, problems: &[String]) -> Option<String> {
    if problems.is_empty() {
        return description;
    }
    let problems = format!("{PROBLEMS_HEADING}\n- {}", problems.join("\n- "));
    Some(match description {
        Some(description) => format!("{description}\n\n{problems}"),
        None => problems,
    })
}

const PROBLEMS_HEADING: &str = "Problems in this plugin:";

fn unread_plugin_description(source: &MarketplacePluginSource, reason: &str) -> String {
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
    const DETAILS_UNREAD: &str = "Its details could not be read:";
    const SOURCE_LABEL: &str = "Source:";
    let source_kind = if matches!(source, MarketplacePluginSource::Npm { .. }) {
        NPM_PLUGIN
    } else {
        CROSS_REPO_PLUGIN
    };
    format!("{source_kind}. {DETAILS_UNREAD} {reason}. {SOURCE_LABEL} {source_description}.")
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
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginHookSummary {
    pub key: String,
    pub event_name: HookEventName,
}

