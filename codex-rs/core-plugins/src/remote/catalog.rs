//! Listing remote marketplaces with their installed state.

use super::GlobalRemotePluginCatalogObservation;
use super::REMOTE_GLOBAL_MARKETPLACE_DISPLAY_NAME;
use super::REMOTE_GLOBAL_MARKETPLACE_NAME;
use super::REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_DISPLAY_NAME;
use super::REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME;
use super::REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_DISPLAY_NAME;
use super::REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME;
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
use super::build_remote_plugin_summary;
use super::catalog_cache;
use super::transport::ensure_chatgpt_auth;
use super::transport::fetch_directory_plugins_for_scope_with_client;
use super::transport::fetch_directory_plugins_for_scope_with_optional_collection_with_client;
use super::transport::fetch_installed_plugins_for_scope_with_client;
use super::transport::fetch_shared_workspace_plugins_with_client;
use super::workspace_plugin_discoverability;
use codex_login::CodexAuth;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use crate::remote::catalog_cache::dedup_cached_directory_plugins;

const OPENAI_CURATED_REMOTE_COLLECTION_KEY: &str = "vertical";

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
