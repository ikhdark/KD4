//! Refreshing installed plugins from non-curated marketplaces.

use super::materialize::materialize_marketplace_plugin_source;
use super::materialize::observe_refresh_plugin_source_revision;
use super::materialize::refresh_git_observation_key;
use crate::is_openai_curated_marketplace_name;
use crate::marketplace::MarketplaceListOutcome;
use crate::marketplace::MarketplacePluginSource;
use crate::marketplace::list_marketplaces_with_home;
use crate::store::PluginStore;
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
    refresh_non_curated_plugin_cache_with_mode(
        codex_home,
        additional_roots,
        configured_plugin_keys,
        NonCuratedCacheRefreshMode::IfContentsChanged,
    )
}

fn refresh_non_curated_plugin_cache_with_mode(
    codex_home: &Path,
    additional_roots: &[AbsolutePathBuf],
    configured_plugin_keys: &[String],
    mode: NonCuratedCacheRefreshMode,
) -> Result<NonCuratedCacheRefreshOutcome, String> {
    refresh_non_curated_plugin_cache_with_discovery(
        codex_home, configured_plugin_keys, mode, || {
            list_marketplaces_with_home(additional_roots, /*home_dir*/ None)
                .map_err(|err| format!("failed to discover marketplaces for cache refresh: {err}"))
        },
    )
}

pub(crate) fn refresh_non_curated_plugin_cache_from_marketplaces(
    codex_home: &Path,
    configured_plugin_keys: &[String],
    mut marketplaces: MarketplaceListOutcome,
) -> Result<NonCuratedCacheRefreshOutcome, String> {
    // Discovery errors were historically appended even when no configured
    // non-curated IDs required refresh. Keep them outside the lazy discovery.
    let discovery_errors = std::mem::take(&mut marketplaces.errors);
    let mut outcome = refresh_non_curated_plugin_cache_with_discovery(
        codex_home,
        configured_plugin_keys,
        NonCuratedCacheRefreshMode::IfVersionChanged,
        || Ok(marketplaces),
    )?;
    outcome.errors.extend(discovery_errors.into_iter().map(|error| NonCuratedCacheRefreshError {
        marketplace_name: error.path.display().to_string(),
        message: format!("failed to discover marketplace {}: {}", error.path.display(), error.message),
    }));
    Ok(outcome)
}

