//! Owns the account's inventory of installed remote plugins across all scopes.

use std::collections::BTreeMap;
use std::sync::Arc;

use codex_http_client::RouteAwareClientPool;
use codex_login::CodexAuth;
use codex_plugin::PluginId;

use crate::remote::REMOTE_GLOBAL_MARKETPLACE_NAME;
use crate::remote::REMOTE_WORKSPACE_MARKETPLACE_NAME;
use crate::remote::REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME;
use crate::remote::REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME;
use crate::remote::REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME;
use crate::remote::RemoteInstalledPlugin;
use crate::remote::RemoteMarketplace;
use crate::remote::RemoteMarketplaceLoadFailure;
use crate::remote::RemoteMarketplaceSource;
use crate::remote::RemotePluginCatalogError;
use crate::remote::RemotePluginInstalledItem;
use crate::remote::RemotePluginScope;
use crate::remote::RemotePluginServiceConfig;
use crate::remote::RemotePluginSummary;
use crate::remote::marketplace_names::REMOTE_INSTALLED_MARKETPLACE_DISPLAY_ORDER;
use crate::remote::remote_installed_plugin_to_cache_entry;
use crate::remote::sort_remote_plugin_summaries_by_display_name;
use crate::remote::transport::ensure_chatgpt_auth;
use crate::remote::transport::fetch_installed_plugins_for_scope_with_client;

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
        .filter_map(|plugin| readable_cache_entry(&plugin))
        .collect::<Vec<_>>();
    sort_remote_installed_plugins_by_marketplace(&mut installed_plugins);
    Ok(installed_plugins)
}

/// One malformed record is left out with a warning and does not hide the others.
pub(in crate::remote) fn readable_cache_entry(plugin: &RemotePluginInstalledItem) -> Option<RemoteInstalledPlugin> {
    remote_installed_plugin_to_cache_entry(plugin)
        .inspect_err(|error| {
            tracing::warn!(remote_plugin_id = %plugin.plugin.id, %error, "skipping a malformed installed plugin record");
        })
        .ok()
}

pub(in crate::remote) fn sort_remote_installed_plugins_by_marketplace(plugins: &mut [RemoteInstalledPlugin]) {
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
        let plugins =
            fetch_installed_plugins_for_scope_with_client(&config.http_clients, config, auth, scope)
                .await?;
        Ok::<_, RemotePluginCatalogError>(
            plugins.iter().filter_map(readable_cache_entry).collect::<Vec<_>>(),
        )
    };
    let (global, workspace, user) = tokio::join!(
        fetch(RemotePluginScope::Global),
        fetch(RemotePluginScope::Workspace),
        fetch(RemotePluginScope::User),
    );
    let mut plugins = Vec::new();
    let mut failures = Vec::new();
    for (marketplace_names, result) in [
        (&[REMOTE_GLOBAL_MARKETPLACE_NAME] as &'static [_], global),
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
) -> Vec<RemoteMarketplace> {
    let mut plugins_by_marketplace = BTreeMap::<String, Vec<RemotePluginSummary>>::new();

    for plugin in plugins {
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
            must_show_installation_interstitial: plugin.must_show_installation_interstitial,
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
