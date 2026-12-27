//! Owns the global remote plugin catalog kept on disk per account, and its refresh.

use super::REMOTE_PLUGIN_CACHE_LABEL;
use super::RemotePluginDirectoryItem;
use super::RemotePluginServiceConfig;
use codex_connectors::account_snapshot::AccountSnapshotKind;
use codex_connectors::account_snapshot::ChatgptAccountScope;
use codex_connectors::account_snapshot::SnapshotContents;
use codex_connectors::account_snapshot::SnapshotFileName;
use codex_connectors::account_snapshot::SnapshotReadError;
use codex_connectors::bounded_json;
use codex_login::CodexAuth;
use serde::Deserialize;
use serde::Serialize;
use std::path::Path;
use std::path::PathBuf;
use tracing::warn;
use crate::chatgpt_account_scope;
use crate::remote::RemoteDiscoverablePlugin;
use crate::remote::RemotePluginCatalogError;
use crate::remote::RemotePluginScope;
use crate::remote::catalog_cache;
use crate::remote::non_empty_string;
use crate::remote::remote_plugin_config_id;
use crate::remote::transport::ensure_chatgpt_auth;
use crate::remote::transport::fetch_directory_plugins_for_scope_with_client;
use std::collections::HashSet;

const CATALOG_SNAPSHOT: AccountSnapshotKind = AccountSnapshotKind {
    directory: "cache/remote_plugin_catalog",
    schema_version: 2,
    file_name: SnapshotFileName::Fnv64,
    label: REMOTE_PLUGIN_CACHE_LABEL,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RemotePluginCatalogDiskCache {
    schema_version: u8,
    plugins: Vec<RemotePluginDirectoryItem>,
}

impl SnapshotContents for RemotePluginCatalogDiskCache {
    fn schema_version(&self) -> u8 {
        self.schema_version
    }
}

/// One request's decoded observation, bound to the complete cache partition.
pub struct GlobalRemotePluginCatalogObservation {
    codex_home: PathBuf,
    key: ChatgptAccountScope,
    cache_hit: bool,
    plugins: Option<Vec<RemotePluginDirectoryItem>>,
}

impl GlobalRemotePluginCatalogObservation {
    /// Ignore the cached snapshot for this request only. Retain partition
    /// identity and the destination for a successful refreshed write.
    pub fn require_refresh(&mut self) {
        self.plugins = None;
        self.cache_hit = false;
    }

    pub fn is_cached_for(
        &self,
        codex_home: &Path,
        config: &RemotePluginServiceConfig,
        auth: Option<&CodexAuth>,
    ) -> bool {
        super::ensure_chatgpt_auth(auth).is_ok_and(|auth| {
            self.cache_hit && self.matches(codex_home, config, auth)
        })
    }

    pub(crate) fn matches(
        &self,
        codex_home: &Path,
        config: &RemotePluginServiceConfig,
        auth: &CodexAuth,
    ) -> bool {
        self.codex_home.as_path() == codex_home
            && self.key == chatgpt_account_scope(&config.chatgpt_base_url, Some(auth))
    }

    pub(super) fn take_plugins(&mut self) -> Option<Vec<RemotePluginDirectoryItem>> {
        self.plugins.take()
    }

    // A syntactically valid older snapshot can still be unusable for listing.
    // Only directory errors invalidate it, never errors in live installed data.
    pub(super) fn prepare_listing(&mut self) {
        if let Some(plugins) = &mut self.plugins {
            dedup_cached_directory_plugins(plugins);
            if plugins.iter().any(|plugin| super::plugin_summary::summary_id(plugin).is_err()) {
                self.require_refresh();
            }
        }
    }
}

pub(crate) async fn load_cached_global_directory_plugins_async(
    codex_home: &Path,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
) -> Option<Vec<RemotePluginDirectoryItem>> {
    let mut observed = observe_cached_global_directory_plugins_async(codex_home, config, auth).await;
    if observed.matches(codex_home, config, auth) {
        observed.take_plugins()
    } else {
        None
    }
}

pub(crate) async fn observe_cached_global_directory_plugins_async(
    codex_home: &Path,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
) -> GlobalRemotePluginCatalogObservation {
    let key = chatgpt_account_scope(&config.chatgpt_base_url, Some(auth));
    let cache_path = CATALOG_SNAPSHOT.path(codex_home, &key);
    let plugins = match tokio::task::spawn_blocking(move || {
        load_cached_global_directory_plugins_at_path(cache_path)
    })
    .await
    {
        Ok(plugins) => plugins,
        Err(err) => {
            warn!("failed to join remote plugin catalog cache read task: {err}");
            None
        }
    };
    GlobalRemotePluginCatalogObservation {
        codex_home: codex_home.to_path_buf(),
        key,
        cache_hit: plugins.is_some(),
        plugins,
    }
}

fn load_cached_global_directory_plugins_at_path(
    cache_path: PathBuf,
) -> Option<Vec<RemotePluginDirectoryItem>> {
    match CATALOG_SNAPSHOT.read::<RemotePluginCatalogDiskCache>(&cache_path) {
        Ok(cache) => cache.map(|cache| cache.plugins),
        Err(SnapshotReadError::Read(err)) => {
            warn!(
                cache_path = %cache_path.display(),
                "failed to read remote plugin catalog disk cache: {err}"
            );
            None
        }
        Err(SnapshotReadError::Parse(err)) => {
            warn!(
                cache_path = %cache_path.display(),
                "failed to parse remote plugin catalog disk cache: {err}"
            );
            None
        }
    }
}

pub(crate) async fn write_cached_global_directory_plugins(
    codex_home: &Path,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    plugins: Vec<RemotePluginDirectoryItem>,
) {
    let cache_path = CATALOG_SNAPSHOT.path(
        codex_home,
        &chatgpt_account_scope(&config.chatgpt_base_url, Some(auth)),
    );
    match tokio::task::spawn_blocking(move || {
        CATALOG_SNAPSHOT.write(
            &cache_path,
            &RemotePluginCatalogDiskCache {
                schema_version: CATALOG_SNAPSHOT.schema_version,
                plugins,
            },
        )
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => warn!("failed to write remote plugin catalog disk cache: {err}"),
        Err(err) => warn!("failed to join remote plugin catalog cache write task: {err}"),
    }
}

// Only automatic refreshes consult this marker. It contains no catalog data
// and shares the positive cache's home, service and account partition.
pub(super) struct OversizeBackoff {
    key: ChatgptAccountScope,
    path: PathBuf,
}

impl OversizeBackoff {
    pub(super) fn new(codex_home: &Path, config: &RemotePluginServiceConfig, auth: &CodexAuth) -> Self {
        let key = chatgpt_account_scope(&config.chatgpt_base_url, Some(auth));
        let path = CATALOG_SNAPSHOT.path(codex_home, &key).with_extension(format!(
            "v{}.{}.oversize",
            CATALOG_SNAPSHOT.schema_version,
            super::MAX_REMOTE_PLUGIN_LIST_BYTES
        ));
        Self { key, path }
    }

    pub(super) fn matches(&self, config: &RemotePluginServiceConfig, auth: &CodexAuth) -> bool {
        self.key == chatgpt_account_scope(&config.chatgpt_base_url, Some(auth))
    }

    pub(super) async fn active(&self) -> bool {
        // Missing/unreadable markers and future timestamps never block a fetch.
        tokio::fs::symlink_metadata(&self.path)
            .await
            .ok()
            .filter(|meta| meta.is_file() && meta.len() == 4)
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.elapsed().ok())
            .is_some_and(|age| age < std::time::Duration::from_secs(15 * 60))
    }

    pub(super) async fn record(self) {
        // The existing atomic writer serializes () as the four bytes "null".
        match tokio::task::spawn_blocking(move || {
            bounded_json::write(&self.path, REMOTE_PLUGIN_CACHE_LABEL, &(), /*pretty*/ false)
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => warn!("failed to record oversized catalog: {err}"),
            Err(err) => warn!("failed to join oversized catalog write: {err}"),
        }
    }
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
    for plugin in &plugins {
        super::plugin_summary::summary_id(plugin)?;
    }
    catalog_cache::write_cached_global_directory_plugins(codex_home, config, auth, plugins).await;
    Ok(())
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

pub(super) fn dedup_cached_directory_plugins(plugins: &mut Vec<RemotePluginDirectoryItem>) {
    // Older cache files can predate overlap handling. Apply the same first-record policy.
    let mut seen = HashSet::new();
    plugins.retain(|plugin| seen.insert(plugin.id.clone()));
}

fn remote_discoverable_plugin_from_directory_item(
    plugin: &RemotePluginDirectoryItem,
) -> Result<RemoteDiscoverablePlugin, RemotePluginCatalogError> {
    let plugin_id = remote_plugin_config_id(plugin)?;
    let display_name =
        non_empty_string(Some(&plugin.release.display_name)).unwrap_or_else(|| plugin.name.clone());
    let description = non_empty_string(plugin.release.interface.short_description.as_deref())
        .or_else(|| non_empty_string(Some(&plugin.release.description)));

    Ok(RemoteDiscoverablePlugin {
        config_id: plugin_id.as_key(),
        remote_plugin_id: plugin.id.clone(),
        name: display_name,
        description,
        app_ids: plugin.release.app_ids.clone(),
        install_policy: plugin.installation_policy,
        availability: plugin.availability.into_protocol(),
    })
}
