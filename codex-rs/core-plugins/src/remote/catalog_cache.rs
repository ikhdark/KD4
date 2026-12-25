use super::RemotePluginDirectoryItem;
use super::RemotePluginServiceConfig;
use codex_login::CodexAuth;
use serde::Deserialize;
use serde::Serialize;
use std::path::Path;
use std::path::PathBuf;
use tracing::warn;
use crate::remote::RemoteDiscoverablePlugin;
use crate::remote::RemotePluginCatalogError;
use crate::remote::RemotePluginScope;
use crate::remote::catalog_cache;
use crate::remote::non_empty_string;
use crate::remote::remote_plugin_config_id;
use crate::remote::transport::ensure_chatgpt_auth;
use crate::remote::transport::fetch_directory_plugins_for_scope_with_client;
use std::collections::HashSet;

const REMOTE_PLUGIN_CATALOG_DISK_CACHE_SCHEMA_VERSION: u8 = 2;
const REMOTE_PLUGIN_CATALOG_DISK_CACHE_DIR: &str = "cache/remote_plugin_catalog";

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct RemotePluginCatalogCacheKey {
    chatgpt_base_url: String,
    account_id: Option<String>,
    chatgpt_user_id: Option<String>,
    is_workspace_account: bool,
}

impl RemotePluginCatalogCacheKey {
    fn global(config: &RemotePluginServiceConfig, auth: &CodexAuth) -> Self {
        Self {
            chatgpt_base_url: config.chatgpt_base_url.clone(),
            account_id: auth.get_account_id(),
            chatgpt_user_id: auth.get_chatgpt_user_id(),
            is_workspace_account: auth.is_workspace_account(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RemotePluginCatalogDiskCache {
    schema_version: u8,
    plugins: Vec<RemotePluginDirectoryItem>,
}

/// One request's decoded observation, bound to the complete cache partition.
pub struct GlobalRemotePluginCatalogObservation {
    codex_home: PathBuf,
    key: RemotePluginCatalogCacheKey,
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
            && self.key == RemotePluginCatalogCacheKey::global(config, auth)
    }

    pub(super) fn take_plugins(&mut self) -> Option<Vec<RemotePluginDirectoryItem>> {
        self.plugins.take()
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
    let key = RemotePluginCatalogCacheKey::global(config, auth);
    let cache_path = cache_path(codex_home, &key);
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
    let bytes = match super::cache_io::read(&cache_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            warn!(
                cache_path = %cache_path.display(),
                "failed to read remote plugin catalog disk cache: {err}"
            );
            return None;
        }
    };
    let cache: RemotePluginCatalogDiskCache = match serde_json::from_slice(&bytes) {
        Ok(cache) => cache,
        Err(err) => {
            warn!(
                cache_path = %cache_path.display(),
                "failed to parse remote plugin catalog disk cache: {err}"
            );
            return None;
        }
    };
    if cache.schema_version != REMOTE_PLUGIN_CATALOG_DISK_CACHE_SCHEMA_VERSION {
        return None;
    }

    Some(cache.plugins)
}

pub(crate) async fn write_cached_global_directory_plugins(
    codex_home: &Path,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    plugins: Vec<RemotePluginDirectoryItem>,
) {
    let cache_path = cache_path(
        codex_home,
        &RemotePluginCatalogCacheKey::global(config, auth),
    );
    match tokio::task::spawn_blocking(move || {
        super::cache_io::write(
            &cache_path,
            &RemotePluginCatalogDiskCache {
                schema_version: REMOTE_PLUGIN_CATALOG_DISK_CACHE_SCHEMA_VERSION,
                plugins,
            },
            /*pretty*/ false,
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
    key: RemotePluginCatalogCacheKey,
    path: PathBuf,
}

impl OversizeBackoff {
    pub(super) fn new(codex_home: &Path, config: &RemotePluginServiceConfig, auth: &CodexAuth) -> Self {
        let key = RemotePluginCatalogCacheKey::global(config, auth);
        let path = cache_path(codex_home, &key).with_extension(format!(
            "v{REMOTE_PLUGIN_CATALOG_DISK_CACHE_SCHEMA_VERSION}.{}.oversize",
            super::MAX_REMOTE_PLUGIN_LIST_BYTES
        ));
        Self { key, path }
    }

    pub(super) fn matches(&self, config: &RemotePluginServiceConfig, auth: &CodexAuth) -> bool {
        self.key == RemotePluginCatalogCacheKey::global(config, auth)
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
        match tokio::task::spawn_blocking(move || super::cache_io::write(&self.path, &(), false)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => warn!("failed to record oversized catalog: {err}"),
            Err(err) => warn!("failed to join oversized catalog write: {err}"),
        }
    }
}

fn cache_path(codex_home: &Path, cache_key: &RemotePluginCatalogCacheKey) -> PathBuf {
    let cache_key_json = serde_json::to_vec(cache_key).unwrap_or_default();
    let mut cache_key_hash = 0xcbf29ce484222325_u64;
    for byte in cache_key_json {
        cache_key_hash ^= u64::from(byte);
        cache_key_hash = cache_key_hash.wrapping_mul(0x100000001b3);
    }
    codex_home
        .join(REMOTE_PLUGIN_CATALOG_DISK_CACHE_DIR)
        .join(format!("{cache_key_hash:016x}.json"))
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
