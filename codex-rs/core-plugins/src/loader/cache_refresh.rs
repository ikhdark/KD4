//! Refreshing installed plugins from non-curated marketplaces.

use super::materialize::RefreshGitObservationKey;
use super::materialize::local_plugin_source_identity;
use super::materialize::materialize_marketplace_plugin_source;
use super::materialize::observe_refresh_plugin_source_revision;
use super::materialize::refresh_git_observation_key;
use crate::is_openai_curated_marketplace_name;
use crate::marketplace::MarketplaceListError;
use crate::marketplace::MarketplaceListOutcome;
use crate::marketplace::MarketplacePlugin;
use crate::marketplace::MarketplacePluginSource;
use crate::marketplace::list_marketplaces_from_roots;
use crate::store::PluginStore;
use crate::store::PluginStoreError;
use crate::store::plugin_version_for_source;
use crate::store::plugin_version_for_source_with_fallback_manifest;
use codex_plugin::PluginId;
use codex_plugin::PluginIdError;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use tracing::warn;
use crate::loader::tree_comparison::installed_tree_matches;

#[derive(Clone, Copy, PartialEq, Eq)]
enum NonCuratedCacheRefreshMode {
    IfVersionChanged,
    IfContentsChanged,
}

pub(crate) fn refresh_non_curated_plugin_cache_if_contents_changed_detailed(
    codex_home: &Path,
    additional_roots: &[AbsolutePathBuf],
    configured_plugin_keys: &[String],
) -> Result<NonCuratedCacheRefreshOutcome, String> {
    refresh_non_curated_plugin_cache_with_discovery(
        codex_home,
        configured_plugin_keys,
        NonCuratedCacheRefreshMode::IfContentsChanged,
        || list_marketplaces_from_roots(additional_roots),
    )
}

pub(crate) fn refresh_non_curated_plugin_cache_from_marketplaces(
    codex_home: &Path,
    configured_plugin_keys: &[String],
    mut marketplaces: MarketplaceListOutcome,
) -> Result<NonCuratedCacheRefreshOutcome, String> {
    // Report discovery errors even when no configured non-curated plugin needs
    // a refresh: the lazy discovery would not run then.
    let discovery_errors = std::mem::take(&mut marketplaces.errors);
    let mut outcome = refresh_non_curated_plugin_cache_with_discovery(
        codex_home,
        configured_plugin_keys,
        NonCuratedCacheRefreshMode::IfVersionChanged,
        || marketplaces,
    )?;
    outcome.errors.extend(discovery_errors.into_iter().map(marketplace_discovery_error));
    Ok(outcome)
}

