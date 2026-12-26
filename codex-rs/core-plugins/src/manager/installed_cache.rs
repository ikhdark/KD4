use super::PluginsConfigInput;
use super::PluginsManager;
use super::remote_plugin_service_config;
use crate::loader::remote_installed_plugin_seed_to_config;
use crate::loader::ProjectedPlugins;
use crate::loader::project_remote_installed_plugins;
use crate::remote::RemoteInstalledPlugin;
use crate::remote::RemoteInstalledPluginSeedEntry;
use crate::remote::RemotePluginCatalogError;
use crate::remote::RemotePluginServiceConfig;
use codex_login::CodexAuth;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tracing::warn;

/// Stands in for remote installed state until this process accepts an `/installed`
/// observation, so plugin loads that run before the startup fetch answers see the
/// startup account's last accepted set instead of none.
///
/// Armed once at plugin startup and read from disk on first use. An accepted
/// observation or a clear retires it; an account change also outdates its generation.
#[derive(Clone, Default)]
pub(super) enum RemoteInstalledPluginsSeed {
    #[default]
    Inactive,
    Pending {
        generation: u64,
        path: PathBuf,
    },
    Loaded {
        generation: u64,
        plugins: Arc<[RemoteInstalledPluginSeedEntry]>,
    },
}

fn failed_remote_projection(
    source: &'static str,
    error: tokio::task::JoinError,
) -> ProjectedPlugins {
    warn!(
        target: "codex_core_plugins::manager",
        source,
        %error,
        "remote installed plugin projection task failed"
    );
    let mut projection = ProjectedPlugins::default();
    projection.retryable_failure = true;
    projection
}

#[derive(Default)]
pub(super) struct PersistedInstalledSeed {
    ticket: u64,
    payload: Option<(PathBuf, Vec<RemoteInstalledPluginSeedEntry>)>,
}

