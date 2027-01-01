//! Installing or removing one plugin.

use super::PluginsManager;
use crate::is_openai_curated_marketplace_name;
use crate::loader::curated_plugin_cache_version;
use crate::loader::local_plugin_source_identity;
use crate::loader::materialize_marketplace_plugin_source;
use crate::loader::plugin_capability_summary_from_root;
use crate::marketplace::MarketplaceError;
use crate::marketplace::ResolvedMarketplacePlugin;
use crate::marketplace::find_installable_marketplace_plugin;
use crate::marketplace::restart_if_changed;
use crate::marketplace_policy::MarketplacePolicy;
use crate::startup_sync::curated_plugins_repo_path;
use crate::startup_sync::read_curated_plugins_sha;
use crate::store::PluginStore;
use crate::store::PluginStoreError;
use crate::store::RetiredPluginRoot;
use codex_config::ConfigLayerStack;
use codex_config::clear_user_plugin_config_blocking;
use codex_config::restore_user_plugin_enabled_blocking;
use codex_config::enable_user_plugin_blocking;
use codex_plugin::PluginId;
use codex_plugin::PluginIdError;
use codex_plugin::PluginTelemetryMetadata;
use codex_utils_absolute_path::AbsolutePathBuf;
use tracing::warn;
use crate::marketplace::MarketplacePluginAuthPolicy;
use crate::manager::lifecycle_telemetry::plugin_install_error_type;
use crate::manager::lifecycle_telemetry::plugin_install_sub_error_type;

impl PluginsManager {
    pub async fn install_plugin(
        &self,
        config_layer_stack: &ConfigLayerStack,
        request: PluginInstallRequest,
    ) -> Result<PluginInstallOutcome, PluginInstallError> {
        let (resolved, curated_snapshot, marketplace_snapshot) = self
            .resolve_installable_plugin(config_layer_stack, &request)
            .await?;
        let plugin_id = resolved.plugin_id.clone();
        match self.install_resolved_plugin(resolved, curated_snapshot, marketplace_snapshot).await {
            Ok(outcome) => Ok(outcome),
            Err(err) => {
                self.track_plugin_install_failed(
                    &plugin_id,
                    plugin_install_error_type(&err),
                    plugin_install_sub_error_type(&err),
                    err.to_string(),
                )
                .await;
                Err(err)
            }
        }
    }

