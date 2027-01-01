//! Reconciles local plugin bundles with the remote installed inventory.

use super::RemoteInstalledPluginBundleSyncError;
use super::RemoteInstalledPluginBundleSyncGuard;
use super::RemoteInstalledPluginBundleSyncOutcome;
use super::RemoteInstalledPluginBundleSyncResult;
use super::RemotePluginCacheMutationKey;
use super::acquire_remote_plugin_cache_mutation;
use super::remote_plugin_cache_root;
use super::super::REMOTE_CREATED_BY_ME_MARKETPLACE_NAME;
use super::super::REMOTE_GLOBAL_MARKETPLACE_NAME;
use super::super::REMOTE_WORKSPACE_MARKETPLACE_NAME;
use super::super::REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME;
use super::super::REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME;
use super::super::REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME;
use super::super::RemotePluginCatalogError;
use super::super::RemotePluginDirectoryItem;
use super::super::RemotePluginScope;
use super::super::RemotePluginServiceConfig;
use super::super::ensure_chatgpt_auth;
use super::super::fetch_installed_plugins_for_scope_with_download_url;
use super::super::installed_inventory::readable_cache_entry;
use crate::store::PluginStore;
use crate::store::PluginStoreError;
use crate::store::is_reserved_plugin_cache_entry;
use crate::store::plugin_cache_entry_from_transaction_record;
use codex_login::CodexAuth;
use codex_plugin::PluginId;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::task::JoinSet;
use tracing::warn;

const MAX_CONCURRENT_BUNDLE_INSTALLS: usize = 4;

pub(super) async fn sync_remote_installed_plugin_bundles_with_registration(
    codex_home: PathBuf,
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    registration: Arc<RemoteInstalledPluginBundleSyncGuard>,
) -> RemoteInstalledPluginBundleSyncResult {
    let mut outcome = RemoteInstalledPluginBundleSyncOutcome::default();
    let result =
        sync_remote_installed_plugin_bundles_inner(codex_home, config, auth, &mut outcome, registration)
            .await;
    outcome.installed_plugin_ids.sort();
    outcome.installed_plugin_ids.dedup();
    outcome.removed_cache_plugin_ids.sort();
    outcome.failed_remote_plugin_ids.sort();
    outcome.failed_remote_plugin_ids.dedup();
    match result {
        Ok(()) => Ok(outcome),
        Err(source) if outcome.changed_local_cache() => {
            Err(RemoteInstalledPluginBundleSyncError::Partial {
                outcome,
                source: Box::new(source),
            })
        }
        Err(err) => Err(err),
    }
}

struct BundleCandidate {
    plugin: RemotePluginDirectoryItem,
    local_id: PluginId,
}

impl BundleCandidate {
    fn release_version(&self) -> Option<&str> {
        self.plugin
            .release
            .version
            .as_deref()
            .map(str::trim)
            .filter(|version| !version.is_empty())
    }
}

type CacheInspection = Option<Result<(), PluginStoreError>>;

fn inspect_cached_bundle(
    store: &PluginStore,
    candidate: &BundleCandidate,
    registration: &RemoteInstalledPluginBundleSyncGuard,
) -> CacheInspection {
    let lease = store.read_plugin(&candidate.local_id).ok()?;
    if !registration.is_current() {
        return Some(Ok(()));
    }
    if !candidate.release_version().is_some_and(|expected| {
        lease.root.as_ref().and_then(|root| root.as_path().file_name())
            .and_then(std::ffi::OsStr::to_str) == Some(expected)
    }) {
        return None;
    }
    // Equal version strings are not provenance. Reacquire a verified
    // bundle instead of attributing unidentified cached bytes to the inventory.
    match lease.remote_plugin_id() {
        Ok(Some(existing)) if existing == candidate.plugin.id => Some(Ok(())),
        Ok(_) => None,
        Err(err) => Some(Err(err)),
    }
}