impl PluginsManager {
    pub(super) async fn remote_installed_plugin_configs(&self) -> ProjectedPlugins {
        loop {
            let plugins = self
                .remote_installed_plugins_cache
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let plugins = match plugins {
                // No observation accepted yet: the startup seed, if any, stands in.
                None => match self.remote_installed_plugin_seed_configs().await {
                    Some(configs) => return configs,
                    None => continue,
                },
                Some(plugins) if plugins.is_empty() => return ProjectedPlugins::default(),
                Some(plugins) => plugins,
            };
            let snapshot = Arc::clone(&plugins);
            let store = self.store.clone();
            let dispatcher = tracing::dispatcher::get_default(Clone::clone);
            let span = tracing::Span::current();
            let configs = tokio::task::spawn_blocking(move || {
                tracing::dispatcher::with_default(&dispatcher, || {
                    span.in_scope(|| project_remote_installed_plugins(&snapshot, &store))
                })
            })
            .await
            .unwrap_or_else(|error| failed_remote_projection("accepted inventory", error));

            // A refresh or clear may win while we inspect the bundle directories.
            // Discard a replaced snapshot without changing the cache's generation or tickets.
            let cache = self
                .remote_installed_plugins_cache
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &plugins))
            {
                return configs;
            }
        }
    }

    /// Projects the startup seed while no observation is cached. `None` means the
    /// cache or the seed changed meanwhile and the caller must read both again.
    async fn remote_installed_plugin_seed_configs(&self) -> Option<ProjectedPlugins> {
        let generation = self
            .remote_installed_plugins_cache_generation
            .load(Ordering::Acquire);
        let seed = self
            .remote_installed_plugins_seed
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let plugins = match seed {
            RemoteInstalledPluginsSeed::Pending {
                generation: seed_generation,
                path,
            } if seed_generation == generation => {
                let dispatcher = tracing::dispatcher::get_default(Clone::clone);
                let span = tracing::Span::current();
                let loaded = match tokio::task::spawn_blocking(move || {
                    tracing::dispatcher::with_default(&dispatcher, || {
                        span.in_scope(|| crate::remote::load_remote_installed_plugins_seed(&path))
                    })
                })
                .await
                {
                    Ok(plugins) => plugins.unwrap_or_default(),
                    Err(err) => {
                        // Do not publish a worker failure as an observed empty seed.
                        // Keep it pending for the next load unless this attempt is stale.
                        let cache = self.remote_installed_plugins_cache.read()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let seed = self.remote_installed_plugins_seed.read()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let current = cache.is_none()
                            && self.remote_installed_plugins_cache_generation.load(Ordering::Acquire)
                                == seed_generation
                            && matches!(&*seed, RemoteInstalledPluginsSeed::Pending { generation, .. }
                                if *generation == seed_generation);
                        return current.then(|| failed_remote_projection("read startup seed", err));
                    }
                };
                // Publish only if no observation, clear, or concurrent read won meanwhile.
                let mut seed = self
                    .remote_installed_plugins_seed
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if matches!(
                    &*seed,
                    RemoteInstalledPluginsSeed::Pending { generation, .. }
                        if *generation == seed_generation
                ) {
                    *seed = RemoteInstalledPluginsSeed::Loaded {
                        generation: seed_generation,
                        plugins: loaded.into(),
                    };
                }
                return None;
            }
            RemoteInstalledPluginsSeed::Loaded {
                generation: seed_generation,
                plugins,
            } if seed_generation == generation && !plugins.is_empty() => plugins,
            _ => return Some(ProjectedPlugins::default()),
        };

        let snapshot = Arc::clone(&plugins);
        let store = self.store.clone();
        let dispatcher = tracing::dispatcher::get_default(Clone::clone);
        let span = tracing::Span::current();
        let configs = tokio::task::spawn_blocking(move || {
            tracing::dispatcher::with_default(&dispatcher, || {
                span.in_scope(|| remote_installed_plugin_seed_to_config(&snapshot, &store))
            })
        })
        .await
        .unwrap_or_else(|error| failed_remote_projection("startup seed", error));

        // Same check as the cached path: an accepted observation, a clear, or an
        // account change may have won while we inspected the bundle directories.
        let cache = self
            .remote_installed_plugins_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let seed = self
            .remote_installed_plugins_seed
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = cache.is_none()
            && self
                .remote_installed_plugins_cache_generation
                .load(Ordering::Acquire)
                == generation
            && matches!(
                &*seed,
                RemoteInstalledPluginsSeed::Loaded {
                    generation: seed_generation,
                    plugins: loaded,
                } if *seed_generation == generation && Arc::ptr_eq(loaded, &plugins)
            );
        current.then_some(configs)
    }

    /// Arms the startup seed for the account that plugin startup observes, unless
    /// an observation is already cached or a seed is armed.
    pub fn arm_remote_installed_plugins_seed(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
    ) {
        let Some(path) = crate::remote::remote_installed_plugins_seed_path(
            self.codex_home.as_path(),
            &config.chatgpt_base_url,
            auth,
        ) else {
            return;
        };
        let cache = self
            .remote_installed_plugins_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.is_some() {
            return;
        }
        let mut seed = self
            .remote_installed_plugins_seed
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(&*seed, RemoteInstalledPluginsSeed::Inactive) {
            *seed = RemoteInstalledPluginsSeed::Pending {
                generation: self
                    .remote_installed_plugins_cache_generation
                    .load(Ordering::Acquire),
                path,
            };
        }
    }

    /// Retires the startup seed and returns the set it may have published in
    /// place of an absent cache. Call with the cache write lock held.
    fn retire_remote_installed_plugins_seed(
        &self,
    ) -> Option<Arc<[RemoteInstalledPluginSeedEntry]>> {
        let mut seed = self
            .remote_installed_plugins_seed
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match std::mem::take(&mut *seed) {
            RemoteInstalledPluginsSeed::Loaded { plugins, .. } if !plugins.is_empty() => {
                Some(plugins)
            }
            _ => None,
        }
    }

    /// Records an accepted observation as its account's next startup seed, off the
    /// caller's path. The newest accepted ticket wins regardless of write order.
    fn persist_remote_installed_plugins_seed(
        &self,
        chatgpt_base_url: &str,
        auth: Option<&CodexAuth>,
        ticket: u64,
        plugins: Vec<RemoteInstalledPluginSeedEntry>,
    ) {
        let Some(path) = crate::remote::remote_installed_plugins_seed_path(
            self.codex_home.as_path(),
            chatgpt_base_url,
            auth,
        ) else {
            return;
        };
        let persisted_fetch = Arc::clone(&self.remote_installed_plugins_seed_persisted_fetch);
        let dispatcher = tracing::dispatcher::get_default(Clone::clone);
        let span = tracing::Span::current();
        drop(tokio::task::spawn_blocking(move || {
            tracing::dispatcher::with_default(&dispatcher, || {
                span.in_scope(|| {
                    let mut persisted_fetch = persisted_fetch
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if ticket < persisted_fetch.ticket {
                        return;
                    }
                    if persisted_fetch.payload.as_ref().is_some_and(|(written_path, written_plugins)|
                        *written_path == path && *written_plugins == plugins
                    ) && crate::remote::load_remote_installed_plugins_seed(&path).as_deref()
                        == Some(plugins.as_slice())
                    {
                        persisted_fetch.ticket = ticket;
                        return;
                    }
                    match crate::remote::write_remote_installed_plugins_seed(&path, &plugins) {
                        Ok(()) => {
                            persisted_fetch.ticket = ticket;
                            persisted_fetch.payload = Some((path, plugins));
                        }
                        Err(err) => warn!(
                            target: "codex_core_plugins::manager",
                            seed_path = %path.display(),
                            "failed to persist remote installed plugins seed: {err}"
                        ),
                    }
                })
            })
        }));
    }

    pub fn build_remote_installed_plugin_marketplaces_from_cache(
        &self,
        visible_marketplaces: &[&str],
    ) -> Option<Vec<crate::remote::RemoteMarketplace>> {
        let plugins = self.remote_installed_plugins_at_observation(None, None)?;
        Some(crate::remote::group_remote_installed_plugins_by_marketplaces(
            &plugins,
            visible_marketplaces,
        ))
    }

    pub(super) fn remote_installed_plugins_at_observation(
        &self,
        generation: Option<u64>,
        ticket: Option<u64>,
    ) -> Option<Arc<[RemoteInstalledPlugin]>> {
        let cache = self
            .remote_installed_plugins_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if generation.is_some_and(|generation| {
            self.remote_installed_plugins_cache_generation.load(Ordering::Acquire) != generation
        }) || ticket.is_some_and(|ticket| {
            self.remote_installed_plugins_accepted_fetch.load(Ordering::Acquire) != ticket
        }) {
            return None;
        }
        cache.clone()
    }

    pub async fn build_and_cache_remote_installed_plugin_marketplaces(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
        visible_marketplaces: &[&str],
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) -> Result<crate::remote::RemoteMarketplaceListOutcome, RemotePluginCatalogError> {
        let generation = self
            .remote_installed_plugins_cache_generation
            .load(Ordering::Acquire);
        let ticket = self.begin_remote_installed_plugins_fetch();
        let (plugins, failures) = crate::remote::fetch_remote_installed_plugins_partial(
            &remote_plugin_service_config(config),
            auth,
        )
        .await?;
        let superseded = || RemotePluginCatalogError::UnexpectedResponse(
            "the installed plugin inventory changed during refresh".to_string(),
        );
        if !failures.is_empty() {
            // Never let a partial observation mutate the complete account
            // inventory, its persisted seed, or effective plugin state. Honor
            // the same observation fence before returning it to this caller.
            let _cache = self
                .remote_installed_plugins_cache
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.remote_installed_plugins_cache_generation.load(Ordering::Acquire) != generation
                || ticket < self.remote_installed_plugins_accepted_fetch.load(Ordering::Acquire)
            {
                return Err(superseded());
            }
            return Ok(crate::remote::RemoteMarketplaceListOutcome {
                marketplaces: crate::remote::group_remote_installed_plugins_by_marketplaces(
                    &plugins,
                    visible_marketplaces,
                ),
                failures,
                ..Default::default()
            });
        }
        let seed = crate::remote::remote_installed_plugins_seed_entries(&plugins);
        let changed = self.write_remote_installed_plugins_cache_if_generation(plugins, generation, ticket)
            .ok_or_else(superseded)?;
        if changed && let Some(on_effective_plugins_changed) = on_effective_plugins_changed {
            on_effective_plugins_changed();
        }
        self.persist_remote_installed_plugins_seed(&config.chatgpt_base_url, auth, ticket, seed);
        // Neither a mutation fence nor a different account's snapshot verifies
        // this caller's fetch. Keep listing and installation verification aligned.
        let observed = self.remote_installed_plugins_at_observation(Some(generation), Some(ticket))
            .ok_or_else(superseded)?;
        Ok(crate::remote::RemoteMarketplaceListOutcome {
            marketplaces: crate::remote::group_remote_installed_plugins_by_marketplaces(
                &observed, visible_marketplaces,
            ),
            ..Default::default()
        })
    }

    pub(super) fn begin_remote_installed_plugins_fetch(&self) -> u64 {
        self.remote_installed_plugins_next_fetch
            .fetch_add(1, Ordering::AcqRel)
            + 1
    }

    pub(super) fn fence_remote_installed_plugins_fetches(&self, generation: u64) -> bool {
        let _cache = self
            .remote_installed_plugins_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self
            .remote_installed_plugins_cache_generation
            .load(Ordering::Acquire)
            != generation
        {
            return false;
        }
        let ticket = self.begin_remote_installed_plugins_fetch();
        self.remote_installed_plugins_accepted_fetch
            .store(ticket, Ordering::Release);
        true
    }

    fn write_remote_installed_plugins_cache_if_generation(
        &self,
        plugins: Vec<RemoteInstalledPlugin>,
        generation: u64,
        ticket: u64,
    ) -> Option<bool> {
        let mut cache = match self.remote_installed_plugins_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if self
            .remote_installed_plugins_cache_generation
            .load(Ordering::Acquire)
            != generation
            || ticket
                < self
                    .remote_installed_plugins_accepted_fetch
                    .load(Ordering::Acquire)
        {
            return None;
        }
        // Even an equal observation supersedes older in-flight responses.
        self.remote_installed_plugins_accepted_fetch
            .store(ticket, Ordering::Release);
        // The first accepted observation replaces the startup seed.
        let seed = if cache.is_none() {
            self.retire_remote_installed_plugins_seed()
        } else {
            None
        };
        match cache.as_deref() {
            Some(cache) if cache == plugins.as_slice() => return Some(false),
            // Before the first observation, loaded plugins saw the startup seed's
            // set if one stood in, else none: an absent cache and an empty one
            // yield the same effective plugin set (remote_installed_plugin_configs
            // is empty for both). A first fetch that matches records the
            // observation without invalidating loaded plugins or notifying an
            // effective change. Readers that distinguish an absent cache from an
            // empty one (remote marketplace listing, remote discoverable
            // suggestions, and the app-server installed-marketplace read that
            // fetches when the cache is absent) read this cache live on each request.
            None if seed.as_ref().map_or(plugins.is_empty(), |seed| {
                seed[..] == crate::remote::remote_installed_plugins_seed_entries(&plugins)[..]
            }) =>
            {
                *cache = Some(plugins.into());
                return Some(false);
            }
            _ => {}
        }
        *cache = Some(plugins.into());
        drop(cache);
        self.clear_loaded_plugins_cache();
        Some(true)
    }

    pub fn clear_remote_installed_plugins_cache(&self) -> bool {
        crate::remote::invalidate_remote_installed_plugin_bundle_sync(&self.codex_home);
        let generation = self
            .remote_installed_plugins_cache_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        self.clear_remote_installed_plugins_cache_if_generation(generation, None)
            .unwrap_or(false)
    }

    pub(super) fn clear_remote_installed_plugins_cache_if_generation(
        &self,
        generation: u64,
        ticket: Option<u64>,
    ) -> Option<bool> {
        let cache = match self.remote_installed_plugins_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if self
            .remote_installed_plugins_cache_generation
            .load(Ordering::Acquire)
            != generation
            || ticket.is_some_and(|ticket| {
                ticket
                    < self
                        .remote_installed_plugins_accepted_fetch
                        .load(Ordering::Acquire)
            })
        {
            return None;
        }
        if let Some(ticket) = ticket {
            self.remote_installed_plugins_accepted_fetch
                .store(ticket, Ordering::Release);
        }
        Some(self.clear_remote_installed_plugins_cache_locked(cache))
    }

    fn clear_remote_installed_plugins_cache_locked(
        &self,
        mut cache: std::sync::RwLockWriteGuard<'_, Option<Arc<[RemoteInstalledPlugin]>>>,
    ) -> bool {
        // Dropping an empty observation leaves the effective plugin set unchanged
        // (see write_remote_installed_plugins_cache_if_generation), so it only
        // resets the cache for the next live read. Retiring a startup seed that
        // stood in for the absent cache does change it.
        let seed = self.retire_remote_installed_plugins_seed();
        match cache.take() {
            None if seed.is_none() => return false,
            Some(plugins) if plugins.is_empty() => return false,
            _ => {}
        }
        drop(cache);
        self.clear_loaded_plugins_cache();
        true
    }

    pub(super) fn accept_remote_installed_plugins(
        &self,
        service_config: &RemotePluginServiceConfig,
        auth: Option<&CodexAuth>,
        plugins: Vec<RemoteInstalledPlugin>,
        generation: u64,
        ticket: u64,
    ) -> Option<bool> {
        let seed = crate::remote::remote_installed_plugins_seed_entries(&plugins);
        let changed = self.write_remote_installed_plugins_cache_if_generation(
            plugins, generation, ticket,
        )?;
        self.persist_remote_installed_plugins_seed(&service_config.chatgpt_base_url, auth, ticket, seed);
        Some(changed)
    }
}
