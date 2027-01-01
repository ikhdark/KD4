use super::ConfigManager;
use super::policy_generation::repeat_if_overtaken;
use codex_config::json_to_toml;
use codex_core::config::Config;
use codex_core::config::ConfigOverrides;
use codex_core::config::PermissionProfileSnapshot;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::Weak;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use toml::Value as TomlValue;
use tracing::instrument;

/// Coalesce the clusters of identical config reads made by one app-server RPC
/// without turning the manager into a long-lived authority over config files.
const CONFIG_LOAD_CACHE_TTL: Duration = Duration::from_millis(250);
const CONFIG_LOAD_CACHE_ENTRIES: usize = 8;

#[derive(Debug, Clone, PartialEq)]
struct ConfigLoadCacheKey {
    cli_count: usize,
    cli_overrides: Vec<(String, TomlValue)>,
    typesafe_overrides: String,
    persisted_permission_profile: Option<PermissionProfileSnapshot>,
    fallback_cwd: Option<PathBuf>,
    ignore_project_config: bool,
}

#[derive(Debug, Clone)]
struct ConfigLoadCacheEntry {
    key: Arc<ConfigLoadCacheKey>,
    generation: u64,
    loaded_at: Instant,
    config: Arc<Config>,
}

impl ConfigLoadCacheEntry {
    fn is_current(&self, generation: u64) -> bool {
        self.generation == generation && self.loaded_at.elapsed() <= CONFIG_LOAD_CACHE_TTL
    }
}

#[derive(Default)]
pub(super) struct ConfigLoadCache {
    ready: VecDeque<ConfigLoadCacheEntry>,
    // Track every admitted key. Weak entries do not extend a flight's lifetime,
    // and distinct keys already load concurrently.
    flights: Vec<(Arc<ConfigLoadCacheKey>, u64, Weak<ConfigLoadFlight>)>,
}

impl ConfigLoadCache {
    fn ready_config(&self, key: &ConfigLoadCacheKey, generation: u64) -> Option<Arc<Config>> {
        self.ready.iter().find_map(|entry| {
            (entry.key.as_ref() == key && entry.is_current(generation))
                .then(|| Arc::clone(&entry.config))
        })
    }
}

enum ConfigLoadLookup {
    Ready(Arc<Config>),
    InFlight(Arc<ConfigLoadFlight>),
}

struct ConfigLoadFlight {
    // A canceled builder drops the guard without a result, and a joined caller
    // can take over. The build is never detached from its callers.
    result: tokio::sync::Mutex<Option<Result<Arc<Config>, SharedConfigLoadError>>>,
    cache: Weak<RwLock<ConfigLoadCache>>,
}

impl ConfigLoadFlight {
    // Completed flights are unregistered before delivering their result. Only
    // joined callers retain it, so subsequent independent calls can retry.
    fn retire(&self, ready: Option<ConfigLoadCacheEntry>) {
        let Some(cache) = self.cache.upgrade() else {
            return;
        };
        let mut cache = cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.flights.retain(|(_, _, flight)| !std::ptr::eq(flight.as_ptr(), self));
        if let Some(ready) = ready {
            cache.ready.retain(|entry| {
                entry.is_current(ready.generation) && entry.key != ready.key
            });
            cache.ready.push_back(ready);
            while cache.ready.len() > CONFIG_LOAD_CACHE_ENTRIES {
                cache.ready.pop_front();
            }
        }
    }
}

impl Drop for ConfigLoadFlight {
    fn drop(&mut self) {
        if self.result.get_mut().is_none() {
            self.retire(None);
        }
    }
}

#[derive(Debug, Clone)]
struct SharedConfigLoadError(Arc<std::io::Error>);

impl SharedConfigLoadError {
    fn to_io_error(&self) -> std::io::Error {
        if let Some(code) = self.0.raw_os_error() {
            std::io::Error::from_raw_os_error(code)
        } else if self.0.get_ref().is_none() {
            std::io::Error::from(self.0.kind())
        } else {
            std::io::Error::new(self.0.kind(), self.clone())
        }
    }
}

impl std::fmt::Display for SharedConfigLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for SharedConfigLoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // RPC error mapping follows the source chain to find managed-policy
        // errors; do not flatten the original into a display string.
        self.0
            .get_ref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

#[derive(Default)]
struct OverridePathNode {
    children: BTreeMap<String, OverridePathNode>,
    terminal: Option<usize>,
    first: Option<usize>,
}