fn refresh_non_curated_plugin_cache_with_discovery(
    codex_home: &Path,
    configured_plugin_keys: &[String],
    mode: NonCuratedCacheRefreshMode,
    discover: impl FnOnce() -> MarketplaceListOutcome,
) -> Result<NonCuratedCacheRefreshOutcome, String> {
    let mut configured_non_curated_plugin_ids = configured_plugin_keys
        .iter()
        .filter_map(|plugin_key| match PluginId::parse(plugin_key) {
            Ok(plugin_id) if !is_openai_curated_marketplace_name(plugin_id.marketplace_name()) => {
                Some(plugin_id)
            }
            Ok(_) => None,
            Err(err) => {
                warn!(
                    target: "codex_core_plugins::loader",
                    plugin_key,
                    error = %err,
                    "ignoring invalid plugin key during non-curated cache refresh setup"
                );
                None
            }
        })
        .collect::<Vec<_>>();
    configured_non_curated_plugin_ids.sort_unstable_by_key(PluginId::as_key);
    if configured_non_curated_plugin_ids.is_empty() {
        return Ok(NonCuratedCacheRefreshOutcome {
            cache_refreshed: false,
            errors: Vec::new(),
        });
    }
    let configured_non_curated_plugin_keys = configured_non_curated_plugin_ids
        .iter()
        .map(PluginId::as_key)
        .collect::<HashSet<_>>();

    let store = PluginStore::try_new(codex_home.to_path_buf()).map_err(|err| err.to_string())?;
    let marketplace_outcome = discover();
    let mut plugin_sources = HashMap::<String, RefreshCandidate>::new();

    for marketplace in marketplace_outcome.marketplaces {
        if is_openai_curated_marketplace_name(&marketplace.name) {
            continue;
        }

        for plugin in marketplace.plugins {
            let plugin_id = match PluginId::new(plugin.name.clone(), marketplace.name.clone()) {
                Ok(plugin_id) => plugin_id,
                Err(PluginIdError::Invalid(message)) => {
                    warn!(
                        target: "codex_core_plugins::loader",
                        plugin = plugin.name,
                        marketplace = marketplace.name,
                        error = %message,
                        "ignoring invalid plugin entry during cache refresh"
                    );
                    continue;
                }
            };
            let plugin_key = plugin_id.as_key();
            if !configured_non_curated_plugin_keys.contains(&plugin_key) {
                continue;
            }
            if plugin_sources.contains_key(&plugin_key) {
                warn!(
                    target: "codex_core_plugins::loader",
                    plugin = plugin.name,
                    marketplace = marketplace.name,
                    "ignoring duplicate non-curated plugin entry during cache refresh"
                );
                continue;
            }

            plugin_sources.insert(plugin_key, RefreshCandidate {
                manifest_fallback: fallback_contents(&plugin),
                source: plugin.source,
                source_identity: marketplace.source_identity.clone(),
                marketplace_path: marketplace.path.clone(),
            });
        }
    }

    let mut cache_refreshed = false;
    let mut refresh_errors = marketplace_outcome
        .errors
        .into_iter()
        .map(marketplace_discovery_error)
        .collect::<Vec<_>>();
    // One successful observation of a network Git selector is enough for the
    // warm candidates in this refresh. The per-plugin checks below still bind
    // the exact subpath, fallback manifest, and installed publication.
    let mut git_observations = HashMap::new();
    for plugin_id in configured_non_curated_plugin_ids {
        let plugin_key = plugin_id.as_key();
        let Some(candidate) = plugin_sources.remove(&plugin_key) else {
            warn!(
                target: "codex_core_plugins::loader",
                plugin = plugin_key,
                "configured plugin has no usable source in discovered marketplaces"
            );
            continue;
        };
        let mut refresh = |candidate: &RefreshCandidate| {
            refresh_plugin(codex_home, &store, &plugin_id, candidate, mode, &mut git_observations)
        };
        let result = match refresh(&candidate) {
            // Start over once with what the same marketplace declares now.
            Err(RefreshFailure::Changed) => candidate
                .read_again(&plugin_id)
                .and_then(|candidate| refresh(&candidate)),
            result => result,
        };
        match result {
            Ok(refreshed) => cache_refreshed |= refreshed,
            Err(failure) => refresh_errors.push(NonCuratedCacheRefreshError {
                marketplace_name: plugin_id.marketplace_name().to_string(),
                message: match failure {
                    RefreshFailure::Changed => {
                        format!("marketplace source for `{plugin_key}` keeps changing during refresh")
                    }
                    RefreshFailure::Failed(message) => message,
                },
            }),
        }
    }

    Ok(NonCuratedCacheRefreshOutcome {
        cache_refreshed,
        errors: refresh_errors,
    })
}

/// What an admitted marketplace declares about one configured plugin.
struct RefreshCandidate {
    source: MarketplacePluginSource,
    manifest_fallback: Option<String>,
    source_identity: String,
    marketplace_path: AbsolutePathBuf,
}

enum RefreshFailure {
    /// The marketplace no longer declares what this attempt had read.
    Changed,
    Failed(String),
}

impl From<String> for RefreshFailure {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl RefreshCandidate {
    fn declared_now(&self, plugin_id: &PluginId) -> Result<Option<Self>, RefreshFailure> {
        let plugin_name = plugin_id.plugin_name();
        let current = crate::marketplace::load_marketplace_for_plugin(&self.marketplace_path, plugin_name)
            .map_err(|err| err.to_string())?;
        // Policy admitted this name and source identity. Others need a new discovery.
        if current.name != plugin_id.marketplace_name()
            || current.source_identity != self.source_identity
        {
            return Ok(None);
        }
        Ok(current.plugins.into_iter().find(|plugin| plugin.name == plugin_name).map(|plugin| Self {
            manifest_fallback: fallback_contents(&plugin),
            source: plugin.source,
            source_identity: self.source_identity.clone(),
            marketplace_path: self.marketplace_path.clone(),
        }))
    }

