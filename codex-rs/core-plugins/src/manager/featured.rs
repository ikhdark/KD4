//! Owns the cached list of featured plugin ids.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use codex_login::CodexAuth;
use tokio::sync::OnceCell;

use crate::manager::PluginsConfigInput;
use crate::manager::PluginsManager;
use crate::manager::remote_plugin_service_config;
use crate::remote_legacy::RemotePluginFetchError;

const FEATURED_PLUGIN_IDS_CACHE_TTL: std::time::Duration =
    std::time::Duration::from_secs(60 * 60 * 3);

#[derive(Clone, Hash, PartialEq, Eq)]
pub(in crate::manager) struct FeaturedPluginIdsCacheKey {
    chatgpt_base_url: String,
    account_id: Option<String>,
    chatgpt_user_id: Option<String>,
    is_workspace_account: bool,
}

#[derive(Clone)]
pub(in crate::manager) struct CachedFeaturedPluginIds {
    key: FeaturedPluginIdsCacheKey,
    expires_at: Instant,
    featured_plugin_ids: Vec<String>,
}

fn featured_plugin_ids_cache_key(
    config: &PluginsConfigInput,
    auth: Option<&CodexAuth>,
) -> FeaturedPluginIdsCacheKey {
    FeaturedPluginIdsCacheKey {
        chatgpt_base_url: config.chatgpt_base_url.clone(),
        account_id: auth.and_then(CodexAuth::get_account_id),
        chatgpt_user_id: auth.and_then(CodexAuth::get_chatgpt_user_id),
        is_workspace_account: auth.is_some_and(CodexAuth::is_workspace_account),
    }
}

pub(in crate::manager) type FeaturedPluginIdsRefresh = OnceCell<Result<Vec<String>, Arc<RemotePluginFetchError>>>;

impl PluginsManager {
    pub(in crate::manager) fn clear_featured_plugin_ids_cache(&self) {
        let mut featured_plugin_ids_cache = match self.featured_plugin_ids_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        self.featured_plugin_ids_cache_generation.fetch_add(1, Ordering::AcqRel);
        *featured_plugin_ids_cache = None;
    }

    fn cached_featured_plugin_ids(
        &self,
        cache_key: &FeaturedPluginIdsCacheKey,
    ) -> Option<Vec<String>> {
        {
            let cache = match self.featured_plugin_ids_cache.read() {
                Ok(cache) => cache,
                Err(err) => err.into_inner(),
            };
            let now = Instant::now();
            if let Some(cached) = cache.as_ref()
                && now < cached.expires_at
                && cached.key == *cache_key
            {
                return Some(cached.featured_plugin_ids.clone());
            }
        }

        let mut cache = match self.featured_plugin_ids_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        let now = Instant::now();
        if cache
            .as_ref()
            .is_some_and(|cached| now >= cached.expires_at || cached.key != *cache_key)
        {
            *cache = None;
        }
        None
    }

    fn write_featured_plugin_ids_cache(
        &self,
        cache_key: FeaturedPluginIdsCacheKey,
        featured_plugin_ids: &[String],
        generation: u64,
    ) {
        let mut cache = match self.featured_plugin_ids_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if self.featured_plugin_ids_cache_generation.load(Ordering::Acquire) != generation {
            return;
        }
        *cache = Some(CachedFeaturedPluginIds {
            key: cache_key,
            expires_at: Instant::now() + FEATURED_PLUGIN_IDS_CACHE_TTL,
            featured_plugin_ids: featured_plugin_ids.to_vec(),
        });
    }

    pub async fn featured_plugin_ids_for_config(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
    ) -> Result<Vec<String>, RemotePluginFetchError> {
        let generation = self.featured_plugin_ids_cache_generation.load(Ordering::Acquire);
        let cache_key = featured_plugin_ids_cache_key(config, auth);
        if let Some(featured_plugin_ids) = self.cached_featured_plugin_ids(&cache_key) {
            return Ok(featured_plugin_ids);
        }

        let refresh = {
            let mut refreshes = self.featured_plugin_ids_refreshes.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            refreshes.retain(|_, refresh| refresh.strong_count() != 0);
            let entry = refreshes.entry((cache_key.clone(), generation)).or_default();
            if let Some(refresh) = entry.upgrade() {
                refresh
            } else {
                let refresh = Arc::new(OnceCell::new());
                *entry = Arc::downgrade(&refresh);
                refresh
            }
        };
        let result = refresh.get_or_init(|| async {
            if let Some(ids) = self.cached_featured_plugin_ids(&cache_key) {
                return Ok(ids);
            }
            match crate::remote_legacy::fetch_remote_featured_plugin_ids(
                &remote_plugin_service_config(config),
                auth,
                self.restriction_product,
            ).await {
                Ok(ids) => {
                    self.write_featured_plugin_ids_cache(cache_key, &ids, generation);
                    Ok(ids)
                }
                Err(error) => Err(Arc::new(error)),
            }
        }).await.clone();
        drop(refresh);
        // Share errors only among overlapping callers. A later miss can retry.
        result.map_err(|error| Arc::try_unwrap(error).unwrap_or_else(RemotePluginFetchError::Shared))
    }
}
