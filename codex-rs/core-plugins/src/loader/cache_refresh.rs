use super::NonCuratedCacheRefreshError;
use super::NonCuratedCacheRefreshOutcome;
use super::materialize::materialize_marketplace_plugin_source;
use super::materialize::observe_refresh_plugin_source_revision;
use super::materialize::refresh_git_observation_key;
use crate::is_openai_curated_marketplace_name;
use crate::marketplace::MarketplaceListOutcome;
use crate::marketplace::MarketplacePluginSource;
use crate::marketplace::list_marketplaces_with_home;
use crate::marketplace::load_marketplace_with_declared_names;
use crate::store::PluginStore;
use crate::store::plugin_version_for_source;
use crate::store::plugin_version_for_source_with_fallback_manifest;
use codex_config::types::PluginConfig;
use codex_plugin::PluginId;
use codex_plugin::PluginIdError;
use codex_plugin::find_plugin_manifest_path;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::io;
use std::path::Path;
use tracing::warn;

const CONFIG_TOML_FILE: &str = "config.toml";

#[derive(Clone, Copy, PartialEq, Eq)]
enum NonCuratedCacheRefreshMode {
    IfVersionChanged,
    IfContentsChanged,
}

pub fn refresh_curated_plugin_cache(
    codex_home: &Path,
    _plugin_version: &str,
    configured_curated_plugin_ids: &[PluginId],
) -> Result<bool, String> {
    // A different sync may have published since the caller's sync returned.
    // Re-read the version under the same authority as manifests and source copy.
    let _snapshot = crate::startup_sync::lock_curated_plugins_startup_sync(codex_home)?;
    let plugin_version = crate::startup_sync::read_curated_plugins_sha(codex_home)
        .ok_or_else(|| "local curated marketplace sha is not available".to_string())?;
    let cache_plugin_version = curated_plugin_cache_version(&plugin_version);
    let store = PluginStore::try_new(codex_home.to_path_buf()).map_err(|err| err.to_string())?;
    let curated_marketplace_paths = curated_marketplace_paths_for_cache_refresh(codex_home)?;
    let mut loaded_marketplace_names = HashSet::<String>::new();
    let mut marketplace_plugin_keys = HashSet::<String>::new();
    let mut plugin_sources = HashMap::<String, AbsolutePathBuf>::new();

    for curated_marketplace_path in curated_marketplace_paths {
        let (curated_marketplace, declared_names) =
            load_marketplace_with_declared_names(&curated_marketplace_path).map_err(|err| {
                format!("failed to load curated marketplace for cache refresh: {err}")
            })?;
        let marketplace_name = curated_marketplace.name;
        loaded_marketplace_names.insert(marketplace_name.clone());
        marketplace_plugin_keys.extend(
            declared_names
                .into_iter()
                .map(|name| format!("{name}@{marketplace_name}")),
        );

        for plugin in curated_marketplace.plugins {
            let plugin_id =
                PluginId::new(plugin.name.clone(), marketplace_name.clone()).map_err(|err| {
                    match err {
                        PluginIdError::Invalid(message) => {
                            format!("failed to prepare curated plugin cache refresh: {message}")
                        }
                    }
                })?;
            let plugin_key = plugin_id.as_key();
            if plugin_sources.contains_key(&plugin_key) {
                warn!(
                    target: "codex_core_plugins::loader",
                    plugin = %plugin.name,
                    marketplace = %marketplace_name,
                    "ignoring duplicate curated plugin entry during cache refresh"
                );
                continue;
            }
            if let MarketplacePluginSource::Local { path } = plugin.source {
                plugin_sources.insert(plugin_key, path);
            }
        }
    }

    let mut cache_refreshed = false;
    for plugin_id in configured_curated_plugin_ids {
        let plugin_key = plugin_id.as_key();
        if !marketplace_plugin_keys.contains(&plugin_key) {
            if !loaded_marketplace_names.contains(plugin_id.marketplace_name()) {
                continue;
            }
            warn!(
                target: "codex_core_plugins::loader",
                plugin = %plugin_id.plugin_name(),
                marketplace = %plugin_id.marketplace_name(),
                "configured curated plugin no longer exists in curated marketplace during cache refresh"
            );
            if store.plugin_base_root(plugin_id).as_path().exists() {
                store.uninstall(plugin_id).map_err(|err| {
                    format!(
                        "failed to remove stale curated plugin cache for {}: {err}",
                        plugin_id.as_key()
                    )
                })?;
                cache_refreshed = true;
            }
            continue;
        }

        let Some(source_path) = plugin_sources.get(&plugin_key).cloned() else {
            continue;
        };

        let installed = store.read_plugin(plugin_id).map_err(|err| err.to_string())?;
        if let Some(root) = installed.root.as_ref()
            && (root == &store.plugin_root(plugin_id, &cache_plugin_version)
                || installed_tree_matches(source_path.as_path(), root.as_path(), None))
        {
            continue;
        }
        drop(installed);

        store
            .install_with_version(source_path, plugin_id.clone(), cache_plugin_version.clone())
            .map_err(|err| {
                format!(
                    "failed to refresh curated plugin cache for {}: {err}",
                    plugin_id.as_key()
                )
            })?;
        cache_refreshed = true;
    }

    Ok(cache_refreshed)
}