async fn sync_remote_installed_plugin_bundles_inner(
    codex_home: PathBuf,
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    outcome: &mut RemoteInstalledPluginBundleSyncOutcome,
    registration: Arc<RemoteInstalledPluginBundleSyncGuard>,
) -> Result<(), RemoteInstalledPluginBundleSyncError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let fetch = |scope| async move {
        let inventory =
            fetch_installed_plugins_for_scope_with_download_url(config, auth, scope).await?;
        let received = inventory.records.len() + inventory.unreadable;
        let plugins = inventory
            .records
            .into_iter()
            .filter_map(|item| readable_cache_entry(&item).map(|projected| (item, projected)))
            .collect::<Vec<_>>();
        let complete = plugins.len() == received;
        Ok::<_, RemotePluginCatalogError>((plugins, complete))
    };
    let (global, workspace, user) = tokio::join!(
        fetch(RemotePluginScope::Global),
        fetch(RemotePluginScope::Workspace),
        fetch(RemotePluginScope::User),
    );

    let mut scope_failure = None;
    let mut every_record_read = true;
    let mut installed_snapshot = Vec::new();
    let mut installed_names = BTreeMap::<String, BTreeSet<String>>::new();
    let mut candidates = BTreeMap::<String, Vec<BundleCandidate>>::new();
    for (scope, result) in [
        (RemotePluginScope::Global, global),
        (RemotePluginScope::Workspace, workspace),
        (RemotePluginScope::User, user),
    ] {
        let (plugins, complete) = match result {
            Ok(scope) => scope,
            Err(error) => {
                warn!(
                    target: "codex_core_plugins::remote::remote_installed_plugin_sync",
                    ?scope, %error, "remote installed plugin inventory scope failed"
                );
                scope_failure.get_or_insert(error);
                continue;
            }
        };
        every_record_read &= complete;
        for (item, projected) in plugins {
            let plugin = item.plugin;
            let marketplace = &projected.marketplace_name;
            installed_names
                .entry(marketplace.clone())
                .or_default()
                .insert(plugin.name.to_ascii_lowercase());
            match PluginId::new(plugin.name.clone(), marketplace.clone()) {
                Ok(local_id) => {
                    // A group keeps catalog order for colliding destinations,
                    // including case-only aliases on case-insensitive filesystems.
                    candidates
                        .entry(local_id.as_key().to_ascii_lowercase())
                        .or_default()
                        .push(BundleCandidate { plugin, local_id });
                }
                Err(error) => {
                    warn!(
                        target: "codex_core_plugins::remote::remote_installed_plugin_sync",
                        remote_plugin_id = %plugin.id, plugin = %plugin.name, %marketplace, %error,
                        "skipping remote installed plugin with invalid local cache id"
                    );
                    outcome.failed_remote_plugin_ids.push(plugin.id);
                }
            }
            installed_snapshot.push(projected);
        }
    }
    registration.accept_installed_snapshot(scope_failure.is_none().then_some(installed_snapshot));
    if !registration.is_current() {
        return Ok(());
    }
    if candidates.is_empty()
        && let Some(error) = scope_failure.take()
    {
        return Err(error.into());
    }

    let runtime = tokio::runtime::Handle::current();
    let cache_registration = Arc::clone(&registration);
    let store_home = codex_home.clone();
    let (store, inspected) = tokio::task::spawn_blocking(move || {
        let store = PluginStore::try_new(store_home)?;
        // One blocking dispatch for every first-entry cache inspection; fully
        // cached inventories never create the per-group async download tasks.
        let mut misses = Vec::new();
        let mut failed = Vec::new();
        for group in candidates.into_values() {
            let mut group = group.into_iter();
            let Some(candidate) = group.next() else { continue; };
            let conflicts = group.filter(|other| {
                candidate.plugin.id != other.plugin.id
                    || candidate.release_version() != other.release_version()
            }).collect::<Vec<_>>();
            if !conflicts.is_empty() {
                // Multiple desired identities for one local slot are an
                // inventory conflict, not a chain of successive replacements.
                warn!(
                    target: "codex_core_plugins::remote::remote_installed_plugin_sync",
                    local_plugin_id = %candidate.local_id.as_key(), "conflicting remote plugin declarations; keeping the existing committed bundle"
                );
                failed.push(candidate.plugin.id);
                failed.extend(conflicts.into_iter().map(|other| other.plugin.id));
                continue;
            }
            match inspect_cached_bundle(&store, &candidate, &cache_registration) {
                Some(Ok(())) => {}
                Some(Err(error)) => record_identity_failure(&candidate, &error, &mut failed),
                None => misses.push(candidate),
            }
        }
        Ok::<_, PluginStoreError>((store, (misses, failed)))
    })
    .await??;
    let (misses, failed) = inspected;
    outcome.failed_remote_plugin_ids.extend(failed);

    let mut queued = misses.into_iter();
    let mut tasks = JoinSet::new();
    let mut install_error = None;
    loop {
        while tasks.len() < MAX_CONCURRENT_BUNDLE_INSTALLS {
            let Some(candidate) = queued.next() else {
                break;
            };
            tasks.spawn(install_bundle_group(
                store.clone(),
                config.clone(),
                Arc::clone(&registration),
                candidate,
            ));
        }
        let Some(result) = tasks.join_next().await else {
            break;
        };
        match result {
            Ok(install) => {
                outcome.installed_plugin_ids.extend(install.installed);
                outcome.failed_remote_plugin_ids.extend(install.failed);
                outcome.retryable_failure |= install.retryable;
            }
            Err(error) => {
                install_error.get_or_insert(error);
            }
        }
    }
    if let Some(error) = install_error {
        return Err(error.into());
    }
    if let Some(error) = scope_failure {
        // Partial inventory can authorize installs, never the retirement of
        // any absent name: neither workspace nor user responses are disjoint.
        return Err(error.into());
    }

    if !every_record_read {
        // An unreadable record may belong to any cached plugin. Retire none.
        return Ok(());
    }

    let (removed, result) = tokio::task::spawn_blocking(move || {
        let mut removed = Vec::new();
        let mut retired = Vec::new();
        let result = retire_stale_remote_plugin_caches(
            &codex_home,
            &installed_names,
            &registration,
            &mut removed,
            &mut retired,
        );
        drop(registration);
        // Detached paths are private and reserved. Their recursive disposal
        // neither owns the active sync nor delays logical-change notification.
        if !retired.is_empty() {
            runtime.spawn_blocking(move || dispose_retired_bundle_caches(retired));
        }
        (removed, result)
    })
    .await?;
    outcome.removed_cache_plugin_ids = removed;
    result.map_err(RemoteInstalledPluginBundleSyncError::CacheRemove)
}