impl OverridePathNode {
    fn insert(&mut self, path: &[String], index: usize) -> Option<usize> {
        if let Some(previous) = self.terminal {
            return Some(previous);
        }
        if path.is_empty() {
            if let Some(previous) = self.first {
                return Some(previous);
            }
            self.terminal = Some(index);
        } else if let Some(previous) = self
            .children
            .entry(path[0].clone())
            .or_default()
            .insert(&path[1..], index)
        {
            return Some(previous);
        }
        self.first.get_or_insert(index);
        None
    }
}

impl ConfigManager {
    pub(super) async fn load_with_cli_overrides_inner(
        &self,
        cli_overrides: &[(String, TomlValue)],
        request_overrides: Option<HashMap<String, serde_json::Value>>,
        typesafe_overrides: ConfigOverrides,
        fallback_cwd: Option<PathBuf>,
        ignore_project_config: bool,
        persisted_permission_profile: Option<PermissionProfileSnapshot>,
    ) -> std::io::Result<Config> {
        repeat_if_overtaken(|| {
            self.load_with_cli_overrides_once(
                cli_overrides,
                request_overrides.clone(),
                typesafe_overrides.clone(),
                fallback_cwd.clone(),
                ignore_project_config,
                persisted_permission_profile.clone(),
            )
        })
        .await
    }