    async fn resolve_installable_plugin(
        &self,
        config_layer_stack: &ConfigLayerStack,
        request: &PluginInstallRequest,
    ) -> Result<(ResolvedMarketplacePlugin, Option<(std::fs::File, String)>, Option<(std::fs::File, String)>), PluginInstallError> {
        let config_layer_stack = config_layer_stack.clone();
        let request = request.clone();
        let codex_home = self.codex_home.clone();
        let restriction_product = self.restriction_product;
        let result = tokio::task::spawn_blocking(move || restart_if_changed(|| {
            let curated_root = curated_plugins_repo_path(&codex_home);
            let curated_path = request.marketplace_path.as_path().starts_with(&curated_root)
                || std::fs::canonicalize(request.marketplace_path.as_path()).ok()
                    .zip(std::fs::canonicalize(&curated_root).ok())
                    .is_some_and(|(path, root)| path.starts_with(root));
            let lock_snapshot = || crate::startup_sync::lock_curated_plugins_startup_sync(&codex_home)
                .map_err(|message| MarketplaceError::InvalidMarketplaceFile {
                    path: request.marketplace_path.to_path_buf(), message,
                });
            // Known curated paths are leased before the first read, including
            // activation's temporary missing-root window. Unrelated marketplaces
            // must not wait behind a curated network sync.
            let mut snapshot = if curated_path { Some(lock_snapshot()?) } else { None };
            let mut resolved = find_installable_marketplace_plugin(
                &request.marketplace_path,
                &request.plugin_name,
                restriction_product,
            )?;
            if snapshot.is_none()
                && is_openai_curated_marketplace_name(resolved.plugin_id.marketplace_name())
            {
                snapshot = Some(lock_snapshot()?);
                // A discovery read is not snapshot authority. Select all source
                // and policy facts again under the lease before reading the SHA.
                resolved = find_installable_marketplace_plugin(
                    &request.marketplace_path,
                    &request.plugin_name,
                    restriction_product,
                )?;
            }
            let marketplace_snapshot = if !is_openai_curated_marketplace_name(resolved.plugin_id.marketplace_name()) {
                let marketplace_name = resolved.plugin_id.marketplace_name().to_string();
                let lease = crate::installed_marketplaces::lock_marketplace_operation(&codex_home, &marketplace_name)
                    .map_err(|err| MarketplaceError::InvalidMarketplaceFile {
                        path: request.marketplace_path.to_path_buf(),
                        message: crate::installed_marketplaces::marketplace_operation_unavailable(err),
                    })?;
                resolved = find_installable_marketplace_plugin(
                    &request.marketplace_path, &request.plugin_name, restriction_product,
                )?;
                if resolved.plugin_id.marketplace_name() != marketplace_name {
                    return Err(MarketplaceError::SourceChanged {
                        path: request.marketplace_path.to_path_buf(),
                    });
                }
                let root = crate::marketplace::marketplace_root_dir(&request.marketplace_path)?;
                let identity = crate::installed_marketplaces::marketplace_source_identity(root.as_path())
                    .map_err(|message| MarketplaceError::InvalidMarketplaceFile {
                        path: request.marketplace_path.to_path_buf(), message,
                    })?;
                Some((lease, identity))
            } else {
                None
            };
            MarketplacePolicy::from_requirements(config_layer_stack.requirements())
                .validate_install(
                    &config_layer_stack,
                    &codex_home,
                    &request.marketplace_path,
                    resolved.plugin_id.marketplace_name(),
                )
                .map_err(|message| MarketplaceError::InvalidMarketplaceFile {
                    path: request.marketplace_path.to_path_buf(),
                    message,
                })?;
            let curated_snapshot = if is_openai_curated_marketplace_name(resolved.plugin_id.marketplace_name()) {
                let version = read_curated_plugins_sha(&codex_home).ok_or_else(|| MarketplaceError::InvalidMarketplaceFile {
                    path: request.marketplace_path.to_path_buf(),
                    message: crate::startup_sync::CURATED_SHA_UNAVAILABLE.to_string(),
                })?;
                let snapshot = snapshot.ok_or_else(|| MarketplaceError::InvalidMarketplaceFile {
                    path: request.marketplace_path.to_path_buf(),
                    message: "curated marketplace source is not leased".to_string(),
                })?;
                Some((snapshot, curated_plugin_cache_version(&version)))
            } else {
                // Non-curated downloads/copies need no curated snapshot lease.
                drop(snapshot);
                None
            };
            Ok::<_, MarketplaceError>((resolved, curated_snapshot, marketplace_snapshot))
        }))
        .await
        .map_err(PluginInstallError::join)?;
        match result {
            Ok(resolved) => Ok(resolved),
            Err(err) => {
                self.track_plugin_install_resolution_failed(&err).await;
                Err(err.into())
            }
        }
    }

