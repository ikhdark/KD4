use super::GlobalRemotePluginCatalogObservation;
use super::REMOTE_CREATED_BY_ME_MARKETPLACE_DISPLAY_NAME;
use super::REMOTE_CREATED_BY_ME_MARKETPLACE_NAME;
use super::REMOTE_GLOBAL_MARKETPLACE_DISPLAY_NAME;
use super::REMOTE_GLOBAL_MARKETPLACE_NAME;
use super::REMOTE_WORKSPACE_MARKETPLACE_DISPLAY_NAME;
use super::REMOTE_WORKSPACE_MARKETPLACE_NAME;
use super::REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME;
use super::REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_DISPLAY_NAME;
use super::REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME;
use super::REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_DISPLAY_NAME;
use super::REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME;
use super::RecommendedPlugin;
use super::RecommendedPluginsMode;
use super::RemoteDiscoverablePlugin;
use super::RemoteInstalledPlugin;
use super::RemoteMarketplace;
use super::RemoteMarketplaceListOutcome;
use super::RemoteMarketplaceLoadFailure;
use super::RemoteMarketplaceSource;
use super::RemotePluginCatalogError;
use super::RemotePluginDirectoryItem;
use super::RemotePluginInstalledItem;
use super::RemotePluginScope;
use super::RemotePluginServiceConfig;
use super::RemotePluginShareDiscoverability;
use super::RemotePluginStatus;
use super::RemotePluginSummary;
use super::build_remote_plugin_summary;
use super::catalog_cache;
use super::is_valid_remote_plugin_id;
use super::non_empty_string;
use super::remote_installed_plugin_to_cache_entry;
use super::remote_plugin_canonical_marketplace_name;
use super::sort_remote_plugin_summaries_by_display_name;
use super::transport::authenticated_request;
use super::transport::ensure_chatgpt_auth;
use super::transport::fetch_directory_plugins_for_scope_with_client;
use super::transport::fetch_directory_plugins_for_scope_with_optional_collection_with_client;
use super::transport::fetch_installed_plugins_for_scope_with_client;
use super::transport::fetch_shared_workspace_plugins_with_client;
use super::transport::remote_plugin_service_url;
use super::transport::send_and_decode;
use super::workspace_plugin_discoverability;
use codex_app_server_protocol::PluginInstallPolicy;
use codex_http_client::RouteAwareClientPool;
use codex_login::CodexAuth;
use codex_plugin::PluginId;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tracing::instrument;

const OPENAI_CURATED_REMOTE_COLLECTION_KEY: &str = "vertical";

const RECOMMENDED_PLUGINS_TIMEOUT: Duration = Duration::from_secs(5);

const MAX_RECOMMENDED_PLUGINS: usize = 50;
const MAX_RECOMMENDED_PLUGIN_NAME_LEN: usize = 64;
const MAX_RECOMMENDED_PLUGIN_DISPLAY_NAME_LEN: usize = 64;