    fn read_again(&self, plugin_id: &PluginId) -> Result<Self, RefreshFailure> {
        self.declared_now(plugin_id)?.ok_or(RefreshFailure::Changed)
    }

    /// Marketplaces that the client manages change their installed copies on purpose,
    /// for example to add the paths of this machine. Only a new version replaces those.
    fn follows_local_contents(&self, codex_home: &Path) -> bool {
        matches!(self.source, MarketplacePluginSource::Local { .. })
            && crate::marketplace::marketplace_root_dir(&self.marketplace_path).is_ok_and(|root| {
                !crate::marketplace_policy::client_manages_marketplace_root(codex_home, root.as_path())
            })
    }
}

fn fallback_contents(plugin: &MarketplacePlugin) -> Option<String> {
    plugin
        .manifest_fallback
        .as_ref()
        .and_then(|fallback| fallback.contents_if_has_metadata())
        .map(str::to_string)
}

fn refresh_plugin(
    codex_home: &Path,
    store: &PluginStore,
    plugin_id: &PluginId,
    candidate: &RefreshCandidate,
    mode: NonCuratedCacheRefreshMode,
    git_observations: &mut HashMap<RefreshGitObservationKey, String>,
) -> Result<bool, RefreshFailure> {
    let plugin_key = plugin_id.as_key();
    let RefreshCandidate { source, manifest_fallback, source_identity, .. } = candidate;
    let manifest_fallback = manifest_fallback.as_deref();
    let validate = || lease_current_marketplace_plugin(codex_home, plugin_id, candidate);
    let read_installed = || match store.read_plugin(plugin_id) {
        Ok(installed) if installed.root.is_some() && installed.matches_marketplace_source(source_identity) => {
            Ok(Some(installed))
        }
        Ok(_) | Err(PluginStoreError::Uncommitted) => Ok(None),
        Err(err) => Err(err.to_string()),
    };
    let mut lease = Some(validate()?);
    // Use proof attached to the committed installation, not the configured
    // selector or the plugin.json version. An install without that proof is
    // materialized and compared.
    let recorded_revision = if source.is_install_materialized() {
        read_installed()?.and_then(|installed| installed.plugin_source_revision().map(str::to_string))
    } else {
        None
    };
    // Local directories and local Git URLs may be inside the live
    // checkout. Network Git/npm staging needs no live checkout.
    let lease_for_materialization = source_needs_marketplace_lease_during_materialization(source);
    if !lease_for_materialization {
        drop(lease.take());
    }
    let git_observation_key = refresh_git_observation_key(source, source_identity);
    if let Some(recorded_revision) = recorded_revision
        && let Some(revision) = observe_refresh_plugin_source_revision(
            codex_home, source, git_observation_key.as_ref(), git_observations,
        )
        && let Some(identity) = revision.identity(source, manifest_fallback)
        && identity == recorded_revision
    {
        // The catalog and installed publication may have changed during
        // the probe. Confirm both again before skipping installation.
        if lease.is_none() {
            lease = Some(validate()?);
        }
        if read_installed()?
            .is_some_and(|installed| installed.plugin_source_revision() == Some(identity.as_str()))
        {
            return Ok(false);
        }
        if !lease_for_materialization {
            drop(lease.take());
        }
    }
    // Materialization can observe a newer tip. Do not let a later
    // candidate skip installation based on the pre-checkout observation.
    if let Some(key) = &git_observation_key {
        git_observations.remove(key);
    }
    let local_identity = candidate
        .follows_local_contents(codex_home)
        .then(|| local_plugin_source_identity(source, manifest_fallback))
        .flatten();
    let materialized = materialize_marketplace_plugin_source(codex_home, source)
        .map_err(|err| format!("failed to materialize plugin source for {plugin_key}: {err}"))?;
    let compare_contents = mode == NonCuratedCacheRefreshMode::IfContentsChanged
        || materialized.source_revision.is_some()
        || local_identity.is_some();
    let plugin_source_revision = local_identity
        .or_else(|| materialized.plugin_source_revision_identity(source, manifest_fallback));
    let _marketplace_lease = match lease {
        Some(lease) => lease,
        None => validate()?,
    };
    let source_path = materialized.path;
    let plugin_version = match manifest_fallback {
        Some(manifest_contents) => plugin_version_for_source_with_fallback_manifest(
            source_path.as_path(),
            manifest_contents,
        ),
        None => plugin_version_for_source(source_path.as_path()),
    }
    .map_err(|err| format!("failed to read plugin version for {plugin_key}: {err}"))?;

    if let Some(current) = read_installed()?
        && let Some(root) = current.root.as_ref()
    {
        let observed_same_revision = plugin_source_revision
            .as_deref()
            .is_some_and(|revision| current.plugin_source_revision() == Some(revision));
        // Client-managed local sources and unproven remote selectors change with
        // their manifest version only.
        let unchanged = observed_same_revision
            || if compare_contents {
                installed_tree_matches(source_path.as_path(), root.as_path(), manifest_fallback)
            } else {
                root == &store.plugin_root(plugin_id, &plugin_version)
            };
        if unchanged {
            let observed = if !observed_same_revision {
                current.installation_id.clone()
            } else {
                None
            };
            // Preserve the active root and capability identity while
            // recording the revision of an equal publication.
            drop(current);
            if let (Some(expected), Some(revision)) =
                (observed.as_deref(), plugin_source_revision.as_deref())
                && let Err(err) = store.record_plugin_source_revision_if_current(
                    plugin_id, expected, revision,
                )
            {
                tracing::debug!(
                    target: "codex_core_plugins::loader",
                    plugin = plugin_key, error = %err, "could not record unchanged plugin source revision"
                );
            }
            return Ok(false);
        }
    }

    let mut pending = match manifest_fallback {
        Some(manifest_contents) => store.begin_install_with_version_and_fallback_manifest(
            source_path,
            plugin_id.clone(),
            plugin_version,
            manifest_contents,
        ),
        None => store.begin_install_with_version(source_path, plugin_id.clone(), plugin_version),
    }
    .map_err(|err| format!("failed to refresh plugin cache for {plugin_key}: {err}"))?;
    pending.bind_marketplace_source(source_identity).map_err(|err| err.to_string())?;
    if let Some(identity) = plugin_source_revision.as_deref() {
        pending
            .bind_marketplace_plugin_source_revision(identity)
            .map_err(|err| err.to_string())?;
    }
    pending.commit().map_err(|err| format!("failed to commit plugin cache for {plugin_key}: {err}"))?;
    Ok(true)
}
pub(crate) fn source_needs_marketplace_lease_during_materialization(source: &MarketplacePluginSource) -> bool {
    match source {
        MarketplacePluginSource::Local { .. } => true,
        MarketplacePluginSource::Git { url, .. } => {
            url.starts_with("file://") || Path::new(url).has_root()
        }
        MarketplacePluginSource::Npm { .. } => false,
    }
}

fn lease_current_marketplace_plugin(
    codex_home: &Path,
    plugin_id: &PluginId,
    candidate: &RefreshCandidate,
) -> Result<fs::File, RefreshFailure> {
    // The selected declaration must still belong to the admitted marketplace
    // and carry the same materialization and fallback inputs.
    let lease = crate::installed_marketplaces::lock_marketplace_operation(
        codex_home,
        plugin_id.marketplace_name(),
    )
    .map_err(crate::installed_marketplaces::marketplace_operation_unavailable)?;
    match candidate.declared_now(plugin_id)? {
        Some(current)
            if current.source == candidate.source
                && current.manifest_fallback == candidate.manifest_fallback =>
        {
            Ok(lease)
        }
        _ => Err(RefreshFailure::Changed),
    }
}
#[derive(Debug)]
pub(crate) struct NonCuratedCacheRefreshOutcome {
    pub(crate) cache_refreshed: bool,
    pub(crate) errors: Vec<NonCuratedCacheRefreshError>,
}

#[derive(Debug)]
pub(crate) struct NonCuratedCacheRefreshError {
    pub(crate) marketplace_name: String,
    pub(crate) message: String,
}

fn marketplace_discovery_error(error: MarketplaceListError) -> NonCuratedCacheRefreshError {
    NonCuratedCacheRefreshError {
        marketplace_name: error.path.display().to_string(),
        message: format!("failed to discover marketplace {}: {}", error.path.display(), error.message),
    }
}