    async fn install_resolved_plugin(
        &self,
        resolved: ResolvedMarketplacePlugin,
        curated_snapshot: Option<(std::fs::File, String)>,
        marketplace_snapshot: Option<(std::fs::File, String)>,
    ) -> Result<PluginInstallOutcome, PluginInstallError> {
        let auth_policy = resolved.policy.authentication;
        let store = self.store.clone();
        let codex_home = self.codex_home.clone();
        let manifest_fallback_contents = resolved
            .manifest_fallback
            .contents_if_has_metadata()
            .map(str::to_string);
        // The worker owns staging, config persistence, and commit together so
        // cancelling its caller cannot roll back files while config is written.
        let (result, publication_id) = tokio::task::spawn_blocking(move || -> Result<_, PluginInstallError> {
            let (snapshot, plugin_version) = match curated_snapshot {
                Some((snapshot, version)) => (Some(snapshot), Some(version)),
                None => (None, None),
            };
            let local_source =
                local_plugin_source_identity(&resolved.source, manifest_fallback_contents.as_deref());
            let materialized =
                materialize_marketplace_plugin_source(codex_home.as_path(), &resolved.source)
                    .map_err(PluginStoreError::Invalid)?;
            let source_revision = local_source.or_else(|| materialized.plugin_source_revision_identity(
                &resolved.source,
                manifest_fallback_contents.as_deref(),
            ));
            let source_path = materialized.path;
            let mut pending_install = match (plugin_version, manifest_fallback_contents.as_deref()) {
                (Some(plugin_version), Some(manifest_contents)) => store
                    .begin_install_with_version_and_fallback_manifest(
                        source_path,
                        resolved.plugin_id,
                        plugin_version,
                        manifest_contents,
                    ),
                (Some(plugin_version), None) => store.begin_install_with_version(
                    source_path,
                    resolved.plugin_id,
                    plugin_version,
                ),
                (None, Some(manifest_contents)) => store.begin_install_with_fallback_manifest(
                    source_path,
                    resolved.plugin_id,
                    manifest_contents,
                ),
                (None, None) => store.begin_install(source_path, resolved.plugin_id),
            }?;
            if let Some((_, identity)) = marketplace_snapshot.as_ref() {
                pending_install.bind_marketplace_source(identity)?;
            }
            if let Some(identity) = source_revision.as_deref() {
                pending_install.bind_marketplace_plugin_source_revision(identity)?;
            }
            // begin_install has synchronously copied and bound the source into
            // its owned transaction. Release source leases before config locking.
            drop(snapshot);
            drop(marketplace_snapshot);
            pending_install.prepare_config_enable(codex_home.as_path())?;
            let enabled_restore = enable_user_plugin_blocking(
                codex_home.as_path(),
                pending_install.result().plugin_id.as_key(),
            )
            .map_err(anyhow::Error::from)?;
            // A failed commit rolls the files back, so undo the enable first
            // rather than leave config enabling a plugin that was withdrawn.
            let publication_id = pending_install.publication_id().to_string();
            let result = pending_install.commit_or_restore(|| {
                if let Some(restore) = enabled_restore
                    && let Err(err) =
                        restore_user_plugin_enabled_blocking(codex_home.as_path(), restore)
                {
                    warn!(
                        target: "codex_core_plugins::manager",
                        "failed to restore plugin config after failed install commit: {err}"
                    );
                }
            })?;
            Ok((result, publication_id))
        })
        .await
        .map_err(PluginInstallError::join)??;

        let analytics_events_client = match self.analytics_events_client.read() {
            Ok(client) => client.clone(),
            Err(err) => err.into_inner().clone(),
        };
        if let Some(analytics_events_client) = analytics_events_client {
            let plugin_id = result.plugin_id.clone();
            let remote_plugin_id = self.cached_remote_plugin_id(&plugin_id);
            let store = self.store.clone();
            self.enqueue_plugin_lifecycle_telemetry(async move {
                let lookup_id = plugin_id.clone();
                let lookup_publication = publication_id.clone();
                let lookup_store = store.clone();
                let (root, local_remote_id) = tokio::task::spawn_blocking(move || {
                    let lease = lookup_store.read_plugin(&lookup_id).ok()
                        .filter(|lease| lease.matches_publication(&lookup_publication));
                    let local_remote_id = lease.as_ref()
                        .and_then(|lease| lease.remote_plugin_id().ok().flatten());
                    (lease.and_then(|lease| lease.root), local_remote_id)
                }).await.unwrap_or_default();

                let mut capability_summary = if let Some(root) = root {
                    plugin_capability_summary_from_root(&plugin_id, &root).await
                } else {
                    None
                };
                // Do not let optional analytics lock out another install or
                // uninstall. Discard enrichment if the source was superseded.
                if capability_summary.is_some() {
                    let lookup_id = plugin_id.clone();
                    let still_current = tokio::task::spawn_blocking(move || {
                        store.read_plugin(&lookup_id).is_ok_and(|lease| lease.matches_publication(&publication_id))
                    }).await.unwrap_or(false);
                    if !still_current {
                        capability_summary = None;
                    }
                }
                analytics_events_client.track_plugin_installed(PluginTelemetryMetadata {
                    plugin_id: Some(plugin_id),
                    remote_plugin_id: remote_plugin_id.or(local_remote_id),
                    capability_summary,
                });
            });
        }

        Ok(PluginInstallOutcome {
            plugin_id: result.plugin_id,
            plugin_version: result.plugin_version,
            installed_path: result.installed_path,
            auth_policy,
        })
    }

    pub async fn uninstall_plugin(&self, plugin_id: String) -> Result<(), PluginUninstallError> {
        let plugin_id = PluginId::parse(&plugin_id)?;
        self.uninstall_plugin_id(plugin_id).await
    }