fn record_identity_failure(
    candidate: &BundleCandidate,
    error: &PluginStoreError,
    failed: &mut Vec<String>,
) {
    warn!(
        target: "codex_core_plugins::remote::remote_installed_plugin_sync",
        remote_plugin_id = %candidate.plugin.id,
        plugin = %candidate.plugin.name,
        marketplace = %candidate.local_id.marketplace_name(),
        %error,
        "failed to persist identity for cached remote installed plugin"
    );
    failed.push(candidate.plugin.id.clone());
}

#[derive(Default)]
struct BundleInstall {
    installed: Option<String>,
    failed: Option<String>,
    retryable: bool,
}

async fn install_bundle_group(
    store: PluginStore,
    config: RemotePluginServiceConfig,
    registration: Arc<RemoteInstalledPluginBundleSyncGuard>,
    candidate: BundleCandidate,
) -> BundleInstall {
    if !registration.is_current() {
        return BundleInstall::default();
    }
    let plugin = &candidate.plugin;
    let marketplace = candidate.local_id.marketplace_name();
    let bundle = match crate::remote_bundle::validate_remote_plugin_bundle(
        &plugin.id,
        marketplace,
        &plugin.name,
        candidate.release_version(),
        plugin.release.bundle_download_url.as_deref(),
        plugin.release.app_manifest.clone(),
    ) {
        Ok(bundle) => bundle,
        Err(error) => {
            warn!(
                target: "codex_core_plugins::remote::remote_installed_plugin_sync",
                remote_plugin_id = %plugin.id, plugin = %plugin.name, %marketplace, %error,
                "skipping remote installed plugin bundle download"
            );
            return BundleInstall { failed: Some(plugin.id.clone()), ..Default::default() };
        }
    };
    let mutation = acquire_remote_plugin_cache_mutation(
        Arc::clone(&registration.root),
        marketplace,
        &plugin.name,
        Some(Arc::clone(&registration)),
    );
    match crate::remote_bundle::download_and_install_remote_plugin_bundle_with_guard(
        store.codex_home().as_path().to_path_buf(),
        bundle,
        &config.http_clients,
        mutation,
    )
    .await
    {
        Ok(result) => BundleInstall {
            installed: Some(result.plugin_id.as_key()),
            ..Default::default()
        },
        Err(error) => {
            warn!(
                target: "codex_core_plugins::remote::remote_installed_plugin_sync",
                remote_plugin_id = %plugin.id, plugin = %plugin.name, %marketplace, %error,
                "failed to download remote installed plugin bundle"
            );
            BundleInstall {
                failed: Some(plugin.id.clone()),
                retryable: error.is_retryable(),
                ..Default::default()
            }
        }
    }
}