    // Preserve the original manager trace target for subscriber filters.
    #[instrument(target = "codex_app_server_config::config_manager", level = "trace", skip_all)]
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Single-flight gate: equal concurrent loads share the first completed build result"
    )]
    async fn load_with_cli_overrides_once(
        &self,
        cli_overrides: &[(String, TomlValue)],
        request_overrides: Option<HashMap<String, serde_json::Value>>,
        mut typesafe_overrides: ConfigOverrides,
        fallback_cwd: Option<PathBuf>,
        ignore_project_config: bool,
        persisted_permission_profile: Option<PermissionProfileSnapshot>,
    ) -> std::io::Result<Config> {
        let mut request_overrides = request_overrides.unwrap_or_default();
        // RPC maps have no last-write order, unlike the ordered CLI flags below.
        // Compare parsed paths so quoted dots are literal, and equivalent
        // spellings cannot bypass the ambiguity check.
        let mut keys = request_overrides
            .keys()
            .map(|key| Ok((key, codex_config::parse_override_key(key)?)))
            .collect::<std::io::Result<Vec<_>>>()?;
        keys.sort_by_key(|(key, _)| *key);
        let mut paths = OverridePathNode::default();
        for (index, (key, path)) in keys.iter().enumerate() {
            if let Some(previous) = paths.insert(path, index) {
                let ancestor = keys[previous].0;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "ambiguous configuration overrides `{ancestor}` and `{key}`: use a single nested value or non-overlapping dotted paths"
                    ),
                ));
            }
        }
        let reserved_key = keys.iter().find_map(|(key, path)| {
            (path.as_slice() == ["bypass_hook_trust"]).then(|| (*key).clone())
        });
        let request_feature_paths = keys.into_iter().map(|(_, path)| path)
            .filter(|path| path.first().is_some_and(|key| key == "features"))
            .collect::<Vec<_>>();
        if let Some(value) = reserved_key.and_then(|key| request_overrides.remove(&key)) {
            typesafe_overrides.bypass_hook_trust = Some(value.as_bool().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "`bypass_hook_trust` override must be a boolean",
                )
            })?);
        }
        let mut merged_cli_overrides = cli_overrides.to_vec();
        let mut overrides = request_overrides.into_iter().collect::<Vec<_>>();
        overrides.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        for (key, value) in overrides {
            let value = json_to_toml(value).map_err(|err| {
                std::io::Error::new(
                    err.kind(),
                    format!("invalid configuration override {key:?}: {err}"),
                )
            })?;
            merged_cli_overrides.push((key, value));
        }

        let cache_key = ConfigLoadCacheKey {
            cli_count: cli_overrides.len(),
            cli_overrides: merged_cli_overrides.clone(),
            typesafe_overrides: format!("{typesafe_overrides:?}"),
            persisted_permission_profile: persisted_permission_profile.clone(),
            fallback_cwd: fallback_cwd.clone(),
            ignore_project_config,
        };
        let generation = self.policy_generation();
        if let Some(config) = self.cached_config(&cache_key, generation) {
            let config = Config::clone(&config);
            return self.with_current_policy(generation, || config);
        }

        let cache_key = Arc::new(cache_key);
        let lookup = self.with_current_policy(generation, || {
            let mut cache = self
                .load_cache
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Recheck under the registration lock: a successful build may have
            // published and retired after the fast path missed.
            if let Some(config) = cache.ready_config(&cache_key, generation) {
                return ConfigLoadLookup::Ready(config);
            }
            if let Some(flight) = cache.flights.iter().find_map(|(key, entry_generation, flight)| {
                (key == &cache_key && *entry_generation == generation)
                    .then(|| flight.upgrade())
                    .flatten()
            }) {
                return ConfigLoadLookup::InFlight(flight);
            }

            let flight = Arc::new(ConfigLoadFlight {
                result: tokio::sync::Mutex::new(None),
                cache: Arc::downgrade(&self.load_cache),
            });
            cache.flights.push((Arc::clone(&cache_key), generation, Arc::downgrade(&flight)));
            ConfigLoadLookup::InFlight(flight)
        })?;
        let flight = match lookup {
            ConfigLoadLookup::Ready(config) => return Ok(Config::clone(&config)),
            ConfigLoadLookup::InFlight(flight) => flight,
        };
        let mut result = flight.result.lock().await;
        if let Some(completed) = result.as_ref() {
            let completed = self.with_current_policy(generation, || completed.clone())?;
            drop(result);
            return completed
                .map(|config| Config::clone(&config))
                .map_err(|err| err.to_io_error());
        }
        self.validate_policy_generation(generation)?;

        let builder = self
            .config_builder(merged_cli_overrides, fallback_cwd, ignore_project_config)
            .harness_overrides(typesafe_overrides);
        let builder = match persisted_permission_profile {
            Some(snapshot) => builder.persisted_permission_profile(snapshot),
            None => builder,
        };
        let mut config = match builder.build().await {
            Ok(config) => config,
            Err(err) => {
                let err = SharedConfigLoadError(Arc::new(err));
                let returned = err.to_io_error();
                *result = Some(Err(err));
                flight.retire(None);
                return Err(returned);
            }
        };
        if !request_feature_paths.is_empty() {
            Arc::make_mut(&mut config.config_layer_stack)
                .record_request_feature_overrides(request_feature_paths);
        }
        self.apply_runtime_overrides(&mut config);
        self.with_current_policy(generation, || {
            let config = Arc::new(config);
            *result = Some(Ok(Arc::clone(&config)));
            flight.retire(Some(ConfigLoadCacheEntry {
                key: cache_key,
                generation,
                loaded_at: Instant::now(),
                config: Arc::clone(&config),
            }));
            config
        })
        .map(|config| Config::clone(&config))
    }

    fn cached_config(&self, key: &ConfigLoadCacheKey, generation: u64) -> Option<Arc<Config>> {
        self.load_cache.read().ok()?.ready_config(key, generation)
    }

    #[track_caller]
    pub fn invalidate_load_cache(&self) {
        let _policy = self.cloud_config_bundle.write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.invalidate_load_cache_locked("explicit_policy_invalidation");
    }

    /// Drops the coalesced config reads without advancing the policy generation.
    ///
    /// For background plugin refreshes only. A `Config` never embeds plugin
    /// state (plugins resolve at use time through the plugins manager), so such
    /// an event changes nothing that thread/start, resume, fork, config writes
    /// or auth transitions admitted against. Advancing the generation would make
    /// any of them roll back and retry. Anything that can change policy inputs
    /// must use [`Self::invalidate_load_cache`] instead.
    pub fn discard_cached_loads(&self) {
        // Policy -> cache is the lock order; this takes the cache lock alone.
        self.load_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ready
            .clear();
    }

    // Caller holds the policy publication write lock. Match the reader's
    // policy -> cache lock order, publishing the generation with its cleanup.
    #[track_caller]
    pub(super) fn invalidate_load_cache_locked(&self, reason: &'static str) {
        let mut cache = self.load_cache.write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = self.load_generation.fetch_add(1, Ordering::AcqRel);
        cache.ready.clear();
        cache.flights.clear();
        drop(cache);
        if codex_protocol::timing::observations::enabled() {
            let location = std::panic::Location::caller();
            let caller = location.file().rsplit(['/', '\\']).next().unwrap_or("unknown");
            let _ = codex_protocol::timing::observations::record(
                "app_server_config_generation_published", "", "", "",
                serde_json::json!({
                    "reason": reason,
                    "previous_generation": previous,
                    "generation": previous.wrapping_add(1),
                    "source_file": caller,
                    "source_line": location.line(),
                }),
            );
        }
    }
}