const REMOTE_INSTALLED_MARKETPLACE_DISPLAY_ORDER: [(&str, &str); 6] = [
    (
        REMOTE_GLOBAL_MARKETPLACE_NAME,
        REMOTE_GLOBAL_MARKETPLACE_DISPLAY_NAME,
    ),
    (
        REMOTE_CREATED_BY_ME_MARKETPLACE_NAME,
        REMOTE_CREATED_BY_ME_MARKETPLACE_DISPLAY_NAME,
    ),
    (
        REMOTE_WORKSPACE_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_MARKETPLACE_DISPLAY_NAME,
    ),
    (
        REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_DISPLAY_NAME,
    ),
    (
        REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_DISPLAY_NAME,
    ),
    (
        REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_DISPLAY_NAME,
    ),
];

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct RecommendedPluginsResponse {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    plugins: Vec<RecommendedPluginItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct RecommendedPluginItem {
    id: String,
    name: String,
    #[serde(default)]
    status: Option<RemotePluginStatus>,
    #[serde(default)]
    installation_policy: Option<PluginInstallPolicy>,
    release: RecommendedPluginRelease,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct RecommendedPluginRelease {
    display_name: String,
    #[serde(default)]
    app_ids: Vec<String>,
}

pub async fn fetch_remote_marketplaces_with_global_cache_observation(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    sources: &[RemoteMarketplaceSource],
    global_catalog_cache_path: Option<&Path>,
    global_observation: Option<&mut GlobalRemotePluginCatalogObservation>,
) -> Result<RemoteMarketplaceListOutcome, RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let client = &config.http_clients;
    let requested = |source| sources.contains(&source);
    let workspace_directory = requested(RemoteMarketplaceSource::WorkspaceDirectory);
    let shared_with_me = requested(RemoteMarketplaceSource::SharedWithMe);

    // Four source lanes and one shared workspace inventory, independent of the caller's
    // source order or repetitions. Each paginated request still follows tokens serially.
    let (global, created, workspace, shared, workspace_installed) = tokio::join!(
        fetch_requested_remote_component(
            requested(RemoteMarketplaceSource::Global),
            fetch_global_remote_marketplace(
                config, auth, global_catalog_cache_path, global_observation,
            ),
        ),
        fetch_requested_remote_component(
            requested(RemoteMarketplaceSource::CreatedByMeRemote),
            async {
                let scope = RemotePluginScope::User;
                let (directory, installed) = tokio::try_join!(
                    fetch_directory_plugins_for_scope_with_client(client, config, auth, scope),
                    fetch_installed_plugins_for_scope_with_client(client, config, auth, scope),
                )?;
                build_remote_marketplace(
                    scope.marketplace_name(),
                    scope.marketplace_display_name(),
                    &directory,
                    &installed,
                    /*include_installed_only*/ false,
                )
            },
        ),
        fetch_requested_remote_component(
            workspace_directory,
            fetch_directory_plugins_for_scope_with_client(
                client, config, auth, RemotePluginScope::Workspace,
            ),
        ),
        fetch_requested_remote_component(
            shared_with_me,
            fetch_shared_workspace_plugins_with_client(client, config, auth),
        ),
        fetch_requested_remote_component(
            workspace_directory || shared_with_me,
            fetch_installed_plugins_for_scope_with_client(
                client, config, auth, RemotePluginScope::Workspace,
            ),
        ),
    );
    let workspace_installed = workspace_installed.map_err(Arc::new);
    let workspace = workspace.map_err(Arc::new).and_then(|directory| {
        let Some(directory) = directory else {
            return Ok(Vec::new());
        };
        let installed = workspace_installed.as_ref().map_err(Arc::clone)?;
        let scope = RemotePluginScope::Workspace;
        build_remote_marketplace(
            scope.marketplace_name(),
            scope.marketplace_display_name(),
            &directory,
            installed.as_deref().unwrap_or_default(),
            /*include_installed_only*/ false,
        )
        .map(|marketplace| marketplace.into_iter().collect::<Vec<_>>())
        .map_err(Arc::new)
    });
    let shared = shared.map_err(Arc::new).and_then(|shared| {
        let Some(shared) = shared else {
            return Ok(Vec::new());
        };
        let installed = workspace_installed.as_ref().map_err(Arc::clone)?;
        build_shared_workspace_marketplaces(shared, installed.as_deref().unwrap_or_default())
            .map_err(Arc::new)
    });

    let one_marketplace = |result: Result<Option<Option<RemoteMarketplace>>, _>| {
        result
            .map(|marketplace| marketplace.flatten().into_iter().collect::<Vec<_>>())
            .map_err(Arc::new)
    };
    let mut lanes = [
        (RemoteMarketplaceSource::Global, Some(one_marketplace(global))),
        (RemoteMarketplaceSource::CreatedByMeRemote, Some(one_marketplace(created))),
        (RemoteMarketplaceSource::WorkspaceDirectory, Some(workspace)),
        (RemoteMarketplaceSource::SharedWithMe, Some(shared)),
    ];
    let mut outcome = RemoteMarketplaceListOutcome::default();
    for source in sources {
        let Some(result) = lanes
            .iter_mut()
            .find(|(candidate, _)| candidate == source)
            .and_then(|(_, result)| result.take())
        else {
            continue;
        };
        match result {
            Ok(marketplaces) => {
                outcome.successful_sources += 1;
                outcome.marketplaces.extend(marketplaces);
            }
            Err(error) => outcome.failures.push(RemoteMarketplaceLoadFailure {
                marketplace_names: source.marketplace_names(),
                error,
            }),
        }
    }
    Ok(outcome)
}

async fn fetch_requested_remote_component<T>(
    requested: bool,
    fetch: impl Future<Output = Result<T, RemotePluginCatalogError>>,
) -> Result<Option<T>, RemotePluginCatalogError> {
    if requested {
        fetch.await.map(Some)
    } else {
        Ok(None)
    }
}

async fn fetch_global_remote_marketplace(
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    global_catalog_cache_path: Option<&Path>,
    global_observation: Option<&mut GlobalRemotePluginCatalogObservation>,
) -> Result<Option<RemoteMarketplace>, RemotePluginCatalogError> {
    let client = &config.http_clients;
    let scope = RemotePluginScope::Global;
    if let Some(codex_home) = global_catalog_cache_path {
        let mut owned_observation;
        let observed = if let Some(observed) = global_observation {
            if !observed.matches(codex_home, config, auth) {
                *observed = catalog_cache::observe_cached_global_directory_plugins_async(
                    codex_home, config, auth,
                )
                .await;
            }
            observed
        } else {
            owned_observation =
                catalog_cache::observe_cached_global_directory_plugins_async(codex_home, config, auth)
                    .await;
            &mut owned_observation
        };
        if observed.is_cached_for(codex_home, config, Some(auth)) {
            let installed_plugins =
                fetch_installed_plugins_for_scope_with_client(client, config, auth, scope).await?;
            // Auth storage may refresh across either await. Never combine a previous
            // partition's directory with the current account.
            if observed.matches(codex_home, config, auth)
                && let Some(mut directory_plugins) = observed.take_plugins()
            {
                dedup_cached_directory_plugins(&mut directory_plugins);
                return build_remote_marketplace(
                    scope.marketplace_name(),
                    scope.marketplace_display_name(),
                    &directory_plugins,
                    &installed_plugins,
                    /*include_installed_only*/ true,
                );
            }
        }
    }

    let (directory_plugins, installed_plugins) = tokio::try_join!(
        fetch_directory_plugins_for_scope_with_client(client, config, auth, scope),
        fetch_installed_plugins_for_scope_with_client(client, config, auth, scope),
    )?;
    let marketplace = build_remote_marketplace(
        scope.marketplace_name(),
        scope.marketplace_display_name(),
        &directory_plugins,
        &installed_plugins,
        /*include_installed_only*/ true,
    )?;
    if let Some(codex_home) = global_catalog_cache_path {
        catalog_cache::write_cached_global_directory_plugins(
            codex_home, config, auth, directory_plugins,
        )
        .await;
    }
    Ok(marketplace)
}

fn build_shared_workspace_marketplaces(
    shared_plugins: Vec<RemotePluginDirectoryItem>,
    workspace_installed: &[RemotePluginInstalledItem],
) -> Result<Vec<RemoteMarketplace>, RemotePluginCatalogError> {
    // This endpoint is authoritative for explicitly shared plugins. Installed unlisted
    // plugins absent here are link-installed and belong in the separate unlisted bucket.
    let shared_plugin_ids = shared_plugins
        .iter()
        .map(|plugin| plugin.id.clone())
        .collect::<BTreeSet<_>>();
    let directly_shared_plugins = shared_plugins
        .into_iter()
        .filter_map(|plugin| match workspace_plugin_discoverability(&plugin) {
            Ok(
                RemotePluginShareDiscoverability::Private
                | RemotePluginShareDiscoverability::Unlisted,
            ) => Some(Ok(plugin)),
            Ok(RemotePluginShareDiscoverability::Listed) => None,
            Err(err) => Some(Err(err)),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let directly_shared = build_remote_marketplace(
        REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_DISPLAY_NAME,
        &directly_shared_plugins,
        workspace_installed,
        /*include_installed_only*/ false,
    )?;

    let unlisted_installed_plugins = workspace_installed
        .iter()
        .filter_map(|plugin| match workspace_plugin_discoverability(&plugin.plugin) {
            Ok(RemotePluginShareDiscoverability::Unlisted)
                if !shared_plugin_ids.contains(&plugin.plugin.id) =>
            {
                Some(Ok(plugin))
            }
            Ok(
                RemotePluginShareDiscoverability::Unlisted
                | RemotePluginShareDiscoverability::Listed
                | RemotePluginShareDiscoverability::Private,
            ) => None,
            Err(err) => Some(Err(err)),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let unlisted = build_remote_marketplace(
        REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_DISPLAY_NAME,
        &[],
        unlisted_installed_plugins,
        /*include_installed_only*/ true,
    )?;
    Ok(directly_shared.into_iter().chain(unlisted).collect())
}

pub(crate) async fn refresh_global_remote_plugin_catalog(
    codex_home: &Path,
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
) -> Result<(), RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let backoff = catalog_cache::OversizeBackoff::new(codex_home, config, auth);
    if backoff.active().await && backoff.matches(config, auth) {
        tracing::debug!(
            target: "codex_core_plugins::remote",
            "deferring automatic refresh of recently oversized global plugin catalog"
        );
        return Ok(());
    }
    let result = fetch_and_cache_global_remote_plugin_catalog(codex_home, config, Some(auth)).await;
    if matches!(result, Err(RemotePluginCatalogError::ListingTooLarge))
        && backoff.matches(config, auth)
    {
        backoff.record().await;
    }
    result
}

pub async fn fetch_and_cache_global_remote_plugin_catalog(
    codex_home: &Path,
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
) -> Result<(), RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let client = &config.http_clients;
    let plugins = fetch_directory_plugins_for_scope_with_client(
        client,
        config,
        auth,
        RemotePluginScope::Global,
    )
    .await?;
    catalog_cache::write_cached_global_directory_plugins(codex_home, config, auth, plugins).await;
    Ok(())
}

#[instrument(target = "codex_core_plugins::remote", level = "trace", skip_all)]
pub async fn fetch_recommended_plugins(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
) -> Result<RecommendedPluginsMode, RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let url = remote_plugin_service_url(config, &["ps", "plugins", "suggested"])?;
    let client = &config.http_clients;
    let request = authenticated_request(client.get(&url), auth)
        .timeout(RECOMMENDED_PLUGINS_TIMEOUT)
        .query(&[("scope", "GLOBAL")]);
    let response: RecommendedPluginsResponse = send_and_decode(request, &url).await?;
    Ok(recommended_plugins_mode(response))
}

fn recommended_plugins_mode(response: RecommendedPluginsResponse) -> RecommendedPluginsMode {
    if response.enabled != Some(true) {
        return RecommendedPluginsMode::Legacy;
    }

    let mut plugins = BTreeMap::new();
    for plugin in response.plugins {
        if !is_valid_remote_plugin_id(&plugin.id)
            || plugin.name.chars().count() > MAX_RECOMMENDED_PLUGIN_NAME_LEN
            || plugin
                .status
                .is_some_and(|status| status != RemotePluginStatus::Enabled)
            || plugin
                .installation_policy
                .is_some_and(|policy| policy != PluginInstallPolicy::Available)
        {
            continue;
        }
        let plugin_id = match PluginId::new(
            plugin.name.clone(),
            REMOTE_GLOBAL_MARKETPLACE_NAME.to_string(),
        ) {
            Ok(plugin_id) => plugin_id,
            Err(err) => {
                tracing::warn!(
                    target: "codex_core_plugins::remote",
                    plugin_name = plugin.name,
                    error = %err,
                    "ignoring invalid recommended plugin"
                );
                continue;
            }
        };
        let RecommendedPluginRelease {
            display_name,
            app_ids,
        } = plugin.release;
        let display_name = non_empty_string(Some(&display_name))
            .unwrap_or_else(|| plugin.name.clone())
            .chars()
            .take(MAX_RECOMMENDED_PLUGIN_DISPLAY_NAME_LEN)
            .collect();
        let mut seen_app_ids = HashSet::new();
        let app_connector_ids = app_ids
            .into_iter()
            .filter(|app_id| !app_id.is_empty() && seen_app_ids.insert(app_id.clone()))
            .collect();
        let config_id = plugin_id.as_key();
        plugins
            .entry(config_id.clone())
            .or_insert(RecommendedPlugin {
                config_id,
                remote_plugin_id: plugin.id,
                display_name,
                app_connector_ids,
            });
    }

    RecommendedPluginsMode::Endpoint {
        plugins: plugins
            .into_values()
            .take(MAX_RECOMMENDED_PLUGINS)
            .collect(),
    }
}


pub async fn observe_cached_global_remote_plugin_catalog(
    codex_home: &Path,
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
) -> Option<GlobalRemotePluginCatalogObservation> {
    let auth = ensure_chatgpt_auth(auth).ok()?;
    Some(catalog_cache::observe_cached_global_directory_plugins_async(codex_home, config, auth).await)
}

pub async fn cached_global_remote_discoverable_plugins(
    codex_home: &Path,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
) -> Vec<RemoteDiscoverablePlugin> {
    let mut plugins =
        catalog_cache::load_cached_global_directory_plugins_async(codex_home, config, auth)
            .await
            .unwrap_or_default();
    dedup_cached_directory_plugins(&mut plugins);
    plugins.into_iter()
        .filter_map(|plugin| match remote_discoverable_plugin_from_directory_item(&plugin) {
            Ok(plugin) => Some(plugin),
            Err(err) => {
                tracing::warn!(
                    target: "codex_core_plugins::remote",
                    error = %err, "ignoring cached remote plugin recommendation entry"
                );
                None
            }
        })
        .collect()
}

pub async fn fetch_openai_curated_remote_collection_marketplace(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
) -> Result<Option<RemoteMarketplace>, RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let client = &config.http_clients;
    let scope = RemotePluginScope::Global;
    let (directory_plugins, installed_plugins) = tokio::try_join!(
        fetch_directory_plugins_for_scope_with_optional_collection_with_client(
            client,
            config,
            auth,
            scope,
            Some(OPENAI_CURATED_REMOTE_COLLECTION_KEY),
        ),
        fetch_installed_plugins_for_scope_with_client(client, config, auth, scope),
    )?;

    build_remote_marketplace(
        REMOTE_GLOBAL_MARKETPLACE_NAME,
        REMOTE_GLOBAL_MARKETPLACE_DISPLAY_NAME,
        &directory_plugins,
        &installed_plugins,
        /*include_installed_only*/ false,
    )
}

fn dedup_cached_directory_plugins(plugins: &mut Vec<RemotePluginDirectoryItem>) {
    // Older cache files can predate overlap handling. Apply the same first-record policy.
    let mut seen = HashSet::new();
    plugins.retain(|plugin| seen.insert(plugin.id.clone()));
}

fn build_remote_marketplace<'a>(
    name: &str,
    display_name: &str,
    directory_plugins: &[RemotePluginDirectoryItem],
    installed_plugins: impl IntoIterator<Item = &'a RemotePluginInstalledItem>,
    include_installed_only: bool,
) -> Result<Option<RemoteMarketplace>, RemotePluginCatalogError> {
    let mut installed_plugins = installed_plugins
        .into_iter()
        .map(|plugin| (plugin.plugin.id.as_str(), plugin))
        .collect::<BTreeMap<_, _>>();
    let mut plugins = directory_plugins
        .iter()
        .map(|plugin| {
            let installed_plugin = installed_plugins.remove(plugin.id.as_str());
            build_remote_plugin_summary(plugin, installed_plugin)
        })
        .collect::<Result<Vec<_>, _>>()?;
    if include_installed_only {
        plugins.extend(
            installed_plugins
                .into_values()
                .map(|plugin| build_remote_plugin_summary(&plugin.plugin, Some(plugin)))
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    if plugins.is_empty() {
        return Ok(None);
    }

    Ok(Some(RemoteMarketplace {
        name: name.to_string(),
        display_name: display_name.to_string(),
        plugins,
    }))
}

pub(crate) async fn fetch_remote_installed_plugins(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
) -> Result<Vec<RemoteInstalledPlugin>, RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let client = &config.http_clients;
    fetch_remote_installed_plugins_with_client(client, config, auth).await
}

async fn fetch_remote_installed_plugins_with_client(
    client: &RouteAwareClientPool,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
) -> Result<Vec<RemoteInstalledPlugin>, RemotePluginCatalogError> {
    let global = async {
        let scope = RemotePluginScope::Global;
        let installed_plugins =
            fetch_installed_plugins_for_scope_with_client(client, config, auth, scope).await?;
        Ok::<_, RemotePluginCatalogError>((scope, installed_plugins))
    };
    let workspace = async {
        let scope = RemotePluginScope::Workspace;
        let installed_plugins =
            fetch_installed_plugins_for_scope_with_client(client, config, auth, scope).await?;
        Ok::<_, RemotePluginCatalogError>((scope, installed_plugins))
    };
    let user = async {
        let scope = RemotePluginScope::User;
        let installed_plugins =
            fetch_installed_plugins_for_scope_with_client(client, config, auth, scope).await?;
        Ok::<_, RemotePluginCatalogError>((scope, installed_plugins))
    };

    let (global, workspace, user) = tokio::try_join!(global, workspace, user)?;
    let mut installed_plugins = [global, workspace, user]
        .into_iter()
        .flat_map(|(_scope, plugins)| plugins)
        .map(|plugin| remote_installed_plugin_to_cache_entry(&plugin))
        .collect::<Result<Vec<_>, _>>()?;
    sort_remote_installed_plugins_by_marketplace(&mut installed_plugins);
    Ok(installed_plugins)
}

pub(super) fn sort_remote_installed_plugins_by_marketplace(plugins: &mut [RemoteInstalledPlugin]) {
    plugins.sort_by(|left, right| {
        left.marketplace_name
            .cmp(&right.marketplace_name)
            .then_with(|| left.id.cmp(&right.id))
    });
}

/// Read all installed-inventory scopes without treating one unavailable scope
/// as evidence that plugins from an unrelated scope are absent.
pub(crate) async fn fetch_remote_installed_plugins_partial(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
) -> Result<(Vec<RemoteInstalledPlugin>, Vec<RemoteMarketplaceLoadFailure>), RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let fetch = |scope| async move {
        fetch_installed_plugins_for_scope_with_client(&config.http_clients, config, auth, scope)
            .await?
            .iter()
            .map(remote_installed_plugin_to_cache_entry)
            .collect::<Result<Vec<_>, _>>()
    };
    let (global, workspace, user) = tokio::join!(
        fetch(RemotePluginScope::Global),
        fetch(RemotePluginScope::Workspace),
        fetch(RemotePluginScope::User),
    );
    let mut plugins = Vec::new();
    let mut failures = Vec::new();
    for (marketplace_names, result) in [
        (RemoteMarketplaceSource::Global.marketplace_names(), global),
        (
            &[
                REMOTE_WORKSPACE_MARKETPLACE_NAME,
                REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME,
                REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME,
                REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME,
            ],
            workspace,
        ),
        (RemoteMarketplaceSource::CreatedByMeRemote.marketplace_names(), user),
    ] {
        match result {
            Ok(scoped_plugins) => plugins.extend(scoped_plugins),
            Err(error) => failures.push(RemoteMarketplaceLoadFailure {
                marketplace_names,
                error: Arc::new(error),
            }),
        }
    }
    sort_remote_installed_plugins_by_marketplace(&mut plugins);
    Ok((plugins, failures))
}