    async fn uninstall_plugin_id(&self, plugin_id: PluginId) -> Result<(), PluginUninstallError> {
        let analytics_events_client = self
            .analytics_events_client
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let cached_remote_id = analytics_events_client.as_ref()
            .and_then(|_| self.cached_remote_plugin_id(&plugin_id));
        let store = self.store.clone();
        let codex_home = self.codex_home.clone();
        let collect_telemetry = analytics_events_client.is_some();
        let uninstall_id = plugin_id.clone();
        // Keep rollback ownership with the config write even if the request ends.
        let retired = tokio::task::spawn_blocking(move || -> Result<_, PluginUninstallError> {
            let retired = uninstall_configured_plugin(&store, codex_home.as_path(), &uninstall_id)?;
            if collect_telemetry {
                Ok(retired)
            } else {
                if let Some(retired) = retired {
                    drop(tokio::task::spawn_blocking(move || drop(retired)));
                }
                Ok(None)
            }
        })
        .await
        .map_err(PluginUninstallError::join)??;

        if let Some(retired) = retired
            && let Some(analytics_events_client) = analytics_events_client
        {
            self.enqueue_plugin_lifecycle_telemetry(async move {
                // Use the transaction's private files, not the mutable live
                // installation. Disposal stays independent of the response.
                let Ok((retired, root, remote_plugin_id)) = tokio::task::spawn_blocking(move || {
                    let root = retired.active_root();
                    let remote_plugin_id = cached_remote_id.or_else(|| {
                        root.as_ref()?;
                        retired.remote_plugin_id().ok().flatten()
                    });
                    (retired, root, remote_plugin_id)
                }).await else { return; };
                if let Some(root) = root {
                    let capability_summary = plugin_capability_summary_from_root(&plugin_id, &root).await;
                    analytics_events_client.track_plugin_uninstalled(PluginTelemetryMetadata {
                        plugin_id: Some(plugin_id),
                        remote_plugin_id,
                        capability_summary,
                    });
                }
                drop(tokio::task::spawn_blocking(move || drop(retired)));
            });
        }

        Ok(())
    }
}

/// Removes the installed files and the user's config entry of one plugin together.
pub(crate) fn uninstall_configured_plugin(
    store: &PluginStore,
    codex_home: &std::path::Path,
    plugin_id: &PluginId,
) -> Result<Option<RetiredPluginRoot>, PluginUninstallError> {
    let mut pending_uninstall = store.begin_uninstall(plugin_id)?;
    pending_uninstall.prepare_config_clear(codex_home, plugin_id)?;
    clear_user_plugin_config_blocking(codex_home, &plugin_id.as_key())
        .map_err(anyhow::Error::from)?;
    Ok(pending_uninstall.commit_with_retired_root()?)
}

#[derive(Debug, thiserror::Error)]
pub enum PluginInstallError {
    #[error("{0}")]
    Marketplace(#[from] MarketplaceError),

    #[error("{0}")]
    Store(#[from] PluginStoreError),

    #[error("{0}")]
    Config(#[from] anyhow::Error),

    #[error("failed to join plugin install task: {0}")]
    Join(#[from] tokio::task::JoinError),
}

impl PluginInstallError {
    fn join(source: tokio::task::JoinError) -> Self {
        Self::Join(source)
    }

    pub fn is_invalid_request(&self) -> bool {
        matches!(
            self,
            Self::Marketplace(
                MarketplaceError::MarketplaceNotFound { .. }
                    | MarketplaceError::SourceChanged { .. }
                    | MarketplaceError::InvalidMarketplaceFile { .. }
                    | MarketplaceError::PluginNotFound { .. }
                    | MarketplaceError::PluginNotAvailable { .. }
                    | MarketplaceError::InvalidPlugin(_)
            ) | Self::Store(PluginStoreError::Uncommitted | PluginStoreError::Invalid(_))
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PluginUninstallError {
    #[error("{0}")]
    InvalidPluginId(#[from] PluginIdError),

    #[error("{0}")]
    Store(#[from] PluginStoreError),

    #[error("{0}")]
    Config(#[from] anyhow::Error),

    #[error("failed to join plugin uninstall task: {0}")]
    Join(#[from] tokio::task::JoinError),
}

impl PluginUninstallError {
    fn join(source: tokio::task::JoinError) -> Self {
        Self::Join(source)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInstallRequest {
    pub plugin_name: String,
    pub marketplace_path: AbsolutePathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInstallOutcome {
    pub plugin_id: PluginId,
    pub plugin_version: String,
    pub installed_path: AbsolutePathBuf,
    pub auth_policy: MarketplacePluginAuthPolicy,
}
