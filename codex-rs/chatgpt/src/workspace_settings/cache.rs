use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
use std::sync::Weak;
use std::time::Duration;
use std::time::Instant;

use codex_core::config::Config;
use codex_login::CodexAuth;

use super::fetch_codex_plugins_enabled;

const WORKSPACE_SETTINGS_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_ACTIVE_REFRESH_KEYS: usize = 128;
const MAX_CACHED_SETTINGS_KEYS: usize = 128;

#[derive(Debug, Default)]
pub struct WorkspaceSettingsCache {
    entries: RwLock<HashMap<WorkspaceSettingsCacheKey, CachedWorkspaceSettings>>,
    /// Only active callers own refresh outcomes. A different key cannot erase
    /// the outcome shared by existing waiters; later calls can retry failures.
    refreshes: Mutex<HashMap<WorkspaceSettingsCacheKey, Weak<WorkspaceRefresh>>>,
}

type WorkspaceRefresh = tokio::sync::Mutex<Option<Result<bool, String>>>;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct WorkspaceSettingsCacheKey {
    chatgpt_base_url: String,
    account_id: String,
}

#[derive(Clone, Debug)]
struct CachedWorkspaceSettings {
    expires_at: Instant,
    codex_plugins_enabled: bool,
}

impl WorkspaceSettingsCache {
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Single-flight refresh: waiters reuse one outcome instead of each paying the timeout"
    )]
    pub(super) async fn codex_plugins_enabled(
        &self,
        config: &Config,
        auth: &CodexAuth,
        account_id: &str,
    ) -> anyhow::Result<bool> {
        let cache_key = WorkspaceSettingsCacheKey {
            chatgpt_base_url: config.chatgpt_base_url.clone(),
            account_id: account_id.to_owned(),
        };
        if let Some(enabled) = self.get_codex_plugins_enabled(&cache_key) {
            return Ok(enabled);
        }

        let Some(shared_refresh) = self.active_refresh(&cache_key) else {
            return fetch_codex_plugins_enabled(config, auth, account_id).await;
        };
        let mut refresh = shared_refresh.lock().await;
        if let Some(enabled) = self.get_codex_plugins_enabled(&cache_key) {
            return Ok(enabled);
        }
        if let Some(result) = refresh.as_ref() {
            return result.clone().map_err(anyhow::Error::msg);
        }

        let result = fetch_codex_plugins_enabled(config, auth, account_id).await;
        if let Ok(enabled) = &result {
            self.set_codex_plugins_enabled(cache_key, *enabled);
        }
        *refresh = Some(result.as_ref().map(|value| *value).map_err(|error| format!("{error:#}")));
        result
    }

    fn active_refresh(&self, key: &WorkspaceSettingsCacheKey) -> Option<Arc<WorkspaceRefresh>> {
        let mut refreshes = self.refreshes.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        refreshes.retain(|_, refresh| refresh.strong_count() != 0);
        if let Some(refresh) = refreshes.get(key).and_then(Weak::upgrade) {
            return Some(refresh);
        }
        if refreshes.len() >= MAX_ACTIVE_REFRESH_KEYS {
            return None;
        }
        let refresh = Arc::new(tokio::sync::Mutex::new(None));
        refreshes.insert(key.clone(), Arc::downgrade(&refresh));
        Some(refresh)
    }

    fn get_codex_plugins_enabled(&self, key: &WorkspaceSettingsCacheKey) -> Option<bool> {
        let entries = self.entries.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let cached = entries.get(key)?;
        (Instant::now() < cached.expires_at).then_some(cached.codex_plugins_enabled)
    }

    fn set_codex_plugins_enabled(&self, key: WorkspaceSettingsCacheKey, enabled: bool) {
        let mut entries = self.entries.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        entries.retain(|_, entry| entry.expires_at > now);
        if !entries.contains_key(&key) && entries.len() >= MAX_CACHED_SETTINGS_KEYS
            && let Some(oldest) = entries.iter().min_by_key(|(_, entry)| entry.expires_at)
                .map(|(key, _)| key.clone())
        {
            entries.remove(&oldest);
        }
        entries.insert(
            key,
            CachedWorkspaceSettings {
                expires_at: now + WORKSPACE_SETTINGS_CACHE_TTL,
                codex_plugins_enabled: enabled,
            },
        );
    }
}
