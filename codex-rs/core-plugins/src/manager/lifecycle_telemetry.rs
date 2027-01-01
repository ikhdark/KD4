//! Owns how a plugin and its install failures are described to analytics.

use codex_plugin::PluginCapabilitySummary;
use codex_plugin::PluginId;
use codex_plugin::PluginTelemetryMetadata;
use codex_utils_absolute_path::AbsolutePathBuf;
use tracing::warn;

use crate::loader::plugin_capability_summary_from_root;
use crate::manager::PluginsManager;
use crate::manager::lifecycle::PluginInstallError;
use crate::marketplace::MarketplaceError;
use crate::store::PluginStoreError;

const REMOTE_IDENTITY_UNREADABLE: &str = "failed to read persisted remote plugin identity";

impl PluginsManager {
    pub(super) fn cached_remote_plugin_id(&self, plugin_id: &PluginId) -> Option<String> {
        let cache = self.remote_installed_plugins_cache.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.as_ref()?.iter().find_map(|plugin| {
            (plugin.name == plugin_id.plugin_name()
                && plugin.marketplace_name == plugin_id.marketplace_name())
                .then(|| plugin.id.clone())
        })
    }

    fn remote_plugin_id_for(&self, plugin_id: &PluginId) -> Option<String> {
        let cached_remote_plugin_id = self.cached_remote_plugin_id(plugin_id);
        if cached_remote_plugin_id.is_some() {
            return cached_remote_plugin_id;
        }

        match self.store.committed_remote_plugin_id(plugin_id) {
            Ok(remote_plugin_id) => remote_plugin_id,
            Err(err) => {
                tracing::warn!(
                    target: "codex_core_plugins::manager",
                    plugin_id = %plugin_id.as_key(),
                    error = %err,
                    "{REMOTE_IDENTITY_UNREADABLE}"
                );
                None
            }
        }
    }

    async fn installed_plugin_root(&self, plugin_id: &PluginId) -> Option<AbsolutePathBuf> {
        let store = self.store.clone();
        let plugin_id = plugin_id.clone();
        match tokio::task::spawn_blocking(move || store.active_plugin_root(&plugin_id)).await {
            Ok(root) => root,
            Err(err) => {
                warn!(
                    target: "codex_core_plugins::manager",
                    error = %err, "failed to inspect installed plugin root"
                );
                None
            }
        }
    }

    pub async fn telemetry_metadata_for_installed_plugin(
        &self,
        plugin_id: &PluginId,
    ) -> PluginTelemetryMetadata {
        let mut metadata = self.telemetry_metadata_for_plugin_id_async(plugin_id).await;
        metadata.capability_summary = match self.installed_plugin_root(plugin_id).await {
            Some(plugin_root) => plugin_capability_summary_from_root(plugin_id, &plugin_root).await,
            None => None,
        };
        metadata
    }

    async fn telemetry_metadata_for_plugin_id_async(
        &self,
        plugin_id: &PluginId,
    ) -> PluginTelemetryMetadata {
        let cached_remote_plugin_id = self.cached_remote_plugin_id(plugin_id);
        let remote_plugin_id = if cached_remote_plugin_id.is_some() {
            cached_remote_plugin_id
        } else {
            let store = self.store.clone();
            let lookup_plugin_id = plugin_id.clone();
            match tokio::task::spawn_blocking(move || store.committed_remote_plugin_id(&lookup_plugin_id))
                .await
            {
                Ok(Ok(id)) => id,
                Ok(Err(err)) => {
                    warn!(
                        target: "codex_core_plugins::manager",
                        plugin_id = %plugin_id.as_key(), error = %err, "{REMOTE_IDENTITY_UNREADABLE}"
                    );
                    None
                }
                Err(err) => {
                    warn!(
                        target: "codex_core_plugins::manager",
                        plugin_id = %plugin_id.as_key(), error = %err, "failed to inspect persisted remote plugin identity"
                    );
                    None
                }
            }
        };
        PluginTelemetryMetadata {
            plugin_id: Some(plugin_id.clone()),
            remote_plugin_id,
            capability_summary: None,
        }
    }

    pub async fn telemetry_metadata_for_installed_plugin_with_remote_id(
        &self,
        plugin_id: &PluginId,
        remote_plugin_id: &str,
    ) -> PluginTelemetryMetadata {
        let mut metadata = PluginTelemetryMetadata {
            plugin_id: Some(plugin_id.clone()),
            remote_plugin_id: Some(remote_plugin_id.to_string()),
            capability_summary: None,
        };
        metadata.capability_summary = match self.installed_plugin_root(plugin_id).await {
            Some(plugin_root) => plugin_capability_summary_from_root(plugin_id, &plugin_root).await,
            None => None,
        };
        metadata
    }