pub fn group_remote_installed_plugins_by_marketplaces(
    plugins: &[RemoteInstalledPlugin],
    visible_marketplaces: &[&str],
) -> Vec<RemoteMarketplace> {
    let mut plugins_by_marketplace = BTreeMap::<String, Vec<RemotePluginSummary>>::new();

    for plugin in plugins {
        if !visible_marketplaces.contains(&plugin.marketplace_name.as_str()) {
            continue;
        }
        let Ok(plugin_id) = PluginId::new(plugin.name.clone(), plugin.marketplace_name.clone())
        else {
            continue;
        };
        let plugin_summary = RemotePluginSummary {
            id: plugin_id.as_key(),
            remote_plugin_id: plugin.id.clone(),
            version: plugin.version.clone(),
            local_version: None,
            name: plugin.name.clone(),
            share_context: None,
            installed: true,
            enabled: plugin.enabled,
            install_policy: plugin.install_policy,
            install_policy_source: plugin.install_policy_source,
            auth_policy: plugin.auth_policy,
            availability: plugin.availability,
            interface: plugin.interface.clone(),
            keywords: plugin.keywords.clone(),
        };
        plugins_by_marketplace
            .entry(plugin.marketplace_name.clone())
            .or_default()
            .push(plugin_summary);
    }

    REMOTE_INSTALLED_MARKETPLACE_DISPLAY_ORDER
        .into_iter()
        .filter_map(|(marketplace_name, display_name)| {
            let mut marketplace_plugins = plugins_by_marketplace.remove(marketplace_name)?;
            sort_remote_plugin_summaries_by_display_name(&mut marketplace_plugins);
            Some(RemoteMarketplace {
                name: marketplace_name.to_string(),
                display_name: display_name.to_string(),
                plugins: marketplace_plugins,
            })
        })
        .collect()
}

fn remote_discoverable_plugin_from_directory_item(
    plugin: &RemotePluginDirectoryItem,
) -> Result<RemoteDiscoverablePlugin, RemotePluginCatalogError> {
    let marketplace_name = remote_plugin_canonical_marketplace_name(plugin)?;
    let plugin_id =
        PluginId::new(plugin.name.clone(), marketplace_name.to_string()).map_err(|err| {
            RemotePluginCatalogError::UnexpectedResponse(format!(
                "invalid remote plugin config id for `{}` in `{marketplace_name}`: {err}",
                plugin.name
            ))
        })?;
    let display_name =
        non_empty_string(Some(&plugin.release.display_name)).unwrap_or_else(|| plugin.name.clone());
    let description = non_empty_string(plugin.release.interface.short_description.as_deref())
        .or_else(|| non_empty_string(Some(&plugin.release.description)));

    Ok(RemoteDiscoverablePlugin {
        config_id: plugin_id.as_key(),
        remote_plugin_id: plugin.id.clone(),
        name: display_name,
        description,
        has_skills: !plugin.release.skills.is_empty(),
        app_ids: plugin.release.app_ids.clone(),
        install_policy: plugin.installation_policy,
        availability: plugin.availability.into_protocol(),
    })
}