fn retire_stale_remote_plugin_caches(
    codex_home: &Path,
    installed_plugin_names_by_marketplace: &BTreeMap<String, BTreeSet<String>>,
    registration: &RemoteInstalledPluginBundleSyncGuard,
    removed_cache_plugin_ids: &mut Vec<String>,
    retired_dirs: &mut Vec<tempfile::TempDir>,
) -> Result<(), String> {
    if !registration.is_current() {
        return Ok(());
    }
    for marketplace_name in [
        REMOTE_GLOBAL_MARKETPLACE_NAME,
        REMOTE_CREATED_BY_ME_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME,
    ] {
        let marketplace_root = remote_plugin_cache_root(codex_home).join(marketplace_name);
        if !marketplace_root.exists() {
            continue;
        }
        let installed_plugin_names = installed_plugin_names_by_marketplace.get(marketplace_name);
        for entry in fs::read_dir(&marketplace_root).map_err(|err| {
            format!(
                "failed to read remote plugin cache directory {}: {err}",
                marketplace_root.display()
            )
        })? {
            if !registration.is_current() {
                return Ok(());
            }
            let entry = entry.map_err(|err| {
                format!(
                    "failed to enumerate remote plugin cache directory {}: {err}",
                    marketplace_root.display()
                )
            })?;
            let plugin_name = entry.file_name().into_string().map_err(|file_name| {
                format!(
                    "remote plugin cache entry under {} is not valid UTF-8: {:?}",
                    marketplace_root.display(),
                    file_name
                )
            })?;
            // A crashed replacement can leave only its record and private
            // backup. Reconcile the same logical entry even without a public
            // directory, or a later read could restore it after retirement.
            let plugin_name =
                if let Some(name) = plugin_cache_entry_from_transaction_record(&plugin_name) {
                    name.to_string()
                } else if is_reserved_plugin_cache_entry(&plugin_name) {
                    continue;
                } else {
                    plugin_name
                };
            if installed_plugin_names.is_some_and(|names|
                names.contains(&plugin_name.to_ascii_lowercase())
            ) {
                continue;
            }

            let cache_path = marketplace_root.join(&plugin_name);
            let _entry_lock = match crate::store::try_lock_plugin_cache_entry(&cache_path) {
                Ok(lock) => lock,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(error) => {
                    return Err(format!(
                        "failed to own stale plugin cache entry {}: {error}",
                        cache_path.display()
                    ));
                }
            };
            let key = RemotePluginCacheMutationKey {
                marketplace_name: marketplace_name.to_string(),
                plugin_name: plugin_name.clone(),
            };
            let _publication = match registration
                .root
                .lock_for_publication(Some(registration), Some(&key))
            {
                Ok(Some(publication)) => publication,
                Ok(None) => continue,
                Err(_) => return Ok(()),
            };
            crate::store::recover_plugin_cache_entry(codex_home, &cache_path).map_err(|err| {
                format!("failed to recover stale plugin cache entry {}: {err}", cache_path.display())
            })?;
            if !cache_path.try_exists().map_err(|err| {
                format!("failed to inspect recovered plugin cache entry {}: {err}", cache_path.display())
            })? {
                continue;
            }
            if !crate::store::is_remote_publication(&cache_path).map_err(|err| err.to_string())? {
                continue;
            }
            let retired = tempfile::Builder::new()
                .prefix(".plugin-stale-")
                .tempdir_in(&marketplace_root)
                .map_err(|err| {
                    format!("failed to stage stale remote plugin cache removal: {err}")
                })?;
            fs::rename(&cache_path, retired.path().join("stale-plugin-root")).map_err(|err| {
                format!(
                    "failed to retire stale remote plugin cache entry {}: {err}",
                    cache_path.display()
                )
            })?;
            let plugin_key = PluginId::new(plugin_name.clone(), marketplace_name.to_string())
                .map(|plugin_id| plugin_id.as_key())
                .unwrap_or_else(|_| format!("{plugin_name}@{marketplace_name}"));
            removed_cache_plugin_ids.push(plugin_key);
            retired_dirs.push(retired);
        }
    }

    Ok(())
}

fn dispose_retired_bundle_caches(retired_dirs: Vec<tempfile::TempDir>) {
    for retired in retired_dirs {
        let retired_path = retired.path().to_path_buf();
        if let Err(error) = retired.close() {
            warn!(
                target: "codex_core_plugins::remote::remote_installed_plugin_sync",
                path = %retired_path.display(), %error,
                "failed to dispose of retired remote plugin cache"
            );
        }
    }
}