fn refresh_non_curated_plugin_cache_with_discovery(
    codex_home: &Path,
    configured_plugin_keys: &[String],
    mode: NonCuratedCacheRefreshMode,
    discover: impl FnOnce() -> Result<MarketplaceListOutcome, String>,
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
    let marketplace_outcome = discover()?;
    let mut plugin_sources = HashMap::<String, (MarketplacePluginSource, Option<String>, String, AbsolutePathBuf)>::new();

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

            let manifest_fallback = plugin
                .manifest_fallback
                .as_ref()
                .and_then(|fallback| fallback.contents_if_has_metadata())
                .map(str::to_string);
            plugin_sources.insert(plugin_key, (
                plugin.source, manifest_fallback, marketplace.source_identity.clone(), marketplace.path.clone(),
            ));
        }
    }

    let mut cache_refreshed = false;
    let mut refresh_errors = marketplace_outcome
        .errors
        .into_iter()
        .map(|error| NonCuratedCacheRefreshError {
            marketplace_name: error.path.display().to_string(),
            message: format!(
                "failed to discover marketplace {}: {}",
                error.path.display(),
                error.message
            ),
        })
        .collect::<Vec<_>>();
    // One successful observation of a network Git selector is enough for the
    // warm candidates in this refresh. The per-plugin checks below still bind
    // the exact subpath, fallback manifest, and installed publication.
    let mut git_observations = HashMap::new();
    for plugin_id in configured_non_curated_plugin_ids {
        let plugin_key = plugin_id.as_key();
        let Some((source, manifest_fallback_contents, source_identity, marketplace_path)) = plugin_sources.get(&plugin_key).cloned()
        else {
            warn!(
                target: "codex_core_plugins::loader",
                plugin = plugin_key,
                "configured plugin has no usable source in discovered marketplaces"
            );
            continue;
        };
        let refresh_result = (|| -> Result<bool, String> {
            let validate = || {
                lease_current_marketplace_plugin(
                    codex_home,
                    &plugin_id,
                    &marketplace_path,
                    &source,
                    &source_identity,
                    manifest_fallback_contents.as_deref(),
                )
            };
            let mut lease = Some(validate()?);
            // Use proof attached to the committed installation, not the configured
            // selector or the plugin.json version. Unbound legacy installs use the
            // same materialize-and-compare path as before.
            let recorded_revision = if source.is_install_materialized() {
                let installed = store.read_plugin(&plugin_id).map_err(|err| err.to_string())?;
                if installed.root.is_some() && installed.matches_marketplace_source(&source_identity) {
                    installed.plugin_source_revision().map(str::to_string)
                } else {
                    None
                }
            } else {
                None
            };
            // Local directories and local Git URLs may be inside the live
            // checkout. Network Git/npm staging needs no live checkout.
            let lease_for_materialization =
                source_needs_marketplace_lease_during_materialization(&source);
            if !lease_for_materialization {
                drop(lease.take());
            }
            let git_observation_key = refresh_git_observation_key(&source, &source_identity);
            if let Some(recorded_revision) = recorded_revision
                && let Some(revision) = observe_refresh_plugin_source_revision(
                    codex_home, &source, git_observation_key.as_ref(), &mut git_observations,
                )
                && let Some(identity) =
                    revision.identity(&source, manifest_fallback_contents.as_deref())
                && identity == recorded_revision
            {
                // The catalog and installed publication may have changed during
                // the probe. Confirm both again before skipping installation.
                if lease.is_none() {
                    lease = Some(validate()?);
                }
                let installed = store.read_plugin(&plugin_id).map_err(|err| err.to_string())?;
                if installed.root.is_some()
                    && installed.matches_marketplace_source(&source_identity)
                    && installed.plugin_source_revision() == Some(identity.as_str())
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
            let materialized = materialize_marketplace_plugin_source(codex_home, &source)
                .map_err(|err| format!("failed to materialize plugin source for {plugin_key}: {err}"))?;
            let has_verified_remote_revision = materialized.source_revision.is_some();
            let plugin_source_revision = materialized.plugin_source_revision_identity(
                &source,
                manifest_fallback_contents.as_deref(),
            );
            let _marketplace_lease = match lease {
                Some(lease) => lease,
                None => validate()?,
            };
            let source_path = materialized.path;
            let plugin_version = match manifest_fallback_contents.as_deref() {
                Some(manifest_contents) => plugin_version_for_source_with_fallback_manifest(
                    source_path.as_path(),
                    manifest_contents,
                ),
                None => plugin_version_for_source(source_path.as_path()),
            }
            .map_err(|err| format!("failed to read plugin version for {plugin_key}: {err}"))?;

            let current = store.read_plugin(&plugin_id).map_err(|err| err.to_string())?;
            if current.matches_marketplace_source(&source_identity)
                && let Some(root) = current.root.as_ref()
            {
                let observed_same_revision = plugin_source_revision
                    .as_deref()
                    .is_some_and(|revision| current.plugin_source_revision() == Some(revision));
                let unchanged = observed_same_revision
                    || match mode {
                        // Local paths and unproven remote selectors retain their
                        // existing manifest-version refresh semantics.
                        NonCuratedCacheRefreshMode::IfVersionChanged
                            if !has_verified_remote_revision =>
                        {
                            root == &store.plugin_root(&plugin_id, &plugin_version)
                        }
                        _ => installed_tree_matches(
                            source_path.as_path(),
                            root.as_path(),
                            manifest_fallback_contents.as_deref(),
                        ),
                    };
                if unchanged {
                    let observed = if !observed_same_revision {
                        current.installation_id.clone()
                    } else {
                        None
                    };
                    // Preserve the active root and capability identity while
                    // backfilling older or source-equivalent publications.
                    drop(current);
                    if let (Some(expected), Some(revision)) =
                        (observed.as_deref(), plugin_source_revision.as_deref())
                        && let Err(err) = store.record_plugin_source_revision_if_current(
                            &plugin_id, expected, revision,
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
            drop(current);

            let mut pending = match manifest_fallback_contents.as_deref() {
                Some(manifest_contents) => store.begin_install_with_version_and_fallback_manifest(
                    source_path,
                    plugin_id.clone(),
                    plugin_version,
                    manifest_contents,
                ),
                None => store.begin_install_with_version(source_path, plugin_id.clone(), plugin_version),
            }
            .map_err(|err| format!("failed to refresh plugin cache for {plugin_key}: {err}"))?;
            pending.bind_marketplace_source(&source_identity).map_err(|err| err.to_string())?;
            if let Some(identity) = plugin_source_revision.as_deref() {
                pending
                    .bind_marketplace_plugin_source_revision(identity)
                    .map_err(|err| err.to_string())?;
            }
            pending.commit().map_err(|err| format!("failed to commit plugin cache for {plugin_key}: {err}"))?;
            Ok(true)
        })();
        match refresh_result {
            Ok(refreshed) => cache_refreshed |= refreshed,
            Err(message) => refresh_errors.push(NonCuratedCacheRefreshError {
                marketplace_name: plugin_id.marketplace_name().to_string(),
                message,
            }),
        }
    }

    Ok(NonCuratedCacheRefreshOutcome {
        cache_refreshed,
        errors: refresh_errors,
    })
}

fn source_needs_marketplace_lease_during_materialization(source: &MarketplacePluginSource) -> bool {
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
    marketplace_path: &AbsolutePathBuf,
    source: &MarketplacePluginSource,
    source_identity: &str,
    fallback_manifest: Option<&str>,
) -> Result<fs::File, String> {
    // The selected declaration must still belong to the admitted marketplace
    // and carry the same materialization and fallback inputs.
    let lease = crate::installed_marketplaces::try_lock_marketplace_operation(
        codex_home,
        plugin_id.marketplace_name(),
    )
    .map_err(|err| format!("marketplace operation is busy or unavailable: {err}"))?;
    let current = crate::marketplace::load_marketplace_for_plugin(
        marketplace_path,
        plugin_id.plugin_name(),
    )
    .map_err(|err| err.to_string())?;
    let plugin_key = plugin_id.as_key();
    let current_plugin = current
        .plugins
        .iter()
        .find(|plugin| plugin.name == plugin_id.plugin_name())
        .ok_or_else(|| format!("marketplace plugin `{plugin_key}` changed during refresh; retry"))?;
    if current.name != plugin_id.marketplace_name()
        || current.source_identity != source_identity
        || &current_plugin.source != source
        || current_plugin
            .manifest_fallback
            .as_ref()
            .and_then(|fallback| fallback.contents_if_has_metadata())
            != fallback_manifest
    {
        return Err(format!("marketplace source for `{plugin_key}` changed during refresh; retry"));
    }
    Ok(lease)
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