    pub fn telemetry_metadata_for_plugin_id_with_remote_id(
        &self,
        plugin_id: &PluginId,
        remote_plugin_id: &str,
    ) -> PluginTelemetryMetadata {
        PluginTelemetryMetadata {
            remote_plugin_id: Some(remote_plugin_id.to_string()),
            plugin_id: Some(plugin_id.clone()),
            capability_summary: None,
        }
    }

    pub fn telemetry_metadata_for_capability_summary(
        &self,
        summary: &PluginCapabilitySummary,
    ) -> Option<PluginTelemetryMetadata> {
        let plugin_id = PluginId::parse(&summary.config_name).ok()?;
        Some(PluginTelemetryMetadata {
            remote_plugin_id: self.remote_plugin_id_for(&plugin_id),
            plugin_id: Some(plugin_id),
            capability_summary: Some(summary.clone()),
        })
    }

    pub(super) async fn track_plugin_install_resolution_failed(&self, err: &MarketplaceError) {
        let plugin_id = match err {
            MarketplaceError::PluginNotFound {
                plugin_name,
                marketplace_name,
            }
            | MarketplaceError::PluginNotAvailable {
                plugin_name,
                marketplace_name,
            } => PluginId::new(plugin_name.clone(), marketplace_name.clone()).ok(),
            MarketplaceError::Io { .. }
            | MarketplaceError::MarketplaceNotFound { .. }
            | MarketplaceError::SourceChanged { .. }
            | MarketplaceError::InvalidMarketplaceFile { .. }
            | MarketplaceError::InvalidPlugin(_) => None,
        };
        if let Some(plugin_id) = plugin_id {
            self.track_plugin_install_failed(
                &plugin_id,
                marketplace_error_type(err),
                /*sub_error_type*/ None,
                err.to_string(),
            )
            .await;
        } else {
            tracing::warn!(
                target: "codex_core_plugins::manager",
                error_type = %marketplace_error_type(err),
                error = %err,
                "plugin install failed while resolving marketplace plugin"
            );
        }
    }

    pub(super) async fn track_plugin_install_failed(
        &self,
        plugin_id: &PluginId,
        error_type: &'static str,
        sub_error_type: Option<String>,
        error_message: String,
    ) {
        tracing::warn!(
            target: "codex_core_plugins::manager",
            plugin_id = %plugin_id.as_key(),
            error_type = %error_type,
            sub_error_type = sub_error_type.as_deref(),
            error = %error_message,
            "plugin install failed"
        );
        let analytics_events_client = match self.analytics_events_client.read() {
            Ok(client) => client.clone(),
            Err(err) => err.into_inner().clone(),
        };
        if let Some(analytics_events_client) = analytics_events_client {
            analytics_events_client.track_plugin_install_failed(
                self.telemetry_metadata_for_plugin_id_async(plugin_id).await,
                error_type.to_string(),
            );
        }
    }

    pub(super) fn enqueue_plugin_lifecycle_telemetry(
        &self,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let (done, next) = tokio::sync::oneshot::channel();
        let previous = self.plugin_telemetry_tail.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(next);
        tokio::spawn(async move {
            // An uninstall following a returned install must not overtake its
            // lifecycle event just because their enrichment takes different time.
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            work.await;
            let _ = done.send(());
        });
    }
}

pub(super) fn plugin_install_error_type(err: &PluginInstallError) -> &'static str {
    match err {
        PluginInstallError::Marketplace(err) => marketplace_error_type(err),
        PluginInstallError::Store(err) => plugin_store_error_type(err),
        PluginInstallError::Config(_) => "config",
        PluginInstallError::Join(_) => "join",
    }
}

pub(super) fn plugin_install_sub_error_type(err: &PluginInstallError) -> Option<String> {
    match err {
        PluginInstallError::Store(err) => err.sub_error_type(),
        PluginInstallError::Marketplace(_)
        | PluginInstallError::Config(_)
        | PluginInstallError::Join(_) => None,
    }
}

fn marketplace_error_type(err: &MarketplaceError) -> &'static str {
    match err {
        MarketplaceError::Io { .. } => "marketplace_io",
        MarketplaceError::MarketplaceNotFound { .. } => "marketplace_not_found",
        MarketplaceError::SourceChanged { .. } => "marketplace_changed",
        MarketplaceError::InvalidMarketplaceFile { .. } => "invalid_marketplace_file",
        MarketplaceError::PluginNotFound { .. } => "plugin_not_found",
        MarketplaceError::PluginNotAvailable { .. } => "plugin_not_available",
        MarketplaceError::InvalidPlugin(_) => "invalid_plugin",
    }
}

fn plugin_store_error_type(err: &PluginStoreError) -> &'static str {
    match err {
        PluginStoreError::Io { .. } => "store_io",
        PluginStoreError::Uncommitted => "store_uncommitted",
        PluginStoreError::Invalid(_) => "store_invalid",
    }
}