fn curated_marketplace_paths_for_cache_refresh(
    codex_home: &Path,
) -> Result<Vec<AbsolutePathBuf>, String> {
    let curated_marketplace_path = AbsolutePathBuf::try_from(
        codex_home
            .join(".tmp/plugins")
            .join(".agents/plugins/marketplace.json"),
    )
    .map_err(|_| "local curated marketplace is not available".to_string())?;
    let mut paths = vec![curated_marketplace_path];

    let api_marketplace_path = codex_home
        .join(".tmp/plugins")
        .join(".agents/plugins/api_marketplace.json");
    if api_marketplace_path.is_file() {
        paths.push(
            AbsolutePathBuf::try_from(api_marketplace_path)
                .map_err(|_| "local API curated marketplace is not available".to_string())?,
        );
    }

    Ok(paths)
}

pub fn curated_plugin_cache_version(plugin_version: &str) -> String {
    // Existing abbreviated directories remain readable and are replaced by the normal
    // versioned install transaction on the next refresh.
    plugin_version.to_string()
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

/// An unchanged checkout should keep its existing versioned root, including
/// roots installed before refreshes used content comparison. Compare against
/// Store's copy inputs; its generated fallback file is the one extra output.
fn installed_tree_matches(source: &Path, installed: &Path, fallback: Option<&str>) -> bool {
    let fallback = fallback.filter(|_| find_plugin_manifest_path(source).is_none());
    let mut budget = PluginTreeComparisonBudget {
        // Publication charges only source entries. The installed tree may
        // also have one generated entry in the traversal: the entire fallback
        // directory (verified separately below) or plugin.json inside it.
        installed_entries: crate::store::MAX_LOCAL_PLUGIN_SOURCE_ENTRIES + usize::from(fallback.is_some()),
        source_entries: crate::store::MAX_LOCAL_PLUGIN_SOURCE_ENTRIES,
        bytes: crate::store::MAX_LOCAL_PLUGIN_SOURCE_BYTES,
    };
    match compare_plugin_tree(source, installed, fallback, 0, &mut budget) {
        Ok(equal) => equal,
        // If we cannot establish equality, let the normal install transaction
        // validate the candidate. Never suppress a repair based on a partial read.
        Err(err) => {
            tracing::debug!(
                target: "codex_core_plugins::loader",
                error = %err, "failed to compare installed marketplace plugin tree"
            );
            false
        }
    }
}

struct PluginTreeComparisonBudget {
    installed_entries: usize,
    source_entries: usize,
    bytes: u64,
}

fn compare_plugin_tree(
    source: &Path,
    installed: &Path,
    fallback: Option<&str>,
    depth: usize,
    budget: &mut PluginTreeComparisonBudget,
) -> io::Result<bool> {
    if depth > crate::store::MAX_LOCAL_PLUGIN_SOURCE_DEPTH {
        return Ok(false);
    }
    let mut remaining = HashSet::new();
    for entry in fs::read_dir(installed)? {
        if budget.installed_entries == 0 {
            return Ok(false);
        }
        budget.installed_entries -= 1;
        remaining.insert(entry?.file_name());
    }

    let has_fallback_dir = depth == 0 && fallback.is_some();
    for entry in fs::read_dir(source)? {
        if budget.source_entries == 0 {
            return Ok(false);
        }
        budget.source_entries -= 1;
        let entry = entry?;
        let name = entry.file_name();
        if !remaining.remove(&name) {
            return Ok(false);
        }
        let installed_entry = installed.join(&name);
        let installed_metadata = fs::symlink_metadata(&installed_entry)?;
        let source_type = entry.file_type()?;
        if has_fallback_dir && name == ".codex-plugin" && !source_type.is_dir() {
            return Ok(false);
        }
        let matches = if source_type.is_dir() && installed_metadata.is_dir() {
            // Only the top-level .codex-plugin directory may gain a file.
            let nested_fallback = if has_fallback_dir && name == ".codex-plugin" {
                fallback
            } else {
                None
            };
            compare_plugin_tree(
                &entry.path(),
                &installed_entry,
                nested_fallback,
                depth + 1,
                budget,
            )?
        } else if source_type.is_file() && installed_metadata.is_file() {
            let metadata = entry.metadata()?;
            let file_size = metadata.len();
            if file_size != installed_metadata.len()
                || file_size > budget.bytes
                || !copied_file_permissions_match(&metadata, &installed_metadata)
            {
                return Ok(false);
            }
            budget.bytes -= file_size;
            plugin_files_match(&entry.path(), &installed_entry, file_size)?
        } else {
            false
        };
        if !matches {
            return Ok(false);
        }
    }

    if let Some(contents) = fallback {
        if depth == 0 && remaining.remove(std::ffi::OsStr::new(".codex-plugin")) {
            let dir = installed.join(".codex-plugin");
            if !fs::symlink_metadata(&dir)?.is_dir() {
                return Ok(false);
            }
            let mut entries = fs::read_dir(&dir)?;
            if entries.next().transpose()?.is_none_or(|entry| entry.file_name() != "plugin.json")
                || entries.next().transpose()?.is_some()
                || !fallback_manifest_matches(&dir.join("plugin.json"), contents)?
            {
                return Ok(false);
            }
        } else if depth == 1
            && (!remaining.remove(std::ffi::OsStr::new("plugin.json"))
                || !fallback_manifest_matches(&installed.join("plugin.json"), contents)?)
        {
            return Ok(false);
        }
    }
    Ok(remaining.is_empty())
}

fn copied_file_permissions_match(source: &fs::Metadata, installed: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (source.permissions().mode() & 0o7777) == (installed.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        source.permissions().readonly() == installed.permissions().readonly()
    }
}

fn plugin_files_match(source: &Path, installed: &Path, size: u64) -> io::Result<bool> {
    let mut left = fs::File::open(source)?;
    let mut right = fs::File::open(installed)?;
    let mut left_bytes = [0; 8 * 1024];
    let mut right_bytes = [0; 8 * 1024];
    let mut remaining = size;
    while remaining != 0 {
        let chunk = remaining.min(left_bytes.len() as u64) as usize;
        left.read_exact(&mut left_bytes[..chunk])?;
        right.read_exact(&mut right_bytes[..chunk])?;
        if left_bytes[..chunk] != right_bytes[..chunk] {
            return Ok(false);
        }
        remaining -= chunk as u64;
    }
    Ok(left.read(&mut left_bytes[..1])? == 0 && right.read(&mut right_bytes[..1])? == 0)
}

fn fallback_manifest_matches(installed: &Path, contents: &str) -> io::Result<bool> {
    let metadata = fs::symlink_metadata(installed)?;
    if !metadata.is_file() || metadata.len() != contents.len() as u64 {
        return Ok(false);
    }
    let mut bytes = Vec::with_capacity(contents.len());
    fs::File::open(installed)?
        .take(contents.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes == contents.as_bytes())
}

fn configured_plugins_from_codex_home(
    codex_home: &Path,
    read_error_message: &str,
    parse_error_message: &str,
) -> HashMap<String, PluginConfig> {
    let config_path = codex_home.join(CONFIG_TOML_FILE);
    let user_config = match fs::read_to_string(&config_path) {
        Ok(user_config) => user_config,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return HashMap::new(),
        Err(err) => {
            warn!(
                target: "codex_core_plugins::loader",
                path = %config_path.display(),
                error = %err,
                "{read_error_message}"
            );
            return HashMap::new();
        }
    };

    let user_config = match toml::from_str::<toml::Value>(&user_config) {
        Ok(user_config) => user_config,
        Err(err) => {
            warn!(
                target: "codex_core_plugins::loader",
                path = %config_path.display(),
                error = %err,
                "{parse_error_message}"
            );
            return HashMap::new();
        }
    };

    crate::marketplace_policy::decode_configured_plugins(&user_config).unwrap_or_else(|err| {
        warn!(target: "codex_core_plugins::loader", "invalid plugins config: {err}");
        HashMap::new()
    })
}

fn configured_plugin_ids(
    configured_plugins: HashMap<String, PluginConfig>,
    invalid_plugin_key_message: &str,
) -> Vec<PluginId> {
    configured_plugins
        .into_keys()
        .filter_map(|plugin_key| match PluginId::parse(&plugin_key) {
            Ok(plugin_id) => Some(plugin_id),
            Err(err) => {
                warn!(
                    target: "codex_core_plugins::loader",
                    plugin_key,
                    error = %err,
                    "{invalid_plugin_key_message}"
                );
                None
            }
        })
        .collect()
}

fn curated_plugin_ids_from_config_keys(
    configured_plugins: HashMap<String, PluginConfig>,
) -> Vec<PluginId> {
    let mut configured_curated_plugin_ids = configured_plugin_ids(
        configured_plugins,
        "ignoring invalid configured plugin key during curated sync setup",
    )
    .into_iter()
    .filter(|plugin_id| is_openai_curated_marketplace_name(plugin_id.marketplace_name()))
    .collect::<Vec<_>>();
    configured_curated_plugin_ids.sort_unstable_by_key(PluginId::as_key);
    configured_curated_plugin_ids
}

pub fn configured_curated_plugin_ids_from_codex_home(codex_home: &Path) -> Vec<PluginId> {
    curated_plugin_ids_from_config_keys(configured_plugins_from_codex_home(
        codex_home,
        "failed to read user config while refreshing curated plugin cache",
        "failed to parse user config while refreshing curated plugin cache",
    ))
}
